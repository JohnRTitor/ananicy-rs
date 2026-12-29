//! Hermetic tests for cgroup lifecycle reconciliation.
//!
//! These run against a temporary cgroup-v2 hierarchy installed through the
//! library's test seam, so nothing here touches the machine's cgroups. Each
//! test takes a lock because the manager and the created-cgroup registry are
//! process-global.

mod common;

use {
    ananicy_platform::{
        cgroup::{CgroupInfo, CgroupVersion},
        cgroups::{
            CgroupApplyStatus, CgroupSettings, CpuQuota, ReconcileOptions, clear_created_registry,
            create_cgroup, created_cgroup_names, reconcile_cgroups, reconcile_cgroups_with,
            record_created_cgroup_for_tests, reset_cgroup_detection, set_cgroup_manager_for_tests,
        },
    },
    common::SimHierarchy,
    std::{
        fmt, fs, io,
        path::Path,
        sync::{Arc, Mutex, MutexGuard},
        time::Duration,
    },
    tracing::{
        Event, Level, Metadata, Subscriber,
        field::{Field, Visit},
        span::Id,
        subscriber,
    },
};

static HIERARCHY_LOCK: Mutex<()> = Mutex::new(());

fn install(hierarchy: &SimHierarchy) -> MutexGuard<'static, ()> {
    let guard = HIERARCHY_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    clear_created_registry();
    set_cgroup_manager_for_tests(
        CgroupInfo {
            version: CgroupVersion::V2,
            mount_point: hierarchy.mount_point.clone(),
        },
        Some(hierarchy.delegated_root.clone()),
    );
    guard
}

fn teardown() {
    clear_created_registry();
    // `reset_cgroup_detection` clears the cached manager, so a test that
    // replaced it (e.g. to model a re-detected foreign root) must not leave
    // the next test rebuilding from the host's real cgroup hierarchy.
    reset_cgroup_detection();
}

/// Creates a cgroup through the public API (which registers it) and then seeds
/// the control files a real kernel would have created with non-default values,
/// so a reset can be observed afterwards.
fn create_registered(hierarchy: &SimHierarchy, name: &str) -> std::path::PathBuf {
    let status = create_cgroup(name, CgroupSettings::default());
    assert!(status.created() && status.is_ok(), "{status}");
    let path = hierarchy.delegated_root.join(name);
    assert!(path.is_dir());
    // Keep the quota line shorter than the default we expect to see written:
    // a real kernel control file replaces its contents on write, while a
    // regular file in a temp hierarchy would retain the tail of a longer line.
    fs::write(path.join("cpu.max"), "0\n").unwrap();
    fs::write(path.join("cpu.weight"), "500\n").unwrap();
    fs::write(path.join("cgroup.procs"), "").unwrap();
    path
}

#[test]
fn an_empty_cgroup_name_is_refused() {
    let hierarchy = SimHierarchy::new();
    let _guard = install(&hierarchy);
    let status = create_cgroup("", CgroupSettings::default());
    assert_eq!(
        status,
        CgroupApplyStatus::Failed {
            kind: ananicy_core::worker::CgroupFailureKind::InvalidName
        }
    );
    assert!(
        !hierarchy.delegated_root.join("cpu.max").exists(),
        "the delegated root itself must never be configured"
    );
    teardown();
}

/// A relative rule name and an absolute-from-root rule name can resolve to
/// the same directory. Keeping only the removed name active must not delete
/// a cgroup the other name still asks for.
#[test]
fn an_active_alias_protects_the_same_cgroup_path() {
    let hierarchy = SimHierarchy::new();
    let _guard = install(&hierarchy);
    let path = create_registered(&hierarchy, "alias.scope");
    let absolute = hierarchy
        .delegated_root
        .strip_prefix(&hierarchy.mount_point)
        .unwrap()
        .join("alias.scope");
    let active = vec![format!("/{}", absolute.display())];

    let summary = reconcile_cgroups_with(
        &active,
        &ReconcileOptions {
            sleep: no_sleep(),
            remove_dir: Arc::new(clean_remove),
        },
    );
    assert_eq!(summary.active, 1);
    assert_eq!(summary.removed, 0, "the alias still owns this directory");
    assert!(path.exists());
    teardown();
}

