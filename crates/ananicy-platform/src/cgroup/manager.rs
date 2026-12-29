use std::{
    fmt, io,
    num::NonZeroUsize,
    os::unix::fs::MetadataExt,
    path::{Component, Path, PathBuf},
    sync::{Arc, Mutex},
    thread,
    time::Duration,
};

use ananicy_core::config::ForeignCpuWeightPolicy;

use {
    lru::LruCache,
    rustix::{
        fd::{IntoRawFd, OwnedFd},
        fs::{AtFlags, Mode, OFlags, ResolveFlags, mkdirat, openat, openat2, unlinkat},
        io::Errno,
    },
    std::{
        fs,
        io::{Read, Write},
    },
    tracing::{debug, error, warn},
};

use crate::{
    cgroup::{
        CgroupError, CgroupInfo, CgroupResult, CgroupVersion,
        ownership::{CgroupOwnership, discover_delegated_root, is_owned},
    },
    cgroups::CpuQuota,
};

/// Strict `openat2(2)` resolution flags enforced on every cgroup lookup:
/// never escape the pinned root (`BENEATH`), never cross a mount boundary
/// (`NO_XDEV`), never follow magic links (`NO_MAGICLINKS`), and never follow
/// symlinks (`NO_SYMLINKS`). There is deliberately no fallback to plain
/// `openat` when the kernel or seccomp refuses `openat2`.
const CGROUP_RESOLVE_FLAGS: ResolveFlags = ResolveFlags::BENEATH
    .union(ResolveFlags::NO_XDEV)
    .union(ResolveFlags::NO_MAGICLINKS)
    .union(ResolveFlags::NO_SYMLINKS);

/// Holds the pinned directory descriptors for `openat2`-confined cgroup access.
#[derive(Clone)]
struct PinnedRoots {
    /// v2: pinned delegated root; v1: pinned `<mount_point>/cpu`.
    owned_root_fd: Option<Arc<OwnedFd>>,
    /// v2: pinned hierarchy mount root (for Foreign `cpu.weight` mirror under `allow`/`warn`).
    mount_root_fd: Option<Arc<OwnedFd>>,
    /// True only when `probe_openat2` succeeded on the pinned root(s).
    openat2_ready: bool,
}

impl fmt::Debug for PinnedRoots {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PinnedRoots")
            .field("has_owned", &self.owned_root_fd.is_some())
            .field("has_mount", &self.mount_root_fd.is_some())
            .field("openat2_ready", &self.openat2_ready)
            .finish()
    }
}

fn open_root_dirfd(path: &Path) -> Result<OwnedFd, Errno> {
    let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC | OFlags::NOFOLLOW;
    openat(rustix::fs::CWD, path, flags, Mode::empty())
}

fn probe_openat2(dirfd: &OwnedFd) -> Result<(), Errno> {
    let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC;
    openat2(dirfd, ".", flags, Mode::empty(), CGROUP_RESOLVE_FLAGS).map(|_| ())
}

impl PinnedRoots {
    fn open(info: &CgroupInfo, delegated_root: Option<&Path>) -> Self {
        match info.version {
            CgroupVersion::None => Self::disabled(),
            CgroupVersion::V1 => {
                // Pin `<mount_point>/cpu` so `RESOLVE_NO_XDEV` stays enabled
                // even though v1 mounts each controller as its own filesystem.
                let cpu_root = joined(&info.mount_point, &["cpu"]);
                let owned_fd = match open_root_dirfd(&cpu_root) {
                    Ok(fd) => fd,
                    Err(e) => {
                        debug!(
                            "Cgroup v1: could not pin controller root {:?} ({}); cgroup mutations disabled",
                            cpu_root, e
                        );
                        return Self::disabled();
                    }
                };
                match probe_openat2(&owned_fd) {
                    Ok(()) => Self {
                        owned_root_fd: Some(Arc::new(owned_fd)),
                        mount_root_fd: None,
                        openat2_ready: true,
                    },
                    Err(e) => {
                        warn!(
                            "Cgroup v1: openat2(RESOLVE_*) unavailable on {:?} ({}); failing closed (cgroup mutations disabled)",
                            cpu_root, e
                        );
                        Self::disabled()
                    }
                }
            }
            CgroupVersion::V2 => {
                let mount_fd = match open_root_dirfd(&info.mount_point) {
                    Ok(fd) => fd,
                    Err(e) => {
                        debug!(
                            "Cgroup v2: could not pin mount root {:?} ({}); cgroup mutations disabled",
                            info.mount_point, e
                        );
                        return Self::disabled();
                    }
                };
                if let Err(e) = probe_openat2(&mount_fd) {
                    warn!(
                        "Cgroup v2: openat2(RESOLVE_*) unavailable on mount root {:?} ({}); failing closed (cgroup mutations disabled)",
                        info.mount_point, e
                    );
                    return Self::disabled();
                }
                // Open `delegated_root` relative to `mount_fd` via `openat2` so
                // intermediate components cannot traverse symlinks or cross mounts.
                let owned_fd = match delegated_root {
                    Some(root) => match relative_to_root(root, &info.mount_point) {
                        Ok(rel) => match open_dir_beneath(&mount_fd, rel) {
                            Ok(fd) => Some(Arc::new(fd)),
                            Err(e) => {
                                warn!(
                                    "Cgroup v2: could not pin delegated root {:?} beneath {:?} ({}); owned mutations disabled",
                                    root, info.mount_point, e
                                );
                                None
                            }
                        },
                        Err(e) => {
                            warn!(
                                "Cgroup v2: delegated root {:?} escapes mount {:?} ({}); owned mutations disabled",
                                root, info.mount_point, e
                            );
                            None
                        }
                    },
                    None => None,
                };
                Self {
                    owned_root_fd: owned_fd,
                    mount_root_fd: Some(Arc::new(mount_fd)),
                    openat2_ready: true,
                }
            }
        }
    }

    fn disabled() -> Self {
        Self {
            owned_root_fd: None,
            mount_root_fd: None,
            openat2_ready: false,
        }
    }
}

/// Strictly parses `cgroup.events` for the `populated` key.
/// Rejects missing, duplicate, or malformed `populated` entries by returning `None`.
pub fn parse_cgroup_events_populated(content: &str) -> Option<bool> {
    let mut populated: Option<bool> = None;
    for line in content.lines() {
        let mut parts = line.split_whitespace();
        let Some(key) = parts.next() else {
            continue;
        };
        if key == "populated" {
            if populated.is_some() {
                return None;
            }
            let val = parts.next()?;
            if parts.next().is_some() {
                return None;
            }
            populated = match val {
                "0" => Some(false),
                "1" => Some(true),
                _ => return None,
            };
        }
    }
    populated
}

/// Returns the path of `target` relative to `root`, refusing escapes.
fn relative_to_root<'a>(target: &'a Path, root: &Path) -> CgroupResult<&'a Path> {
    let rel = target
        .strip_prefix(root)
        .map_err(|_| CgroupError::Foreign)?;
    for comp in rel.components() {
        match comp {
            Component::Normal(_) => {}
            _ => return Err(CgroupError::InvalidName(target.display().to_string())),
        }
    }
    Ok(rel)
}

fn rel_or_dot(rel: &Path) -> &Path {
    if rel.as_os_str().is_empty() {
        Path::new(".")
    } else {
        rel
    }
}

fn open_dir_beneath(root: &OwnedFd, rel: &Path) -> CgroupResult<OwnedFd> {
    let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC;
    openat2(
        root,
        rel_or_dot(rel),
        flags,
        Mode::empty(),
        CGROUP_RESOLVE_FLAGS,
    )
    .map_err(|e| control_error(rel, io::Error::from(e)))
}

fn open_file_beneath(
    root: &OwnedFd,
    rel_dir: &Path,
    file: &str,
    oflags: OFlags,
) -> CgroupResult<fs::File> {
    let rel_file = if rel_dir.as_os_str().is_empty() {
        PathBuf::from(file)
    } else {
        rel_dir.join(file)
    };
    openat2(
        root,
        &rel_file,
        oflags | OFlags::CLOEXEC,
        Mode::empty(),
        CGROUP_RESOLVE_FLAGS,
    )
    .map(fs::File::from)
    .map_err(|e| control_error(&rel_file, io::Error::from(e)))
}

fn read_file_beneath(dirfd: &OwnedFd, file: &str) -> io::Result<String> {
    let mut f = openat2(
        dirfd,
        file,
        OFlags::RDONLY | OFlags::CLOEXEC,
        Mode::empty(),
        CGROUP_RESOLVE_FLAGS,
    )
    .map(fs::File::from)
    .map_err(io::Error::from)?;
    let mut buf = String::new();
    f.read_to_string(&mut buf)?;
    Ok(buf)
}

/// Checks whether a pinned directory contains any immediate child directory,
/// without following symlinks or resolving paths outside `dirfd`.
fn dir_has_child_dir(dirfd: &OwnedFd) -> bool {
    let Ok(scan_fd) = openat2(
        dirfd,
        ".",
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
        Mode::empty(),
        CGROUP_RESOLVE_FLAGS,
    ) else {
        return true; // fail closed if directory cannot be inspected
    };
    // SAFETY: `into_raw_fd` transfers exclusive ownership of the fd to `fdopendir`,
    // and `closedir` frees the stream and closes that fd on every exit path.
    let raw = scan_fd.into_raw_fd();
    let dir = unsafe { libc::fdopendir(raw) };
    if dir.is_null() {
        unsafe { libc::close(raw) };
        return true; // fail closed
    }
    let raw_dirfd = unsafe { libc::dirfd(dir) };
    let mut found_dir = false;
    loop {
        // Clear errno before each `readdir(3)` so EOF (errno == 0) can be
        // distinguished from a read error (errno != 0) and fail closed.
        unsafe { *libc::__errno_location() = 0 };
        let entry = unsafe { libc::readdir(dir) };
        if entry.is_null() {
            if unsafe { *libc::__errno_location() } != 0 {
                found_dir = true; // fail closed on readdir error
            }
            break;
        }
        // SAFETY: `entry` is non-null and valid until the next `readdir`/`closedir`.
        let name_ptr = unsafe { (*entry).d_name.as_ptr() };
        let name = unsafe { std::ffi::CStr::from_ptr(name_ptr) };
        let bytes = name.to_bytes();
        if bytes == b"." || bytes == b".." {
            continue;
        }
        let d_type = unsafe { (*entry).d_type };
        let is_dir = if d_type == libc::DT_DIR {
            true
        } else if d_type == libc::DT_UNKNOWN {
            let mut stat: libc::stat = unsafe { std::mem::zeroed() };
            let rc =
                unsafe { libc::fstatat(raw_dirfd, name_ptr, &mut stat, libc::AT_SYMLINK_NOFOLLOW) };
            if rc != 0 {
                // Only ENOENT means the entry vanished; any other error fails closed.
                unsafe { *libc::__errno_location() != libc::ENOENT }
            } else {
                (stat.st_mode & libc::S_IFMT) == libc::S_IFDIR
            }
        } else {
            false
        };
        if is_dir {
            found_dir = true;
            break;
        }
    }
    unsafe { libc::closedir(dir) };
    found_dir
}

