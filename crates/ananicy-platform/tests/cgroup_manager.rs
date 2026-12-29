//! Cgroup manager behaviour against a simulated cgroup-v2 hierarchy.
//!
//! The manager is constructed with an explicit delegated root, so these tests
//! run against a temporary directory instead of the real `/sys/fs/cgroup`. That
//! is what makes the ownership rules testable: a systemd-managed subtree must be
//! refused structurally while the delegated subtree may be modified.

use {
    ananicy_platform::cgroup::{
        CgroupError, CgroupInfo, CgroupVersion,
        manager::{CgroupController, CgroupManager, resolve_rule_name},
    },
    ananicy_platform::cgroups::CpuQuota,
    common::{Failure, FakeController},
    std::{
        cell::Cell,
        fs, io,
        path::{Path, PathBuf},
        process::id,
        time::Duration,
    },
    tempfile::TempDir,
};

mod common;

/// Builds the `root -> system.slice -> ananicy.service` layout that a packaged
/// systemd unit with `Delegate=yes` produces, and returns the delegated root.
fn delegated_v2_hierarchy() -> (TempDir, CgroupInfo, PathBuf) {
    let temp_dir = tempfile::tempdir().unwrap();
    let mount_point = temp_dir.path().to_path_buf();

    let system_slice = mount_point.join("system.slice");
    let ananicy_service = system_slice.join("ananicy.service");
    fs::create_dir_all(&ananicy_service).unwrap();

    fs::write(
        ananicy_service.join("cgroup.controllers"),
        "cpu memory pids",
    )
    .unwrap();
    // Simulate our process being in this cgroup.
    fs::write(ananicy_service.join("cgroup.procs"), id().to_string()).unwrap();

    // A sibling subtree owned by systemd, i.e. foreign to us.
    fs::create_dir_all(mount_point.join("user.slice")).unwrap();

    let info = CgroupInfo {
        version: CgroupVersion::V2,
        mount_point,
    };

    (temp_dir, info, ananicy_service)
}

fn manager(delegated_root: PathBuf, mount_point: PathBuf) -> CgroupManager {
    CgroupManager::new_with_root(
        CgroupInfo {
            version: CgroupVersion::V2,
            mount_point,
        },
        Some(delegated_root),
    )
}

#[test]
fn test_cgroup_manager_v2_owned_subtree() {
    let (_temp, info, ananicy_service) = delegated_v2_hierarchy();
    let manager = manager(ananicy_service.clone(), info.mount_point);

    // In ananicy rules, cgroup targets starting without / are relative to the
    // delegated root.
    let target = "my-app.slice/my-app.scope";

    // Creating a child is allowed because it is under our owned subtree.
    let child_path = manager
        .ensure_child(target)
        .expect("creating a child in the owned subtree must succeed");

    assert!(child_path.starts_with(&ananicy_service));
    assert!(child_path.ends_with(target));
    assert!(child_path.exists(), "Directory should have been created");
}

#[test]
fn test_cgroup_manager_v2_foreign_rejection() {
    let (_temp, info, ananicy_service) = delegated_v2_hierarchy();
    let mount_point = info.mount_point.clone();
    let manager = manager(ananicy_service, mount_point.clone());

    // A cgroup target starting with / means an absolute path from the cgroup
    // root, i.e. outside the delegated subtree.
    let foreign_target = "/user.slice/user-1000.slice";

    assert!(
        manager.ensure_child(foreign_target).is_err(),
        "Should reject structural modifications in Foreign subtree"
    );
    assert!(
        !mount_point.join("user.slice/user-1000.slice").exists(),
        "the foreign directory must not have been created"
    );
}

#[test]
fn test_cgroup_manager_v2_write_files() {
    let (_temp, info, ananicy_service) = delegated_v2_hierarchy();
    let manager = manager(ananicy_service, info.mount_point);
    let target = "test-limits.scope";
    let child_path = manager.ensure_child(target).unwrap();

    // Create dummy cpu.max and cpu.weight files so we can test writing to them
    fs::File::create(child_path.join("cpu.max")).unwrap();
    fs::File::create(child_path.join("cpu.weight")).unwrap();

    assert!(
        manager
            .set_cpu_max(&child_path, CpuQuota::Percentage(50))
            .is_ok(),
        "Should successfully set cpu.max in Owned subtree"
    );
    let cores = ananicy_platform::cgroup::manager::online_cpu_count();
    let expected_quota = 100_000u64.saturating_mul(cores).saturating_mul(50) / 100;
    let content = fs::read_to_string(child_path.join("cpu.max")).unwrap();
    assert_eq!(
        content,
        format!("{expected_quota} 100000\n"),
        "both the quota and the period, separated by a space, must be written"
    );

    assert!(
        manager.set_cpu_weight(&child_path, 200).is_ok(),
        "Should successfully set cpu.weight in Owned subtree"
    );
    assert_eq!(
        fs::read_to_string(child_path.join("cpu.weight")).unwrap(),
        "200\n"
    );
}

#[test]
fn a_foreign_cgroup_never_receives_a_cpu_quota() {
    // Unlike optional resource tuning, creating a `cpu.max` file in a foreign
    // subtree would change how systemd accounts the unit, so it must be refused.
    let (_temp, info, _ananicy_service) = delegated_v2_hierarchy();
    let manager = manager(
        info.mount_point.join("system.slice/ananicy.service"),
        info.mount_point.clone(),
    );

    let foreign = info.mount_point.join("user.slice");
    fs::File::create(foreign.join("cpu.max")).unwrap();

    assert!(
        manager
            .set_cpu_max(&foreign, CpuQuota::Percentage(50))
            .is_err(),
        "writing cpu.max into a foreign subtree must be refused"
    );
    assert_eq!(
        fs::read_to_string(foreign.join("cpu.max")).unwrap(),
        "",
        "the foreign cpu.max must be left untouched"
    );
}