#[test]
fn a_recreated_cgroup_path_is_not_reset_or_removed() {
    let hierarchy = SimHierarchy::new();
    let _guard = install(&hierarchy);
    let path = create_registered(&hierarchy, "recreated.scope");
    clean_remove(&path).unwrap();
    hierarchy.owned_cgroup("recreated.scope", &["cpu.max", "cpu.weight"]);
    fs::write(path.join("cpu.max"), "50000 100000\n").unwrap();

    let summary = reconcile_cgroups_with(
        &[],
        &ReconcileOptions {
            sleep: no_sleep(),
            remove_dir: Arc::new(clean_remove),
        },
    );
    assert_eq!(summary.skipped_recreated, 1);
    assert_eq!(summary.removed, 0);
    assert_eq!(
        fs::read_to_string(path.join("cpu.max")).unwrap(),
        "50000 100000\n"
    );
    teardown();
}

/// A temp hierarchy's control files are regular files, not kernel pseudo-files:
/// they have to be removed before `rmdir` can succeed, the way the kernel
/// removes its own control files when a cgroup is deleted.
fn clean_remove(path: &Path) -> io::Result<()> {
    for file in ["cpu.max", "cpu.weight", "cgroup.procs", "cgroup.events"] {
        match fs::remove_file(path.join(file)) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
    }
    fs::remove_dir(path)
}

/// systemd clears a delegated unit's controllers before a fresh start. A
/// `.cgroups` rule whose directory survived a restart must re-enable `+cpu`
/// before re-applying its settings, or quota and weight silently do nothing.
#[test]
fn an_adopted_cgroup_re_enables_cpu_on_its_parent() {
    let hierarchy = SimHierarchy::new();
    let _guard = install(&hierarchy);
    hierarchy.owned_cgroup("adopted.scope", &["cpu.max", "cpu.weight"]);
    fs::write(hierarchy.delegated_root.join("cgroup.subtree_control"), "").unwrap();

    let status = create_cgroup("adopted.scope", CgroupSettings::default());
    assert!(!status.created(), "the cgroup already existed");
    assert_eq!(
        fs::read_to_string(hierarchy.delegated_root.join("cgroup.subtree_control")).unwrap(),
        "+cpu\n",
        "adoption must repair the controller state too"
    );
    teardown();
}

fn no_sleep() -> Arc<dyn Fn(Duration) + Send + Sync> {
    Arc::new(|_| panic!("no EBUSY was injected, so there must be no retry sleep"))
}

/// The smallest subscriber that can answer "was a warning emitted for this
/// cgroup?". `tracing-subscriber` is not a dependency of this crate, and the
/// summary count alone cannot distinguish a warning from a silent skip.
#[derive(Default)]
struct WarningCapture(Arc<Mutex<Vec<String>>>);