/// Render a whole control-file line into a caller-provided stack buffer.
///
/// The kernel needs the value and its newline in one `write()` (see the comment
/// in `move_pid`), and `format!` would allocate for every such write. Every value
/// this module renders fits in 48 bytes — the widest is two `u64`s plus a space
/// and a newline — so a short write cannot occur here.
fn control_line<'a>(buf: &'a mut [u8], value: std::fmt::Arguments<'_>) -> &'a [u8] {
    let capacity = buf.len();
    let mut remaining: &mut [u8] = buf;
    // A short write would hand the kernel a truncated control value, so make
    // the size assumption explicit rather than silently ignoring it.
    assert!(
        write!(remaining, "{value}").is_ok(),
        "control line exceeds its buffer"
    );
    let len = capacity - remaining.len();
    &buf[..len]
}

/// Writes a complete control line through one `write_all` call.
///
/// `cgroup.procs` rejects a newline written on its own, so the whole
/// `"pid\n"` has to reach the kernel in a single write. Keeping the call in a
/// helper lets a test count writes with a recording `Write` implementation.
fn write_control_line(writer: &mut impl Write, line: &[u8]) -> std::io::Result<()> {
    writer.write_all(line)
}

/// How many times a transient control-line write is attempted. The kernel can
/// reject a `cgroup.procs` write with `EINVAL` or `EINTR` while a process is
/// being moved between cgroups by another writer; retrying a bounded number of
/// times absorbs that without hiding a persistent failure.
const CONTROL_WRITE_ATTEMPTS: u8 = 3;

/// Retries only the transient errnos; everything else is returned at once.
fn write_control_line_with_retry(
    writer: &mut impl Write,
    line: &[u8],
    attempts: u8,
) -> io::Result<()> {
    let mut last = None;
    for attempt in 0..attempts {
        match write_control_line(writer, line) {
            Ok(()) => return Ok(()),
            Err(e) if matches!(e.raw_os_error(), Some(libc::EINVAL | libc::EINTR)) => {
                // EINVAL here is typically a task in TASK_NEW, which lasts
                // longer than back-to-back syscalls. runc sleeps 30 ms between
                // its attempts; without a pause all retries hit the same state.
                if attempt + 1 < attempts {
                    thread::sleep(Duration::from_millis(30));
                }
                last = Some(e)
            }
            Err(e) => return Err(e),
        }
    }
    Err(last.expect("at least one attempt is made"))
}

/// Type of the optional directory-removal seam injected by lifecycle tests.
pub type RemoveDirHook<'a> = &'a dyn Fn(&Path) -> io::Result<()>;

pub trait CgroupController: Send + Sync {
    fn info(&self) -> &CgroupInfo;
    fn delegated_root(&self) -> Option<&Path>;
    fn resolve(&self, name: &str) -> Option<PathBuf>;
    fn resolve_process_path(&self, path: &Path) -> CgroupResult<PathBuf>;
    fn is_removable_owned(&self, target: &Path) -> bool;
    fn stat_inode(&self, target: &Path) -> CgroupResult<u64>;
    fn create_or_adopt(&self, name: &str) -> CgroupResult<(PathBuf, Vec<PathBuf>)>;
    fn ensure_child(&self, name: &str) -> CgroupResult<PathBuf>;
    fn ensure_cpu(&self, target: &Path) -> CgroupResult<()>;
    fn is_empty(&self, target: &Path) -> bool;
    fn reset_cpu_settings(&self, target: &Path) -> CgroupResult<()>;
    fn delete(
        &self,
        target: &Path,
        attempts: u8,
        backoff: Duration,
        sleep: &dyn Fn(Duration),
        remove_dir: Option<RemoveDirHook<'_>>,
    ) -> CgroupResult<usize>;
    fn move_pid(&self, pid: i32, target: &Path) -> CgroupResult<()>;
    fn set_cpu_max(&self, target: &Path, quota: CpuQuota) -> CgroupResult<()>;
    fn set_cpu_weight(&self, target: &Path, weight: u32) -> CgroupResult<()>;
    fn set_cpu_weight_with_policy(
        &self,
        target: &Path,
        weight: u32,
        policy: ForeignCpuWeightPolicy,
    ) -> CgroupResult<()>;
}

/// Maps an I/O failure from a control file to a typed cgroup error.
///
/// `CgroupError::from` keeps the errno-specific variants (`NotFound`, `Busy`,
/// `Gone`) distinct from a generic `Io`. A generic error that carries a raw
/// errno keeps it too: callers need to tell `EINVAL` (retryable on a v1 period
/// write) from `EACCES` (not retryable), and formatting the path into the
/// `io::Error` would discard `raw_os_error()`. The callers' log lines name the
/// path instead; only the error path formats anything here.
fn control_error(path: &Path, error: io::Error) -> CgroupError {
    match CgroupError::from(error) {
        CgroupError::Io(e) if e.raw_os_error().is_none() => {
            CgroupError::Io(io::Error::new(e.kind(), format!("{}: {e}", path.display())))
        }
        other => other,
    }
}

/// Whether a typed cgroup error carries a particular raw errno.
fn is_errno(error: &CgroupError, errno: i32) -> bool {
    matches!(error, CgroupError::Io(e) if e.raw_os_error() == Some(errno))
}

// All cgroup control and directory opens go through `open_file_beneath` /
// `open_dir_beneath` (`openat2` with `RESOLVE_BENEATH | NO_XDEV |
// NO_MAGICLINKS | NO_SYMLINKS`) against pinned root directory descriptors.

/// `base` with each of `segments` appended, in a single allocation.
///
/// `PathBuf::join` allocates a fresh buffer for every call, so a v1 target — a
/// controller directory and then a name — was two allocations, and the same
/// shape appeared in three of the four version arms. The worker resolves a
/// target twice per process, once to move the pid and once to weight its
/// cgroup, so this is two allocations per process for a path nothing keeps.
///
/// Empty segments are skipped rather than appended, which is how an empty
/// cgroup name means "the base itself" rather than a trailing separator.
fn joined(base: &Path, segments: &[&str]) -> PathBuf {
    let appended: usize = segments
        .iter()
        .filter(|segment| !segment.is_empty())
        .map(|segment| segment.len() + 1)
        .sum();
    let mut path = PathBuf::with_capacity(base.as_os_str().len() + appended);
    path.push(base);
    for segment in segments.iter().filter(|segment| !segment.is_empty()) {
        path.push(segment);
    }
    path
}

/// Validates a rule name or an absolute-from-root cgroup path component-wise.
///
/// The returned slice borrows `name` with one leading `/` removed, so validation
/// costs no allocation on the per-process path. Both nested names
/// (`my-app.slice/my-app.scope`) and a leading `/` are valid and keep their old
/// meaning. Only structural components are refused: `..`, redundant `.`, empty
/// components (other than the single leading slash), and control bytes. Any
/// other character is allowed inside a component, because systemd escapes and
/// existing rule files use names (`.scope`, `.slice`, `@`, `_`) that a strict
/// `[alnum|-|_]` allowlist would reject. Since no component can be `..` and
/// the result is relative, it cannot normalize outside the cgroup mount.
/// Names the kernel or systemd reserves for their own cgroup files and the
/// daemon's own delegation layout. A `.cgroups` rule must not be able to name
/// one of these (systemd applies the same rule to `DelegateSubgroup=`).
const RESERVED_CGROUP_NAMES: [&str; 7] = [
    "delegated",
    ".control",
    "cgroup.procs",
    "cgroup.threads",
    "cgroup.subtree_control",
    "tasks",
    "notify_on_release",
];

/// Parses a Linux cpulist string such as `"0-7,12-15"` into a CPU count.
pub fn parse_online_cpus(content: &str) -> Option<u64> {
    let trimmed = content.trim();
    if trimmed.is_empty() {
        return None;
    }
    let mut total = 0u64;
    for part in trimmed.split(',') {
        let part = part.trim();
        if let Some((start, end)) = part.split_once('-') {
            let start: u64 = start.trim().parse().ok()?;
            let end: u64 = end.trim().parse().ok()?;
            if end < start {
                return None;
            }
            total = total.checked_add(end - start + 1)?;
        } else {
            let _: u64 = part.parse().ok()?;
            total = total.checked_add(1)?;
        }
    }
    (total > 0).then_some(total)
}

/// Returns the number of online CPUs on the machine (matching `ananicy-cpp`'s
/// "percent of machine" semantics, ignoring process affinity and cgroup quotas).
pub fn online_cpu_count() -> u64 {
    if let Ok(content) = fs::read_to_string("/sys/devices/system/cpu/online")
        && let Some(count) = parse_online_cpus(&content)
    {
        return count;
    }
    // SAFETY: sysconf with `_SC_NPROCESSORS_ONLN` takes no pointers.
    let count = unsafe { libc::sysconf(libc::_SC_NPROCESSORS_ONLN) };
    if count > 0 { count as u64 } else { 1 }
}

/// Whether a cgroup rule name needs escaping or contains disallowed characters.
pub fn cg_needs_escape(name: &str) -> bool {
    name.is_empty()
        || name.chars().any(char::is_control)
        || name.starts_with(' ')
        || name.ends_with(' ')
        || name.contains('\\')
        || !ananicy_core::rules::cgroup_name_within_bounds(name)
}

