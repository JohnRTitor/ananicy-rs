use {
    ananicy_core::types::Pid,
    rustix::{buffer::spare_capacity, event::epoll, fs::OFlags, io::Errno, time::Timespec},
    std::{
        os::fd::BorrowedFd,
        process::id,
        sync::{
            Arc,
            atomic::{AtomicBool, Ordering},
        },
        thread,
        time::{Duration, Instant},
    },
    tracing::warn,
};

use {
    neli::{
        connector::{CnMsg, ProcEvent, ProcEventHeader},
        consts::{
            connector::{CnMsgIdx, CnMsgVal, ProcCnMcastOp},
            nl::{NlmF, Nlmsg},
            socket::NlFamily,
        },
        nl::{NlPayload, NlmsghdrBuilder},
        socket::synchronous::NlSocketHandle,
        utils::Groups,
    },
    std::{io, sync::mpsc::Sender},
    tracing::{debug, error, info},
};

use {crate::procfs::get_command_from_pid, ananicy_core::process::Process};

/// What a failed receive on the netlink socket means for the drain loop.
#[derive(Debug, PartialEq, Eq)]
enum RecvFailure {
    /// The kernel dropped messages because the receive buffer overflowed. The
    /// stream has a gap in it, so the listener has to stop and be rebuilt.
    BufferOverrun,
    /// The non-blocking socket has nothing queued. This is the normal end of a
    /// drain, not a failure.
    Drained,
    /// Anything else. The socket is not usable and the caller reconnects.
    Fatal,
}

/// The errno behind a socket error, if it carries one.
///
/// The netlink library wraps an I/O failure in its own enum, so the errno has to
/// be dug out of the variant rather than read off the error directly.
fn errno_of(e: &neli::err::SocketError) -> Option<Errno> {
    match e {
        // An `io::Error` built from a custom `ErrorKind` carries no errno, and
        // that is reported as "no errno" rather than guessed at. It lands in the
        // fatal arm, which is where an unidentifiable error belongs.
        neli::err::SocketError::Io(io) => io.raw_os_error().map(Errno::from_raw_os_error),
        _ => None,
    }
}

/// Classifies a receive error by its errno.
///
/// This used to render the error to a string and look for "No buffer space
/// available", "ENOBUFS", "Resource temporarily unavailable", "EAGAIN" and
/// "WouldBlock" in the result. That couples the control flow to how one library
/// happens to phrase its errors: a wording change, a different rendering, or any
/// unrelated error whose text happens to contain one of those tokens would
/// silently change whether the loop drains or tears the listener down. The errno
/// is the thing being classified, so it is what is compared.
///
/// `EWOULDBLOCK` needs no separate case because on Linux it is `EAGAIN`; the
/// kernel returns one value under both names.
fn classify_recv_error(e: &neli::err::SocketError) -> RecvFailure {
    match errno_of(e) {
        Some(Errno::NOBUFS) => RecvFailure::BufferOverrun,
        // A signal interrupting recv says nothing about the socket. Reconnect
        // and a full scan would be a disproportionate response (and ananicy-cpp
        // and System76 both simply continue).
        Some(Errno::AGAIN | Errno::INTR) => RecvFailure::Drained,
        _ => RecvFailure::Fatal,
    }
}

/// The single place the listener waits for epoll events. Keeping the call in a
/// helper lets a test exercise the exact buffer shape production uses rather
/// than a detached copy of it.
fn wait_for_events<Fd: rustix::fd::AsFd>(
    epoll_fd: Fd,
    events: &mut Vec<epoll::Event>,
    timeout: &Timespec,
) -> io::Result<usize> {
    epoll::wait(epoll_fd, spare_capacity(events), Some(timeout)).map_err(io::Error::from)
}

/// Carries a socket error back as an `io::Error` with its errno intact.
///
/// The old code returned `io::Error::other(err_str)`, which keeps the message and
/// discards the code -- so a caller inspecting `raw_os_error` to decide whether to
/// retry saw nothing, and could only re-parse the same string.
fn to_io_error(e: &neli::err::SocketError) -> io::Error {
    match errno_of(e) {
        Some(errno) => io::Error::from_raw_os_error(errno.raw_os_error()),
        None => io::Error::other(e.to_string()),
    }
}

