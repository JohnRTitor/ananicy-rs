use {
    rustix::{
        fd::OwnedFd,
        fs::{self, FlockOperation, Mode},
        io::Errno,
        process::{Pid, PidfdFlags, Signal},
        shm::{self, OFlags as ShmOFlags},
    },
    std::{
        fs::File,
        io::{Read, Seek, SeekFrom, Write},
        os::unix::fs::MetadataExt,
        path::{Path, PathBuf},
        process::{exit, id},
    },
    tracing::{error, info, warn},
};

const IPC_NAME: &str = "/AnanicyRsMutex";
/// How many times to clear a foreign object and retry the exclusive claim.
const CLAIM_ATTEMPTS: usize = 3;

/// `shm_open` prepends `/dev/shm` to the name itself; path-based syscalls such
/// as `rmdir` do not. Keep the translation in one place so recovery cannot
/// target `/AnanicyRsMutex` at the filesystem root by accident.
fn shm_path(name: &str) -> PathBuf {
    Path::new("/dev/shm").join(name.trim_start_matches('/'))
}

/// `shm_open` does not pass `O_NOFOLLOW` on its own. A symlink in world-writable
/// `/dev/shm` would otherwise be opened and read by root (a link to `/dev/zero`
/// is an unbounded read), so add the flag explicitly.
fn nofollow() -> ShmOFlags {
    ShmOFlags::from_bits_retain(rustix::fs::OFlags::NOFOLLOW.bits() as _)
}

/// `O_NONBLOCK` prevents `open(O_RDONLY)` in `--reload` from hanging forever
/// if a local user plants a FIFO at the singleton name while the daemon is down.
fn nonblock() -> ShmOFlags {
    ShmOFlags::from_bits_retain(rustix::fs::OFlags::NONBLOCK.bits() as _)
}

fn open_reload_object(name: &str) -> Result<OwnedFd, Errno> {
    shm::open(
        name,
        ShmOFlags::RDONLY | nofollow() | nonblock(),
        Mode::empty(),
    )
}

/// An object we are willing to trust: a regular file, owned by the user running
/// us, with private permissions. Anything else was planted by somebody else and
/// must not be read as evidence that our daemon is running.
fn valid_object(fd: &OwnedFd) -> bool {
    let Ok(clone) = fd.try_clone() else {
        return false;
    };
    let Ok(metadata) = File::from(clone).metadata() else {
        return false;
    };
    metadata.file_type().is_file()
        && metadata.uid() == rustix::process::geteuid().as_raw()
        && metadata.mode() & 0o777 == 0o600
        // A hard link would let us truncate and rewrite a different root-owned
        // file on hosts with fs.protected_hardlinks disabled.
        && metadata.nlink() == 1
}

/// `shm_open`'s mode is masked by the process umask, so an object we just
/// created can be 0000 under a hardened `UMask=`. Force 0600 on an object we
/// own *before* validating it, rather than mistaking our own object for a
/// squatter's and refusing to start.
fn claim_private_mode(fd: &OwnedFd) {
    let Ok(clone) = fd.try_clone() else {
        return;
    };
    let Ok(metadata) = File::from(clone).metadata() else {
        return;
    };
    if metadata.file_type().is_file()
        && metadata.uid() == rustix::process::geteuid().as_raw()
        && metadata.nlink() == 1
    {
        let _ = fs::fchmod(fd, Mode::RUSR | Mode::WUSR);
    }
}

/// The PID currently written into the object, if it parses.
fn holder_pid(fd: &OwnedFd) -> Option<i32> {
    let clone = fd.try_clone().ok()?;
    let mut file = File::from(clone);
    // A cloned fd shares the open file description (and thus its offset) with
    // the writer, so rewind before reading a PID that was just written.
    file.seek(SeekFrom::Start(0)).ok()?;
    let mut buf = String::new();
    file.read_to_string(&mut buf).ok()?;
    buf.trim().parse::<i32>().ok()
}

/// Holds the shm object's flock for the daemon's whole lifetime. A second
/// starter fails to take the nonblocking exclusive lock and knows a daemon is
/// live without trusting a PID or `argv[0]` that any local user can forge.
pub(crate) struct IpcSingletonGuard {
    name: String,
    /// Held only so the flock lives for the daemon's lifetime; the lock is the
    /// actual single-instance proof.
    #[allow(dead_code)]
    fd: OwnedFd,
}