pub fn resolve_rule_name(name: &str) -> CgroupResult<&str> {
    let absolute = name.starts_with('/');
    let relative = name.strip_prefix('/').unwrap_or(name);
    // An empty *relative* name would resolve to the delegated root itself and
    // let a `.rules` entry migrate processes into the daemon's own cgroup.
    // Absolute "/" remains resolvable (it is then refused as Foreign).
    let valid = !name.chars().any(char::is_control)
        && ananicy_core::rules::cgroup_name_within_bounds(name)
        && (absolute || !relative.is_empty())
        && (relative.is_empty()
            || relative.split('/').all(|part| {
                !part.is_empty()
                    && part != ".."
                    && part != "."
                    && (absolute || !cg_needs_escape(part))
                    // Reserved names apply to relative rule names only. An
                    // absolute path from /proc/<pid>/cgroup legitimately
                    // contains `delegated` on the shipped unit; rejecting it
                    // would silently disable the nice -> cpu.weight mirror.
                    && (absolute || !RESERVED_CGROUP_NAMES.contains(&part))
            }));
    if valid {
        Ok(relative)
    } else {
        warn!("Security: Rejecting invalid cgroup name: {}", name);
        Err(CgroupError::InvalidName(name.to_string()))
    }
}

/// The CFS period a quota is expressed against: 100 ms on cgroup v2 (the kernel's
/// own default for `cpu.max`) and 1 s on cgroup v1 (the maximum the v1 files
/// accept), matching the reference daemon.
const V2_PERIOD_US: u64 = 100_000;
const V1_PERIOD_US: u64 = 1_000_000;

/// `period * cores * quota / 100`, the bandwidth a `.cgroups` rule's `CPUQuota`
/// percentage asks for, in microseconds per period.
///
/// `CPUQuota` is a percentage *of the machine*, so it has to be multiplied out
/// against the CPU count before it means anything. That product does not fit in
/// 32 bits once the machine has a few hundred CPUs, and the arithmetic this
/// replaced was done in `u32`: at 430 cores and a 100% quota the multiplication
/// wrapped and the cgroup was silently limited to a two-thousandth of one CPU
/// instead of 430. The kernel reads the field as a `u64`, so it is computed as
/// one here and only formatted at the point of writing.
fn bandwidth_us(cores: u64, quota: u32, period: u64) -> u64 {
    period
        .saturating_mul(cores)
        .saturating_mul(u64::from(quota.min(100)))
        / 100
}

/// Writes the cgroup v1 period, then the quota.
///
/// A v1 `cpu.cfs_period_us` write can fail with `EINVAL` when the old quota
/// divided by the new period would exceed the parent's allowance. crun defers
/// the period in that case, writes the *intended* quota first and then retries
/// the period. Writing `-1` (unlimited) as an interim value, as this used to,
/// could itself be rejected by a limited parent — and if the retry then failed
/// the cgroup was left with no cap at all.
fn v1_write_period_then_quota(
    period_line: &[u8],
    quota_line: &[u8],
    mut write_period: impl FnMut(&[u8]) -> CgroupResult<()>,
    mut write_quota: impl FnMut(&[u8]) -> CgroupResult<()>,
) -> CgroupResult<()> {
    match write_period(period_line) {
        Ok(()) => write_quota(quota_line),
        Err(e) if is_errno(&e, libc::EINVAL) => {
            write_quota(quota_line)?;
            write_period(period_line)
        }
        Err(e) => Err(e),
    }
}

#[derive(Clone)]
struct CpuCountSource(Arc<dyn Fn() -> u64 + Send + Sync>);

impl fmt::Debug for CpuCountSource {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("<cpu_count>")
    }
}

#[derive(Debug, Clone)]
pub struct CgroupManager {
    info: CgroupInfo,
    delegated_root: Option<PathBuf>,
    pinned: PinnedRoots,
    cpu_count: CpuCountSource,
    /// Cgroups already reported as having no bandwidth control file.
    ///
    /// Behind an `Arc` because the manager lives in a process-global and is
    /// cloned to reach it, so the memory has to be shared rather than per-clone.
    ///
    /// Bounded, because it was a `HashSet` that only ever grew: entries are
    /// inserted on a failure path and nothing removes them, so its size was
    /// whatever the daemon happened to see before it was killed. The number of
    /// distinct cgroups a host has is small — one per `.cgroups` rule, really —
    /// so a bound of this size is never reached in practice, and being wrong
    /// about that costs a repeated warning and nothing else.
    reported_weightless: Arc<Mutex<LruCache<PathBuf, ()>>>,
    /// Cgroups already reported for a real write failure of their weight file.
    ///
    /// Separate from `reported_weightless`: "the controller file is missing"
    /// and "the kernel refused the write" are different conditions, and a
    /// cgroup that hits one should still be reported if it later hits the
    /// other. Shared across clones for the same reason as the first cache.
    reported_weight_write_failures: Arc<Mutex<LruCache<PathBuf, ()>>>,
    /// Foreign cgroups already warned about when `foreign_cgroup_cpu_weight_policy=warn`.
    reported_foreign_weight: Arc<Mutex<LruCache<PathBuf, ()>>>,
    /// Parents where enabling `+cpu` failed. Adoption on every reload retries
    /// the write, so without this cache one broken unit emits one warning per
    /// `.cgroups` rule per reload.
    reported_controller_failures: Arc<Mutex<LruCache<PathBuf, ()>>>,
}

/// How many cgroups the "already reported" set remembers. Comfortably above the
/// number of cgroups a `.cgroups` rule set creates, and small enough that
/// forgetting one is a log line rather than a problem.
const REPORTED_WEIGHTLESS_CAPACITY: usize = 256;

/// The kernel default `cpu.weight` on v2 (and the default `cpu.shares` divisor
/// on v1). Used only when undoing settings on a cgroup this run created.
const DEFAULT_CPU_WEIGHT: u32 = 100;

fn reported_cache() -> LruCache<PathBuf, ()> {
    LruCache::new(NonZeroUsize::new(REPORTED_WEIGHTLESS_CAPACITY).unwrap_or(NonZeroUsize::MIN))
}

impl CgroupManager {
    pub fn new(info: CgroupInfo) -> Self {
        let delegated_root = if info.version == CgroupVersion::V2 {
            discover_delegated_root(&info.mount_point)
        } else {
            None
        };

        if info.version == CgroupVersion::V2 {
            match &delegated_root {
                Some(root) => debug!("Cgroup v2: Discovered delegated root at {:?}", root),
                None => warn!(
                    "Cgroup v2: No writable delegated root discovered. Cgroup modifications will be disabled. Please run ananicy-rs as a systemd service with `Delegate=yes`."
                ),
            }
        }

        let pinned = PinnedRoots::open(&info, delegated_root.as_deref());
        Self {
            info,
            delegated_root,
            pinned,
            cpu_count: CpuCountSource(Arc::new(online_cpu_count)),
            reported_weightless: Arc::new(Mutex::new(reported_cache())),
            reported_weight_write_failures: Arc::new(Mutex::new(reported_cache())),
            reported_foreign_weight: Arc::new(Mutex::new(reported_cache())),
            reported_controller_failures: Arc::new(Mutex::new(reported_cache())),
        }
    }

    /// Creates a CgroupManager with a specific delegated root, useful for testing.
    #[doc(hidden)]
    pub fn new_with_root(info: CgroupInfo, delegated_root: Option<PathBuf>) -> Self {
        let pinned = PinnedRoots::open(&info, delegated_root.as_deref());
        Self {
            info,
            delegated_root,
            pinned,
            cpu_count: CpuCountSource(Arc::new(online_cpu_count)),
            reported_weightless: Arc::new(Mutex::new(reported_cache())),
            reported_weight_write_failures: Arc::new(Mutex::new(reported_cache())),
            reported_foreign_weight: Arc::new(Mutex::new(reported_cache())),
            reported_controller_failures: Arc::new(Mutex::new(reported_cache())),
        }
    }

    /// Simulates an unavailable `openat2` syscall so tests can verify
    /// fail-closed behavior with no plain-`openat` fallback.
    #[doc(hidden)]
    pub fn with_openat2_unavailable(mut self) -> Self {
        self.pinned = PinnedRoots::disabled();
        self
    }

    fn require_owned_root(&self) -> CgroupResult<(&OwnedFd, PathBuf)> {
        if !self.pinned.openat2_ready {
            return Err(CgroupError::NoController);
        }
        let fd = self
            .pinned
            .owned_root_fd
            .as_deref()
            .ok_or(CgroupError::NoController)?;
        let root_path = match self.info.version {
            CgroupVersion::V1 => joined(&self.info.mount_point, &["cpu"]),
            CgroupVersion::V2 => self
                .delegated_root
                .clone()
                .ok_or(CgroupError::NoController)?,
            CgroupVersion::None => return Err(CgroupError::NoController),
        };
        Ok((fd, root_path))
    }

    fn require_mount_root(&self) -> CgroupResult<(&OwnedFd, &Path)> {
        if !self.pinned.openat2_ready {
            return Err(CgroupError::NoController);
        }
        let fd = self
            .pinned
            .mount_root_fd
            .as_deref()
            .ok_or(CgroupError::NoController)?;
        Ok((fd, &self.info.mount_point))
    }

    fn unlink_dir_beneath(&self, target: &Path) -> CgroupResult<()> {
        let (root_fd, root_path) = self.require_owned_root()?;
        let rel = relative_to_root(target, &root_path)?;
        let Some(leaf) = rel.file_name() else {
            return Err(CgroupError::InvalidName(target.display().to_string()));
        };
        let parent_rel = rel.parent().unwrap_or_else(|| Path::new(""));
        let parent_fd = open_dir_beneath(root_fd, parent_rel)?;
        match unlinkat(&parent_fd, leaf, AtFlags::REMOVEDIR) {
            Ok(()) => Ok(()),
            Err(Errno::NOENT) => Ok(()),
            Err(e) => Err(control_error(target, io::Error::from(e))),
        }
    }

    /// Overrides the CPU count source used for `CPUQuota` calculations (tests).
    #[doc(hidden)]
    pub fn with_cpu_count(mut self, cpu_count: impl Fn() -> u64 + Send + Sync + 'static) -> Self {
        self.cpu_count = CpuCountSource(Arc::new(cpu_count));
        self
    }

    pub fn info(&self) -> &CgroupInfo {
        &self.info
    }

