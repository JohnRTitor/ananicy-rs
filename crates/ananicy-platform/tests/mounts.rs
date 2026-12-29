//! Mount-table parsing and cgroup detection.
//!
//! `parse_cgroups_from_str` is fed the content of `/proc/self/mounts`, so it has
//! to cope with whatever the host happens to mount. The hermetic tests below
//! drive it with synthetic mount tables; the one system test checks the answer
//! it gives for the machine the suite is running on.

use {
    ananicy_platform::mounts::{
        CGROUP_INIT_ATTEMPTS, CGROUP_INIT_INTERVAL, CGROUP_INIT_TIMEOUT, CgroupInfo, CgroupVersion,
        get_cgroup_info, init_cgroups, parse_cgroups_from_str,
    },
    std::{
        path::{Path, PathBuf},
        time::{Duration, Instant},
    },
};

fn empty_info() -> CgroupInfo {
    CgroupInfo {
        version: CgroupVersion::None,
        mount_point: PathBuf::new(),
    }
}

/// A cgroup v1 hierarchy: the `cgroup` filesystem is mounted somewhere and the
/// per-controller directories (`cpu`, `cpuacct`, ...) are its siblings.
fn v1_hierarchy() -> tempfile::TempDir {
    let directory = tempfile::tempdir().unwrap();
    for controller in ["cpu", "cpuacct", "memory", "blkio"] {
        std::fs::create_dir(directory.path().join(controller)).unwrap();
    }
    std::fs::create_dir(directory.path().join("pids")).unwrap();
    directory
}

fn mount_line(device: &str, mount_point: &Path, fs_type: &str) -> String {
    format!(
        "{device} {} {fs_type} rw,nosuid,nodev,noexec,relatime 0 0\n",
        mount_point.display()
    )
}

fn read_only_mount_line(mount_point: &Path) -> String {
    format!(
        "cgroup2 {} cgroup2 ro,nosuid,nodev,noexec,relatime 0 0\n",
        mount_point.display()
    )
}

#[test]
fn an_empty_mount_table_yields_no_cgroup() {
    let mut info = empty_info();
    parse_cgroups_from_str("", &mut info);
    assert_eq!(info.version, CgroupVersion::None);
    assert!(info.mount_point.as_os_str().is_empty());
}

#[test]
fn a_mount_table_without_cgroups_yields_no_cgroup() {
    let mut info = empty_info();
    parse_cgroups_from_str(
        "proc /proc proc rw,nosuid,nodev,noexec,relatime 0 0\n\
         sysfs /sys sysfs rw,nosuid,nodev,noexec,relatime 0 0\n\
         tmpfs /tmp tmpfs rw,nosuid,nodev,relatime 0 0\n",
        &mut info,
    );
    assert_eq!(info.version, CgroupVersion::None);
}

#[test]
fn malformed_lines_are_skipped() {
    let mut info = empty_info();
    parse_cgroups_from_str(
        "\n\
         # a comment line\n\
         proc\n\
         /only/two/fields\n\
         /three/fields rw 0\n\
         \n",
        &mut info,
    );
    assert_eq!(info.version, CgroupVersion::None);
    assert!(
        info.mount_point.as_os_str().is_empty(),
        "a rejected line must not contribute a mount point"
    );
}

#[test]
fn a_cgroup_v1_hierarchy_is_detected() {
    let hierarchy = v1_hierarchy();
    let mount_point = hierarchy.path().join("cgroup");
    let mut info = empty_info();

    parse_cgroups_from_str(
        &format!(
            "proc /proc proc rw,relatime 0 0\n{}",
            mount_line("none", &mount_point, "cgroup")
        ),
        &mut info,
    );

    assert_eq!(info.version, CgroupVersion::V1);
    assert_eq!(
        info.mount_point,
        hierarchy.path(),
        "v1 reports the parent of the controller directories, not the mount point"
    );
}

#[test]
fn a_cgroup_v1_mount_without_controller_directories_is_ignored() {
    // A `cgroup` line is only accepted when the per-controller directories next
    // to it are present; otherwise the mount point is a leftover from a system
    // that no longer uses v1.
    let directory = tempfile::tempdir().unwrap();
    let mount_point = directory.path().join("cgroup");
    std::fs::create_dir(&mount_point).unwrap();

    let mut info = empty_info();
    parse_cgroups_from_str(&mount_line("none", &mount_point, "cgroup"), &mut info);

    assert_eq!(info.version, CgroupVersion::None);
}

/// A read-only cgroup2 mount passes the controller probe but cannot be
/// written to. Detection must skip it and prefer a later writable candidate.
#[test]
fn a_read_only_cgroup2_mount_is_skipped_in_favour_of_a_writable_one() {
    let ro = tempfile::tempdir().unwrap();
    std::fs::write(ro.path().join("cgroup.controllers"), "cpu\n").unwrap();
    std::fs::write(ro.path().join("cgroup.procs"), "").unwrap();
    let rw = tempfile::tempdir().unwrap();
    std::fs::write(rw.path().join("cgroup.controllers"), "cpu\n").unwrap();
    std::fs::write(rw.path().join("cgroup.procs"), "").unwrap();

    let table = format!(
        "{}{}",
        read_only_mount_line(ro.path()),
        mount_line("cgroup2", rw.path(), "cgroup2")
    );
    let mut info = empty_info();
    parse_cgroups_from_str(&table, &mut info);
    assert_eq!(info.version, CgroupVersion::V2);
    assert_eq!(info.mount_point, rw.path(), "the writable mount must win");
}