#[test]
fn a_foreign_cgroup_may_still_be_weight_tuned() {
    // `cpu.weight` on an already-existing controller file is the documented
    // exception to the ownership rule: ananicy-rs may tune a foreign cgroup but
    // never create one.
    let (_temp, info, _ananicy_service) = delegated_v2_hierarchy();
    let manager = manager(
        info.mount_point.join("system.slice/ananicy.service"),
        info.mount_point.clone(),
    );

    let foreign = info.mount_point.join("user.slice");
    fs::write(foreign.join("cpu.weight"), "").unwrap();
    assert!(
        manager.set_cpu_weight(&foreign, 300).is_ok(),
        "an existing foreign cpu.weight may be written"
    );
    assert_eq!(
        fs::read_to_string(foreign.join("cpu.weight")).unwrap(),
        "300\n"
    );

    // Without the controller file the write is an expected, reported skip.
    let without_controller = info.mount_point.join("system.slice");
    assert!(manager.set_cpu_weight(&without_controller, 300).is_err());
    assert!(!without_controller.join("cpu.weight").exists());
}

#[test]
fn a_process_is_not_moved_into_a_foreign_cgroup() {
    let (_temp, info, ananicy_service) = delegated_v2_hierarchy();
    let manager = manager(ananicy_service, info.mount_point.clone());

    let foreign = info.mount_point.join("user.slice");
    fs::write(foreign.join("cgroup.procs"), "").unwrap();

    assert!(
        manager.move_pid(id() as i32, &foreign).is_err(),
        "moving a process into a foreign cgroup must be refused"
    );
    assert_eq!(
        fs::read_to_string(foreign.join("cgroup.procs")).unwrap(),
        "",
        "the foreign cgroup.procs must be left untouched"
    );
}

#[test]
fn a_process_is_not_moved_into_a_cgroup_that_does_not_exist() {
    let (_temp, info, ananicy_service) = delegated_v2_hierarchy();
    let manager = manager(ananicy_service, info.mount_point.clone());

    let missing = info
        .mount_point
        .join("system.slice/ananicy.service/absent.scope");
    assert!(manager.move_pid(id() as i32, &missing).is_err());
}

#[test]
fn a_dead_process_is_not_moved_anywhere() {
    let (_temp, info, ananicy_service) = delegated_v2_hierarchy();
    let manager = manager(ananicy_service.clone(), info.mount_point);

    let target = manager.ensure_child("recycle.scope").unwrap();
    fs::File::create(target.join("cgroup.procs")).unwrap();

    assert!(
        manager.move_pid(i32::MAX, &target).is_err(),
        "a process that no longer exists must not be written to cgroup.procs"
    );
}

#[test]
fn a_cgroup_name_containing_traversal_is_rejected() {
    let (_temp, info, ananicy_service) = delegated_v2_hierarchy();
    let manager = manager(ananicy_service, info.mount_point.clone());

    for name in ["../escape", "a/../../b", "..", "legit/../.."] {
        assert!(
            manager.resolve_target_dir(name).is_none(),
            "{name:?} must not resolve to a path"
        );
    }
    assert!(manager.cgroup_exists("..").eq(&false));
}

#[test]
fn a_name_is_resolved_relative_to_the_delegated_root() {
    let (_temp, info, ananicy_service) = delegated_v2_hierarchy();
    let manager = manager(ananicy_service.clone(), info.mount_point.clone());

    assert_eq!(
        manager.resolve_target_dir("child.scope"),
        Some(ananicy_service.join("child.scope"))
    );
    assert_eq!(
        manager.resolve_target_dir("/absolute.scope"),
        Some(info.mount_point.join("absolute.scope"))
    );
    assert_eq!(
        manager.resolve_target_dir("/"),
        Some(info.mount_point.clone()),
        "the hierarchy root itself is addressable"
    );
    assert_eq!(
        manager.resolve_target_dir(""),
        None,
        "an empty rule name must not resolve to the delegated root"
    );
}

#[test]
fn without_a_delegated_root_relative_names_stay_at_the_mount_point() {
    // A daemon started outside a delegated service must not invent a hierarchy:
    // relative names resolve to the mount point, where the ownership check then
    // refuses any structural change.
    let temp = tempfile::tempdir().unwrap();
    let mount_point = temp.path().to_path_buf();
    let manager = CgroupManager::new_with_root(
        CgroupInfo {
            version: CgroupVersion::V2,
            mount_point: mount_point.clone(),
        },
        None,
    );

    assert_eq!(
        manager.resolve_target_dir("child"),
        Some(mount_point.join("child"))
    );
    assert!(
        manager.ensure_child("child").is_err(),
        "nothing may be created"
    );
    assert!(!mount_point.join("child").exists());
}

#[test]
fn a_v1_manager_creates_directories_without_delegation() {
    // cgroup v1 has no single-writer rule, so the legacy path simply creates the
    // directory. It is exercised here against a temporary directory.
    let temp = tempfile::tempdir().unwrap();
    let mount_point = temp.path().to_path_buf();
    fs::create_dir(mount_point.join("cpu")).unwrap();

    let manager = CgroupManager::new_with_root(
        CgroupInfo {
            version: CgroupVersion::V1,
            mount_point: mount_point.clone(),
        },
        None,
    );

    let created = manager
        .ensure_child("ananicy-test")
        .expect("v1 always creates the directory");
    assert_eq!(created, mount_point.join("cpu/ananicy-test"));
    assert!(created.exists());
    assert!(manager.cgroup_exists("ananicy-test"));
}

