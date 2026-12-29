use {
    std::fs::{OpenOptions, read_to_string},
    tracing::{debug, warn},
};

use std::path::{Path, PathBuf};

/// Represents the ownership classification of a target cgroup path.
///
/// In cgroups v2, the kernel enforces a "single-writer rule", meaning a single subtree
/// should only be managed by one writer (e.g., systemd). Multiple concurrent writers
/// modifying the same cgroup directory will cause conflicts, race conditions, and
/// undefined behavior in systemd's state tracking.
///
/// `ananicy-rs` strictly adheres to this rule by only performing active cgroup mutations
/// (like creating directories or modifying controllers) in its **Owned** delegated subtree
/// (usually `/sys/fs/cgroup/system.slice/ananicy.service`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CgroupOwnership {
    /// Legacy cgroup v1 handling. We don't track delegation closely here.
    Legacy,
    /// We own this v2 cgroup (it is at or below our delegated root).
    /// It is safe to perform mutations like creating directories and modifying controllers.
    Owned,
    /// Foreign v2 cgroup (managed by systemd or another entity).
    /// We cannot safely write to this directory. `ananicy-rs` will refuse to perform
    /// any structural modifications here.
    Foreign,
}

impl CgroupOwnership {
    /// Classifies a target path based on whether it is a descendant of the delegated root.
    pub fn classify(
        target_path: &Path,
        delegated_root: Option<&Path>,
        is_v2: bool,
    ) -> CgroupOwnership {
        if !is_v2 {
            return CgroupOwnership::Legacy;
        }

        if let Some(root) = delegated_root
            && target_path.starts_with(root)
        {
            return CgroupOwnership::Owned;
        }

        CgroupOwnership::Foreign
    }
}

/// Whether a target is inside the delegated cgroup on a v2 hierarchy.
///
/// The single-writer rule allows structural changes only there. Callers that
/// also remove cgroups must check the root itself separately: it is `Owned` by
/// this classification but is the delegation boundary and must never be
/// deleted.
pub fn is_owned(target: &Path, delegated_root: Option<&Path>, is_v2: bool) -> bool {
    CgroupOwnership::classify(target, delegated_root, is_v2) == CgroupOwnership::Owned
}

/// The `DelegateSubgroup` value used by the shipped unit
/// (`data/ananicy-rs.service.in`). It is the only layout in which a step up
/// from the discovered root can be proven to stay inside our own unit.
const DELEGATED_SUBGROUP: &str = "delegated";

/// Moves the delegated root up one level for the shipped
/// `DelegateSubgroup=delegated` layout, where the daemon sits one level below
/// the cgroup systemd actually delegated.
///
/// A cgroup that still holds processes cannot have a domain controller enabled
/// underneath it (`cgroup_vet_subtree_control_enable()` returns `-EBUSY` when
/// `cgroup_has_tasks()`), so a root we hold processes in is a root we cannot
/// use, while an empty parent is exactly what we need.
///
/// The step up is deliberately narrow. Only a root whose final component is
/// `delegated` can have a parent that is provably this unit's cgroup; for any
/// other root, an empty parent is just as likely to be a systemd slice holding
/// a sibling unit, and adopting it would classify those siblings as `Owned`.
/// The parent must also be readable, empty, and strictly inside the mount
/// point — never the hierarchy root itself. Finally, the name alone is not
/// evidence: it must be exactly the parent of this process's own cgroup, with
/// the `delegated` component stripped. That path comes from `/proc/self/cgroup`
/// and cannot be guessed by another process that happens to create a cgroup
/// named `delegated`. A root we cannot improve is returned unchanged, and the
/// caller reports the `-EBUSY` it gets.
///
/// `own_cgroup` is the v2 path from `/proc/self/cgroup`, passed in by the
/// discovery path so tests can supply a hermetic value.
#[cfg(test)]
fn usable_root(root: PathBuf, mount_point: &Path, own_cgroup: Option<&str>) -> PathBuf {
    usable_root_with(root, mount_point, own_cgroup, has_trusted_delegate_xattr)
}