#[test]
fn a_non_cgroup2_filesystem_magic_is_skipped() {
    let fake = tempfile::tempdir().unwrap();
    std::fs::write(fake.path().join("cgroup.controllers"), "cpu\n").unwrap();
    std::fs::write(fake.path().join("cgroup.procs"), "").unwrap();
    let real = tempfile::tempdir().unwrap();
    std::fs::write(real.path().join("cgroup.controllers"), "cpu\n").unwrap();
    std::fs::write(real.path().join("cgroup.procs"), "").unwrap();

    let table = format!(
        "{}{}",
        mount_line("cgroup2", fake.path(), "cgroup2"),
        mount_line("cgroup2", real.path(), "cgroup2")
    );
    let mut info = empty_info();
    ananicy_platform::mounts::parse_cgroups_from_str_with(&table, &mut info, |p| p == real.path());
    assert_eq!(info.version, CgroupVersion::V2);
    assert_eq!(info.mount_point, real.path());
}

/// A `cgroup2` mount point is recognised from its own `cgroup.controllers` and
/// `cgroup.procs`, with nothing else present and nothing written.
///
/// The signature is deliberately the *root* of a unified hierarchy, which is
/// exactly what a real cgroup2 mount point looks like: `cgroup.controllers`
/// naming the controllers available to its children, and `cgroup.procs`. The
/// root has no `cpu.max` of its own — a cgroup only gets controller files once
/// its parent has the controller enabled — so the detection cannot depend on
/// one.
///
/// It could not depend on creating a directory either. The probe this replaces
/// did `mkdir`/`rmdir` a throwaway cgroup inside the mount point, which needs
/// write access to the cgroup root. A read-only cgroupfs mount — the default in
/// most container runtimes' cgroup namespace, and any `ro` sysfs — gives it to
/// nobody, so the probe failed and a fully functional hierarchy was reported as
/// unavailable.
#[test]
fn a_cgroup2_root_is_recognised_without_being_written_to() {
    let hierarchy = tempfile::tempdir().unwrap();
    std::fs::write(
        hierarchy.path().join("cgroup.controllers"),
        "cpuset cpu io memory pids\n",
    )
    .unwrap();
    std::fs::write(hierarchy.path().join("cgroup.procs"), "").unwrap();
    // The real root of a unified hierarchy has no `cpu.max`; prove the detection
    // does not go looking for one either.
    assert!(!hierarchy.path().join("cpu.max").exists());

    let mut info = empty_info();
    parse_cgroups_from_str(
        &mount_line("cgroup2", hierarchy.path(), "cgroup2"),
        &mut info,
    );

    assert_eq!(
        info.version,
        CgroupVersion::V2,
        "a cgroup2 root offering the cpu controller is a usable hierarchy"
    );
    assert_eq!(info.mount_point, hierarchy.path());
    assert!(
        !hierarchy.path().join("ananicy_test_cgroup2").exists(),
        "detection must not leave a probe cgroup behind"
    );
    assert_eq!(
        std::fs::read_dir(hierarchy.path()).unwrap().count(),
        2,
        "detection must not add anything to the hierarchy: {:?}",
        std::fs::read_dir(hierarchy.path())
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect::<Vec<_>>()
    );
}

/// Detection is a read-only operation: it must never create a probe cgroup,
/// even transiently. Comparing the full directory listing before and after
/// catches the old `mkdir`/`rmdir ananicy_test_cgroup2` fallback as well as any
/// other mutation of the foreign hierarchy.
#[test]
fn a_cpu_cgroup2_mount_is_detected_without_creating_any_directory() {
    let hierarchy = tempfile::tempdir().unwrap();
    std::fs::write(
        hierarchy.path().join("cgroup.controllers"),
        "cpuset cpu io memory pids\n",
    )
    .unwrap();
    std::fs::write(hierarchy.path().join("cgroup.procs"), "").unwrap();
    let before: Vec<_> = std::fs::read_dir(hierarchy.path())
        .unwrap()
        .map(|entry| entry.unwrap().file_name())
        .collect();

    let mut info = empty_info();
    parse_cgroups_from_str(
        &mount_line("cgroup2", hierarchy.path(), "cgroup2"),
        &mut info,
    );

    assert_eq!(info.version, CgroupVersion::V2);
    assert_eq!(info.mount_point, hierarchy.path());
    assert!(
        !hierarchy.path().join("ananicy_test_cgroup2").exists(),
        "the removed probe must not be reintroduced"
    );
    let after: Vec<_> = std::fs::read_dir(hierarchy.path())
        .unwrap()
        .map(|entry| entry.unwrap().file_name())
        .collect();
    assert_eq!(
        before, after,
        "detection must leave the hierarchy untouched"
    );
}