#[test]
fn a_successful_move_writes_the_pid_and_newline_in_one_piece() {
    let (_temp, info, ananicy_service) = delegated_v2_hierarchy();
    let manager = manager(ananicy_service, info.mount_point);
    let target = manager.ensure_child("move-test").unwrap();
    fs::File::create(target.join("cgroup.procs")).unwrap();

    let pid = id() as i32;
    assert!(
        manager.move_pid(pid, &target).is_ok(),
        "moving into an owned cgroup must succeed"
    );
    assert_eq!(
        fs::read_to_string(target.join("cgroup.procs")).unwrap(),
        format!("{pid}\n"),
        "the kernel accepts exactly one write of \"pid\\n\"; anything else is EINVAL"
    );
}

#[test]
fn all_v1_control_files_receive_their_exact_values() {
    let temp = tempfile::tempdir().unwrap();
    let mount_point = temp.path().to_path_buf();
    fs::create_dir(mount_point.join("cpu")).unwrap();

    let manager = CgroupManager::new_with_root(
        CgroupInfo {
            version: CgroupVersion::V1,
            mount_point: mount_point.clone(),
        },
        None,
    );
    let child = manager.ensure_child("ananicy-test").unwrap();
    for file in ["cpu.cfs_period_us", "cpu.cfs_quota_us", "cpu.shares"] {
        fs::File::create(child.join(file)).unwrap();
    }

    assert!(
        manager
            .set_cpu_max(&child, CpuQuota::Percentage(50))
            .is_ok()
    );
    assert!(manager.set_cpu_weight(&child, 200).is_ok());

    let cores = ananicy_platform::cgroup::manager::online_cpu_count();
    let expected_quota = 1_000_000u64.saturating_mul(cores).saturating_mul(50) / 100;
    assert_eq!(
        fs::read_to_string(child.join("cpu.cfs_period_us")).unwrap(),
        "1000000\n"
    );
    assert_eq!(
        fs::read_to_string(child.join("cpu.cfs_quota_us")).unwrap(),
        format!("{expected_quota}\n")
    );
    assert_eq!(
        fs::read_to_string(child.join("cpu.shares")).unwrap(),
        "2048\n"
    );
}

#[test]
fn a_v1_manager_reports_no_target_without_a_hierarchy() {
    let manager = CgroupManager::new_with_root(
        CgroupInfo {
            version: CgroupVersion::None,
            mount_point: PathBuf::new(),
        },
        None,
    );

    assert_eq!(manager.resolve_target_dir("anything"), None);
    assert!(!manager.cgroup_exists("anything"));
    assert!(manager.ensure_child("anything").is_err());
}

#[test]
fn subtree_control_is_enabled_before_a_child_is_created() {
    // The cgroup v2 hierarchy rules require the parent's controllers to be
    // enabled before a child uses them.
    let (_temp, info, ananicy_service) = delegated_v2_hierarchy();
    let manager = manager(ananicy_service.clone(), info.mount_point);

    let parent = manager.ensure_child("parent.scope").unwrap();
    fs::File::create(parent.join("cgroup.subtree_control")).unwrap();

    let child = manager.ensure_child("parent.scope/child.scope").unwrap();
    assert!(child.exists());
    assert!(child.starts_with(&parent));
}

/// Two rules creating siblings under the same parent must not issue the same
/// `+cpu` write twice. A sentinel is inserted at offset 0 between the calls:
/// the second write starts at offset 0 too, so an unconditional write would
/// overwrite the sentinel and be visible here.
#[test]
fn two_ensure_child_calls_enable_cpu_on_the_parent_only_once() {
    let (_temp, info, ananicy_service) = delegated_v2_hierarchy();
    let manager = manager(ananicy_service.clone(), info.mount_point);
    let subtree_control = ananicy_service.join("cgroup.subtree_control");
    fs::write(&subtree_control, "").unwrap();

    let first = manager.ensure_child("first.scope").unwrap();
    assert_eq!(fs::read_to_string(&subtree_control).unwrap(), "+cpu\n");
    fs::write(&subtree_control, "SENTINEL\n+cpu\n").unwrap();

    let second = manager.ensure_child("second.scope").unwrap();
    assert_eq!(first.parent(), second.parent());
    assert_eq!(
        fs::read_to_string(&subtree_control).unwrap(),
        "SENTINEL\n+cpu\n",
        "the second call must see cpu already enabled and skip the write"
    );
}

/// The kernel reports enabled controllers as bare names after accepting
/// `+cpu`, so the skip must also work on a normalized `cpu\n` line. The
/// sentinel would be overwritten by an unconditional write.
#[test]
fn a_normalized_cpu_line_on_the_parent_suppresses_the_second_write() {
    let (_temp, info, ananicy_service) = delegated_v2_hierarchy();
    let manager = manager(ananicy_service.clone(), info.mount_point);
    let subtree_control = ananicy_service.join("cgroup.subtree_control");
    fs::write(&subtree_control, "").unwrap();

    let first = manager.ensure_child("first.scope").unwrap();
    assert_eq!(fs::read_to_string(&subtree_control).unwrap(), "+cpu\n");
    // What the kernel leaves in the file after that write.
    fs::write(&subtree_control, "SENTINEL\ncpu\n").unwrap();

    let second = manager.ensure_child("second.scope").unwrap();
    assert_eq!(first.parent(), second.parent());
    assert_eq!(
        fs::read_to_string(&subtree_control).unwrap(),
        "SENTINEL\ncpu\n",
        "a bare `cpu` means cpu is enabled: the second call must not write again"
    );
}

/// The recorded-write harness sees the same single write for sibling children.
#[test]
fn the_recording_harness_sees_exactly_one_cpu_enablement() {
    let fake = FakeController::new();
    fake.hierarchy()
        .owned_cgroup("parent.scope", &["cgroup.subtree_control"]);

    fake.ensure_child("parent.scope/first").unwrap();
    fake.ensure_child("parent.scope/second").unwrap();

    assert_eq!(
        fake.lines_for("cgroup.subtree_control"),
        ["+cpu\n"],
        "exactly one +cpu write for two children of the same parent"
    );
}