    /// Reports a cgroup that has no bandwidth control file, once per cgroup.
    ///
    /// A missing `cpu.weight` is a property of the cgroup, not of the process: it
    /// means `cpu` is not in the parent cgroup's `cgroup.subtree_control`. The
    /// process's `nice` was applied either way, so nothing is wrong, but the
    /// bandwidth that `nice` implies on cgroup v2 was not. This was a `debug`
    /// line, which on a machine where no leaf has the file meant one line per
    /// process per rule and nothing at all at the default log level.
    ///
    /// Once per path rather than once per process, because the condition repeats
    /// for every process in that cgroup and saying it again adds nothing.
    fn report_weightless(&self, target: &Path, file: &Path) {
        Self::report_once(&self.reported_weightless, target, || {
            format!(
                "Cgroup {} has no {}: nice applied, implied cpu weight skipped. \
                 Needs +cpu in the parent's cgroup.subtree_control.",
                target.display(),
                file.file_name().unwrap_or_default().to_string_lossy(),
            )
        });
    }

    /// Reports a real kernel refusal to write a cgroup's weight file, once per
    /// cgroup. The path and the typed error (which includes the errno for
    /// `EACCES`/`EINVAL`) are both in the message: at the default log level a
    /// `debug!` line here was invisible, and the process's `nice` had been
    /// applied whether or not the cgroup could be reweighted.
    fn report_weight_write_failure(&self, target: &Path, file: &Path, error: &CgroupError) {
        Self::report_once(&self.reported_weight_write_failures, target, || {
            Self::weight_write_failure_message(target, file, error)
        });
    }

    /// The exact warning text, kept separate from the logging so a test can
    /// assert the path and errno are present without depending on the global
    /// `tracing` callsite registry.
    fn weight_write_failure_message(target: &Path, file: &Path, error: &CgroupError) -> String {
        format!(
            "Cgroup {} could not write {}: {error}. The nice value was still applied, \
             but the cgroup keeps its previous weight.",
            target.display(),
            file.display(),
        )
    }

    /// The bounded, clone-shared once-per-cgroup warning cache used by both the
    /// missing-controller and the write-failure reports.
    fn report_once(
        cache: &Arc<Mutex<LruCache<PathBuf, ()>>>,
        target: &Path,
        message: impl FnOnce() -> String,
    ) {
        // Recover a poisoned cache rather than silencing every future
        // diagnostic for the rest of the process lifetime.
        let mut seen = cache
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        // Borrowed check before the owned insert. `to_path_buf` copies the whole
        // path, and this is called for every process in a cgroup that has
        // already been reported, where the copy would be thrown away again.
        if seen.contains(target) {
            return;
        }
        seen.put(target.to_path_buf(), ());
        warn!("{}", message());
    }

    /// Helper to resolve the target directory based on the cgroup name and version.
    ///
    /// Kept as `Option` for backward compatibility with callers that only need
    /// to know whether a name is usable; the typed reason is available from the
    /// two resolution entry points below.
    pub fn resolve_target_dir(&self, name: &str) -> Option<PathBuf> {
        self.resolve_target(name).ok()
    }

    /// Resolves a rule name or an absolute-from-root cgroup path with its reason
    /// preserved.
    fn resolve_target(&self, name: &str) -> CgroupResult<PathBuf> {
        let relative_name = resolve_rule_name(name)?;

        match self.info.version {
            CgroupVersion::None => Err(CgroupError::NoController),
            // v1 keeps its controller directory even for a name written with a
            // leading slash, exactly as before the resolver was split.
            CgroupVersion::V1 => Ok(joined(&self.info.mount_point, &["cpu", relative_name])),
            CgroupVersion::V2 => {
                if name.starts_with('/') {
                    return self.resolve_process_path(Path::new(name));
                }
                // Relative names resolve from the delegated root, and a
                // relative name on a host with no delegated root falls back to
                // the mount point.
                let base: &Path = self
                    .delegated_root
                    .as_deref()
                    .unwrap_or(&self.info.mount_point);
                Ok(joined(base, &[relative_name]))
            }
        }
    }

    /// Resolves an absolute path as reported by `/proc/<pid>/cgroup` (or the
    /// equivalent absolute-from-root name in a rule).
    ///
    /// Such paths are relative to the cgroup *mount*, not to the delegated
    /// unit, so they are joined to the mount point. Validation is shared with
    /// rule names: every component is checked, and the result is verified to
    /// stay inside the mount. A path outside the delegated root is still a
    /// valid result — `cpu.weight` tuning of an existing foreign cgroup is a
    /// deliberate exception; the ownership classifier decides which writes
    /// are allowed, not this resolver.
    pub fn resolve_process_path(&self, path: &Path) -> CgroupResult<PathBuf> {
        if self.info.version == CgroupVersion::None {
            return Err(CgroupError::NoController);
        }
        let name = path
            .to_str()
            .ok_or_else(|| CgroupError::InvalidName(path.display().to_string()))?;
        if !path.is_absolute() {
            return Err(CgroupError::InvalidName(name.to_string()));
        }
        let relative_name = resolve_rule_name(name)?;
        let resolved = joined(&self.info.mount_point, &[relative_name]);
        if !resolved.starts_with(&self.info.mount_point) {
            return Err(CgroupError::InvalidName(name.to_string()));
        }
        Ok(resolved)
    }

    pub fn cgroup_exists(&self, name: &str) -> bool {
        let Ok(target) = self.resolve_target(name) else {
            return false;
        };
        let ownership = CgroupOwnership::classify(
            &target,
            self.delegated_root.as_deref(),
            self.info.version == CgroupVersion::V2,
        );
        let Ok((root_fd, root_path)) = (if ownership == CgroupOwnership::Foreign {
            self.require_mount_root()
                .map(|(fd, p)| (fd, p.to_path_buf()))
        } else {
            self.require_owned_root()
        }) else {
            return false;
        };
        let Ok(rel) = relative_to_root(&target, &root_path) else {
            return false;
        };
        open_dir_beneath(root_fd, rel).is_ok()
    }

    /// The delegated root this manager resolves relative names against, if any.
    pub fn delegated_root(&self) -> Option<&Path> {
        self.delegated_root.as_deref()
    }

    /// Whether a cgroup directory may be removed by this daemon.
    ///
    /// The root itself is `Owned` by the ownership classification but is the
    /// delegation boundary: removing it would take the whole subtree with it.
    /// Ancestors of the root are `Foreign` and refused for the same reason.
    pub fn is_removable_owned(&self, target: &Path) -> bool {
        self.info.version == CgroupVersion::V2
            && self
                .delegated_root()
                .is_some_and(|root| target.starts_with(root) && target != root)
            && is_owned(target, self.delegated_root(), true)
    }

    /// Restores the kernel defaults on a cgroup this run created.
    ///
    /// Both files are attempted even when the first fails: a cgroup with no
    /// `cpu.max` (the controller was never enabled in its parent) may still
    /// have a `cpu.weight`, and leaving that at the rule's value would keep a
    /// setting the rule no longer asks for. The errors are returned to the
    /// caller, which logs them and continues with the next cgroup.
    pub fn reset_cpu_settings(&self, target: &Path) -> CgroupResult<()> {
        if !self.is_removable_owned(target) {
            return Err(CgroupError::Foreign);
        }
        let max = self.set_cpu_max(target, CpuQuota::Unlimited);
        let weight = self.set_cpu_weight(target, DEFAULT_CPU_WEIGHT);
        max.and(weight)
    }

    /// Removes an empty Owned cgroup, retrying only `EBUSY` a bounded number of
    /// times. Returns how many retries were needed.
    ///
    /// `remove_dir` and `sleep` are parameters so the retry can be driven by a
    /// hermetic test without real backoff or mutating cgroupfs. Production
    /// callers pass `None` via `reconcile_cgroups`, which uses pinned-dirfd
    /// `unlinkat(..., AtFlags::REMOVEDIR)`.
    pub fn remove_cgroup(
        &self,
        target: &Path,
        attempts: u8,
        backoff: Duration,
        sleep: &dyn Fn(Duration),
        remove_dir: RemoveDirHook<'_>,
    ) -> CgroupResult<usize> {
        self.delete_impl(target, attempts, backoff, sleep, Some(remove_dir))
    }
    /// Enables the `cpu` controller on `dir` if it is ours and the kernel
    /// exposes the control file. Read-before-write keeps repeated writes out
    /// of the single-writer `cgroup.subtree_control`; failure is warned about
    /// once rather than fatal, as it has always been for this daemon.
    fn enable_cpu_on(&self, dir: &Path) {
        if self.info.version != CgroupVersion::V2 {
            return;
        }
        // The delegated root's own parent is still systemd's: never enable a
        // controller above the delegation boundary.
        if CgroupOwnership::classify(dir, self.delegated_root.as_deref(), true)
            == CgroupOwnership::Foreign
        {
            return;
        }
        let Ok((root_fd, root_path)) = self.require_owned_root() else {
            return;
        };
        let Ok(rel) = relative_to_root(dir, &root_path) else {
            return;
        };
        let Ok(dirfd) = open_dir_beneath(root_fd, rel) else {
            return;
        };
        let Ok(controllers) = read_file_beneath(&dirfd, "cgroup.subtree_control") else {
            return;
        };
        let cpu_enabled = controllers
            .split_whitespace()
            .any(|c| c == "cpu" || c == "+cpu");
        if cpu_enabled {
            return;
        }
        let subtree_control = dir.join("cgroup.subtree_control");
        if let Err(e) = open_file_beneath(
            &dirfd,
            Path::new(""),
            "cgroup.subtree_control",
            OFlags::WRONLY,
        )
        .and_then(|mut f| {
            f.write_all(b"+cpu\n")
                .map_err(|e| control_error(&subtree_control, e))
        }) {
            let parent = dir.to_path_buf();
            let message = format!(
                "Could not enable the cpu controller on {}: {}. Cgroups created under it \
                 will have no cpu.max or cpu.weight, so CPUQuota and CPUWeight rules \
                 cannot be applied to them.",
                dir.display(),
                e
            );
            Self::report_once(&self.reported_controller_failures, &parent, || message);
        }
    }