/// The pid an event says to go and read `/proc` for, if it says to go at all.
///
/// Every event this returns a pid for costs a full
/// [`get_command_from_pid`] — two or three procfs reads, ~10 us — and the
/// ordinary way a program starts delivers three events for the same pid, so
/// which ones are worth that read is the whole cost of the listener.
///
/// `Exec` and `Comm` are the two that answer it. `Fork` is not, and this is
/// the change: at `Fork` time the child has not run `execve`, so its `mm` —
/// and therefore its `/proc/<pid>/cmdline`, `/proc/<pid>/exe` and
/// `/proc/<pid>/comm` — is still a copy of the parent's, and the read
/// *cannot* return the child's name. It returns the parent's, which the
/// child already inherits every attribute of, because `fork(2)` copies nice,
/// latency_nice, `sched`/`rtprio`, ioclass/ionice, `oom_score_adj`, cgroup
/// membership and affinity from parent to child. Applying the parent's rule to
/// a forked child is therefore idempotent: it re-writes the values the child
/// already has, and writing a pid to a `cgroup.procs` it already belongs to
/// does nothing.
///
/// The behaviour change is that a process which forks and never execs — a
/// shell subshell, a background job — is no longer reported at all. It keeps
/// its parent's tuning, which is what it would have been given anyway, so the
/// observable result is unchanged; what is gone is the redundant
/// re-application. `docs/COMPATIBILITY.md` records it.
///
/// Note what this is *not*: the old filter's bug. Deduplicating on "the pid
/// differs from the last one" discarded the `Exec` in exactly the case it
/// mattered, because a `fork()` immediately followed by an `execve()` produces
/// `FORK(p)` then `EXEC(p)` and the second was dropped as a repeat. A shell
/// running one command got the *shell's* rule and the command's never ran.
/// [`ReportedNames`] is the filter that fixed that, and it is unchanged here:
/// this function decides whether an event is worth reading, and the filter
/// still decides whether a second event for the same pid is a repeat.
fn pid_to_classify(event: &ProcEvent) -> Option<i32> {
    let pid = match event {
        ProcEvent::Exec { process_pid, .. } | ProcEvent::Comm { process_pid, .. } => *process_pid,
        // See above: the read is of the parent's, not the child's.
        ProcEvent::Fork { .. } => return None,
        // Exit carries nothing to classify, and neither does anything else
        // this daemon has a use for. It can be handled here if one appears.
        _ => return None,
    };

    // The swapper/idle thread is PID 0. It is not a process, and matching a
    // rule against it is never what anyone meant.
    (pid != 0).then_some(pid)
}

pub struct NetlinkMonitor {
    sock: NlSocketHandle,
}

/// A process' identity as the filter remembers it: a length and a digest, never
/// the name.
///
/// The bound that matters here is the *size* of an entry, not the count of them.
/// The process name is the basename of `argv[0]`, which the kernel does not
/// upper-bound — `MAX_ARG_STRLEN` is 128 KiB — and storing it verbatim at
/// `REPORTED_NAMES_CAPACITY` entries would let any unprivileged local process
/// make this cache cost a gigabyte against a `MemoryMax=64M`. Storing a digest
/// fixes the size at 32 bytes per entry (digest plus start time), so the whole
/// cache is bounded at about 256 KiB no matter what names pass through it.
///
/// This is the same reasoning as `Rules::MAX_CACHEABLE_NAME`, arrived at the
/// second time; the first time it was applied to the rule cache and missed here.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Identity {
    len: u32,
    digest: u64,
    /// A recycled pid that resolves to the same name is a different process
    /// and must be reported again. The start time is what tells them apart.
    start_time: Option<u64>,
}

impl Identity {
    /// FNV-1a. Not chosen for cryptographic strength: it only has to tell one
    /// process' name from another's, and the cost of a collision is one process
    /// not being re-reported, not a security property.
    fn of(name: &str, start_time: Option<u64>) -> Self {
        let mut digest = 0xcbf2_9ce4_8422_2325u64;
        for byte in name.as_bytes() {
            digest ^= u64::from(*byte);
            digest = digest.wrapping_mul(0x0000_0100_0000_01b3);
        }
        Self {
            len: name.len() as u32,
            digest,
            start_time,
        }
    }
}

/// Decides which proc-connector events turn into work for the rule engine.
///
/// The proc connector delivers at least two, and often three, events for the
/// ordinary way a program starts:
///
/// ```text
/// FORK(p)   the child exists, but has not exec'd: /proc/p/* is the parent's
/// EXEC(p)   p has exec'd: this is the first event that carries p's real name
/// COMM(p)   p's `comm` was set, which exec also does
/// ```
///
/// A `FORK(p)` immediately followed by an `EXEC(p)` is the norm, not the
/// exception: it is what `posix_spawn`, `system(3)`, `sh -c` and the Go/Java
/// runtimes all do. Reporting only the first of them classifies every
/// `fork`+`exec`'d process under *its parent*, and the one event that would
/// have corrected that is the one a "same pid as last time" filter throws away.
///
/// So the filter is per process and name-based rather than positional: a pid is
/// reported when it is seen for the first time, or when the name resolved for it
/// now differs from the name it was last reported under. That keeps the
/// `COMM`-after-`EXEC` pair from being processed twice — the two resolve to the
/// same name — while letting a process that really did change its identity
/// through `execve` be reclassified.
///
/// Bounded so a long-running daemon under process churn cannot grow it without
/// limit; eviction only costs a redundant report of a still-live pid.
struct ReportedNames {
    seen: lru::LruCache<i32, Identity, crate::PidHasher>,
}

/// How many pids' last-reported identities are remembered. Comfortably above the
/// number of concurrently live processes on a large machine, and small enough
/// that the bookkeeping is free. At 32 bytes of identity per entry the whole
/// cache is ~256 KiB at this size.
const REPORTED_NAMES_CAPACITY: usize = 8192;

impl ReportedNames {
    fn new() -> Self {
        Self {
            seen: lru::LruCache::with_hasher(
                std::num::NonZeroUsize::new(REPORTED_NAMES_CAPACITY)
                    .unwrap_or(std::num::NonZeroUsize::MIN),
                crate::PidHasher::default(),
            ),
        }
    }

    /// Records `name` as `pid`'s reported identity and answers whether the
    /// caller should hand the process to the worker.
    fn should_report(&mut self, pid: i32, name: &str, start_time: Option<u64>) -> bool {
        let identity = Identity::of(name, start_time);
        match self.seen.get(&pid) {
            Some(previous) if *previous == identity => false,
            _ => {
                self.seen.put(pid, identity);
                true
            }
        }
    }
}