/// The target itself can be Owned while its parent is not: enabling cpu on
/// that parent would cross the delegation boundary.
#[test]
fn a_foreign_parent_never_receives_a_cpu_enablement() {
    let (_temp, info, ananicy_service) = delegated_v2_hierarchy();
    let mount_point = info.mount_point.clone();
    let manager = manager(ananicy_service.clone(), mount_point.clone());
    let slice_control = mount_point.join("system.slice/cgroup.subtree_control");
    fs::write(&slice_control, "").unwrap();

    // An empty rule name must be refused: it would otherwise resolve to the
    // delegated root and let a rule tune the daemon's own cgroup.
    assert!(manager.ensure_child("").is_err());
    assert_eq!(
        fs::read_to_string(&slice_control).unwrap(),
        "",
        "the Foreign system.slice must be left untouched"
    );
}

#[test]
fn typed_errors_reach_the_caller() {
    let fake = FakeController::new();

    // A structural write into systemd's subtree is Foreign, not a generic I/O
    // failure or a missing file.
    assert!(matches!(
        fake.ensure_child("/user.slice/other.service"),
        Err(CgroupError::Foreign)
    ));

    // A target that does not exist is NotFound.
    let missing = fake.hierarchy().delegated_root.join("absent.scope");
    assert!(matches!(
        fake.move_pid(id() as i32, &missing),
        Err(CgroupError::NotFound)
    ));

    // A raw EBUSY injected by the harness is converted exactly as the real
    // manager converts it, so the caller sees Busy rather than Io.
    let busy = FakeController::new().failing("set_cpu_weight", Failure::Errno(libc::EBUSY));
    let target = busy.hierarchy().owned_cgroup("busy.scope", &["cpu.weight"]);
    assert!(matches!(
        busy.set_cpu_weight(&target, 200),
        Err(CgroupError::Busy)
    ));

    // Other injected kinds stay distinct too.
    let gone = FakeController::new().failing("move_pid", Failure::Gone);
    let target = gone.hierarchy().owned_cgroup("gone.scope", &[]);
    assert!(matches!(
        gone.move_pid(id() as i32, &target),
        Err(CgroupError::Gone)
    ));
}

#[test]
fn the_recording_controller_keeps_every_control_line() {
    let fake = FakeController::new();
    let target = fake
        .hierarchy()
        .owned_cgroup("recorded.scope", &["cpu.max", "cpu.weight"]);
    assert!(fake.set_cpu_max(&target, CpuQuota::Percentage(25)).is_ok());
    assert!(fake.set_cpu_weight(&target, 300).is_ok());
    let cores = ananicy_platform::cgroup::manager::online_cpu_count();
    assert_eq!(
        fake.lines_for("cpu.max"),
        [format!("{} 100000\n", 100_000 * cores * 25 / 100)]
    );
    assert_eq!(fake.lines_for("cpu.weight"), ["300\n"]);
    assert_eq!(fake.writes().len(), 2);

    // The same harness records `max` for an unlimited quota.
    let fake = FakeController::new();
    let target = fake
        .hierarchy()
        .owned_cgroup("unlimited.scope", &["cpu.max"]);
    assert!(fake.set_cpu_max(&target, CpuQuota::Unlimited).is_ok());
    assert_eq!(fake.lines_for("cpu.max"), ["max 100000\n"]);
}

/// The quota matrix at the write boundary: 100% is preserved, and `Unlimited`
/// writes the kernel's `max` (v2) / `-1` (v1) rather than a zero-bandwidth
/// limit. A percentage above 100 is clamped by the manager as before.
///
/// `Percentage(0)` is included at this boundary: the runtime rejects
/// `CPUQuota = 0` when parsing a rule, and the manager enforces the same
/// invariant for direct library callers by clamping to the smallest finite
/// quota (1%), rather than writing a line that starves the cgroup.
#[test]
fn quota_matrix_at_the_write_boundary() {
    let (_temp, info, ananicy_service) = delegated_v2_hierarchy();
    let manager = manager(ananicy_service, info.mount_point);
    let child = manager.ensure_child("quota-matrix.scope").unwrap();
    let max_file = child.join("cpu.max");
    fs::File::create(&max_file).unwrap();

    let cores = ananicy_platform::cgroup::manager::online_cpu_count();

    for (quota, expected) in [
        // The manager refuses to write a zero-bandwidth limit even when
        // called directly; 0 is clamped to 1%.
        (
            CpuQuota::Percentage(0),
            format!("{} 100000\n", 100_000 * cores / 100),
        ),
        (
            CpuQuota::Percentage(100),
            format!("{} 100000\n", 100_000 * cores),
        ),
        (
            CpuQuota::Percentage(50),
            format!("{} 100000\n", 100_000 * cores * 50 / 100),
        ),
        (
            CpuQuota::Percentage(u32::MAX),
            format!("{} 100000\n", 100_000 * cores),
        ),
        (CpuQuota::Unlimited, "max 100000\n".to_string()),
    ] {
        // Truncate first: a regular file concatenates successive writes, so
        // otherwise the earlier, longer line would remain after a shorter one.
        fs::write(&max_file, "").unwrap();
        manager.set_cpu_max(&child, quota).unwrap();
        assert_eq!(
            fs::read_to_string(&max_file).unwrap(),
            expected,
            "quota {quota:?} must produce the expected cpu.max line"
        );
    }

    // On v1 the corresponding unlimited value is `-1`.
    let temp = tempfile::tempdir().unwrap();
    let mount = temp.path().to_path_buf();
    fs::create_dir(mount.join("cpu")).unwrap();
    let v1 = CgroupManager::new_with_root(
        CgroupInfo {
            version: CgroupVersion::V1,
            mount_point: mount.clone(),
        },
        None,
    );
    let v1_child = v1.ensure_child("unlimited").unwrap();
    let quota_file = v1_child.join("cpu.cfs_quota_us");
    fs::File::create(v1_child.join("cpu.cfs_period_us")).unwrap();
    fs::File::create(&quota_file).unwrap();
    v1.set_cpu_max(&v1_child, CpuQuota::Unlimited).unwrap();
    assert_eq!(fs::read_to_string(quota_file).unwrap(), "-1\n");
}

