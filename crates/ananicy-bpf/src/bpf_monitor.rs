use {
    ananicy_core::types::Pid,
    std::{
        ffi::CStr,
        mem::MaybeUninit,
        sync::{
            Arc,
            atomic::{AtomicBool, Ordering::Relaxed},
        },
    },
};

use {
    libbpf_rs::{
        PerfBufferBuilder, PrintLevel,
        skel::{OpenSkel, Skel, SkelBuilder},
    },
    std::{io, sync::mpsc::Sender, time::Duration},
    tracing::{debug, error, info},
};

use ananicy_core::process::Process;

use crate::ananicy_cpp::*;

#[repr(C)]
#[derive(Debug, Copy, Clone)]
struct Event {
    pid: i32,
    prev_pid: i32,
    delta_us: u64,
    task: [u8; 16],
}

/// Whether an event names a process the daemon can do anything about.
///
/// PID 0 is the swapper, which the kernel names on every CPU, and it is not a
/// process: there is nothing to renice and a rule read out of it would be a
/// coincidence.
///
/// The `prev_pid` comparison that used to sit here is gone, and must not come
/// back. `prev_pid` is the pid of the previous event *on the same CPU*, so the
/// test discarded the second of any two events that named the same process —
/// and two events in a row is the shape of every Nix-wrapped program, whose
/// `bin/foo` script execs `.foo-wrapped` a moment later. The name that second
/// event carries is the only one that names the program rather than its
/// interpreter, so discarding it is how a `#!/bin/bash` wrapper came to be
/// matched as `bash` and given the `bash` rule. It turned actively wrong once
/// fork events named the child instead of the parent: a fork and the child's
/// exec then share a pid, and the filter ate the exec.
fn is_reportable(event: &Event) -> bool {
    event.pid != 0
}

pub struct BpfMonitor {
    // We must keep the skeleton alive so the BPF program stays attached.
    #[allow(dead_code)]
    skel: AnanicyCppSkel<'static>,
    /// Set by the perf-buffer loss callback and consumed by the daemon so a
    /// long-lived monitor that overruns still triggers a recovery scan.
    events_lost: Arc<AtomicBool>,
}

/// libbpf's own diagnostics, forwarded to stderr when `--verbose` is given.
///
/// These are the only place the reason for a refused load or attach is printed,
/// and libbpf says nothing above debug on its own, so the daemon's log level
/// does not reach them.
fn print_libbpf_message(_level: PrintLevel, message: String) {
    eprint!("{message}");
}

impl BpfMonitor {
    /// Loads and attaches the tracepoint programs.
    ///
    /// `verbose` mirrors `--verbose` in the reference: it turns on libbpf's own
    /// diagnostics, which are the only way to see why a load or an attach was
    /// refused (a missing BTF, a tracepoint the kernel does not have, a missing
    /// `CAP_BPF`).
    pub fn new(min_us: Option<u32>, verbose: bool) -> Result<Self, io::Error> {
        if verbose {
            libbpf_rs::set_print(Some((PrintLevel::Debug, print_libbpf_message)));
        }

        let skel_builder = AnanicyCppSkelBuilder::default();
        let open_object = Box::leak(Box::new(MaybeUninit::uninit()));
        let mut open_skel = skel_builder
            .open(open_object)
            .map_err(|e| io::Error::other(format!("Failed to open BPF skeleton: {}", e)))?;

        if let Some(min) = min_us
            && let Some(rodata) = open_skel.maps.rodata_data.as_mut()
        {
            // The minimum interval between reported events, per CPU. Zero -- the
            // default, and what an invocation without the flag gets -- leaves the
            // check in the program inert, so nothing changes unless it is asked
            // for. See the flag's documentation for what a non-zero value does,
            // because the name is easy to read as a rate and it is not one.
            rodata.min_us = min as u64;
        }

        let mut skel = open_skel
            .load()
            .map_err(|e| io::Error::other(format!("Failed to load BPF skeleton: {}", e)))?;

        skel.attach()
            .map_err(|e| io::Error::other(format!("Failed to attach BPF skeleton: {}", e)))?;

        info!("BPF Monitor initialized successfully.");

        // The maps and the perf buffer are charged to this cgroup as kernel
        // memory, which is the part of the footprint reclaim cannot return, so it
        // is worth a line next to the rule set's own cost. `summary()` already
        // carries the `kernel` and `slab` figures.
        debug!(
            "Memory after loading the BPF program: {}",
            ananicy_platform::memstats::Snapshot::read().summary(),
        );

        Ok(Self {
            skel,
            events_lost: Arc::new(AtomicBool::new(false)),
        })
    }