fn usable_root_with(
    root: PathBuf,
    mount_point: &Path,
    own_cgroup: Option<&str>,
    has_trusted_delegate: impl Fn(&Path) -> bool,
) -> PathBuf {
    let is_delegated_subgroup =
        root.file_name().and_then(|name| name.to_str()) == Some(DELEGATED_SUBGROUP);
    let Some(parent) = root.parent() else {
        return root;
    };
    if !has_tasks(&root) {
        // Already empty: this is the unit's own cgroup and it is usable as it is.
        return root;
    }
    // The mount point is the hierarchy root, which systemd owns. Stepping into
    // it would widen ownership to every cgroup on the host.
    if parent == mount_point || !parent.starts_with(mount_point) {
        return root;
    }
    if !is_delegated_subgroup {
        let trusted = has_trusted_delegate(parent);
        if !trusted {
            if has_user_delegate_xattr(parent) {
                debug!(
                    "Cgroup v2: {} has user.delegate (hint only, not proof); refusing step-up.",
                    parent.display()
                );
            }
            return root;
        }
    }
    if !parent.join("cgroup.procs").exists() || has_tasks(parent) {
        return root;
    }
    if !own_cgroup.is_some_and(|own| {
        if is_delegated_subgroup {
            parent_is_own_unit(parent, mount_point, own)
        } else {
            parent_matches_own_cgroup(parent, mount_point, own)
        }
    }) {
        debug!(
            "Cgroup v2: Not stepping from {} into {}: the parent is empty but is not \
             the parent of this process's own cgroup.",
            root.display(),
            parent.display()
        );
        return root;
    }
    debug!(
        "Cgroup v2: Delegated root {} still holds processes, so a controller cannot \
         be enabled in it; using its parent {} instead.",
        root.display(),
        parent.display()
    );
    parent.to_path_buf()
}

fn parent_is_own_unit(parent: &Path, mount_point: &Path, own_cgroup: &str) -> bool {
    if own_cgroup.split('/').any(|part| part == "..") {
        return false;
    }
    let own = mount_point.join(own_cgroup.trim_start_matches('/'));
    own.file_name().and_then(|name| name.to_str()) == Some(DELEGATED_SUBGROUP)
        && own.parent() == Some(parent)
        && own.starts_with(mount_point)
}

fn parent_matches_own_cgroup(parent: &Path, mount_point: &Path, own_cgroup: &str) -> bool {
    if own_cgroup.split('/').any(|part| part == "..") {
        return false;
    }
    let own = mount_point.join(own_cgroup.trim_start_matches('/'));
    own.parent() == Some(parent) && own.starts_with(mount_point)
}

fn has_xattr(path: &Path, name: &[u8]) -> bool {
    use std::os::unix::ffi::OsStrExt;
    let Ok(c_path) = std::ffi::CString::new(path.as_os_str().as_bytes()) else {
        return false;
    };
    let Ok(c_name) = std::ffi::CString::new(name) else {
        return false;
    };
    // SAFETY: both pointers are valid NUL-terminated C strings; size=0 queries
    // existence/length without writing into any buffer.
    let len = unsafe { libc::getxattr(c_path.as_ptr(), c_name.as_ptr(), std::ptr::null_mut(), 0) };
    len >= 0
}

fn has_trusted_delegate_xattr(path: &Path) -> bool {
    has_xattr(path, b"trusted.delegate")
}

fn has_user_delegate_xattr(path: &Path) -> bool {
    has_xattr(path, b"user.delegate")
}

/// Shared `cgroup.procs` emptiness check used by both ownership discovery and
/// lifecycle reconciliation. Unreadable files fail closed (not empty).
pub(crate) fn cgroup_procs_is_empty(cgroup: &Path) -> bool {
    match read_to_string(cgroup.join("cgroup.procs")) {
        Ok(list) => list.trim().is_empty(),
        Err(_) => false,
    }
}