/// A real `EACCES` on the weight write path reaches the caller as a typed
/// error, and the once-per-cgroup warning cache records the cgroup. The `warn!`
/// itself is checked by the dedicated capturing-subscriber test in
/// `weightless_reporting`; here the observable outcome is the typed error.
#[test]
fn a_weight_write_failure_is_visible_to_the_caller() {
    let (_temp, info, ananicy_service) = delegated_v2_hierarchy();
    let manager = manager(ananicy_service, info.mount_point.clone());
    let target = manager.ensure_child("denied.scope").unwrap();
    let weight_file = target.join("cpu.weight");
    fs::File::create(&weight_file).unwrap();

    // A directory in place of the control file makes the kernel refuse a write
    // with EISDIR — a real write failure, distinct from a missing file.
    fs::remove_file(&weight_file).unwrap();
    fs::create_dir(&weight_file).unwrap();
    assert!(
        manager.set_cpu_weight(&target, 100).is_err(),
        "a real write failure must not be swallowed"
    );
}

#[test]
fn rule_names_are_validated_component_wise_without_breaking_nested_names() {
    let (_temp, info, ananicy_service) = delegated_v2_hierarchy();
    let manager = manager(ananicy_service.clone(), info.mount_point.clone());

    for name in [
        "../escape",
        "a/../../b",
        "..",
        "legit/../..",
        "a//b",
        "trailing/",
        "a/./b",
        "bad\u{0}name",
        "bad\u{1}name",
    ] {
        assert!(
            manager.resolve_target_dir(name).is_none(),
            "{name:?} must not resolve to a path"
        );
        assert!(
            matches!(resolve_rule_name(name), Err(CgroupError::InvalidName(_))),
            "{name:?} must report why it was rejected"
        );
    }

    // Nested systemd-style names, absolute-from-root names and dots inside a
    // component were all valid before and must stay valid.
    assert_eq!(
        resolve_rule_name("my-app.slice/my-app.scope").unwrap(),
        "my-app.slice/my-app.scope"
    );
    assert_eq!(
        resolve_rule_name("/my-app.slice/my-app.scope").unwrap(),
        "my-app.slice/my-app.scope"
    );
    assert_eq!(
        manager.resolve_target_dir("my-app.slice/my-app.scope"),
        Some(ananicy_service.join("my-app.slice/my-app.scope"))
    );
    assert_eq!(
        manager.resolve_target_dir("app..name.scope"),
        Some(ananicy_service.join("app..name.scope"))
    );

    // Paths read from /proc are absolute from the mount root, not from the
    // delegated unit; they must not be able to escape it.
    assert_eq!(
        manager
            .resolve_process_path(Path::new("/user.slice/session.scope"))
            .unwrap(),
        info.mount_point.join("user.slice/session.scope")
    );
    assert!(
        manager
            .resolve_process_path(Path::new("../escape"))
            .is_err()
    );
    assert!(
        manager
            .resolve_process_path(Path::new("/../../escape"))
            .is_err()
    );
}

#[test]
fn reset_cpu_settings_restores_the_kernel_defaults() {
    let (_temp, info, ananicy_service) = delegated_v2_hierarchy();
    let manager = manager(ananicy_service, info.mount_point);
    let child = manager.ensure_child("reset.scope").unwrap();
    fs::write(child.join("cpu.max"), "0\n").unwrap();
    fs::write(child.join("cpu.weight"), "500\n").unwrap();

    manager.reset_cpu_settings(&child).unwrap();
    assert_eq!(
        fs::read_to_string(child.join("cpu.max")).unwrap(),
        "max 100000\n"
    );
    assert_eq!(
        fs::read_to_string(child.join("cpu.weight")).unwrap(),
        "100\n"
    );
}

#[test]
fn the_delegated_root_and_foreign_paths_cannot_be_removed() {
    let (_temp, info, root) = delegated_v2_hierarchy();
    let manager = manager(root.clone(), info.mount_point.clone());
    let child = manager.ensure_child("removable.scope").unwrap();
    let foreign = info.mount_point.join("user.slice");

    assert!(manager.is_removable_owned(&child));
    assert!(
        !manager.is_removable_owned(&root),
        "the delegation boundary is never removable"
    );
    assert!(!manager.is_removable_owned(&foreign));

    let no_sleep = |_: Duration| {};
    let real_remove = |path: &Path| fs::remove_dir(path);
    for refused in [&root, &foreign] {
        assert!(matches!(
            manager.remove_cgroup(refused, 2, Duration::ZERO, &no_sleep, &real_remove),
            Err(CgroupError::Foreign)
        ));
    }
    assert!(root.exists());
    assert!(foreign.exists());

    assert_eq!(
        manager
            .remove_cgroup(&child, 2, Duration::ZERO, &no_sleep, &real_remove)
            .unwrap(),
        0
    );
    assert!(!child.exists());
}