    fn rollback_created(&self, root_fd: &OwnedFd, root_path: &Path, created_dirs: &[PathBuf]) {
        for created in created_dirs.iter().rev() {
            if let Ok(rel) = relative_to_root(created, root_path)
                && let Some(leaf) = rel.file_name()
            {
                let parent_rel = rel.parent().unwrap_or_else(|| Path::new(""));
                if let Ok(parent_fd) = open_dir_beneath(root_fd, parent_rel) {
                    let _ = unlinkat(&parent_fd, leaf, AtFlags::REMOVEDIR);
                }
            }
        }
    }

    /// Makes sure every Owned directory from the delegation root down to and
    /// including `dir` exists and has `+cpu` enabled before a child is created
    /// below it. Nested rule names need this: a single `create_dir_all` would
    /// otherwise leave intermediates with no controllers at all.
    ///
    /// `create` should be true only on the creation path; adoption walks the
    /// existing prefix without creating anything. Returns the directories
    /// created by this call so the caller can register them for cleanup, and
    /// rolls them back if a later step fails.
    pub fn ensure_cpu_on_prefix(&self, dir: &Path, create: bool) -> CgroupResult<Vec<PathBuf>> {
        if self.info.version != CgroupVersion::V2 {
            return Ok(Vec::new());
        }
        let (root_fd, base) = self.require_owned_root()?;
        // A parent above the delegation boundary is not ours to configure.
        let Ok(relative) = dir.strip_prefix(&base) else {
            return Ok(Vec::new());
        };
        let mut current = base.clone();
        let mut created_dirs = Vec::new();
        self.enable_cpu_on(&current);
        for component in relative.components() {
            let Component::Normal(name) = component else {
                self.rollback_created(root_fd, &base, &created_dirs);
                return Err(CgroupError::InvalidName(dir.display().to_string()));
            };
            let parent_rel = current
                .strip_prefix(&base)
                .map_err(|_| CgroupError::Foreign)?
                .to_path_buf();
            current.push(name);
            let cur_rel = current
                .strip_prefix(&base)
                .map_err(|_| CgroupError::Foreign)?;
            if create {
                match open_dir_beneath(root_fd, cur_rel) {
                    Ok(_) => {}
                    Err(CgroupError::NotFound) => {
                        let parent_fd = match open_dir_beneath(root_fd, &parent_rel) {
                            Ok(fd) => fd,
                            Err(e) => {
                                self.rollback_created(root_fd, &base, &created_dirs);
                                return Err(e);
                            }
                        };
                        match mkdirat(&parent_fd, name, Mode::from_raw_mode(0o755)) {
                            Ok(()) => created_dirs.push(current.clone()),
                            Err(Errno::EXIST) => {}
                            Err(e) => {
                                self.rollback_created(root_fd, &base, &created_dirs);
                                return Err(control_error(&current, io::Error::from(e)));
                            }
                        }
                    }
                    Err(e) => {
                        self.rollback_created(root_fd, &base, &created_dirs);
                        return Err(e);
                    }
                }
            }
            self.enable_cpu_on(&current);
        }
        Ok(created_dirs)
    }

    /// Creates `name` (and any missing Owned intermediate directories) via
    /// pinned-dirfd `openat2` + `mkdirat` and returns `(target_dir, created_dirs)`
    /// so callers can register every directory created by this run. Rolls back
    /// newly created intermediates if creating the leaf fails.
    pub fn ensure_child_tracking(&self, name: &str) -> CgroupResult<(PathBuf, Vec<PathBuf>)> {
        let target_dir = self.resolve_target(name)?;
        let ownership = CgroupOwnership::classify(
            &target_dir,
            self.delegated_root.as_deref(),
            self.info.version == CgroupVersion::V2,
        );

        match ownership {
            CgroupOwnership::Legacy => {
                let (root_fd, base) = self.require_owned_root()?;
                let rel = relative_to_root(&target_dir, &base)?.to_path_buf();
                let mut current = base.clone();
                let mut created_dirs = Vec::new();
                for component in rel.components() {
                    let Component::Normal(part) = component else {
                        self.rollback_created(root_fd, &base, &created_dirs);
                        return Err(CgroupError::InvalidName(name.to_string()));
                    };
                    let parent_rel = current
                        .strip_prefix(&base)
                        .map_err(|_| CgroupError::Foreign)?
                        .to_path_buf();
                    current.push(part);
                    let cur_rel = current
                        .strip_prefix(&base)
                        .map_err(|_| CgroupError::Foreign)?;
                    match open_dir_beneath(root_fd, cur_rel) {
                        Ok(_) => {}
                        Err(CgroupError::NotFound) => {
                            let parent_fd = match open_dir_beneath(root_fd, &parent_rel) {
                                Ok(fd) => fd,
                                Err(e) => {
                                    self.rollback_created(root_fd, &base, &created_dirs);
                                    return Err(e);
                                }
                            };
                            match mkdirat(&parent_fd, part, Mode::from_raw_mode(0o755)) {
                                Ok(()) => created_dirs.push(current.clone()),
                                Err(Errno::EXIST) => {}
                                Err(e) => {
                                    self.rollback_created(root_fd, &base, &created_dirs);
                                    error!(
                                        "ensure_child(V1): Failed to create cgroup {}: {}",
                                        name, e
                                    );
                                    return Err(control_error(&current, io::Error::from(e)));
                                }
                            }
                        }
                        Err(e) => {
                            self.rollback_created(root_fd, &base, &created_dirs);
                            return Err(e);
                        }
                    }
                }
                Ok((target_dir, created_dirs))
            }
            CgroupOwnership::Owned => {
                let (root_fd, base) = self.require_owned_root()?;
                let mut created_dirs = if let Some(parent) = target_dir.parent() {
                    self.ensure_cpu_on_prefix(parent, true)?
                } else {
                    Vec::new()
                };

                let rel = match relative_to_root(&target_dir, &base) {
                    Ok(rel) => rel,
                    Err(e) => {
                        self.rollback_created(root_fd, &base, &created_dirs);
                        return Err(e);
                    }
                };
                match open_dir_beneath(root_fd, rel) {
                    Ok(_) => {}
                    Err(CgroupError::NotFound) => {
                        let parent_rel = rel.parent().unwrap_or_else(|| Path::new(""));
                        let Some(leaf) = rel.file_name() else {
                            self.rollback_created(root_fd, &base, &created_dirs);
                            return Err(CgroupError::InvalidName(name.to_string()));
                        };
                        let parent_fd = match open_dir_beneath(root_fd, parent_rel) {
                            Ok(fd) => fd,
                            Err(e) => {
                                self.rollback_created(root_fd, &base, &created_dirs);
                                return Err(e);
                            }
                        };
                        match mkdirat(&parent_fd, leaf, Mode::from_raw_mode(0o755)) {
                            Ok(()) => created_dirs.push(target_dir.clone()),
                            Err(Errno::EXIST) => {}
                            Err(e) => {
                                self.rollback_created(root_fd, &base, &created_dirs);
                                error!("ensure_child(V2): Failed to create cgroup {}: {}", name, e);
                                return Err(control_error(&target_dir, io::Error::from(e)));
                            }
                        }
                    }
                    Err(e) => {
                        self.rollback_created(root_fd, &base, &created_dirs);
                        return Err(e);
                    }
                }
                Ok((target_dir, created_dirs))
            }
            CgroupOwnership::Foreign => {
                debug!(
                    "ensure_child(V2): Path {:?} is Foreign (not in delegated root). Refusing to create.",
                    target_dir
                );
                Err(CgroupError::Foreign)
            }
        }
    }

    fn stat_inode_impl(&self, target: &Path) -> CgroupResult<u64> {
        let (root_fd, root_path) = self.require_owned_root()?;
        let rel = relative_to_root(target, &root_path)?;
        let dirfd = open_dir_beneath(root_fd, rel)?;
        let meta = fs::File::from(dirfd)
            .metadata()
            .map_err(|e| control_error(target, e))?;
        Ok(meta.ino())
    }

    fn is_empty_impl(&self, target: &Path) -> bool {
        let Ok((root_fd, root_path)) = self.require_owned_root() else {
            return false;
        };
        let Ok(rel) = relative_to_root(target, &root_path) else {
            return false;
        };
        let Ok(dirfd) = open_dir_beneath(root_fd, rel) else {
            return false;
        };
        if dir_has_child_dir(&dirfd) {
            return false;
        }
        if let Ok(events) = read_file_beneath(&dirfd, "cgroup.events") {
            return matches!(parse_cgroup_events_populated(&events), Some(false));
        }
        match read_file_beneath(&dirfd, "cgroup.procs") {
            Ok(procs) => procs.trim().is_empty(),
            Err(_) => false,
        }
    }

    fn delete_impl(
        &self,
        target: &Path,
        attempts: u8,
        backoff: Duration,
        sleep: &dyn Fn(Duration),
        remove_dir: Option<RemoveDirHook<'_>>,
    ) -> CgroupResult<usize> {
        if !self.is_removable_owned(target) {
            return Err(CgroupError::Foreign);
        }
        if remove_dir.is_none() {
            let _ = self.require_owned_root()?;
        }
        let mut retries = 0;
        let mut eintr_left: u8 = 8;
        let mut attempt: u8 = 0;
        while attempt < attempts {
            let result = match remove_dir {
                Some(hook) => hook(target).map_err(|e| control_error(target, e)),
                None => self.unlink_dir_beneath(target),
            };
            match result {
                Ok(()) => return Ok(retries),
                Err(CgroupError::NotFound) => return Ok(retries),
                Err(CgroupError::Io(e)) if e.raw_os_error() == Some(libc::EINTR) => {
                    if eintr_left == 0 {
                        return Err(CgroupError::Io(e));
                    }
                    eintr_left -= 1;
                    continue;
                }
                Err(CgroupError::Io(e)) if e.raw_os_error() == Some(libc::ENOTEMPTY) => {
                    return Err(CgroupError::Busy);
                }
                Err(CgroupError::Busy) => {
                    if attempt + 1 == attempts {
                        return Err(CgroupError::Busy);
                    }
                    retries += 1;
                    attempt += 1;
                    sleep(backoff);
                }
                Err(error) => return Err(error),
            }
        }
        Err(CgroupError::Busy)
    }
}

impl CgroupController for CgroupManager {
    fn info(&self) -> &CgroupInfo {
        &self.info
    }

    fn delegated_root(&self) -> Option<&Path> {
        self.delegated_root.as_deref()
    }