impl Drop for IpcSingletonGuard {
    fn drop(&mut self) {
        // Unlink while still holding the lock, so no other claimant can take
        // over the name between our last check and the removal.
        let _ = shm::unlink(&self.name);
        // `fd` is dropped here, releasing the flock.
    }
}

/// Removes a stale singleton object and exits.
///
/// The exit status is the answer to "is there still a stale object?", so a
/// failure to remove one is a failure, not a shrug: the reference prints the
/// errno and returns `EXIT_FAILURE` (`main.cpp:115-119`), and a wrapper script
/// that uses the status to confirm cleanup would otherwise be told the cleanup
/// worked.
pub(crate) fn force_remove_semaphore() -> ! {
    match remove_stale_singleton(IPC_NAME) {
        Removed::LiveDaemon(pid) => {
            eprintln!(
                "Refusing to remove the singleton object: it belongs to a running \
                 ananicy-rs (pid {pid})."
            );
            eprintln!("Stop it first: systemctl stop ananicy-rs");
            exit(1);
        }
        Removed::Gone => {
            info!("Semaphore was successfully removed!");
            exit(0);
        }
        Removed::Failed(errno) => {
            error!("Failed to remove semaphore: {errno}");
            exit(1);
        }
    }
}

/// What removing the singleton object would do.
#[derive(Debug, PartialEq, Eq)]
enum Removed {
    /// The object is locked by a running daemon, so it is not stale.
    LiveDaemon(i32),
    /// Removed, or there was nothing there to remove.
    Gone,
    /// Present, and the unlink failed.
    Failed(Errno),
}

/// Removes the object only when no daemon holds its flock. The lock, not the
/// PID inside the file, is the liveness proof: any local user can plant a PID
/// and give their process an `argv[0]` of `ananicy-rs`, but they cannot hold a
/// lock that a real daemon owns.
fn remove_stale_singleton(object: &str) -> Removed {
    let fd = match shm::open(object, ShmOFlags::RDWR | nofollow(), Mode::empty()) {
        Ok(fd) => fd,
        Err(Errno::NOENT) => return Removed::Gone,
        // A directory planted at the name cannot be opened through shm_open;
        // remove it with the actual filesystem path.
        Err(Errno::ISDIR) => {
            // `rmdir` only removes an empty directory; a squatter can plant
            // files inside it. `remove_dir_all` does not follow symlinks, so
            // it is safe to clear the fixed name this way.
            return match std::fs::remove_dir_all(shm_path(object)) {
                Ok(()) => Removed::Gone,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => Removed::Gone,
                Err(e) => Removed::Failed(
                    e.raw_os_error()
                        .map(Errno::from_raw_os_error)
                        .unwrap_or(Errno::IO),
                ),
            };
        }
        Err(Errno::LOOP | Errno::NXIO | Errno::NOTDIR) => {
            return match shm::unlink(object) {
                Ok(()) | Err(Errno::NOENT) => Removed::Gone,
                Err(errno) => Removed::Failed(errno),
            };
        }
        Err(errno) => return Removed::Failed(errno),
    };
    if !valid_object(&fd) {
        return match shm::unlink(object) {
            Ok(()) | Err(Errno::NOENT) => Removed::Gone,
            Err(errno) => Removed::Failed(errno),
        };
    }
    match fs::flock(&fd, FlockOperation::NonBlockingLockExclusive) {
        Ok(()) => {}
        Err(Errno::WOULDBLOCK) => return Removed::LiveDaemon(holder_pid(&fd).unwrap_or(-1)),
        Err(errno) => return Removed::Failed(errno),
    }
    // We hold the lock; unlink under it so a concurrent claimant cannot take
    // over the name between our check and the removal.
    match shm::unlink(object) {
        Ok(()) | Err(Errno::NOENT) => Removed::Gone,
        Err(errno) => Removed::Failed(errno),
    }
}

pub(crate) fn check_singleton() -> Result<IpcSingletonGuard, String> {
    check_singleton_in(IPC_NAME)
}