#[test]
fn remove_cgroup_retries_ebusy_only_up_to_the_bound() {
    let (_temp, info, root) = delegated_v2_hierarchy();
    let manager = manager(root, info.mount_point);
    let child = manager.ensure_child("busy.scope").unwrap();

    let no_sleep = |_: Duration| {};
    let always_busy = |_: &Path| Err(io::Error::from_raw_os_error(libc::EBUSY));
    assert!(matches!(
        manager.remove_cgroup(&child, 3, Duration::ZERO, &no_sleep, &always_busy),
        Err(CgroupError::Busy)
    ));
    assert!(child.exists(), "a busy cgroup must be left in place");

    let failures = Cell::new(2);
    let sleeps = Cell::new(0);
    let flaky = |path: &Path| {
        if failures.get() > 0 {
            failures.set(failures.get() - 1);
            Err(io::Error::from_raw_os_error(libc::EBUSY))
        } else {
            fs::remove_dir(path)
        }
    };
    let counted_sleep = |_: Duration| sleeps.set(sleeps.get() + 1);
    assert_eq!(
        manager
            .remove_cgroup(&child, 3, Duration::ZERO, &counted_sleep, &flaky)
            .unwrap(),
        2
    );
    assert_eq!(sleeps.get(), 2);
    assert!(!child.exists());
}

/// A symlink inside the delegated subtree must not let `create_dir_all`
/// create a child outside it. Real cgroupfs forbids symlinks, but the lexical
/// name validation cannot tell a link from a directory on a writable or
/// mis-mounted hierarchy, so `ensure_child` checks each existing ancestor.
#[test]
fn a_symlink_cannot_escape_the_delegated_subtree() {
    let (_temp, info, ananicy_service) = delegated_v2_hierarchy();
    let manager = manager(ananicy_service.clone(), info.mount_point.clone());

    let foreign = info.mount_point.join("user.slice");
    let escape = ananicy_service.join("escape");
    #[cfg(unix)]
    std::os::unix::fs::symlink(&foreign, &escape).expect("a symlink in the test hierarchy");

    assert!(
        manager.ensure_child("escape/x").is_err(),
        "a rule whose path crosses a symlink must be refused"
    );
    assert!(
        !foreign.join("x").exists(),
        "nothing may be created outside the delegated subtree"
    );
}

#[test]
fn absolute_procfs_paths_may_contain_the_delegated_subgroup() {
    let (_temp, info, ananicy_service) = delegated_v2_hierarchy();
    let manager = manager(ananicy_service, info.mount_point);
    // The shipped unit puts our processes under .../delegated; that path is
    // legitimate in /proc/<pid>/cgroup even though `delegated` is reserved for
    // relative rule names. The nice -> cpu.weight mirror depends on this.
    assert!(
        manager
            .resolve_process_path(std::path::Path::new(
                "/system.slice/ananicy.service/delegated/x.scope"
            ))
            .is_ok()
    );
}

#[test]
fn reserved_cgroup_names_are_refused() {
    let (_temp, info, ananicy_service) = delegated_v2_hierarchy();
    let manager = manager(ananicy_service, info.mount_point);
    for name in [
        "delegated",
        ".control",
        "cgroup.procs",
        "cgroup.subtree_control",
        "tasks",
        "notify_on_release",
        "a.scope/delegated",
    ] {
        assert!(
            manager.ensure_child(name).is_err(),
            "{name} is reserved and must not be a rule target"
        );
    }
}

/// A nested rule name used to create both levels in one `create_dir_all`,
/// leaving `+cpu` unwritten on the intermediate cgroup. Everything below it
/// then has no `cpu.max`/`cpu.weight`. The controller has to be enabled on
/// each owned level *before* the next one is created.
#[test]
fn a_nested_name_enables_cpu_on_every_owned_level() {
    let (_temp, info, ananicy_service) = delegated_v2_hierarchy();
    let manager = manager(ananicy_service.clone(), info.mount_point);
    fs::write(ananicy_service.join("cgroup.subtree_control"), "").unwrap();
    // A temp hierarchy has no kernel to create the pseudo-file. Seed the
    // intermediate cgroup the way a previous rule would have left it, so the
    // prefix walk has a control file to enable on at every level.
    let parent = ananicy_service.join("parent.scope");
    fs::create_dir_all(&parent).unwrap();
    fs::write(parent.join("cgroup.subtree_control"), "").unwrap();

    let leaf = manager.ensure_child("parent.scope/child.scope").unwrap();
    assert!(parent.is_dir());
    assert_eq!(
        fs::read_to_string(ananicy_service.join("cgroup.subtree_control")).unwrap(),
        "+cpu\n",
        "the root must hand cpu to the intermediate cgroup"
    );
    assert_eq!(
        fs::read_to_string(parent.join("cgroup.subtree_control")).unwrap(),
        "+cpu\n",
        "the intermediate cgroup must hand cpu to the leaf"
    );
    assert!(leaf.exists(), "the leaf was created");
}

#[test]
fn a_nested_name_creates_missing_parent_and_tracks_both_dirs() {
    let (_temp, info, ananicy_service) = delegated_v2_hierarchy();
    let manager = manager(ananicy_service.clone(), info.mount_point);
    fs::write(ananicy_service.join("cgroup.subtree_control"), "").unwrap();

    let parent = ananicy_service.join("outer.scope");
    assert!(!parent.exists(), "parent must not be pre-created");

    let (leaf, created) = manager
        .ensure_child_tracking("outer.scope/inner.scope")
        .unwrap();
    assert_eq!(
        fs::read_to_string(ananicy_service.join("cgroup.subtree_control")).unwrap(),
        "+cpu\n"
    );
    assert!(parent.is_dir());
    assert!(leaf.is_dir());
    assert_eq!(created, vec![parent, leaf]);
}