    fn resolve(&self, name: &str) -> Option<PathBuf> {
        self.resolve_target_dir(name)
    }

    fn resolve_process_path(&self, path: &Path) -> CgroupResult<PathBuf> {
        CgroupManager::resolve_process_path(self, path)
    }

    fn is_removable_owned(&self, target: &Path) -> bool {
        CgroupManager::is_removable_owned(self, target)
    }

    fn stat_inode(&self, target: &Path) -> CgroupResult<u64> {
        self.stat_inode_impl(target)
    }

    fn create_or_adopt(&self, name: &str) -> CgroupResult<(PathBuf, Vec<PathBuf>)> {
        let target_dir = self.resolve_target(name)?;
        let ownership = CgroupOwnership::classify(
            &target_dir,
            self.delegated_root.as_deref(),
            self.info.version == CgroupVersion::V2,
        );
        if ownership == CgroupOwnership::Foreign {
            // Foreign existing paths are allowed to be returned as adopted so
            // `create_cgroup` can apply its policy checks (e.g. refusing
            // rule-driven `cpu.weight`/`cpu.max` on Foreign targets). A missing
            // foreign path stays `CgroupError::Foreign` rather than leaking
            // existence or changing the single-writer error kind.
            let (mount_fd, mount_path) = self.require_mount_root()?;
            let rel = relative_to_root(&target_dir, mount_path)?;
            return match open_dir_beneath(mount_fd, rel) {
                Ok(_) => Ok((target_dir, Vec::new())),
                Err(CgroupError::NotFound) => Err(CgroupError::Foreign),
                Err(e) => Err(e),
            };
        }
        let (root_fd, root_path) = self.require_owned_root()?;
        let rel = relative_to_root(&target_dir, &root_path)?;
        match open_dir_beneath(root_fd, rel) {
            Ok(_) => Ok((target_dir, Vec::new())),
            Err(CgroupError::NotFound) => self.ensure_child_tracking(name),
            Err(e) => Err(e),
        }
    }

    fn ensure_child(&self, name: &str) -> CgroupResult<PathBuf> {
        self.ensure_child_tracking(name).map(|(target, _)| target)
    }

    fn ensure_cpu(&self, target: &Path) -> CgroupResult<()> {
        self.ensure_cpu_on_prefix(target, false).map(|_| ())
    }

    fn is_empty(&self, target: &Path) -> bool {
        self.is_empty_impl(target)
    }

    fn reset_cpu_settings(&self, target: &Path) -> CgroupResult<()> {
        CgroupManager::reset_cpu_settings(self, target)
    }

    fn delete(
        &self,
        target: &Path,
        attempts: u8,
        backoff: Duration,
        sleep: &dyn Fn(Duration),
        remove_dir: Option<RemoveDirHook<'_>>,
    ) -> CgroupResult<usize> {
        self.delete_impl(target, attempts, backoff, sleep, remove_dir)
    }

    fn move_pid(&self, pid: i32, target: &Path) -> CgroupResult<()> {
        if pid <= 1 {
            return Err(CgroupError::ProtectedPid(pid));
        }
        if self.info.version == CgroupVersion::None {
            return Err(CgroupError::NoController);
        }
        let ownership = CgroupOwnership::classify(
            target,
            self.delegated_root.as_deref(),
            self.info.version == CgroupVersion::V2,
        );

        if ownership == CgroupOwnership::Foreign {
            debug!(
                "move_pid: Target {:?} is Foreign. Refusing to write.",
                target
            );
            return Err(CgroupError::Foreign);
        }

        let (root_fd, root_path) = self.require_owned_root()?;
        let rel = relative_to_root(target, &root_path)?;

        let procs_file = if self.info.version == CgroupVersion::V2 {
            "cgroup.procs"
        } else {
            "tasks"
        };
        let procs_path = target.join(procs_file);

        let mut file = match open_file_beneath(root_fd, rel, procs_file, OFlags::WRONLY) {
            Ok(file) => file,
            Err(e) => {
                debug!("move_pid: Failed to open {:?}: {}", procs_path, e);
                return Err(e);
            }
        };

        // If in CgroupV2, we must write the TGID (process ID), not the TID, to cgroup.procs
        // Writing a TID that is not a thread group leader to cgroup.procs fails with EINVAL (os error 22)
        let pid_to_write = if self.info.version == CgroupVersion::V2 {
            match crate::procfs::get_tgid(pid) {
                Some(tgid) => tgid,
                None => return Err(CgroupError::Gone),
            }
        } else {
            pid
        };

        // Read last, immediately before the write, and for the narrowest window
        // the sequence allows. Note what this does and does not do:
        //
        // The write below is irreversible, and the kernel resolves the pid in it
        // with its own `find_task_by_pid`. There is no way to make it reuse-safe
        // from here — `cgroup.procs` takes a pid, not a pidfd, and no pidfd API
        // exists for cgroup membership. So the comparison *after* the write is a
        // diagnostic that reports a mis-move that has already happened, not a
        // guard that prevents one. All that is available here is to make the
        // window as small as possible, and to be honest in the message about what
        // has occurred.
        // The kernel acts on `pid_to_write`, so that is the identity to guard.
        // For a non-leader TID the input pid may be a different thread whose
        // start time is not the one that identifies the moved task group.
        let Some(start_time_before) = crate::procfs::get_start_time(pid_to_write) else {
            return Err(CgroupError::Gone);
        };

        // CRITICAL: Do NOT use writeln!() here. On an unbuffered File,
        // writeln!(f, "{}", pid) performs two separate write() syscalls:
        //   write(fd, "1234", 4)  → succeeds (kernel moves the PID)
        //   write(fd, "\n", 1)    → EINVAL (kernel tries to parse "\n" as a PID)
        // Instead, format the PID + newline into a single buffer so that
        // write_all() issues one atomic write() syscall.
        let mut buf = [0u8; 48];
        let pid_buf = control_line(&mut buf, format_args!("{}\n", pid_to_write));
        if let Err(e) = write_control_line_with_retry(&mut file, pid_buf, CONTROL_WRITE_ATTEMPTS) {
            debug!(
                "move_pid: Failed to write to {:?} after {} attempts: {}",
                procs_path, CONTROL_WRITE_ATTEMPTS, e
            );
            return Err(control_error(&procs_path, e));
        }

        match crate::procfs::get_start_time(pid_to_write) {
            // Unchanged identity: the task we checked is the one the kernel moved.
            Some(after) if after == start_time_before => {}
            // The pid is gone. Either it died in the window, in which case the
            // write found nothing to move and there is nothing to undo, or it
            // died after being moved, which leaves no live process to affect.
            None => {
                debug!(
                    "move_pid: PID {} is gone after the move; nothing to attribute",
                    pid
                );
                return Err(CgroupError::Gone);
            }
            // A different process holds the pid, so the write moved that process
            // and not the one this was checked against. The move already happened
            // and cannot be undone from here; what can be done is not pretend
            // otherwise, and report which cgroup now holds a process that did not
            // ask to be there.
            Some(after) => {
                warn!(
                    "move_pid: PID {} was reused between the check (start time {}) and the \
                     write (start time {}), so {} — not the process that was inspected — is \
                     now in {:?}. This cannot be undone; expect the new process to be \
                     mis-tuned until it exits.",
                    pid_to_write, start_time_before, after, pid_to_write, target,
                );
                return Err(CgroupError::Gone);
            }
        }

        debug!("move_pid: Successfully added {} to {:?}", pid, target);
        Ok(())
    }

    fn set_cpu_max(&self, target: &Path, quota: CpuQuota) -> CgroupResult<()> {
        if self.info.version == CgroupVersion::None {
            return Err(CgroupError::NoController);
        }
        let ownership = CgroupOwnership::classify(
            target,
            self.delegated_root.as_deref(),
            self.info.version == CgroupVersion::V2,
        );

        if ownership == CgroupOwnership::Foreign {
            warn!(
                "set_cpu_max: Target {:?} is Foreign. Refusing to write.",
                target
            );
            return Err(CgroupError::Foreign);
        }

        // Percent of online CPUs (matching `ananicy-cpp` "percent of machine"
        // semantics rather than affinity/quota-limited `available_parallelism`).
        let logical_cores = (self.cpu_count.0)().max(1);

        // `period * cores * quota / 100` in `u32` wraps on any machine with more
        // than ~430 CPUs at a 100% quota: 100_000 * 430 * 100 is 4.3e9, one more
        // than `u32::MAX`. See `bandwidth_us`.
        let period: u64 = if self.info.version == CgroupVersion::V2 {
            V2_PERIOD_US
        } else {
            V1_PERIOD_US
        };

        // Render both possible values up front so the v1 retry path can reuse
        // the intended line. `max` on v2 and `-1` on v1 mean "no limit"; a rule
        // asking for `Unlimited` explicitly gets the kernel default written.
        let mut quota_buf = [0u8; 48];
        let mut period_buf = [0u8; 48];
        let quota_line = match quota {
            CpuQuota::Unlimited => {
                if self.info.version == CgroupVersion::V2 {
                    control_line(&mut quota_buf, format_args!("max {period}\n"))
                } else {
                    control_line(&mut quota_buf, format_args!("-1\n"))
                }
            }
            CpuQuota::Percentage(percent) => {
                // Zero means zero CPU time on cgroup v2, not "unset". The
                // rule parser rejects it, and the library enforces the same
                // invariant for callers that bypass the parser.
                let clamped = percent.clamp(1, 100);
                let quota_val = bandwidth_us(logical_cores, clamped, period);
                if self.info.version == CgroupVersion::V2 {
                    control_line(&mut quota_buf, format_args!("{quota_val} {period}\n"))
                } else {
                    control_line(&mut quota_buf, format_args!("{quota_val}\n"))
                }
            }
        };
        let period_line = control_line(&mut period_buf, format_args!("{period}\n"));

        let (root_fd, root_path) = self.require_owned_root()?;
        let rel = relative_to_root(target, &root_path)?;

        if self.info.version == CgroupVersion::V2 {
            let max_file = target.join("cpu.max");
            let mut f =
                open_file_beneath(root_fd, rel, "cpu.max", OFlags::WRONLY).map_err(|e| {
                    error!("set_cpu_max: Failed to open {:?}: {}", max_file, e);
                    e
                })?;
            if let Err(e) = write_control_line(&mut f, quota_line) {
                error!("set_cpu_max: Failed to write {:?}: {}", max_file, e);
                return Err(control_error(&max_file, e));
            }
        } else {
            let period_file = target.join("cpu.cfs_period_us");
            let quota_file = target.join("cpu.cfs_quota_us");
            let mut pf = open_file_beneath(root_fd, rel, "cpu.cfs_period_us", OFlags::WRONLY)
                .map_err(|e| {
                    error!("set_cpu_max: Failed to open {:?}: {}", period_file, e);
                    e
                })?;
            let mut qf = open_file_beneath(root_fd, rel, "cpu.cfs_quota_us", OFlags::WRONLY)
                .map_err(|e| {
                    error!("set_cpu_max: Failed to open {:?}: {}", quota_file, e);
                    e
                })?;
            let line = quota_line.to_vec();
            let period_path = period_file.clone();
            let quota_path = quota_file.clone();
            v1_write_period_then_quota(
                period_line,
                &line,
                |bytes| {
                    write_control_line(&mut pf, bytes).map_err(|e| control_error(&period_path, e))
                },
                |bytes| {
                    write_control_line(&mut qf, bytes).map_err(|e| control_error(&quota_path, e))
                },
            )
            .inspect_err(|e| error!("set_cpu_max: v1 write failed: {e}"))?;
        }
        Ok(())
    }