/// Whether a cgroup currently holds any process.
///
/// `cgroup.procs` lists one pid per line, so an empty file is a cgroup with no
/// processes in it. A file that cannot be read is reported as holding tasks, so an
/// unreadable cgroup is never mistaken for an empty one.
fn has_tasks(cgroup: &Path) -> bool {
    !cgroup_procs_is_empty(cgroup)
}

/// Checks whether a cgroup directory exposes the `cpu` controller.
fn base_has_cpu_controller(dir: &Path) -> bool {
    read_to_string(dir.join("cgroup.controllers"))
        .is_ok_and(|controllers| controllers.split_whitespace().any(|c| c == "cpu"))
}

/// A `/proc/self/cgroup` value is relative to the cgroup mount. Reject values
/// whose components walk out of it: systemd refuses `..`, and a path such as
/// `0::/../../etc` would otherwise be joined into a directory outside the
/// mount, where the root's `CAP_DAC_OVERRIDE` makes the write probe succeed
/// regardless of delegation.
fn path_within_mount(value: &str, mount_point: &Path) -> bool {
    if value.split('/').any(|component| component == "..") {
        return false;
    }
    mount_point
        .join(value.trim_start_matches('/'))
        .starts_with(mount_point)
}

/// Helper to determine the delegated root by inspecting our own process's cgroup.
/// For systemd services, this is typically something like `/sys/fs/cgroup/system.slice/ananicy.service`.
pub fn discover_delegated_root(mount_point: &Path) -> Option<PathBuf> {
    let content = read_to_string("/proc/self/cgroup").ok()?;
    discover_delegated_root_in(
        mount_point,
        &content,
        is_writable,
        base_has_cpu_controller,
        has_trusted_delegate_xattr,
    )
}

/// Hermetic core of [`discover_delegated_root`], parameterized for testing
/// multi-mount, `0::/`, missing-controller, and `trusted.delegate` cases.
pub fn discover_delegated_root_in(
    mount_point: &Path,
    proc_cgroup: &str,
    is_writable_fn: impl Fn(&Path) -> bool,
    has_cpu_controller: impl Fn(&Path) -> bool,
    has_trusted_delegate: impl Fn(&Path) -> bool,
) -> Option<PathBuf> {
    for line in proc_cgroup.lines() {
        if let Some(raw_path) = line.strip_prefix("0::") {
            let path = raw_path.trim_start_matches('/');

            // Reject transient systemd scopes (e.g. app-org.chromium.Chromium-1234.scope).
            if path.ends_with(".scope") {
                warn!(
                    "Cgroup v2: Detected manual execution inside a transient .scope ('{}'). \
                     Cgroup mutations are disabled to prevent hijacking. \
                     Please run ananicy-rs as a systemd service with `Delegate=yes`.",
                    path
                );
                return None;
            }

            if !path_within_mount(path, mount_point) {
                warn!(
                    "Cgroup v2: Rejecting /proc/self/cgroup entry '{}': it escapes the mount point '{}'.",
                    path,
                    mount_point.display()
                );
                continue;
            }

            let full_path = mount_point.join(path.trim_start_matches('/'));

            // `0::/` makes the mount point itself the "delegated root". On a
            // normal host that marks every cgroup on the machine as Owned and
            // allows `+cpu` at the hierarchy root.
            if full_path == mount_point {
                warn!(
                    "Cgroup v2: /proc/self/cgroup reports the hierarchy root; refusing to \
                     treat it as a delegated root. Cgroup mutations are disabled."
                );
                continue;
            }

            // Check write access and that the cpu controller is actually
            // delegated at this base (or its stepped-up unit parent).
            if is_writable_fn(&full_path.join("cgroup.procs")) {
                let candidate =
                    usable_root_with(full_path, mount_point, Some(path), &has_trusted_delegate);
                if has_cpu_controller(&candidate) {
                    return Some(candidate);
                }
                debug!(
                    "Cgroup v2: Delegated candidate {} lacks the cpu controller in cgroup.controllers",
                    candidate.display()
                );
            }
        }
    }
    None
}