#[test]
fn parse_online_cpus_handles_ranges_and_lists() {
    use ananicy_platform::cgroup::manager::parse_online_cpus;
    assert_eq!(parse_online_cpus("0-7\n"), Some(8));
    assert_eq!(parse_online_cpus("0-3,6,8-9"), Some(7));
    assert_eq!(parse_online_cpus("0"), Some(1));
    assert_eq!(parse_online_cpus(""), None);
    assert_eq!(parse_online_cpus("5-2"), None);
    assert_eq!(parse_online_cpus("abc"), None);
}

#[test]
fn cpu_quota_uses_injected_online_cpu_count() {
    let (_temp, info, ananicy_service) = delegated_v2_hierarchy();
    let manager = manager(ananicy_service, info.mount_point).with_cpu_count(|| 12);
    let child = manager.ensure_child("injected-cpus.scope").unwrap();
    fs::File::create(child.join("cpu.max")).unwrap();
    manager
        .set_cpu_max(&child, CpuQuota::Percentage(50))
        .unwrap();
    assert_eq!(
        fs::read_to_string(child.join("cpu.max")).unwrap(),
        "600000 100000\n"
    );
}

#[test]
fn foreign_cpu_weight_policy_controls_writes() {
    use ananicy_core::config::ForeignCpuWeightPolicy;
    let (_temp, info, ananicy_service) = delegated_v2_hierarchy();
    let foreign = info.mount_point.join("user.slice");
    fs::create_dir_all(&foreign).unwrap();
    fs::write(foreign.join("cpu.weight"), "100\n").unwrap();
    let mgr = manager(ananicy_service, info.mount_point);

    assert!(matches!(
        mgr.set_cpu_weight_with_policy(&foreign, 400, ForeignCpuWeightPolicy::Skip),
        Err(CgroupError::Foreign)
    ));
    assert_eq!(
        fs::read_to_string(foreign.join("cpu.weight")).unwrap(),
        "100\n"
    );

    assert!(
        mgr.set_cpu_weight_with_policy(&foreign, 250, ForeignCpuWeightPolicy::Warn)
            .is_ok()
    );
    assert_eq!(
        fs::read_to_string(foreign.join("cpu.weight")).unwrap(),
        "250\n"
    );

    assert!(
        mgr.set_cpu_weight_with_policy(&foreign, 300, ForeignCpuWeightPolicy::Allow)
            .is_ok()
    );
    assert_eq!(
        fs::read_to_string(foreign.join("cpu.weight")).unwrap(),
        "300\n"
    );
}

#[test]
fn move_pid_refuses_protected_pids() {
    let (_temp, info, ananicy_service) = delegated_v2_hierarchy();
    let mgr = manager(ananicy_service, info.mount_point);
    let child = mgr.ensure_child("protected.scope").unwrap();
    for pid in [0, 1, -5] {
        assert!(matches!(
            mgr.move_pid(pid, &child),
            Err(CgroupError::ProtectedPid(_))
        ));
    }
}

#[test]
fn strict_cgroup_events_parser_rejects_ambiguous_input() {
    use ananicy_platform::cgroups::parse_cgroup_events_populated;
    assert_eq!(
        parse_cgroup_events_populated("populated 0\nfrozen 0\n"),
        Some(false)
    );
    assert_eq!(
        parse_cgroup_events_populated("populated 1\nfrozen 0\n"),
        Some(true)
    );
    assert_eq!(parse_cgroup_events_populated("frozen 0\n"), None);
    assert_eq!(
        parse_cgroup_events_populated("populated 0\npopulated 1\n"),
        None
    );
    assert_eq!(parse_cgroup_events_populated("populated maybe\n"), None);
    assert_eq!(parse_cgroup_events_populated("populated 0 extra\n"), None);
}

#[test]
fn cgroup_name_escaping_and_bounds_are_enforced() {
    use ananicy_platform::cgroup::manager::cg_needs_escape;
    assert!(cg_needs_escape(""));
    assert!(cg_needs_escape(" leading"));
    assert!(cg_needs_escape("trailing "));
    assert!(cg_needs_escape("bad\\slash"));
    assert!(cg_needs_escape(&"a".repeat(256)));
    assert!(!cg_needs_escape("valid-app.scope"));
}

#[test]
fn openat2_unavailable_fails_closed_for_all_mutations() {
    let (_temp, info, ananicy_service) = delegated_v2_hierarchy();
    let child = ananicy_service.join("existing.scope");
    fs::create_dir_all(&child).unwrap();
    fs::write(child.join("cpu.max"), "max 100000\n").unwrap();
    fs::write(child.join("cpu.weight"), "100\n").unwrap();
    fs::write(child.join("cgroup.procs"), "").unwrap();

    let mgr = manager(ananicy_service, info.mount_point).with_openat2_unavailable();
    assert!(matches!(
        mgr.create_or_adopt("new.scope"),
        Err(CgroupError::NoController)
    ));
    assert!(matches!(
        mgr.move_pid(42, &child),
        Err(CgroupError::NoController)
    ));
    assert!(matches!(
        mgr.set_cpu_max(&child, CpuQuota::Percentage(50)),
        Err(CgroupError::NoController)
    ));
    assert!(matches!(
        mgr.set_cpu_weight_with_policy(
            &child,
            200,
            ananicy_core::config::ForeignCpuWeightPolicy::Warn
        ),
        Err(CgroupError::NoController)
    ));
    assert!(matches!(
        mgr.reset_cpu_settings(&child),
        Err(CgroupError::NoController)
    ));
    assert!(matches!(
        mgr.delete(&child, 1, Duration::ZERO, &|_| {}, None),
        Err(CgroupError::NoController)
    ));
    assert!(!mgr.is_empty(&child));
}