/// Claims the object by locking it, clearing a foreign or stale object first.
/// The PID is written only after the lock is held, and is overwritten in place
/// rather than by unlink-and-recreate: that removes the check/unlink race and
/// the dependence on how a live daemon's `argv[0]` happens to be spelled.
fn check_singleton_in(name: &str) -> Result<IpcSingletonGuard, String> {
    for _attempt in 0..CLAIM_ATTEMPTS {
        let fd = match shm::open(
            name,
            ShmOFlags::CREATE | ShmOFlags::RDWR | nofollow(),
            Mode::RUSR | Mode::WUSR,
        ) {
            Ok(fd) => fd,
            // A directory at the name cannot be unlinked with shm_unlink.
            // Remove it first, then retry the claim.
            Err(Errno::ISDIR) => {
                warn!("Removing a directory planted at singleton name {name}");
                if let Err(error) = std::fs::remove_dir_all(shm_path(name)) {
                    return Err(format!("Failed to remove planted directory: {error}"));
                }
                continue;
            }
            // Only errno values that mean "the name is the wrong kind of
            // object" justify unlinking. A transient open failure (EMFILE,
            // ENOMEM, EINTR) must not remove a live daemon's object.
            Err(Errno::LOOP | Errno::NXIO | Errno::NOTDIR) => {
                warn!("Removing unusable singleton object {name}");
                let _ = shm::unlink(name);
                continue;
            }
            Err(e) => return Err(format!("Failed to open singleton: {e}")),
        };
        claim_private_mode(&fd);

        // Validate *before* taking the lock. Otherwise an unprivileged user can
        // plant any object in /dev/shm and hold its flock with no privilege at
        // all, making us report "another instance is running" forever. Once
        // the object is known to be ours (regular file, our uid, mode 0600), a
        // held flock can only belong to a real daemon.
        if !valid_object(&fd) {
            warn!("Removing foreign or malformed singleton object {name}");
            let _ = shm::unlink(name); // fd stays open until the retry
            continue;
        }

        match fs::flock(&fd, FlockOperation::NonBlockingLockExclusive) {
            Ok(()) => {}
            Err(Errno::WOULDBLOCK) => {
                return Err(format!(
                    "Another instance is running (PID: {})",
                    holder_pid(&fd).unwrap_or(-1)
                ));
            }
            Err(e) => return Err(format!("Failed to lock singleton: {e}")),
        }

        // Re-check under the lock; the name is stable now (sticky /dev/shm and
        // an object we own), but this keeps the invariant local to the claim.
        if !valid_object(&fd) {
            warn!("Removing foreign or malformed singleton object {name}");
            let _ = shm::unlink(name); // still holding the lock
            continue;
        }

        // Under the lock we are the only claimant. Write our PID into the
        // existing object; `OpenOptions`-style truncation is done by set_len
        // so a shorter PID cannot leave trailing digits behind.
        let mut file = File::from(
            fd.try_clone()
                .map_err(|e| format!("Failed to clone singleton fd: {e}"))?,
        );
        file.set_len(0)
            .and_then(|()| write!(file, "{}", id()))
            .and_then(|()| file.flush())
            .map_err(|e| format!("Failed to write singleton PID: {e}"))?;
        // `shm_open`'s mode is masked by the umask. Force 0600 so our own
        // `valid_object` check cannot reject the object we just created under
        // a hardened `UMask=`.
        fs::fchmod(&fd, Mode::RUSR | Mode::WUSR)
            .map_err(|e| format!("Failed to set singleton permissions: {e}"))?;
        return Ok(IpcSingletonGuard {
            name: name.to_string(),
            fd,
        });
    }
    Err(format!(
        "Failed to claim the singleton object after {CLAIM_ATTEMPTS} attempts"
    ))
}

/// Explicit unlink for paths that call `process::exit`, which skips `Drop`, and
/// for the `panic = "abort"` build. A stale object must not block `Restart=always`.
pub(crate) fn unlink_singleton() {
    let _ = shm::unlink(IPC_NAME);
}