fn is_writable(path: &Path) -> bool {
    OpenOptions::new().append(true).open(path).is_ok()
}

#[cfg(test)]
mod tests {
    use {super::*, std::path::Path};

    #[test]
    fn test_classify_v1() {
        assert_eq!(
            CgroupOwnership::classify(Path::new("/foo/bar"), None, false),
            CgroupOwnership::Legacy
        );
    }

    #[test]
    fn test_classify_v2_foreign() {
        assert_eq!(
            CgroupOwnership::classify(
                Path::new("/sys/fs/cgroup/user.slice"),
                Some(Path::new("/sys/fs/cgroup/system.slice/ananicy.service")),
                true
            ),
            CgroupOwnership::Foreign
        );

        assert_eq!(
            CgroupOwnership::classify(
                Path::new("/sys/fs/cgroup/system.slice"),
                Some(Path::new("/sys/fs/cgroup/system.slice/ananicy.service")),
                true
            ),
            CgroupOwnership::Foreign
        );
    }

    #[test]
    fn test_classify_v2_owned() {
        assert_eq!(
            CgroupOwnership::classify(
                Path::new("/sys/fs/cgroup/system.slice/ananicy.service/foo"),
                Some(Path::new("/sys/fs/cgroup/system.slice/ananicy.service")),
                true
            ),
            CgroupOwnership::Owned
        );

        assert_eq!(
            CgroupOwnership::classify(
                Path::new("/sys/fs/cgroup/system.slice/ananicy.service"),
                Some(Path::new("/sys/fs/cgroup/system.slice/ananicy.service")),
                true
            ),
            CgroupOwnership::Owned
        );
    }
}

#[cfg(test)]
mod usable_root_tests {
    use {
        super::{DELEGATED_SUBGROUP, usable_root},
        std::path::Path,
    };

    fn cgroup(dir: &Path, pids: &[u32]) -> std::path::PathBuf {
        std::fs::create_dir_all(dir).expect("a cgroup directory");
        std::fs::write(
            dir.join("cgroup.procs"),
            pids.iter()
                .map(u32::to_string)
                .collect::<Vec<_>>()
                .join("\n"),
        )
        .expect("cgroup.procs");
        dir.to_path_buf()
    }

    /// The case that made CPU bandwidth rules inert. The unit sets
    /// DelegateSubgroup=, so the daemon sits one level below the cgroup systemd
    /// actually delegated, and the sub-cgroup it sits in cannot have `cpu` enabled
    /// underneath it because it holds the daemon. The parent is empty, so it is
    /// the usable root.
    #[test]
    fn a_populated_root_with_an_empty_parent_steps_up_one_level() {
        let dir = tempfile::tempdir().expect("a temporary hierarchy");
        let unit = cgroup(&dir.path().join("ananicy-rs.service"), &[]);
        let sub = cgroup(&unit.join("delegated"), &[4242]);

        assert_eq!(
            usable_root(sub, dir.path(), Some("ananicy-rs.service/delegated")),
            unit,
            "the sub-cgroup holds the daemon, so the unit cgroup is the boundary"
        );
    }

    /// The step-up requires the candidate parent to be exactly the parent of
    /// this process's own cgroup, not merely an empty directory named like a
    /// unit. A different unit's `delegated` path must not qualify.
    #[test]
    fn the_parent_must_be_the_parent_of_our_own_cgroup() {
        let dir = tempfile::tempdir().expect("a temporary hierarchy");
        let unit = cgroup(&dir.path().join("ananicy-rs.service"), &[]);
        let sub = cgroup(&unit.join(DELEGATED_SUBGROUP), &[4242]);

        assert_eq!(
            usable_root(
                sub.clone(),
                dir.path(),
                Some("system.slice/other.service/delegated")
            ),
            sub,
            "another unit's delegated path must not prove this parent is ours"
        );
        assert_eq!(
            usable_root(sub, dir.path(), Some("ananicy-rs.service/delegated")),
            unit,
            "the exact parent of our own cgroup does qualify"
        );
    }