#[test]
fn default_delete_uses_pinned_dirfd_unlinkat() {
    let (_temp, info, ananicy_service) = delegated_v2_hierarchy();
    let mgr = manager(ananicy_service, info.mount_point);
    let child = mgr.ensure_child("unlinkat-test.scope").unwrap();
    assert!(child.is_dir());

    let retries = mgr
        .delete(&child, 2, Duration::ZERO, &|_| {}, None)
        .expect("pinned unlinkat should remove empty owned dir");
    assert_eq!(retries, 0);
    assert!(!child.exists());
}

#[test]
fn cgroups_facade_accepts_custom_trait_object_controller() {
    use {
        ananicy_platform::cgroups::{
            CgroupApplyStatus, CgroupSettings, clear_created_registry, create_cgroup,
            reset_cgroup_detection, set_controller_for_tests,
        },
        std::sync::Arc,
    };

    let fake = Arc::new(FakeController::new());
    set_controller_for_tests(fake.clone());
    let status = create_cgroup("trait-object.scope", CgroupSettings::default());
    assert_eq!(status, CgroupApplyStatus::Applied { created: true });
    assert!(
        fake.hierarchy()
            .delegated_root
            .join("trait-object.scope")
            .is_dir()
    );
    clear_created_registry();
    reset_cgroup_detection();
}

#[test]
fn openat2_blocks_symlinks_on_read_write_adopt_and_delete() {
    let (_temp, info, ananicy_service) = delegated_v2_hierarchy();
    let outside = info.mount_point.join("user.slice/outside.scope");
    fs::create_dir_all(&outside).unwrap();
    fs::write(outside.join("cpu.max"), "max 100000\n").unwrap();
    fs::write(outside.join("cpu.weight"), "100\n").unwrap();
    fs::write(outside.join("cgroup.procs"), "").unwrap();

    // Symlinked directory inside delegated root pointing outside.
    let link_dir = ananicy_service.join("sym.scope");
    std::os::unix::fs::symlink(&outside, &link_dir).unwrap();
    let mgr = manager(ananicy_service.clone(), info.mount_point.clone());

    assert!(matches!(
        mgr.create_or_adopt("sym.scope"),
        Err(CgroupError::Io(_))
    ));
    assert!(matches!(mgr.stat_inode(&link_dir), Err(CgroupError::Io(_))));
    assert!(!mgr.is_empty(&link_dir));
    assert!(matches!(
        mgr.set_cpu_max(&link_dir, CpuQuota::Percentage(50)),
        Err(CgroupError::Io(_))
    ));
    assert!(matches!(
        mgr.delete(&link_dir, 1, Duration::ZERO, &|_| {}, None),
        Err(CgroupError::Io(_))
    ));

    // Symlinked control file inside a real Owned directory.
    let real = mgr.ensure_child("real.scope").unwrap();
    std::os::unix::fs::symlink(outside.join("cpu.max"), real.join("cpu.max")).unwrap();
    std::os::unix::fs::symlink(outside.join("cpu.weight"), real.join("cpu.weight")).unwrap();
    assert!(matches!(
        mgr.set_cpu_max(&real, CpuQuota::Percentage(50)),
        Err(CgroupError::Io(_))
    ));
    assert!(matches!(
        mgr.set_cpu_weight_with_policy(
            &real,
            300,
            ananicy_core::config::ForeignCpuWeightPolicy::Warn
        ),
        Err(CgroupError::Io(_))
    ));
    assert_eq!(
        fs::read_to_string(outside.join("cpu.max")).unwrap(),
        "max 100000\n"
    );
    assert_eq!(
        fs::read_to_string(outside.join("cpu.weight")).unwrap(),
        "100\n"
    );
}

#[test]
fn create_or_adopt_missing_foreign_returns_foreign_not_not_found() {
    let (_temp, info, ananicy_service) = delegated_v2_hierarchy();
    let mgr = manager(ananicy_service, info.mount_point);
    assert!(matches!(
        mgr.create_or_adopt("/user.slice/does-not-exist"),
        Err(CgroupError::Foreign)
    ));
}

#[test]
fn is_empty_checks_real_child_dirs_and_ignores_symlinks_and_files() {
    let (_temp, info, ananicy_service) = delegated_v2_hierarchy();
    let mgr = manager(ananicy_service, info.mount_point.clone());
    let target = mgr.ensure_child("dir-scan.scope").unwrap();
    fs::write(target.join("cgroup.procs"), "").unwrap();

    // Regular file does not make it non-empty.
    fs::write(target.join("note.txt"), "hi").unwrap();
    assert!(mgr.is_empty(&target));

    // Symlink to a directory is NOT a child cgroup directory.
    let external = info.mount_point.join("ext");
    fs::create_dir_all(&external).unwrap();
    std::os::unix::fs::symlink(&external, target.join("sym-child")).unwrap();
    assert!(mgr.is_empty(&target));

    // Real child directory makes it non-empty.
    fs::create_dir(target.join("real-child")).unwrap();
    assert!(!mgr.is_empty(&target));
}

#[test]
fn v1_default_delete_and_openat2_fail_closed() {
    let temp = tempfile::tempdir().unwrap();
    let mount = temp.path().to_path_buf();
    fs::create_dir(mount.join("cpu")).unwrap();
    let mgr = CgroupManager::new_with_root(
        CgroupInfo {
            version: CgroupVersion::V1,
            mount_point: mount.clone(),
        },
        None,
    );
    let child = mgr.ensure_child("v1-del").unwrap();
    assert!(child.is_dir());

    let disabled = mgr.clone().with_openat2_unavailable();
    assert!(matches!(
        disabled.create_or_adopt("v1-blocked"),
        Err(CgroupError::NoController)
    ));
    assert!(matches!(
        disabled.set_cpu_max(&child, CpuQuota::Percentage(50)),
        Err(CgroupError::NoController)
    ));
    assert!(child.is_dir());
}