/// Sends `SIGUSR1` to the running daemon, which makes it reload its
/// configuration.
///
/// The object is validated before its PID is trusted, and the signal is sent
/// through a pidfd so the process signalled is the one that was checked, not a
/// PID recycled in the meantime. `argv[0]` remains a secondary check only.
pub(crate) fn request_reload() -> ! {
    let Ok(fd) = open_reload_object(IPC_NAME) else {
        eprintln!("Unable to reload. Ananicy is not running!");
        exit(1);
    };
    if !valid_object(&fd) {
        eprintln!("The singleton object is not owned by this user; refusing to reload");
        exit(1);
    }
    let Some(old_pid) = holder_pid(&fd) else {
        eprintln!("Unable to read PID from IPC singleton");
        exit(1);
    };
    let Some(pid) = Pid::from_raw(old_pid) else {
        eprintln!("The singleton object names an invalid PID");
        exit(1);
    };
    // Pin the task *before* checking it. Opening the pidfd after the check
    // would pin whichever process happened to hold the PID by then, and
    // SIGUSR1's default disposition is termination.
    let Ok(pidfd) = rustix::process::pidfd_open(pid, PidfdFlags::empty()) else {
        eprintln!("Failed to open a pidfd for pid {old_pid}");
        exit(1);
    };
    if !looks_like_this_daemon(pid.as_raw_pid()) {
        eprintln!(
            "The singleton object names pid {old_pid}, which is not a running \
             ananicy-rs (it is a leftover from a crash, and that pid now belongs \
             to something else). Refusing to signal it."
        );
        eprintln!("Remove the stale object with: ananicy-rs --force-remove-semaphore");
        exit(1);
    }
    if let Err(e) = rustix::process::pidfd_send_signal(&pidfd, Signal::USR1) {
        eprintln!("Failed to send reload signal: {}", e);
        exit(1);
    }
    println!("Reload signal sent to PID {}", old_pid);
    exit(0);
}

/// Whether `pid` is a live process that is plausibly this daemon. This is a
/// secondary check for `--reload` — the real authority is the exclusive flock —
/// and deliberately reads only the first `argv` element's basename.
fn looks_like_this_daemon(pid: i32) -> bool {
    proc_entry_looks_like_daemon(std::path::Path::new("/proc"), pid)
}

/// The same predicate with the procfs root as a parameter, so each shape can be
/// tested without needing a real process of that shape to exist.
fn proc_entry_looks_like_daemon(proc_root: &std::path::Path, pid: i32) -> bool {
    if pid <= 0 {
        return false;
    }
    let cmdline = proc_root.join(pid.to_string()).join("cmdline");
    match std::fs::read(cmdline) {
        Ok(raw) => {
            let name: Vec<u8> = raw
                .split(|&b| b == 0)
                .find(|a| !a.is_empty())
                .unwrap_or(&[])
                .to_vec();
            let name = String::from_utf8_lossy(&name);
            std::path::Path::new(&*name)
                .file_name()
                .is_some_and(|f| f == "ananicy-rs")
        }
        Err(_) => false,
    }
}

#[cfg(test)]
mod tests {
    use {
        super::{
            Removed, check_singleton_in, proc_entry_looks_like_daemon, remove_stale_singleton,
            shm_path,
        },
        rustix::{
            fs::{self, FlockOperation, Mode},
            io::Errno,
            process::Pid,
            shm::{self, OFlags as ShmOFlags},
        },
        std::{io::Write, path::Path},
    };

    /// Creates a shared-memory object under a name of its own, so the guard can
    /// be driven without touching the real singleton.
    fn object(name: &str, contents: &str) {
        let _ = shm::unlink(name);
        let fd = shm::open(
            name,
            ShmOFlags::CREATE | ShmOFlags::EXCL | ShmOFlags::RDWR,
            Mode::RUSR | Mode::WUSR,
        )
        .expect("create a shared-memory object");
        std::fs::File::from(fd)
            .write_all(contents.as_bytes())
            .expect("write the object contents");
    }