/// Builds the 8-byte Linux 6.6+ `struct proc_input` payload subscribing only
/// to `PROC_EVENT_EXEC | PROC_EVENT_COMM` (keeps `prctl` renames while letting
/// the kernel drop noisy `FORK`/`EXIT`/etc. events before delivery).
fn proc_input_filter_payload() -> Vec<u8> {
    let mut payload = Vec::with_capacity(8);
    payload.extend_from_slice(&libc::PROC_CN_MCAST_LISTEN.to_ne_bytes());
    let mask = libc::PROC_EVENT_EXEC | libc::PROC_EVENT_COMM;
    payload.extend_from_slice(&mask.to_ne_bytes());
    payload
}

/// Parses a kernel release string such as `"6.12.4-arch1-1"` into `(major, minor)`.
fn parse_kernel_release(release: &str) -> Option<(u32, u32)> {
    let mut parts = release.split(['.', '-', '+']);
    let major: u32 = parts.next()?.parse().ok()?;
    let minor: u32 = parts.next()?.parse().ok()?;
    Some((major, minor))
}

/// Linux 6.6 introduced `struct proc_input` event filtering for `cn_proc`.
/// Older kernels silently ignore messages whose length is not `sizeof(u32)`, so
/// only send the filtered payload on kernels >= 6.6.
fn kernel_supports_proc_filter() -> bool {
    let Ok(release) = std::fs::read_to_string("/proc/sys/kernel/osrelease") else {
        return false;
    };
    parse_kernel_release(release.trim()).is_some_and(|v| v >= (6, 6))
}

impl NetlinkMonitor {
    pub fn new() -> Result<Self, io::Error> {
        let pid = id();
        let sock = NlSocketHandle::connect(
            NlFamily::Connector,
            Some(pid),
            Groups::new_bitmask(CnMsgIdx::Proc.into()),
        )
        .map_err(|e| io::Error::other(format!("Netlink connect error: {}", e)))?;

        use std::os::unix::io::AsRawFd;
        let fd = sock.as_raw_fd();
        // SAFETY: the fd belongs to `sock`, which this function owns and which
        // is still alive at every use of `borrowed` below (it is moved into the
        // returned `Self` only after those uses).
        let borrowed = unsafe { BorrowedFd::borrow_raw(fd) };
        if let Err(e) = rustix::net::sockopt::set_socket_recv_buffer_size(borrowed, 8 * 1024 * 1024)
        {
            warn!(
                "Failed to set Netlink SO_RCVBUF to 8MB: {}. (ENOBUFS may be more frequent)",
                e
            );
        }

        let subscribed_filtered = if kernel_supports_proc_filter() {
            let filtered = NlmsghdrBuilder::default()
                .nl_type(Nlmsg::Done)
                .nl_flags(NlmF::empty())
                .nl_pid(pid)
                .nl_payload(NlPayload::Payload(
                    neli::connector::CnMsgBuilder::default()
                        .idx(CnMsgIdx::Proc)
                        .val(CnMsgVal::Proc)
                        .payload(proc_input_filter_payload())
                        .build()
                        .map_err(|e| io::Error::other(format!("CnMsg error: {}", e)))?,
                ))
                .build()
                .map_err(|e| io::Error::other(format!("Nlmsghdr error: {}", e)))?;
            match sock.send(&filtered) {
                Ok(()) => {
                    debug!("Netlink proc connector subscribed with EXEC|COMM kernel filter");
                    true
                }
                Err(e) => {
                    debug!("Netlink filtered subscribe failed ({e}); falling back to full Listen");
                    false
                }
            }
        } else {
            false
        };

        if !subscribed_filtered {
            let subscribe = NlmsghdrBuilder::default()
                .nl_type(Nlmsg::Done)
                .nl_flags(NlmF::empty())
                .nl_pid(pid)
                .nl_payload(NlPayload::Payload(
                    neli::connector::CnMsgBuilder::default()
                        .idx(CnMsgIdx::Proc)
                        .val(CnMsgVal::Proc)
                        .payload(ProcCnMcastOp::Listen)
                        .build()
                        .map_err(|e| io::Error::other(format!("CnMsg error: {}", e)))?,
                ))
                .build()
                .map_err(|e| io::Error::other(format!("Nlmsghdr error: {}", e)))?;

            sock.send(&subscribe)
                .map_err(|e| io::Error::other(format!("Netlink send error: {}", e)))?;
        }

        Ok(Self { sock })
    }