/// The same root without a `cpu` controller is not a hierarchy this daemon can
/// apply `CPUQuota` to, and saying so is better than detecting it and failing
/// every cgroup rule later.
#[test]
fn a_cgroup2_root_without_the_cpu_controller_is_not_accepted() {
    let hierarchy = tempfile::tempdir().unwrap();
    std::fs::write(
        hierarchy.path().join("cgroup.controllers"),
        "cpuset memory pids\n",
    )
    .unwrap();
    std::fs::write(hierarchy.path().join("cgroup.procs"), "").unwrap();

    let mut info = empty_info();
    parse_cgroups_from_str(
        &mount_line("cgroup2", hierarchy.path(), "cgroup2"),
        &mut info,
    );

    assert_eq!(info.version, CgroupVersion::None);
}

/// A cgroup2 mount point that is not there at all is skipped, and the parser
/// keeps looking rather than reporting a broken hierarchy.
#[test]
fn a_cgroup2_mount_is_not_accepted_for_a_missing_hierarchy() {
    let directory = tempfile::tempdir().unwrap();
    let mount_point = directory.path().join("not-mounted-here");
    let mut info = empty_info();

    parse_cgroups_from_str(&mount_line("cgroup2", &mount_point, "cgroup2"), &mut info);

    assert_eq!(info.version, CgroupVersion::None);
    assert!(info.mount_point.as_os_str().is_empty());
}

#[test]
fn the_first_usable_cgroup2_mount_wins() {
    // Only a mount point the kernel backs with a cpu controller and `cpu.max` is
    // accepted, which is why the cgroup2 probe is not satisfied by a plain
    // temporary directory. Whichever entry is found first, the result must be
    // self-consistent.
    let mut info = empty_info();
    parse_cgroups_from_str(
        "proc /proc proc rw,relatime 0 0\n\
         cgroup2 /sys/fs/cgroup cgroup2 rw,relatime 0 0\n\
         cgroup2 /sys/fs/cgroup/other cgroup2 rw,relatime 0 0\n",
        &mut info,
    );

    if info.version == CgroupVersion::V2 {
        assert_eq!(info.mount_point, Path::new("/sys/fs/cgroup"));
    } else {
        assert_eq!(info.version, CgroupVersion::None);
    }
}

#[test]
fn a_v2_result_is_never_overwritten_by_a_later_v1_entry() {
    // v2 takes precedence: once the unified hierarchy has been found the parser
    // stops instead of falling back to a v1 controller directory.
    let mut info = empty_info();
    parse_cgroups_from_str(
        "cgroup2 /sys/fs/cgroup cgroup2 rw,relatime 0 0\n\
         none /sys/fs/cgroup/unified cgroup rw,relatime 0 0\n",
        &mut info,
    );

    if info.version == CgroupVersion::V2 {
        assert_eq!(info.mount_point, Path::new("/sys/fs/cgroup"));
    } else {
        assert_eq!(info.version, CgroupVersion::None);
    }
}

/// System test: the answer for the host running the suite.
#[test]
fn the_detected_cgroup_hierarchy_of_this_host_is_consistent() {
    let info = get_cgroup_info();

    match info.version {
        CgroupVersion::None => {
            assert!(
                info.mount_point.as_os_str().is_empty(),
                "no hierarchy means no mount point"
            );
        }
        CgroupVersion::V1 | CgroupVersion::V2 => {
            assert!(
                info.mount_point.is_absolute(),
                "a detected mount point must be absolute, got {:?}",
                info.mount_point
            );
            assert!(
                info.mount_point.exists(),
                "a detected mount point must exist, got {:?}",
                info.mount_point
            );
        }
    }
}

/// The startup retry for a late cgroup mount is bounded, so a host that has no
/// cgroup support at all cannot hold the daemon hostage.
#[test]
fn the_cgroup_retry_is_bounded() {
    assert_eq!(
        CGROUP_INIT_TIMEOUT,
        CGROUP_INIT_INTERVAL * CGROUP_INIT_ATTEMPTS as u32,
        "the reported timeout must be the one the loop actually spends"
    );
    assert!(
        CGROUP_INIT_TIMEOUT <= Duration::from_secs(30),
        "a startup wait of {:?} is too long to be reasonable",
        CGROUP_INIT_TIMEOUT
    );
}

#[test]
fn the_cgroup_retry_costs_nothing_when_a_hierarchy_exists() {
    if get_cgroup_info().version == CgroupVersion::None {
        return; // no cgroup hierarchy on this host: the daemon waits by design
    }
    let start = Instant::now();
    assert!(
        init_cgroups(),
        "an existing hierarchy is found on the first try"
    );
    assert!(
        start.elapsed() < CGROUP_INIT_INTERVAL,
        "finding a hierarchy that is already there must not sleep, took {:?}",
        start.elapsed()
    );
}