    fn set_cpu_weight(&self, target: &Path, weight: u32) -> CgroupResult<()> {
        self.set_cpu_weight_with_policy(target, weight, ForeignCpuWeightPolicy::Warn)
    }

    fn set_cpu_weight_with_policy(
        &self,
        target: &Path,
        weight: u32,
        policy: ForeignCpuWeightPolicy,
    ) -> CgroupResult<()> {
        CgroupManager::set_cpu_weight_with_policy(self, target, weight, policy)
    }
}

impl CgroupManager {
    pub fn set_cpu_weight_with_policy(
        &self,
        target: &Path,
        weight: u32,
        policy: ForeignCpuWeightPolicy,
    ) -> CgroupResult<()> {
        if self.info.version == CgroupVersion::None {
            return Err(CgroupError::NoController);
        }
        let ownership = CgroupOwnership::classify(
            target,
            self.delegated_root.as_deref(),
            self.info.version == CgroupVersion::V2,
        );

        if ownership == CgroupOwnership::Foreign && policy == ForeignCpuWeightPolicy::Skip {
            debug!(
                "set_cpu_weight: Skipping foreign target {:?} (foreign_cgroup_cpu_weight_policy=skip)",
                target
            );
            return Err(CgroupError::Foreign);
        }

        if self.info.version == CgroupVersion::V2 {
            let weight_val = weight.clamp(1, 10000);
            let weight_file = target.join("cpu.weight");
            let (root_fd, root_path) = if ownership == CgroupOwnership::Foreign {
                let (fd, path) = self.require_mount_root()?;
                (fd, path.to_path_buf())
            } else {
                self.require_owned_root()?
            };
            let rel = relative_to_root(target, &root_path)?;
            let mut f =
                open_file_beneath(root_fd, rel, "cpu.weight", OFlags::WRONLY).map_err(|e| {
                    if matches!(e, CgroupError::NotFound) {
                        self.report_weightless(target, &weight_file);
                    }
                    debug!("set_cpu_weight: Failed to open {:?}: {}", weight_file, e);
                    e
                })?;
            if ownership == CgroupOwnership::Foreign {
                match policy {
                    ForeignCpuWeightPolicy::Warn => {
                        let message = format!(
                            "Writing cpu.weight to foreign cgroup {}: systemd owns this cgroup and \
                             may overwrite the value on reload or property updates. Set \
                             foreign_cgroup_cpu_weight_policy=skip for strict single-writer \
                             containment, or =allow to silence this warning.",
                            target.display()
                        );
                        Self::report_once(&self.reported_foreign_weight, target, || message);
                    }
                    ForeignCpuWeightPolicy::Allow => {
                        debug!(
                            "set_cpu_weight: Target {:?} is outside the delegated cgroup; attempting optional resource tuning (foreign_cgroup_cpu_weight_policy=allow)",
                            target
                        );
                    }
                    ForeignCpuWeightPolicy::Skip => unreachable!(),
                }
            }
            let mut buf = [0u8; 48];
            let line = control_line(&mut buf, format_args!("{}\n", weight_val));
            if let Err(e) = f.write_all(line) {
                let error = control_error(&weight_file, e);
                self.report_weight_write_failure(target, &weight_file, &error);
                debug!(
                    "set_cpu_weight: Failed to write {:?}: {}",
                    weight_file, error
                );
                return Err(error);
            }
        } else {
            let (root_fd, root_path) = self.require_owned_root()?;
            let rel = relative_to_root(target, &root_path)?;
            // Deliberately linear, matching systemd's `CPUWeight` → `cpu.shares`
            // mapping. crun uses a logarithmic mapping; switching to it would
            // change the meaning of every existing `.cgroups` rule on v1.
            let shares = (weight as f32 / 100.0 * 1024.0) as u32;
            let shares = shares.clamp(2, 262144);
            let shares_file = target.join("cpu.shares");
            let mut f =
                open_file_beneath(root_fd, rel, "cpu.shares", OFlags::WRONLY).map_err(|e| {
                    if matches!(e, CgroupError::NotFound) {
                        self.report_weightless(target, &shares_file);
                    }
                    debug!("set_cpu_weight: Failed to open {:?}: {}", shares_file, e);
                    e
                })?;
            let mut buf = [0u8; 48];
            let line = control_line(&mut buf, format_args!("{}\n", shares));
            if let Err(e) = f.write_all(line) {
                let error = control_error(&shares_file, e);
                self.report_weight_write_failure(target, &shares_file, &error);
                debug!(
                    "set_cpu_weight: Failed to write {:?}: {}",
                    shares_file, error
                );
                return Err(error);
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use {
        super::*,
        crate::mounts::{CgroupInfo, CgroupVersion},
        PathBuf,
    };

    /// A regular file concatenates successive writes, so the byte-exact
    /// integration test cannot tell one `write()` from two. This counting
    /// writer can: `cgroup.procs` treats a newline written on its own as EINVAL,
    /// so the whole line must go out in a single call.
    #[test]
    fn a_control_line_is_written_in_one_call() {
        struct CountingWriter {
            writes: usize,
            bytes: Vec<u8>,
        }
        impl Write for CountingWriter {
            fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
                self.writes += 1;
                self.bytes.extend_from_slice(buf);
                Ok(buf.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }

        let mut buf = [0u8; 48];
        let line = control_line(&mut buf, format_args!("{}\n", 1234)).to_vec();
        let mut writer = CountingWriter {
            writes: 0,
            bytes: Vec::new(),
        };
        write_control_line(&mut writer, &line).unwrap();
        assert_eq!(writer.writes, 1, "the whole line must be one write()");
        assert_eq!(writer.bytes, b"1234\n");
    }

    /// The bounded retry used by `move_pid` for a transient `EINVAL`/`EINTR`
    /// on `cgroup.procs`: two failures followed by success works, a persistent
    /// error is returned immediately, and `EACCES` is never retried. The retry
    /// helper is tested directly because a hermetic test cannot inject an
    /// errno into the kernel's cgroup.procs write on a real file descriptor.
    #[test]
    fn move_pid_control_writes_retry_transient_errnos_only() {
        assert_eq!(CONTROL_WRITE_ATTEMPTS, 3, "the retry must stay bounded");
        struct FlakyWriter {
            remaining_failures: usize,
            writes: usize,
        }
        impl Write for FlakyWriter {
            fn write(&mut self, _buf: &[u8]) -> io::Result<usize> {
                self.writes += 1;
                if self.remaining_failures > 0 {
                    self.remaining_failures -= 1;
                    return Err(io::Error::from_raw_os_error(libc::EINVAL));
                }
                Ok(_buf.len())
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }

        let mut flaky = FlakyWriter {
            remaining_failures: 2,
            writes: 0,
        };
        write_control_line_with_retry(&mut flaky, b"1\n", CONTROL_WRITE_ATTEMPTS).unwrap();
        assert_eq!(flaky.writes, 3, "two failures then success");

        let mut flaky = FlakyWriter {
            remaining_failures: 1,
            writes: 0,
        };
        assert!(write_control_line_with_retry(&mut flaky, b"1\n", CONTROL_WRITE_ATTEMPTS).is_ok());
        assert_eq!(flaky.writes, 2);

        let mut persistent = FlakyWriter {
            remaining_failures: CONTROL_WRITE_ATTEMPTS as usize,
            writes: 0,
        };
        assert!(
            write_control_line_with_retry(&mut persistent, b"1\n", CONTROL_WRITE_ATTEMPTS).is_err()
        );
        assert_eq!(
            persistent.writes, CONTROL_WRITE_ATTEMPTS as usize,
            "the retry is bounded"
        );

        struct DeniedWriter(FlakyWriter);
        impl Write for DeniedWriter {
            fn write(&mut self, _buf: &[u8]) -> io::Result<usize> {
                self.0.writes += 1;
                Err(io::Error::from_raw_os_error(libc::EACCES))
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }
        let mut denied = DeniedWriter(FlakyWriter {
            remaining_failures: 1,
            writes: 0,
        });
        assert!(
            write_control_line_with_retry(&mut denied, b"1\n", CONTROL_WRITE_ATTEMPTS).is_err()
        );
        assert_eq!(denied.0.writes, 1, "EACCES is not transient");
    }

    /// The v1 write order is period, quota, and nothing else in the normal
    /// case. When the period is refused with `EINVAL`, the intended quota is
    /// written before the period is retried — never `-1`, which would leave a
    /// limited parent rejecting the retry and the cgroup uncapped if it failed.
    #[test]
    fn v1_period_write_retries_after_setting_the_intended_quota() {
        let lines = std::cell::RefCell::new(Vec::<String>::new());
        let mut period_fails = 1usize;
        let result = v1_write_period_then_quota(
            b"1000000\n",
            b"500000\n",
            |line| {
                lines
                    .borrow_mut()
                    .push(format!("period: {}", String::from_utf8_lossy(line)));
                if period_fails > 0 {
                    period_fails -= 1;
                    Err(CgroupError::Io(io::Error::from_raw_os_error(libc::EINVAL)))
                } else {
                    Ok(())
                }
            },
            |line| {
                lines
                    .borrow_mut()
                    .push(format!("quota: {}", String::from_utf8_lossy(line)));
                Ok(())
            },
        );
        assert!(result.is_ok());
        assert_eq!(
            lines.borrow().as_slice(),
            ["period: 1000000\n", "quota: 500000\n", "period: 1000000\n",]
        );

        // A different errno is not retried, so the intended quota is not
        // written at all.
        let lines = std::cell::RefCell::new(Vec::<String>::new());
        let result = v1_write_period_then_quota(
            b"1000000\n",
            b"500000\n",
            |line| {
                lines
                    .borrow_mut()
                    .push(format!("period: {}", String::from_utf8_lossy(line)));
                Err(CgroupError::Io(io::Error::from_raw_os_error(libc::EACCES)))
            },
            |line| {
                lines
                    .borrow_mut()
                    .push(format!("quota: {}", String::from_utf8_lossy(line)));
                Ok(())
            },
        );
        assert!(result.is_err());
        assert_eq!(lines.borrow().as_slice(), ["period: 1000000\n"]);

        // A failure of the retry is propagated as a typed error.
        let result = v1_write_period_then_quota(
            b"1000000\n",
            b"500000\n",
            |_| Err(CgroupError::Io(io::Error::from_raw_os_error(libc::EINVAL))),
            |_| Ok(()),
        );
        assert!(is_errno(&result.unwrap_err(), libc::EINVAL));
    }

    /// Integration tests in `tests/cgroup_manager.rs` drive the manager through
    /// `new_with_root` against a temporary hierarchy, so this module only keeps
    /// the checks that need the private fields.
    ///
    /// The product `period * cores * quota` first exceeds `u32::MAX`, which is
    /// where the old `u32` arithmetic started writing nonsense. The v2 period is
    /// 100 ms, so it takes 430 cores at a full quota; the v1 period is ten times
    /// that, so 430 cores too. Below the threshold the two agree, which is why
    /// this went unnoticed on every ordinary machine.
    #[test]
    fn a_quota_beyond_the_32_bit_product_is_not_wrapped() {
        for period in [V2_PERIOD_US, V1_PERIOD_US] {
            for cores in [1u64, 8, 64, 128, 256, 430, 512, 1024, 4096, 65536] {
                for quota in [0u32, 1, 25, 50, 99, 100, 255] {
                    let expected = period * cores * u64::from(quota.min(100)) / 100;
                    assert_eq!(
                        bandwidth_us(cores, quota, period),
                        expected,
                        "period={period} cores={cores} quota={quota}"
                    );
                    assert!(
                        bandwidth_us(cores, quota, period) <= u64::from(u32::MAX) * 100,
                        "the value has to be representable in the u64 the kernel reads"
                    );
                }
            }
        }
    }

    /// The concrete case the overflow produced: a 512-core machine asking for a
    /// full quota, on cgroup v2. `u32` arithmetic gave 8_250_327 µs — 0.08 of a
    /// CPU — where 51_200_000 µs is 512 CPUs.
    #[test]
    fn the_512_core_full_quota_case() {
        assert_eq!(bandwidth_us(512, 100, V2_PERIOD_US), 51_200_000);
        assert_eq!(bandwidth_us(430, 100, V2_PERIOD_US), 43_000_000);
        assert_eq!(bandwidth_us(8, 100, V2_PERIOD_US), 800_000);
        assert_eq!(bandwidth_us(8, 50, V2_PERIOD_US), 400_000);
        assert_eq!(bandwidth_us(8, 100, V1_PERIOD_US), 8_000_000);
        // A quota above 100 is still clamped, as it always was.
        assert_eq!(bandwidth_us(8, 1000, V2_PERIOD_US), 800_000);
        assert_eq!(bandwidth_us(8, 0, V2_PERIOD_US), 0);
    }

    #[test]
    fn info_is_reported_back() {
        let manager = CgroupManager::new_with_root(
            CgroupInfo {
                mount_point: PathBuf::from("/sys/fs/cgroup"),
                version: CgroupVersion::V2,
            },
            None,
        );

        assert_eq!(manager.info().version, CgroupVersion::V2);
        assert_eq!(manager.info().mount_point, PathBuf::from("/sys/fs/cgroup"));
    }
}

#[cfg(test)]
mod weightless_reporting {
    use {
        super::*,
        std::sync::atomic::{AtomicUsize, Ordering},
    };

    /// Counts what the logger was actually handed, so "warns once" is measured
    /// rather than assumed. `tracing` has no capture harness here, so the set the
    /// helper maintains is inspected directly instead -- it is the thing that
    /// decides whether the second call logs.
    fn manager() -> CgroupManager {
        CgroupManager::new_with_root(
            CgroupInfo {
                mount_point: PathBuf::from("/sys/fs/cgroup"),
                version: CgroupVersion::V2,
            },
            Some(PathBuf::from("/sys/fs/cgroup/delegated")),
        )
    }

    #[test]
    fn a_cgroup_is_reported_once_and_a_second_one_still_is_reported() {
        let m = manager();
        let a = Path::new("/sys/fs/cgroup/delegated/a");
        let b = Path::new("/sys/fs/cgroup/delegated/b");
        let f = Path::new("/sys/fs/cgroup/delegated/a/cpu.weight");

        m.report_weightless(a, f);
        m.report_weightless(a, f);
        m.report_weightless(b, f);

        let seen = m
            .reported_weightless
            .lock()
            .expect("the set is not poisoned");
        assert_eq!(seen.len(), 2, "one entry per cgroup, not per call");
        assert!(seen.contains(a));
        assert!(seen.contains(b));
    }

    /// The manager is cloned to reach the process-global, so the memory has to be
    /// shared. If it were per-clone, a clone would re-report everything.
    #[test]
    fn a_clone_does_not_re_report_what_the_original_reported() {
        let m = manager();
        let a = Path::new("/sys/fs/cgroup/delegated/a");
        let f = Path::new("/sys/fs/cgroup/delegated/a/cpu.weight");
        m.report_weightless(a, f);

        let clone = m.clone();
        clone.report_weightless(a, f);
        let seen = clone.reported_weightless.lock().expect("not poisoned");
        assert_eq!(seen.len(), 1, "the set must be shared across clones");
    }

    /// The bound is the point: this set only ever grows, so without one its size
    /// is whatever the daemon happened to meet before it was killed. Reported
    /// paths are made up here, which no real run would produce — a real one has
    /// a handful of cgroups — because the assertion is about the bound holding
    /// and not about it being reached in practice.
    #[test]
    fn the_reported_set_does_not_grow_past_its_bound() {
        let m = manager();
        let f = Path::new("/sys/fs/cgroup/delegated/a/cpu.weight");
        for i in 0..(REPORTED_WEIGHTLESS_CAPACITY * 4) {
            m.report_weightless(Path::new(&format!("/sys/fs/cgroup/delegated/c{i}")), f);
        }
        let seen = m.reported_weightless.lock().expect("not poisoned");
        assert_eq!(
            seen.len(),
            REPORTED_WEIGHTLESS_CAPACITY,
            "four times the bound went in, so the set is bounded rather than growing"
        );
    }

    /// A cgroup still in the set is not reported a second time, which is the
    /// whole reason the set exists.
    #[test]
    fn a_bounded_set_still_deduplicates_what_it_keeps() {
        let m = manager();
        let a = Path::new("/sys/fs/cgroup/delegated/a");
        let f = Path::new("/sys/fs/cgroup/delegated/a/cpu.weight");
        m.report_weightless(a, f);
        m.report_weightless(a, f);
        m.report_weightless(a, f);
        let seen = m.reported_weightless.lock().expect("not poisoned");
        assert_eq!(seen.len(), 1, "three calls, one cgroup, one entry");
        assert!(seen.contains(a));
    }

    /// A real write failure must produce a warning carrying the cgroup path
    /// and the error including its errno; once per cgroup rather than once per
    /// process. Before the fix these failures were `debug!` and invisible at
    /// the default log level.
    #[test]
    fn a_weight_write_failure_warning_names_the_cgroup_and_errno() {
        let m = manager();
        let a = Path::new("/sys/fs/cgroup/delegated/a");
        let b = Path::new("/sys/fs/cgroup/delegated/b");
        let file = a.join("cpu.weight");
        let error = CgroupError::Io(io::Error::from_raw_os_error(libc::EACCES));

        let message = CgroupManager::weight_write_failure_message(a, &file, &error);
        assert!(
            message.contains(&a.display().to_string()),
            "the warning must name the cgroup: {message}"
        );
        assert!(
            message.contains(&file.display().to_string()),
            "the warning must name the control file: {message}"
        );
        assert!(
            message.contains("Permission denied"),
            "the warning must carry the errno: {message}"
        );

        m.report_weight_write_failure(a, &file, &error);
        m.report_weight_write_failure(a, &file, &error);
        m.report_weight_write_failure(b, &file, &error);
        let seen = m
            .reported_weight_write_failures
            .lock()
            .expect("the set is not poisoned");
        assert_eq!(seen.len(), 2, "one warning per cgroup, not per call");
        assert!(seen.contains(a));
        assert!(seen.contains(b));
        assert!(
            !m.reported_weightless
                .lock()
                .expect("not poisoned")
                .contains(a),
            "a write failure is a different condition from a missing controller file"
        );
    }

    /// A poisoned lock must not take the daemon down: the worst outcome of losing
    /// the set is a repeated warning, which is what it was before.
    #[test]
    fn a_poisoned_lock_is_survivable() {
        static CALLED: AtomicUsize = AtomicUsize::new(0);
        let m = manager();
        m.reported_weightless
            .lock()
            .expect("lock it once")
            .put(PathBuf::from("/poison"), ());
        let _ = std::panic::catch_unwind(|| {
            let _guard = m.reported_weightless.lock().unwrap();
            panic!("poison");
        });
        CALLED.fetch_add(1, Ordering::SeqCst);
        // Must not panic even though the lock is now poisoned.
        m.report_weightless(Path::new("/sys/fs/cgroup/delegated/x"), Path::new("x"));
        assert_eq!(CALLED.load(Ordering::SeqCst), 1);
    }
}