    /// `on_ready` runs once the perf buffer is built and events can actually
    /// be delivered; `on_loss` runs inside the poll loop so recovery does not
    /// have to wait for `listen` to return (which only happens on shutdown).
    pub fn listen(
        &mut self,
        tx: Sender<Process>,
        shutdown_flag: Arc<AtomicBool>,
        on_ready: impl FnOnce(),
        on_loss: impl Fn(),
    ) {
        let tx_clone = tx.clone();
        let shutdown_on_channel_close = shutdown_flag.clone();
        let events_lost = Arc::clone(&self.events_lost);

        let perf_buffer = PerfBufferBuilder::new(&self.skel.maps.events)
            .sample_cb(move |_cpu: i32, data: &[u8]| {
                if data.len() < std::mem::size_of::<Event>() {
                    return;
                }

                // SAFETY: We checked `data.len()` above to ensure we have enough bytes.
                // We use `read_unaligned` because the BPF perf buffer may not provide
                // the alignment required for `Event`, which would trigger UB on some archs.
                let event = unsafe { std::ptr::read_unaligned(data.as_ptr() as *const Event) };

                // Ignore PID 0 (swapper/idle thread) to prevent warning floods
                if !is_reportable(&event) {
                    return;
                }

                // We do NOT call get_command_from_pid here because it performs slow file I/O
                // which blocks the BPF polling loop, causing thousands of lost events under load.
                // We just extract the 16-byte task name from the event. The worker thread will
                // resolve the full command line name using procfs asynchronously.
                let name = match CStr::from_bytes_until_nul(&event.task) {
                    Ok(cstr) => cstr.to_string_lossy().into_owned(),
                    Err(_) => String::from_utf8_lossy(&event.task).into_owned(),
                };

                let mut p = Process::new(Pid(event.pid), name);
                p.delta_us = Some(event.delta_us);
                if tx_clone.send(p).is_err() {
                    shutdown_on_channel_close.store(true, Relaxed);
                }
            })
            .lost_cb(move |_cpu: i32, _count: u64| {
                // The daemon logs and recovers on its rate-limited callback;
                // logging here would emit one line per perf-buffer read.
                events_lost.store(true, Relaxed);
            })
            .build();

        let Ok(perf_buffer) =
            perf_buffer.inspect_err(|e| error!("Failed to build BPF perf buffer: {}", e))
        else {
            return;
        };

        on_ready();
        loop {
            if shutdown_flag.load(Relaxed) {
                break;
            }
            if let Err(e) = perf_buffer.poll(Duration::from_millis(100)) {
                error!("Error polling BPF perf buffer: {}", e);
            }
            if self.events_lost.swap(false, Relaxed) {
                on_loss();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn event(pid: i32, prev_pid: i32) -> Event {
        Event {
            pid,
            prev_pid,
            delta_us: 0,
            task: [0; 16],
        }
    }

    /// Repeated events for one pid must all reach the worker. The ordinary case
    /// is a NixOS wrapper script execing the real binary — both events carry the
    /// same pid, and only the second names the program rather than its
    /// interpreter. A fork and the child's exec share the pid for the same
    /// reason. `is_reportable` ignores `prev_pid`; the `pid == prev_pid` event
    /// below is the shape the old filter dropped, and the other is the first
    /// event of the same pair.
    #[test]
    fn repeated_events_for_one_pid_are_all_reported() {
        assert!(is_reportable(&event(4143, 4143)));
        assert!(is_reportable(&event(4143, 2898)));
    }

    #[test]
    fn the_swapper_is_not_reported() {
        assert!(!is_reportable(&event(0, 0)));
    }
}