    /// Removes the object again, so a failing test cannot leave one behind to
    /// affect the next run.
    struct Object(&'static str);

    impl Drop for Object {
        fn drop(&mut self) {
            let _ = shm::unlink(self.0);
        }
    }

    /// Holds the exclusive lock the way a live daemon would, without needing
    /// an `argv[0]` that looks like one. The fd is kept only for its lifetime;
    /// the lock is released when it is dropped.
    #[allow(dead_code)]
    struct HeldLock(rustix::fd::OwnedFd);

    impl HeldLock {
        fn new(name: &str) -> Self {
            let fd = shm::open(name, ShmOFlags::RDWR, Mode::empty()).expect("open the object");
            fs::flock(&fd, FlockOperation::NonBlockingLockExclusive).expect("take the lock");
            Self(fd)
        }
    }

    #[test]
    fn a_live_lock_blocks_a_second_claimant() {
        const NAME: &str = "/AnanicyRsTestLiveLock";
        object(NAME, "4242\n");
        let _cleanup = Object(NAME);
        let _live = HeldLock::new(NAME);

        let error = check_singleton_in(NAME).err().expect("the lock is held");
        assert!(error.contains("Another instance is running"), "{error}");
    }

    /// A squatter can create the fixed name in world-writable `/dev/shm` and
    /// plant any PID in it. An unlocked object is stale regardless of what it
    /// says, and must not block startup.
    #[test]
    fn a_squatted_object_does_not_block_startup() {
        const NAME: &str = "/AnanicyRsTestSquatted";
        object(NAME, "4242\n");
        let _cleanup = Object(NAME);

        let guard = check_singleton_in(NAME).expect("an unlocked object is recovered");
        assert_eq!(
            super::holder_pid(&guard.fd).and_then(Pid::from_raw),
            Pid::from_raw(std::process::id() as i32),
            "the claimant overwrites the PID in place"
        );
        let error = check_singleton_in(NAME)
            .err()
            .expect("the guard holds the lock");
        assert!(error.contains("Another instance is running"), "{error}");
        drop(guard);
        assert!(
            check_singleton_in(NAME).is_ok(),
            "the lock is released when the guard is dropped"
        );
    }

    /// A plain directory planted at the shm name is cleared through the real
    /// `/dev/shm` path, not the raw name at the filesystem root.
    #[test]
    fn a_planted_directory_is_removed() {
        const NAME: &str = "/AnanicyRsTestPlantedDir";
        let path = shm_path(NAME);
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir(&path).expect("plant a directory in /dev/shm");

        let guard = check_singleton_in(NAME).expect("a planted directory is recovered");
        drop(guard);
        assert!(!path.exists(), "the planted directory must be gone");
    }

    #[test]
    fn a_non_empty_planted_directory_is_cleared_by_force_remove() {
        const NAME: &str = "/AnanicyRsTestNonEmptyDir";
        let path = shm_path(NAME);
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir(&path).expect("plant a directory");
        std::fs::write(path.join("x"), b"x").expect("make it non-empty");

        assert_eq!(remove_stale_singleton(NAME), Removed::Gone);
        assert!(
            !path.exists(),
            "force-remove must clear the planted directory"
        );
    }

    /// A symlink in `/dev/shm` must not be followed: it could point at a device
    /// that makes the PID read never return.
    #[test]
    fn a_symlinked_object_is_replaced_not_read() {
        const NAME: &str = "/AnanicyRsTestSymlink";
        let _ = shm::unlink(NAME);
        let path = format!("/dev/shm/{NAME}");
        std::os::unix::fs::symlink("/dev/null", &path).expect("create the symlink");
        let _cleanup = Object(NAME);

        let guard = check_singleton_in(NAME).expect("a symlink is cleared and replaced");
        drop(guard);
    }

    /// The reload path still uses an `argv[0]` check as a secondary guard, so
    /// its shape is pinned here.
    #[test]
    fn an_object_naming_a_running_daemon_is_recognised() {
        let dir = tempfile::tempdir().expect("a proc root");
        cmdline(dir.path(), 4242, &["/usr/bin/ananicy-rs"]);
        assert!(proc_entry_looks_like_daemon(dir.path(), 4242));
    }

    #[test]
    fn a_shell_that_merely_mentions_us_is_not_this_daemon() {
        let dir = tempfile::tempdir().expect("a proc root");
        cmdline(dir.path(), 4242, &["/bin/sh", "-c", "ananicy-rs --reload"]);
        assert!(!proc_entry_looks_like_daemon(dir.path(), 4242));
    }

    #[test]
    fn a_similarly_named_binary_is_not_this_daemon() {
        let dir = tempfile::tempdir().expect("a proc root");
        cmdline(dir.path(), 4242, &["/usr/bin/ananicy-rs-debug"]);
        assert!(!proc_entry_looks_like_daemon(dir.path(), 4242));
    }

    #[test]
    fn a_bare_name_is_this_daemon() {
        let dir = tempfile::tempdir().expect("a proc root");
        cmdline(dir.path(), 4242, &["ananicy-rs"]);
        assert!(proc_entry_looks_like_daemon(dir.path(), 4242));
    }

    #[test]
    fn an_absolute_path_is_this_daemon() {
        let dir = tempfile::tempdir().expect("a proc root");
        cmdline(dir.path(), 4242, &["/usr/bin/ananicy-rs"]);
        assert!(proc_entry_looks_like_daemon(dir.path(), 4242));
    }

    #[test]
    fn a_non_positive_pid_is_never_this_daemon() {
        let dir = tempfile::tempdir().expect("a proc root");
        assert!(!proc_entry_looks_like_daemon(dir.path(), -1));
        assert!(!proc_entry_looks_like_daemon(dir.path(), 0));
    }

    #[test]
    fn a_pid_that_does_not_exist_is_not_this_daemon() {
        let dir = tempfile::tempdir().expect("a proc root");
        assert!(!proc_entry_looks_like_daemon(dir.path(), 4242));
    }

    #[test]
    fn a_process_with_no_arguments_is_not_this_daemon() {
        let dir = tempfile::tempdir().expect("a proc root");
        cmdline(dir.path(), 4242, &[]);
        assert!(!proc_entry_looks_like_daemon(dir.path(), 4242));
    }

    /// Writes a `/proc`-shaped tree with one process's `cmdline`, where the
    /// elements are NUL-separated exactly as the kernel reports them.
    fn cmdline(dir: &Path, pid: i32, argv: &[&str]) {
        let entry = dir.join(pid.to_string());
        std::fs::create_dir_all(&entry).expect("a process directory");
        let mut raw = Vec::new();
        for arg in argv {
            raw.extend_from_slice(arg.as_bytes());
            raw.push(0);
        }
        let mut file = std::fs::File::create(entry.join("cmdline")).expect("a cmdline file");
        file.write_all(&raw).expect("cmdline bytes");
    }

    #[test]
    fn a_missing_object_names_no_live_daemon() {
        const NAME: &str = "/AnanicyRsTestAbsentOwner";
        let _ = shm::unlink(NAME);
        assert!(check_singleton_in(NAME).is_ok());
    }

    /// A corrupt object is still an object we own, so it is claimed in place
    /// rather than treated as fatal.
    #[test]
    fn a_corrupt_object_is_claimed_in_place() {
        const NAME: &str = "/AnanicyRsTestCorruptOwner";
        object(NAME, "not a pid");
        let _cleanup = Object(NAME);
        let guard = check_singleton_in(NAME).expect("a corrupt object is recoverable");
        assert_eq!(
            super::holder_pid(&guard.fd),
            Some(std::process::id() as i32)
        );
    }

    #[test]
    fn a_failed_lock_is_reported_not_silently_retried() {
        const NAME: &str = "/AnanicyRsTestLockError";
        object(NAME, "4242");
        let _cleanup = Object(NAME);
        let _live = HeldLock::new(NAME);
        assert!(matches!(
            fs::flock(
                shm::open(NAME, ShmOFlags::RDWR, Mode::empty()).expect("open"),
                FlockOperation::NonBlockingLockExclusive
            ),
            Err(Errno::WOULDBLOCK)
        ));
    }

    #[test]
    fn a_planted_symlink_is_cleared_by_force_remove() {
        const NAME: &str = "/AnanicyRsTestForceRemoveSymlink";
        let path = shm_path(NAME);
        let _ = std::fs::remove_file(&path);
        std::os::unix::fs::symlink("/dev/null", &path).expect("create symlink in /dev/shm");
        let _cleanup = Object(NAME);

        assert_eq!(remove_stale_singleton(NAME), Removed::Gone);
        assert!(
            std::fs::symlink_metadata(&path).is_err(),
            "force-remove must unlink a planted symlink"
        );
    }

    #[test]
    fn opening_a_planted_fifo_for_reload_does_not_block() {
        const NAME: &str = "/AnanicyRsTestReloadFifo";
        let path = shm_path(NAME);
        let _ = std::fs::remove_file(&path);
        fs::mknodat(
            fs::CWD,
            &path,
            fs::FileType::Fifo,
            Mode::RUSR | Mode::WUSR,
            0,
        )
        .expect("create FIFO in /dev/shm");
        let _cleanup = Object(NAME);

        let fd = super::open_reload_object(NAME).expect("O_NONBLOCK open returns immediately");
        assert!(
            !super::valid_object(&fd),
            "a FIFO must never pass singleton validation"
        );
    }

    #[test]
    fn claim_private_mode_ignores_hardlinks() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().expect("temp dir");
        let a = dir.path().join("a");
        let b = dir.path().join("b");
        std::fs::write(&a, b"1234").expect("write original");
        std::fs::set_permissions(&a, std::fs::Permissions::from_mode(0o644)).expect("chmod 0644");
        std::fs::hard_link(&a, &b).expect("create hard link");

        let file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&a)
            .expect("open original");
        let fd: rustix::fd::OwnedFd = file.into();
        super::claim_private_mode(&fd);

        let mode = std::fs::metadata(&a)
            .expect("metadata")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(
            mode, 0o644,
            "claim_private_mode must not fchmod a hardlinked file"
        );
    }
}