    /// `on_ready` runs after nonblocking mode and epoll registration succeed,
    /// immediately before the receive loop, so systemd readiness means events
    /// can actually be delivered.
    pub fn listen(
        &mut self,
        tx: Sender<Process>,
        shutdown_flag: Arc<AtomicBool>,
        on_ready: impl FnOnce(),
    ) -> Result<(), io::Error> {
        use std::os::unix::io::AsRawFd;

        let fd = self.sock.as_raw_fd();
        // SAFETY: `fd` comes from `self.sock`, and `&mut self` is borrowed for
        // the whole of `listen`, so the socket outlives every use of `borrowed`.
        let borrowed = unsafe { BorrowedFd::borrow_raw(fd) };

        // Ensure non-blocking so recv doesn't hang if epoll wakes spuriously
        let flags = rustix::fs::fcntl_getfl(borrowed)?;
        rustix::fs::fcntl_setfl(borrowed, flags | OFlags::NONBLOCK)?;

        let epoll_fd = epoll::create(epoll::CreateFlags::CLOEXEC)?;
        epoll::add(
            &epoll_fd,
            borrowed,
            epoll::EventData::new_u64(1),
            epoll::EventFlags::IN,
        )?;
        on_ready();

        // rustix's `Buffer for &mut Vec<T>` passes the vector's *length* as
        // `maxevents`, not its capacity. `Vec::with_capacity(1)` therefore asks
        // the kernel for zero events: `epoll_pwait` returns `EINVAL` at once,
        // the error arm spins, and `recv` below is never reached. Ask for the
        // spare capacity explicitly and trust the returned count instead.
        let mut event_list: Vec<epoll::Event> = Vec::with_capacity(16);
        let mut reported = ReportedNames::new();
        let mut last_epoll_error: Option<Instant> = None;

        info!("Starting epoll-based Netlink event loop");

        loop {
            if shutdown_flag.load(Ordering::Relaxed) {
                return Ok(());
            }

            let timeout = Timespec {
                tv_sec: 0,
                tv_nsec: 100_000_000,
            };
            let ready = match wait_for_events(&epoll_fd, &mut event_list, &timeout) {
                Ok(ready) => ready,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {
                    event_list.clear();
                    continue;
                }
                Err(e) => {
                    // A genuinely broken fd would log on every pass through
                    // this loop, so keep the error visible but bounded.
                    if last_epoll_error.is_none_or(|at| at.elapsed() >= Duration::from_secs(1)) {
                        error!("epoll_wait error: {}", e);
                        last_epoll_error = Some(Instant::now());
                    }
                    // Without a delay a permanently bad fd would spin at
                    // 100% CPU while the log is throttled to once a second.
                    thread::sleep(Duration::from_millis(10));
                    event_list.clear();
                    continue;
                }
            };
            // The events themselves carry no information we use — the socket
            // is drained below — but the vector must be emptied so it cannot
            // grow for the lifetime of the daemon.
            event_list.clear();
            if ready == 0 {
                continue; // Timeout
            }

            loop {
                let iter = match self.sock.recv::<Nlmsg, CnMsg<ProcEventHeader>>() {
                    Ok(msgs) => msgs.0,
                    Err(e) => match classify_recv_error(&e) {
                        RecvFailure::BufferOverrun => {
                            error!(
                                "Netlink recv error (ENOBUFS): buffer overrun. Stopping listener for recovery."
                            );
                            return Err(to_io_error(&e));
                        }
                        // Non-blocking mode returns EAGAIN once the queue is drained.
                        RecvFailure::Drained => break,
                        RecvFailure::Fatal => {
                            error!("Netlink recv error: {}", e);
                            return Err(to_io_error(&e));
                        }
                    },
                };

                for event in iter {
                    let event = match event {
                        Ok(e) => e,
                        Err(e) => {
                            error!("Netlink event error: {}", e);
                            continue;
                        }
                    };

                    let Some(payload) = event.get_payload() else {
                        continue;
                    };

                    let Some(pid) = pid_to_classify(&payload.payload().event) else {
                        continue;
                    };

                    let name = get_command_from_pid(pid);
                    let start_time = crate::procfs::get_start_time(pid);
                    if !reported.should_report(pid, &name, start_time) {
                        continue;
                    }

                    if tx
                        .send(
                            Process::new(Pid(pid), name)
                                .with_authoritative_name()
                                .with_start_time(start_time),
                        )
                        .is_err()
                    {
                        // The receiver is gone, which means the worker has
                        // stopped and nothing is left to apply rules to.
                        // Tearing the monitor down lets the caller join the
                        // worker and shut down; panicking here would take the
                        // whole daemon down on the main thread instead.
                        warn!("Worker thread is gone, stopping the netlink listener");
                        shutdown_flag.store(true, Ordering::SeqCst);
                        return Ok(());
                    }
                }
            }
        }
    }
}