    /// The finding this guards against: the name `delegated` under an empty
    /// parent is only a guess. Without an xattr or the daemon's own cgroup
    /// underneath it, the parent may be a systemd slice with sibling units, so
    /// it must not be adopted.
    #[test]
    fn a_delegated_child_under_an_arbitrary_empty_parent_is_not_stepped_up() {
        let dir = tempfile::tempdir().expect("a temporary hierarchy");
        let arbitrary = cgroup(&dir.path().join("unrelated.slice"), &[]);
        let sub = cgroup(&arbitrary.join(DELEGATED_SUBGROUP), &[4242]);

        assert_eq!(
            usable_root(sub.clone(), dir.path(), None),
            sub,
            "an empty parent with no delegation evidence is not ours"
        );
        assert_eq!(
            usable_root(
                sub.clone(),
                dir.path(),
                Some("system.slice/other.service/delegated")
            ),
            sub,
            "the daemon being elsewhere rules out this parent as its delegation"
        );
        assert_eq!(
            usable_root(sub.clone(), dir.path(), Some("/../escape")),
            sub,
            "a procfs path with traversal must not prove anything"
        );
    }

    /// A plain Delegate=yes unit: the daemon is the only thing in the unit's own
    /// cgroup, and that cgroup is empty as far as *other* processes go -- but it
    /// holds us, so it cannot take a controller. Its parent is the slice, which is
    /// full of processes, so there is nowhere to step up to and the root stands.
    #[test]
    fn a_populated_root_whose_parent_is_also_populated_stays_put() {
        let dir = tempfile::tempdir().expect("a temporary hierarchy");
        let slice = cgroup(&dir.path().join("system.slice"), &[1, 2, 3]);
        let unit = cgroup(&slice.join("ananicy-rs.service"), &[4242]);

        assert_eq!(
            usable_root(unit, dir.path(), None),
            slice.join("ananicy-rs.service"),
            "system.slice is not empty, so stepping up would leave the delegation"
        );
    }

    /// The dangerous case: the unit cgroup is populated but its parent is an
    /// *empty* systemd slice. Emptiness alone proves nothing about ownership,
    /// so a unit cgroup that is not named `delegated` must never step up into
    /// its slice -- doing so would classify sibling units as `Owned`.
    #[test]
    fn a_populated_unit_with_an_empty_slice_parent_does_not_step_up() {
        let dir = tempfile::tempdir().expect("a temporary hierarchy");
        let slice = cgroup(&dir.path().join("system.slice"), &[]);
        let unit = cgroup(&slice.join("ananicy-rs.service"), &[4242]);

        assert_eq!(
            usable_root(unit.clone(), dir.path(), None),
            unit,
            "an empty systemd slice is not provably our delegated unit"
        );
    }

    /// A root with nothing in it is already what a controller needs, and is used
    /// unchanged -- stepping up would needlessly widen what we may write to.
    #[test]
    fn an_empty_root_is_left_alone() {
        let dir = tempfile::tempdir().expect("a temporary hierarchy");
        let unit = cgroup(&dir.path().join("ananicy-rs.service"), &[]);
        cgroup(&unit.join("..").join("system.slice"), &[1]);

        assert_eq!(usable_root(unit.clone(), dir.path(), None), unit);
    }

    /// A container's root is the mount point itself, which has no parent inside
    /// the mount to step up to.
    #[test]
    fn a_root_at_the_top_of_its_mount_cannot_step_up() {
        let dir = tempfile::tempdir().expect("a temporary hierarchy");
        let root = cgroup(dir.path(), &[1]);

        assert_eq!(usable_root(root.clone(), dir.path(), None), root);

        // Even a `delegated` child must not step into the hierarchy root: that
        // is systemd's, not this unit's, cgroup.
        let delegated = cgroup(&root.join(DELEGATED_SUBGROUP), &[4242]);
        assert_eq!(
            usable_root(delegated.clone(), dir.path(), Some("delegated")),
            delegated
        );
    }