impl Subscriber for WarningCapture {
    fn enabled(&self, _: &Metadata<'_>) -> bool {
        true
    }
    fn new_span(&self, _: &tracing::span::Attributes<'_>) -> Id {
        Id::from_u64(1)
    }
    fn record(&self, _: &Id, _: &tracing::span::Record<'_>) {}
    fn record_follows_from(&self, _: &Id, _: &Id) {}
    fn enter(&self, _: &Id) {}
    fn exit(&self, _: &Id) {}
    fn event(&self, event: &Event<'_>) {
        if *event.metadata().level() == Level::WARN {
            let mut visitor = MessageVisitor(String::new());
            event.record(&mut visitor);
            self.0.lock().unwrap().push(visitor.0);
        }
    }
}

struct MessageVisitor(String);

impl Visit for MessageVisitor {
    fn record_debug(&mut self, field: &Field, value: &dyn fmt::Debug) {
        if field.name() == "message" {
            self.0 = format!("{value:?}");
        }
    }
}

#[test]
fn a_removed_rule_has_its_settings_reset_and_its_empty_cgroup_deleted() {
    let hierarchy = SimHierarchy::new();
    let _guard = install(&hierarchy);
    let path = create_registered(&hierarchy, "removed.scope");

    // Observe the control files at the moment of rmdir: that proves the reset
    // happens before the delete, rather than only afterwards in a test.
    let seen = Arc::new(Mutex::new(Vec::new()));
    let seen_by_rmdir = Arc::clone(&seen);
    let options = ReconcileOptions {
        sleep: no_sleep(),
        remove_dir: Arc::new(move |path: &Path| {
            seen_by_rmdir.lock().unwrap().push((
                fs::read_to_string(path.join("cpu.max")).unwrap(),
                fs::read_to_string(path.join("cpu.weight")).unwrap(),
            ));
            clean_remove(path)
        }),
    };

    let summary = reconcile_cgroups_with(&[], &options);
    assert_eq!(summary.removed, 1);
    assert_eq!(summary.failures, 0);
    assert!(!path.exists(), "the empty cgroup must be deleted");
    assert_eq!(
        *seen.lock().unwrap(),
        vec![("max 100000\n".to_string(), "100\n".to_string())],
        "cpu.max and cpu.weight must be back at their kernel defaults before rmdir"
    );
    assert!(
        !created_cgroup_names().contains(&"removed.scope".to_string()),
        "a deleted cgroup must leave the registry"
    );
    teardown();
}

#[test]
fn a_new_cgroup_whose_settings_failed_is_still_registered() {
    let hierarchy = SimHierarchy::new();
    let _guard = install(&hierarchy);
    // The simulated hierarchy has no cpu.max file yet, so the quota write
    // fails while the directory itself is created.
    let status = create_cgroup(
        "failed-settings.scope",
        CgroupSettings {
            cpu_quota: Some(CpuQuota::Percentage(50)),
            ..Default::default()
        },
    );
    assert_eq!(
        status,
        CgroupApplyStatus::SettingsFailed {
            created: true,
            kind: ananicy_core::worker::CgroupFailureKind::NotFound,
        }
    );
    assert!(
        created_cgroup_names().contains(&"failed-settings.scope".to_string()),
        "a created cgroup must be registered even when its settings failed"
    );

    // Registration is what lets reconciliation clean it up later. Seed the
    // procs file the kernel would expose so the cgroup is known to be empty.
    let path = hierarchy.delegated_root.join("failed-settings.scope");
    fs::write(path.join("cgroup.procs"), "").unwrap();
    let options = ReconcileOptions {
        sleep: no_sleep(),
        remove_dir: Arc::new(clean_remove),
    };
    let summary = reconcile_cgroups_with(&[], &options);
    assert_eq!(
        summary.removed, 1,
        "the failed cgroup must still be cleaned up"
    );
    assert!(!path.exists());
    teardown();
}

#[test]
fn a_still_active_rule_keeps_its_cgroup() {
    let hierarchy = SimHierarchy::new();
    let _guard = install(&hierarchy);
    let path = create_registered(&hierarchy, "kept.scope");

    let summary = reconcile_cgroups(&["kept.scope".to_string()]);
    assert_eq!(summary.active, 1);
    assert_eq!(summary.removed, 0);
    assert!(path.exists());
    assert_eq!(
        fs::read_to_string(path.join("cpu.max")).unwrap(),
        "0\n",
        "an active rule's settings must not be reset"
    );
    teardown();
}

#[test]
fn a_populated_cgroup_is_retained_with_a_warning() {
    let hierarchy = SimHierarchy::new();
    let _guard = install(&hierarchy);
    let path = create_registered(&hierarchy, "populated.scope");
    fs::write(path.join("cgroup.procs"), "4242\n").unwrap();

    let capture = WarningCapture::default();
    let messages = Arc::clone(&capture.0);
    let summary = subscriber::with_default(capture, || reconcile_cgroups(&[]));

    assert_eq!(summary.retained_populated, 1);
    assert_eq!(summary.removed, 0);
    assert!(path.exists(), "a populated cgroup must never be deleted");
    assert_eq!(
        fs::read_to_string(path.join("cpu.max")).unwrap(),
        "0\n",
        "a retained cgroup's settings must be left untouched"
    );
    assert_eq!(
        fs::read_to_string(path.join("cpu.weight")).unwrap(),
        "500\n",
        "both settings must survive retention"
    );
    assert!(
        messages
            .lock()
            .unwrap()
            .iter()
            .any(|line| line.contains("populated.scope") && line.contains("keeping it")),
        "the retained cgroup must be reported at warn level: {messages:?}"
    );
    teardown();
}

#[test]
fn a_foreign_path_is_never_deleted() {
    let hierarchy = SimHierarchy::new();
    let _guard = install(&hierarchy);
    let path = create_registered(&hierarchy, "changed-ownership.scope");

    // Model delegation being re-detected elsewhere: the recorded path is now
    // outside the new delegated root, so it must be refused even though it is
    // still in the registry.
    let other_root = hierarchy.mount_point.join("system.slice/other.service");
    fs::create_dir_all(&other_root).unwrap();
    set_cgroup_manager_for_tests(
        CgroupInfo {
            version: CgroupVersion::V2,
            mount_point: hierarchy.mount_point.clone(),
        },
        Some(other_root),
    );

    let summary = reconcile_cgroups(&[]);
    assert_eq!(summary.skipped_foreign, 1);
    assert_eq!(summary.removed, 0);
    assert!(path.exists());
    assert_eq!(
        fs::read_to_string(path.join("cpu.max")).unwrap(),
        "0\n",
        "a foreign path must not even have its settings reset"
    );

    // A foreign cgroup that was never registered is equally untouched.
    let foreign = hierarchy.foreign_root.join("untouched.scope");
    fs::create_dir_all(&foreign).unwrap();
    fs::write(foreign.join("cgroup.procs"), "").unwrap();
    assert!(reconcile_cgroups(&[]).removed == 0);
    assert!(foreign.exists());
    // Restore this test's own hierarchy before releasing the lock: a later
    // test must not inherit a manager pointed at the foreign root.
    set_cgroup_manager_for_tests(
        CgroupInfo {
            version: CgroupVersion::V2,
            mount_point: hierarchy.mount_point.clone(),
        },
        Some(hierarchy.delegated_root.clone()),
    );
    teardown();
}

#[test]
fn shutdown_reconciliation_does_not_delete_the_delegated_root() {
    let hierarchy = SimHierarchy::new();
    let _guard = install(&hierarchy);
    let child = create_registered(&hierarchy, "shutdown.scope");

    // A defensive registry entry for the root itself: even if one slipped in,
    // the delegation boundary is not a cgroup this daemon may remove.
    record_created_cgroup_for_tests("delegated-root", &hierarchy.delegated_root);

    let options = ReconcileOptions {
        sleep: no_sleep(),
        remove_dir: Arc::new(clean_remove),
    };
    let summary = reconcile_cgroups_with(&[], &options);
    assert_eq!(summary.removed, 1, "the registered child is cleaned up");
    assert_eq!(summary.skipped_foreign, 1, "the root is refused");
    assert!(!child.exists());
    assert!(hierarchy.delegated_root.is_dir(), "the root must survive");
    teardown();
}

#[test]
fn a_cgroup_left_by_an_earlier_run_is_not_deleted() {
    let hierarchy = SimHierarchy::new();
    let _guard = install(&hierarchy);
    let leftover = hierarchy.delegated_root.join("from-previous-run.scope");
    fs::create_dir_all(&leftover).unwrap();
    fs::write(leftover.join("cgroup.procs"), "").unwrap();
    fs::write(leftover.join("cpu.max"), "50000 100000\n").unwrap();

    assert!(!created_cgroup_names().contains(&"from-previous-run.scope".to_string()));
    let summary = reconcile_cgroups(&[]);
    assert_eq!(summary.removed, 0);
    assert!(leftover.exists());
    assert_eq!(
        fs::read_to_string(leftover.join("cpu.max")).unwrap(),
        "50000 100000\n",
        "an unregistered cgroup is not ours to reset or delete"
    );
    teardown();
}

#[test]
fn an_ebusy_rmdir_is_retried_within_a_bounded_backoff() {
    let hierarchy = SimHierarchy::new();
    let _guard = install(&hierarchy);
    let path = create_registered(&hierarchy, "busy.scope");

    let failures = Arc::new(Mutex::new(2usize));
    let sleeps = Arc::new(Mutex::new(Vec::new()));
    let remaining = Arc::clone(&failures);
    let slept = Arc::clone(&sleeps);
    let options = ReconcileOptions {
        sleep: Arc::new(move |delay: Duration| slept.lock().unwrap().push(delay)),
        remove_dir: Arc::new(move |path: &Path| {
            let mut remaining = remaining.lock().unwrap();
            if *remaining > 0 {
                *remaining -= 1;
                return Err(io::Error::from_raw_os_error(libc::EBUSY));
            }
            drop(remaining);
            clean_remove(path)
        }),
    };

    let summary = reconcile_cgroups_with(&[], &options);
    assert_eq!(summary.busy_retries, 2);
    assert_eq!(summary.removed, 1);
    assert!(!path.exists());
    assert_eq!(*sleeps.lock().unwrap(), vec![Duration::from_millis(50); 2]);
    teardown();
}

#[test]
fn a_persistently_busy_cgroup_is_left_in_place_after_the_retry_bound() {
    let hierarchy = SimHierarchy::new();
    let _guard = install(&hierarchy);
    let path = create_registered(&hierarchy, "always-busy.scope");

    let sleeps = Arc::new(Mutex::new(0usize));
    let slept = Arc::clone(&sleeps);
    let options = ReconcileOptions {
        sleep: Arc::new(move |_: Duration| *slept.lock().unwrap() += 1),
        remove_dir: Arc::new(|_: &Path| Err(io::Error::from_raw_os_error(libc::EBUSY))),
    };

    let summary = reconcile_cgroups_with(&[], &options);
    assert_eq!(summary.removed, 0);
    assert_eq!(summary.failures, 1);
    assert!(path.exists());
    assert_eq!(*sleeps.lock().unwrap(), 19, "20 attempts means 19 backoffs");
    teardown();
}

/// A concurrent removal between the existence check and `rmdir` is success,
/// not a failure that leaves a stale ledger entry and a warning on every reload.
#[test]
fn an_enoent_rmdir_counts_as_removed() {
    let hierarchy = SimHierarchy::new();
    let _guard = install(&hierarchy);
    let path = create_registered(&hierarchy, "vanished.scope");
    let options = ReconcileOptions {
        sleep: no_sleep(),
        remove_dir: Arc::new(|_: &Path| Err(io::Error::from_raw_os_error(libc::ENOENT))),
    };

    let summary = reconcile_cgroups_with(&[], &options);
    assert_eq!(summary.removed, 1);
    assert_eq!(summary.failures, 0);
    assert!(
        created_cgroup_names().is_empty(),
        "the ledger entry is forgotten"
    );
    assert!(path.exists(), "we did not remove anything ourselves");
    teardown();
}

/// `cgroup.events: populated 0` says nothing about *empty child cgroups*.
/// A child this run did not create is not ours to delete, so its parent is
/// retained with its settings intact instead of being reset for a removal
/// that would fail with ENOTEMPTY.
#[test]
fn a_cgroup_with_an_unregistered_empty_child_is_retained() {
    let hierarchy = SimHierarchy::new();
    let _guard = install(&hierarchy);
    let path = create_registered(&hierarchy, "parent.scope");
    let child = hierarchy.owned_cgroup("parent.scope/child.scope", &[]);
    assert!(child.is_dir());
    fs::write(path.join("cgroup.events"), "populated 0\n").unwrap();
    fs::write(path.join("cpu.max"), "50000 100000\n").unwrap();

    let summary = reconcile_cgroups_with(
        &[],
        &ReconcileOptions {
            sleep: no_sleep(),
            remove_dir: Arc::new(clean_remove),
        },
    );
    assert_eq!(summary.retained_populated, 1);
    assert_eq!(summary.removed, 0);
    assert!(path.exists());
    assert_eq!(
        fs::read_to_string(path.join("cpu.max")).unwrap(),
        "50000 100000\n",
        "settings of a retained cgroup must not be reset"
    );
    teardown();
}

/// Both levels are registered. Cleanup must visit the child first, or the
/// parent would look occupied and be left behind with its old CPU settings.
#[test]
fn nested_cgroups_are_removed_deepest_first() {
    let hierarchy = SimHierarchy::new();
    let _guard = install(&hierarchy);
    let parent = create_registered(&hierarchy, "outer.scope");
    let child = create_registered(&hierarchy, "outer.scope/inner.scope");

    let summary = reconcile_cgroups_with(
        &[],
        &ReconcileOptions {
            sleep: no_sleep(),
            remove_dir: Arc::new(clean_remove),
        },
    );
    assert_eq!(summary.removed, 2, "both the child and the parent are ours");
    assert!(!child.exists());
    assert!(!parent.exists());
    teardown();
}

#[test]
fn an_eintr_rmdir_is_retried_without_a_backoff() {
    let hierarchy = SimHierarchy::new();
    let _guard = install(&hierarchy);
    let path = create_registered(&hierarchy, "interrupted.scope");
    let failures = Arc::new(Mutex::new(2usize));
    let remaining = Arc::clone(&failures);
    let sleeps = Arc::new(Mutex::new(0usize));
    let slept = Arc::clone(&sleeps);
    let options = ReconcileOptions {
        sleep: Arc::new(move |_: Duration| *slept.lock().unwrap() += 1),
        remove_dir: Arc::new(move |path: &Path| {
            let mut remaining = remaining.lock().unwrap();
            if *remaining > 0 {
                *remaining -= 1;
                return Err(io::Error::from_raw_os_error(libc::EINTR));
            }
            drop(remaining);
            clean_remove(path)
        }),
    };

    let summary = reconcile_cgroups_with(&[], &options);
    assert_eq!(summary.removed, 1);
    assert_eq!(summary.busy_retries, 0, "EINTR is not a busy retry");
    assert_eq!(*sleeps.lock().unwrap(), 0);
    assert!(!path.exists());
    teardown();
}

#[test]
fn an_enotempty_rmdir_is_not_retried() {
    let hierarchy = SimHierarchy::new();
    let _guard = install(&hierarchy);
    let path = create_registered(&hierarchy, "nonempty.scope");
    let sleeps = Arc::new(Mutex::new(0usize));
    let slept = Arc::clone(&sleeps);
    let options = ReconcileOptions {
        sleep: Arc::new(move |_: Duration| *slept.lock().unwrap() += 1),
        remove_dir: Arc::new(|_: &Path| Err(io::Error::from_raw_os_error(libc::ENOTEMPTY))),
    };

    let summary = reconcile_cgroups_with(&[], &options);
    assert_eq!(summary.failures, 1);
    assert_eq!(*sleeps.lock().unwrap(), 0, "ENOTEMPTY is terminal");
    assert!(path.exists());
    teardown();
}

/// The symlink guard must also run when a rule names a cgroup that already
/// exists: `Path::exists()` follows the link, so the "adopt existing" branch
/// is otherwise a bypass around `ensure_child`'s check.
#[test]
fn an_existing_symlinked_cgroup_is_refused_on_the_adoption_path() {
    let hierarchy = SimHierarchy::new();
    let _guard = install(&hierarchy);
    let foreign = hierarchy.mount_point.join("user.slice");
    fs::create_dir_all(&foreign).unwrap();
    fs::write(foreign.join("cgroup.procs"), "").unwrap();

    #[cfg(unix)]
    std::os::unix::fs::symlink(&foreign, hierarchy.delegated_root.join("escape.scope")).unwrap();

    let status = create_cgroup("escape.scope", CgroupSettings::default());
    assert_eq!(
        status,
        CgroupApplyStatus::Failed {
            kind: ananicy_core::worker::CgroupFailureKind::InvalidName
        },
        "an adopted cgroup behind a symlink must be refused"
    );
    teardown();
}

/// Creating a nested rule cgroup without a pre-existing parent must register
/// the implicitly created intermediate directory too. Keeping the leaf active
/// preserves the parent without warning; removing the leaf cleans both up
/// deepest-first.
#[test]
fn nested_create_registers_and_cleans_intermediate_cgroup() {
    let hierarchy = SimHierarchy::new();
    let _guard = install(&hierarchy);
    let status = create_cgroup("parent.scope/child.scope", CgroupSettings::default());
    assert_eq!(status, CgroupApplyStatus::Applied { created: true });
    let parent = hierarchy.delegated_root.join("parent.scope");
    let child = parent.join("child.scope");
    assert!(parent.is_dir());
    assert!(child.is_dir());

    // Keep the leaf active: the intermediate must stay active, not warn/delete.
    let active_summary = reconcile_cgroups_with(
        &["parent.scope/child.scope".to_string()],
        &ReconcileOptions {
            sleep: no_sleep(),
            remove_dir: Arc::new(clean_remove),
        },
    );
    assert_eq!(active_summary.active, 2);
    assert_eq!(active_summary.retained_populated, 0);
    assert_eq!(active_summary.removed, 0);

    // Seed empty `cgroup.procs` files (the kernel creates them on real
    // cgroupfs; a temp dir without them is treated as populated, fail-closed).
    fs::write(parent.join("cgroup.procs"), "").unwrap();
    fs::write(child.join("cgroup.procs"), "").unwrap();

    // Drop the leaf rule: both child and parent must be removed deepest-first.
    let cleanup_summary = reconcile_cgroups_with(
        &[],
        &ReconcileOptions {
            sleep: no_sleep(),
            remove_dir: Arc::new(clean_remove),
        },
    );
    assert_eq!(cleanup_summary.removed, 2);
    assert!(!child.exists());
    assert!(!parent.exists());
    teardown();
}

/// A `.cgroups` rule naming an absolute Foreign cgroup must not write
/// `cpu.weight` outside the delegated subtree via the adoption branch.
#[test]
fn a_foreign_cgroups_rule_cannot_write_cpu_weight() {
    let hierarchy = SimHierarchy::new();
    let _guard = install(&hierarchy);
    let foreign = hierarchy.mount_point.join("user.slice");
    fs::create_dir_all(&foreign).unwrap();
    fs::write(foreign.join("cpu.weight"), "100\n").unwrap();

    let status = create_cgroup(
        "/user.slice",
        CgroupSettings {
            cpu_weight: Some(500),
            ..Default::default()
        },
    );
    assert_eq!(
        status,
        CgroupApplyStatus::SettingsFailed {
            created: false,
            kind: ananicy_core::worker::CgroupFailureKind::Foreign,
        },
        "rule-driven cpu.weight must be refused on a foreign cgroup"
    );
    assert_eq!(
        fs::read_to_string(foreign.join("cpu.weight")).unwrap(),
        "100\n"
    );
    teardown();
}