impl Drop for NetlinkMonitor {
    fn drop(&mut self) {
        let pid = id();
        if let Ok(unsubscribe) = NlmsghdrBuilder::default()
            .nl_type(Nlmsg::Done)
            .nl_flags(NlmF::empty())
            .nl_pid(pid)
            .nl_payload(NlPayload::Payload(
                neli::connector::CnMsgBuilder::default()
                    .idx(CnMsgIdx::Proc)
                    .val(CnMsgVal::Proc)
                    .payload(ProcCnMcastOp::Ignore)
                    .build()
                    .unwrap_or_else(|_| unreachable!()),
            ))
            .build()
        {
            let _ = self.sock.send(&unsubscribe);
            debug!("Netlink monitor unsubscribed successfully");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn proc_input_filter_encodes_listen_and_exec_comm_mask() {
        let bytes = proc_input_filter_payload();
        assert_eq!(bytes.len(), 8);
        let op = u32::from_ne_bytes(bytes[0..4].try_into().unwrap());
        let mask = u32::from_ne_bytes(bytes[4..8].try_into().unwrap());
        assert_eq!(op, libc::PROC_CN_MCAST_LISTEN);
        assert_eq!(mask, libc::PROC_EVENT_EXEC | libc::PROC_EVENT_COMM);
    }

    #[test]
    fn kernel_release_parser_handles_distro_suffixes() {
        assert_eq!(parse_kernel_release("6.6.0"), Some((6, 6)));
        assert_eq!(parse_kernel_release("6.12.4-arch1-1"), Some((6, 12)));
        assert_eq!(parse_kernel_release("5.15.100+deb12u1"), Some((5, 15)));
        assert_eq!(parse_kernel_release("invalid"), None);
    }

    #[test]
    fn fork_exec_event_reaches_worker_when_privileged() {
        let Ok(mut monitor) = NetlinkMonitor::new() else {
            eprintln!("skipping netlink e2e test: connector socket unavailable or unprivileged");
            return;
        };
        let (tx, rx) = std::sync::mpsc::channel();
        let shutdown = Arc::new(AtomicBool::new(false));
        let shutdown_thread = Arc::clone(&shutdown);
        let (ready_tx, ready_rx) = std::sync::mpsc::channel();

        let handle = thread::spawn(move || {
            let _ = monitor.listen(tx, shutdown_thread, move || {
                let _ = ready_tx.send(());
            });
        });

        let _ = ready_rx.recv_timeout(Duration::from_secs(2));
        let child = std::process::Command::new("/bin/true")
            .spawn()
            .expect("spawn /bin/true");
        let child_pid = child.id() as i32;
        let _ = child.wait_with_output();

        let deadline = Instant::now() + Duration::from_secs(2);
        let mut saw_child = false;
        while Instant::now() < deadline {
            if let Ok(proc_event) = rx.recv_timeout(Duration::from_millis(100))
                && proc_event.identity.pid.0 == child_pid
            {
                saw_child = true;
                break;
            }
        }
        shutdown.store(true, Ordering::SeqCst);
        let _ = handle.join();
        assert!(
            saw_child,
            "netlink must deliver the exec event for pid {child_pid}"
        );
    }

    /// The listener passes `spare_capacity(&mut event_list)` to `epoll::wait`.
    /// Passing `&mut event_list` instead compiles just as happily but hands the
    /// kernel the vector's *length* (zero for `Vec::with_capacity`) as
    /// `maxevents`, which `epoll_wait` rejects with `EINVAL`. This test pins the
    /// shape of the call that actually works, without needing a netlink socket.
    #[test]
    fn epoll_wait_accepts_the_buffers_spare_capacity() {
        use rustix::event::epoll;

        let epoll_fd = epoll::create(epoll::CreateFlags::CLOEXEC).expect("an epoll fd");
        let mut events: Vec<epoll::Event> = Vec::with_capacity(16);
        let timeout = Timespec {
            tv_sec: 0,
            tv_nsec: 0,
        };

        let ready = wait_for_events(&epoll_fd, &mut events, &timeout)
            .expect("maxevents must be greater than zero");
        assert_eq!(ready, 0, "nothing is registered on this epoll fd");
        assert!(events.is_empty(), "no events were delivered");

        // The shape that used to be used is the regression this guards.
        let mut empty: Vec<epoll::Event> = Vec::with_capacity(16);
        assert_eq!(
            epoll::wait(&epoll_fd, &mut empty, Some(&timeout)).unwrap_err(),
            Errno::INVAL,
            "a zero-length buffer is not a valid epoll_wait buffer"
        );
    }

    #[test]
    fn a_recycled_pid_with_the_same_name_is_reported_again() {
        let mut reported = ReportedNames::new();
        assert!(reported.should_report(42, "sh", Some(1)));
        assert!(
            !reported.should_report(42, "sh", Some(1)),
            "the same process/name pair is a duplicate"
        );
        assert!(
            reported.should_report(42, "sh", Some(2)),
            "a new process under the same pid must be tuned"
        );
    }

    /// The `Fork` event is not worth a `/proc` read, and this is why: at `Fork`
    /// time the child has not run `execve`, so its `mm` is still the parent's
    /// and `/proc/<child>/cmdline` is the parent's copy. The read cannot return
    /// the child's name.
    ///
    /// It used to be made anyway, so a normal program start cost three of them —
    /// `fork` + `exec` + `comm` — for one that mattered. `get_command_from_pid`
    /// is ~10 us, which is more than the entire rule lookup this daemon does to
    /// decide what to do with the result.
    #[test]
    fn the_fork_event_is_not_worth_reading_proc_for() {
        assert_eq!(
            pid_to_classify(&ProcEvent::Fork {
                parent_pid: 100,
                parent_tgid: 100,
                child_pid: 4242,
                child_tgid: 4242,
            }),
            None,
            "a forked child still shares its parent's mm, so the read is of the \
             parent's name and tells us nothing about the child"
        );
    }

    /// The other half of the same sequence: the `Exec` that follows a `Fork` is
    /// the one event that carries the child's real name, and it has to survive.
    ///
    /// This is the regression guard for the change above. Skipping the `Fork` is
    /// only safe because the `Exec` is still read; if a later change stopped
    /// reading it, a process started by `sh -c` would never be seen and would
    /// keep the shell's rule for its whole life.
    #[test]
    fn the_exec_after_a_skipped_fork_is_still_read() {
        let exec = ProcEvent::Exec {
            process_pid: 4242,
            process_tgid: 4242,
        };
        assert_eq!(
            pid_to_classify(&exec),
            Some(4242),
            "the exec is the only event that carries the name the rule engine \
             matches on, so it must never be skipped"
        );
    }

    /// The kernel emits a `Comm` after every `execve`, and the name it resolves
    /// to is the one the `Exec` already produced, so `ReportedNames` drops it.
    /// Both are still read, because the filter cannot know what the name will
    /// be without reading — which is why this is a filter question and not a
    /// `pid_to_classify` one.
    #[test]
    fn a_comm_event_is_read_and_deduplicated_rather_than_skipped() {
        assert_eq!(
            pid_to_classify(&ProcEvent::Comm {
                process_pid: 4242,
                process_tgid: 4242,
                comm: *b"sleep\0\0\0\0\0\0\0\0\0\0\0",
            }),
            Some(4242),
            "comm is a rename, and a process can rename itself without execing, \
             so it is worth a read"
        );
    }

    /// PID 0 is the swapper/idle thread. It is not a process, and matching a
    /// rule against it is never what anyone meant, so it is filtered before the
    /// read rather than after it.
    #[test]
    fn the_idle_thread_is_not_read_either() {
        assert_eq!(
            pid_to_classify(&ProcEvent::Exec {
                process_pid: 0,
                process_tgid: 0,
            }),
            None
        );
    }

    /// Events this daemon has no use for, checked so that adding a `ProcEvent`
    /// variant to the connector library does not silently start being read.
    #[test]
    fn events_with_nothing_to_classify_are_skipped() {
        for event in [
            ProcEvent::Exit {
                exit_code: 0,
                exit_signal: 0,
                process_pid: 1,
                process_tgid: 1,
                parent_pid: 0,
                parent_tgid: 0,
            },
            ProcEvent::Uid {
                process_pid: 1,
                process_tgid: 1,
                ruid: 0,
                euid: 0,
            },
            ProcEvent::Gid {
                process_pid: 1,
                process_tgid: 1,
                rgid: 0,
                egid: 0,
            },
            ProcEvent::Sid {
                process_pid: 1,
                process_tgid: 1,
            },
            ProcEvent::Ptrace {
                process_pid: 1,
                process_tgid: 1,
                tracer_pid: 0,
                tracer_tgid: 0,
            },
            ProcEvent::Coredump {
                process_pid: 1,
                process_tgid: 1,
                parent_pid: 0,
                parent_tgid: 0,
            },
        ] {
            assert_eq!(
                pid_to_classify(&event),
                None,
                "{event:?} carries nothing this daemon acts on"
            );
        }
    }

    /// The ordinary `fork` → `exec` → `comm` sequence resolves to the same name
    /// twice, so the third event is a repeat and costs nothing to skip. The
    /// `comm` the kernel emits after every `execve` would otherwise double the
    /// `/proc` reads for every single process the system starts.
    #[test]
    fn the_comm_after_an_exec_is_a_repeat_and_is_skipped() {
        let mut reported = ReportedNames::new();

        assert!(
            reported.should_report(1, "sh", None),
            "fork, under the parent's name"
        );
        assert!(
            reported.should_report(1, "vim", None),
            "exec, under the process' own name"
        );
        assert!(
            !reported.should_report(1, "vim", None),
            "the comm the kernel emits after an execve resolves to the same \
             name and is a repeat"
        );
    }

    /// The two decisions that decide what the worker is told, exercised
    /// together over a real event sequence.
    ///
    /// `pid_to_classify` and `ReportedNames` answer different questions — is
    /// this event worth a `/proc` read, and is this a repeat — and every other
    /// test here exercises one or the other in isolation. That is the shape of
    /// the bug `ReportedNames` was written to fix: the old filter
    /// deduplicated on "the pid differs from the last one" and threw the
    /// `Exec` away as a repeat of the `Fork` that had just set the marker, so a
    /// shell running one command got the shell's rule and the command's own
    /// never ran. Neither half looks wrong on its own; the interaction does.
    ///
    /// The name a pid resolves to is stood in for rather than read from
    /// `/proc`, because the real read is what this test is trying not to
    /// perform — and because the property under test is the *scheduling* of
    /// reads and reports, not what is in any of them. The kernel's claim being
    /// relied on is the one the comment above `pid_to_classify` argues: at
    /// `Fork` the child is still a copy of the parent, so the read would say
    /// `bash`.
    fn run_event_sequence(sequence: &[(ProcEvent, &str)]) -> (Vec<i32>, Vec<String>) {
        let mut reported = ReportedNames::new();
        let mut reads = Vec::new();
        let mut handed_to_worker = Vec::new();

        for (event, name) in sequence {
            let Some(pid) = pid_to_classify(event) else {
                continue;
            };
            reads.push(pid);
            if reported.should_report(pid, name, None) {
                handed_to_worker.push((*name).to_owned());
            }
        }
        (reads, handed_to_worker)
    }

    fn fork(parent: i32, child: i32) -> ProcEvent {
        ProcEvent::Fork {
            parent_pid: parent,
            parent_tgid: parent,
            child_pid: child,
            child_tgid: child,
        }
    }

    fn exec(pid: i32) -> ProcEvent {
        ProcEvent::Exec {
            process_pid: pid,
            process_tgid: pid,
        }
    }

    fn comm(pid: i32, name: &str) -> ProcEvent {
        let mut bytes = [0u8; 16];
        let raw = name.as_bytes();
        let len = raw.len().min(15);
        bytes[..len].copy_from_slice(&raw[..len]);
        ProcEvent::Comm {
            process_pid: pid,
            process_tgid: pid,
            comm: bytes,
        }
    }

    /// A normal `sh -c sleep`: three events, two reads, one report, and the
    /// name reported is the child's.
    #[test]
    fn a_normal_program_start_is_read_twice_and_reported_once() {
        let (reads, reported) = run_event_sequence(&[
            (fork(100, 4242), "bash"),      // what /proc would say: the parent's
            (exec(4242), "sleep"),          // and now the child's own name
            (comm(4242, "sleep"), "sleep"), // the kernel's echo of the exec
        ]);

        assert_eq!(
            reads,
            vec![4242, 4242],
            "the fork is not read; the exec and the comm are, because only \
             those can carry the child's name"
        );
        assert_eq!(
            reported,
            vec!["sleep".to_owned()],
            "and the process is handed to the worker once, under its own name"
        );
    }

    /// The regression this whole arrangement exists for: a child that forks,
    /// waits, and only then execs. If the `Exec` is ever mistaken for a repeat
    /// of the `Fork` — which is what the old "same pid as last time" filter
    /// did — the process is tuned with its parent's rule for the rest of its
    /// life, and nothing in the log says so.
    #[test]
    fn an_exec_that_follows_a_fork_is_never_mistaken_for_a_repeat() {
        // The events that arrive, in order. The gap between the fork and the
        // exec is what the kernel connector does not report, so the listener
        // sees exactly this: nothing at all, then the exec.
        let (reads, reported) = run_event_sequence(&[(exec(4242), "sleep")]);

        assert_eq!(reads, vec![4242], "the exec is read");
        assert_eq!(
            reported,
            vec!["sleep".to_owned()],
            "and it is a first sighting, so it reaches the worker -- no prior \
             event exists to have made it a repeat"
        );
    }

    /// A process that renames itself without execing is a second sighting, and
    /// must be reported: `prctl(PR_SET_NAME)` produces a `Comm` and no `Exec`,
    /// and if `Comm` were dropped as an echo of an exec that never happened,
    /// the new name would never be matched.
    #[test]
    fn a_self_rename_without_an_exec_is_still_reported() {
        let (reads, reported) = run_event_sequence(&[
            (exec(4242), "long-original-name"),
            (comm(4242, "renamed"), "renamed"),
        ]);

        assert_eq!(reads, vec![4242, 4242], "both are read");
        assert_eq!(
            reported,
            vec!["long-original-name".to_owned(), "renamed".to_owned()],
            "and the rename is a second report, not a repeat: the name changed"
        );
    }

    /// A fork that never execs — a shell subshell, a background job — is no
    /// longer reported at all.
    ///
    /// This is the behaviour change, stated as a test so it is a decision on
    /// the record rather than a consequence nobody wrote down. The child's
    /// tuning is unaffected: `fork(2)` copies nice, latency_nice,
    /// `sched`/`rtprio`, ioclass/ionice, `oom_score_adj`, cgroup membership and
    /// affinity from parent to child, so re-applying the parent's rule to it
    /// wrote values it already had. What is gone is the redundant write. See
    /// `docs/COMPATIBILITY.md` §5.
    #[test]
    fn a_fork_that_never_execs_is_not_reported() {
        let (reads, reported) = run_event_sequence(&[(fork(100, 4242), "bash")]);

        assert!(reads.is_empty(), "nothing is read for it");
        assert!(
            reported.is_empty(),
            "and nothing reaches the worker; the child keeps what the fork \
             gave it, which is the parent's own settings"
        );
    }

    /// A process that renames itself with `prctl(PR_SET_NAME)` while keeping its
    /// `argv[0]`, and therefore while `get_command_from_pid` keeps answering
    /// with the same string, is not re-reported: the rule engine matched on
    /// `argv[0]` both times and there is nothing new to apply.
    #[test]
    fn an_unchanged_name_is_never_reported_twice() {
        let mut reported = ReportedNames::new();
        assert!(reported.should_report(7, "kworker", None));
        for _ in 0..100 {
            assert!(!reported.should_report(7, "kworker", None));
        }
    }

    /// The filter is per pid: interleaved processes do not suppress each other.
    #[test]
    fn different_pids_do_not_suppress_each_other() {
        let mut reported = ReportedNames::new();
        assert!(reported.should_report(100, "sh", None));
        assert!(reported.should_report(200, "sh", None));
        assert!(reported.should_report(100, "sleep", None));
        assert!(reported.should_report(200, "sleep", None));
        assert!(!reported.should_report(100, "sleep", None));
        assert!(!reported.should_report(200, "sleep", None));
    }

    /// A pid is reused by a new process. If the entry has already been evicted
    /// the new process is reported, as a first sighting. If the pid is *still*
    /// cached and the new process resolves to the same name, it is not — the
    /// filter cannot see the difference, because all it knows is a pid and a
    /// string.
    ///
    /// That gap is bounded and worth stating rather than hiding: the entry is
    /// only reachable while the pid is among the last 8192 processes seen, so
    /// reuse has to happen inside a burst that recent to be missed, and the
    /// initial `/proc` walk at start-up reports every process that existed
    /// before the listener was attached. The alternative — reporting on every
    /// event — costs one `/proc` read per thread creation for the lifetime of
    /// the daemon, which is the larger and more certain waste.
    #[test]
    fn eviction_lets_a_recycled_pid_be_reported_again() {
        let mut reported = ReportedNames::new();
        assert!(reported.should_report(1, "sh", None));

        for pid in 2..=(REPORTED_NAMES_CAPACITY as i32 + 8) {
            assert!(reported.should_report(pid, "sh", None));
        }

        assert!(
            reported.should_report(1, "sh", None),
            "pid 1 fell out of the cache, so its next sighting is a first sighting"
        );
    }
}

/// The identity is fixed-size, so the cache cannot be made expensive by a long
/// `argv[0]`. This is the same bound as `Rules::MAX_CACHEABLE_NAME`, and it is
/// asserted here because the first version of this filter stored the name
/// verbatim and had exactly the hole BUG-014 describes.
#[test]
fn an_absurdly_long_name_does_not_grow_the_cache() {
    let mut reported = ReportedNames::new();

    // 128 KiB is `MAX_ARG_STRLEN`, the most a process can put in `argv[0]`.
    let huge = "z".repeat(128 * 1024);
    assert!(reported.should_report(1, &huge, None));

    // The point is not the name, it is that two absurd names are still told apart
    // and that a short name is not confused with a long one — a filter that
    // stored a truncated prefix would fail the second half of this.
    assert!(
        !reported.should_report(1, &huge, None),
        "the same absurd name is a repeat"
    );
    assert!(
        reported.should_report(1, &("z".repeat(128 * 1024 - 1) + "y"), None),
        "a different name of nearly the same length is not a repeat"
    );
    assert!(
        reported.should_report(2, "sh", None),
        "a short name is not confused with a long one"
    );
    assert!(
        !reported.should_report(2, "sh", None),
        "and is still de-duplicated normally"
    );
}

#[test]
fn the_identity_has_a_fixed_size_regardless_of_the_name() {
    assert_eq!(
        std::mem::size_of::<Identity>(),
        32,
        "name digest plus an Option<u64> start time: a fixed size bounds the cache"
    );
}

#[cfg(test)]
mod recv_classification {
    use {
        super::{RecvFailure, classify_recv_error, errno_of, to_io_error},
        rustix::io::Errno,
    };

    fn socket_error(errno: Errno) -> neli::err::SocketError {
        neli::err::SocketError::Io(std::sync::Arc::new(std::io::Error::from_raw_os_error(
            errno.raw_os_error(),
        )))
    }

    /// The two the loop branches on. Everything else tears the listener down, so
    /// a value landing in the wrong arm means either a dropped message or a
    /// reconnect on every idle pass.
    #[test]
    fn an_overrun_and_an_empty_queue_are_told_apart() {
        assert_eq!(
            classify_recv_error(&socket_error(Errno::NOBUFS)),
            RecvFailure::BufferOverrun
        );
        assert_eq!(
            classify_recv_error(&socket_error(Errno::AGAIN)),
            RecvFailure::Drained
        );
        assert_eq!(
            classify_recv_error(&socket_error(Errno::INTR)),
            RecvFailure::Drained,
            "a signal must not tear down the listener"
        );
    }

    #[test]
    fn everything_else_is_fatal() {
        for e in [Errno::BADF, Errno::CONNREFUSED, Errno::PERM, Errno::PIPE] {
            assert_eq!(
                classify_recv_error(&socket_error(e)),
                RecvFailure::Fatal,
                "{e:?}"
            );
        }
    }

    /// The old test rendered the error and looked for five substrings. None of
    /// them is an errno, so each of them now has to classify as fatal: that is
    /// the whole point, since a message that happens to contain "ENOBUFS" must
    /// not read as a buffer overrun.
    #[test]
    fn the_classification_does_not_depend_on_the_error_text() {
        for text in [
            "No buffer space available",
            "ENOBUFS",
            "Resource temporarily unavailable",
            "EAGAIN",
            "WouldBlock",
        ] {
            let e = neli::err::SocketError::Msg(neli::err::MsgError::new(text));
            assert_eq!(
                classify_recv_error(&e),
                RecvFailure::Fatal,
                "{text:?} must not classify by its wording"
            );
        }
    }

    /// An error carrying no errno at all -- a parse or serialisation failure
    /// inside the library -- is not a drained queue and must not be read as one.
    #[test]
    fn an_error_carrying_no_errno_is_fatal() {
        let e = neli::err::SocketError::Msg(neli::err::MsgError::new("nope"));
        assert_eq!(errno_of(&e), None);
        assert_eq!(classify_recv_error(&e), RecvFailure::Fatal);
    }

    /// EWOULDBLOCK is the same value as EAGAIN on Linux, so the drained arm
    /// catches both spellings with one case. That is why the old code listed
    /// "WouldBlock" as a separate token to look for.
    #[test]
    fn ewould_block_is_the_same_value_as_eagain() {
        assert_eq!(Errno::WOULDBLOCK, Errno::AGAIN);
        assert_eq!(
            classify_recv_error(&socket_error(Errno::WOULDBLOCK)),
            RecvFailure::Drained
        );
    }

    /// The errno has to survive the trip back out, so a caller can decide whether
    /// to retry without re-parsing a message.
    #[test]
    fn the_errno_survives_conversion_back_to_an_io_error() {
        for e in [Errno::NOBUFS, Errno::AGAIN, Errno::CONNREFUSED] {
            let back = to_io_error(&socket_error(e));
            assert_eq!(back.raw_os_error(), Some(e.raw_os_error()), "{e:?}");
        }
    }
}