    /// A cgroup whose cgroup.procs cannot be read is treated as populated. That
    /// matters for the *candidate parent*: the cost of treating an unreadable
    /// parent as empty is adopting a cgroup as ours that we know nothing about,
    /// which is the mistake the whole ownership check exists to prevent. The cost
    /// of the opposite is one refused write.
    #[test]
    fn an_unreadable_parent_is_never_treated_as_an_empty_one() {
        let dir = tempfile::tempdir().expect("a temporary hierarchy");
        let unit = dir.path().join("unit");
        std::fs::create_dir_all(&unit).expect("a cgroup directory");
        // A parent that exists but whose cgroup.procs we cannot read: the
        // directory is there, the file is not.
        let sub = unit.join("delegated");
        std::fs::create_dir_all(&sub).expect("a cgroup directory");
        std::fs::write(sub.join("cgroup.procs"), "4242\n").expect("cgroup.procs");

        assert_eq!(
            usable_root(sub.clone(), dir.path(), None),
            sub,
            "an unreadable parent must not qualify as an empty one to step up into"
        );
    }
}

#[cfg(test)]
mod procfs_path_tests {
    use {super::path_within_mount, std::path::Path};

    #[test]
    fn cgroup_paths_with_traversal_are_rejected() {
        let mount = Path::new("/sys/fs/cgroup");
        for bad in [
            "/../escape",
            "/system.slice/../escape",
            "/a/../../b",
            "/../../etc/passwd",
            "system.slice/..",
        ] {
            assert!(
                !path_within_mount(bad, mount),
                "{bad:?} must not resolve outside the cgroup mount"
            );
        }
    }

    #[test]
    fn ordinary_procfs_cgroup_paths_are_accepted() {
        let mount = Path::new("/sys/fs/cgroup");
        for good in [
            "/",
            "/system.slice/ananicy.service",
            "/system.slice/ananicy.service/delegated",
            "/user.slice/user-1000.slice/session-3.scope",
        ] {
            assert!(
                path_within_mount(good, mount),
                "{good:?} is a legitimate path under the mount"
            );
        }
    }

    #[test]
    fn discover_delegated_root_in_checks_root_cpu_and_trusted_delegate() {
        let dir = tempfile::tempdir().unwrap();
        let mount = dir.path();
        let unit = mount.join("system.slice/ananicy.service");
        let sub = unit.join("custom-sub");
        std::fs::create_dir_all(&sub).unwrap();
        std::fs::write(unit.join("cgroup.procs"), "").unwrap();
        std::fs::write(sub.join("cgroup.procs"), "4242\n").unwrap();

        // `0::/` is refused.
        assert_eq!(
            super::discover_delegated_root_in(mount, "0::/\n", |_| true, |_| true, |_| false),
            None
        );
        // Missing `cpu` in delegated base `cgroup.controllers` is refused.
        assert_eq!(
            super::discover_delegated_root_in(
                mount,
                "0::/system.slice/ananicy.service/custom-sub\n",
                |_| true,
                |_| false,
                |_| false
            ),
            None
        );
        // Non-`delegated` subgroup does NOT step up without trusted.delegate.
        assert_eq!(
            super::discover_delegated_root_in(
                mount,
                "0::/system.slice/ananicy.service/custom-sub\n",
                |_| true,
                |_| true,
                |_| false
            ),
            Some(sub.clone())
        );
        // With trusted.delegate xattr on the empty parent unit, step-up succeeds.
        assert_eq!(
            super::discover_delegated_root_in(
                mount,
                "0::/system.slice/ananicy.service/custom-sub\n",
                |_| true,
                |_| true,
                |p| p == unit
            ),
            Some(unit)
        );
    }
}
