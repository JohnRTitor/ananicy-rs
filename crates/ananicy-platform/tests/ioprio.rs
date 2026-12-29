//! The `ioprio_set(2)` ABI.
//!
//! These are system tests: they call the real syscall, and only ever against the
//! test process itself, which may always change its own I/O priority without
//! privileges. Every test takes [`ioprio_lock`] and restores the priority it
//! found, because the test binary is one process shared by all its threads.

use {
    ananicy_core::worker::PlatformError,
    ananicy_platform::abi::ioprio::{
        IOPRIO_CLASS_BE, IOPRIO_CLASS_IDLE, IOPRIO_WHO_PROCESS, ioprio_get,
    },
    std::{
        fs, process,
        sync::{Arc, Barrier},
        thread,
    },
};

/// These tests drive the calling thread only, so the TID list is that pid.
fn set_io_priority(pid: i32, class: &str, value: i32) -> Result<(), PlatformError> {
    ananicy_platform::priority::set_io_priority(pid, &[pid], class, value)
}

static IOPRIO: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn ioprio_lock() -> std::sync::MutexGuard<'static, ()> {
    IOPRIO.lock().unwrap_or_else(|e| e.into_inner())
}

fn self_pid() -> i32 {
    process::id() as i32
}

fn class_and_data(value: i32) -> (i32, i32) {
    (value >> 13, value & ((1 << 13) - 1))
}

fn current() -> i32 {
    ioprio_get(IOPRIO_WHO_PROCESS, self_pid()).expect("a live process has an ioprio")
}

/// I/O priority is per task, so a rule must reach worker threads as well as
/// the thread-group leader. This is the ioprio counterpart of the sched test.
#[test]
fn a_priority_reaches_every_thread_of_the_process() {
    let _guard = ioprio_lock();
    if !require_ioprio_support() {
        return;
    }

    let barrier = Arc::new(Barrier::new(2));
    let worker_barrier = Arc::clone(&barrier);
    let worker = thread::spawn(move || {
        worker_barrier.wait();
        thread::park();
    });
    barrier.wait();

    let tids: Vec<i32> = fs::read_dir("/proc/self/task")
        .unwrap()
        .flatten()
        .filter_map(|entry| entry.file_name().to_string_lossy().parse::<i32>().ok())
        .collect();
    assert!(tids.len() > 1, "the spawned worker thread must be visible");

    assert!(ananicy_platform::priority::set_io_priority(self_pid(), &tids, "idle", 0).is_ok());
    for tid in &tids {
        let observed = ioprio_get(IOPRIO_WHO_PROCESS, *tid)
            .unwrap_or_else(|e| panic!("tid {tid} has no ioprio: {e}"));
        assert_eq!(
            observed >> 13,
            IOPRIO_CLASS_IDLE,
            "thread {tid} kept its old I/O class"
        );
    }

    // Leave the shared test process in a known state.
    for tid in &tids {
        let _ = ananicy_platform::abi::ioprio::ioprio_set(
            IOPRIO_WHO_PROCESS,
            *tid,
            ananicy_platform::abi::ioprio::ioprio_prio_value(IOPRIO_CLASS_BE, 4),
        );
    }
    worker.thread().unpark();
    let _ = worker.join();
}

/// The kernel may not implement `ioprio_set` at all (an unsupported filesystem
/// answers `EINVAL`/`ENOSYS`). Skipping loudly beats asserting on a platform
/// that never had the feature.
fn require_ioprio_support() -> bool {
    if set_io_priority(self_pid(), "best-effort", 4).is_ok() {
        true
    } else {
        eprintln!("skipping: ioprio_set is not available on this kernel");
        false
    }
}

#[test]
fn a_class_the_task_can_hold_is_written_through() {
    let _guard = ioprio_lock();
    if !require_ioprio_support() {
        return;
    }
    let before = current();

    assert!(
        set_io_priority(self_pid(), "best-effort", 3).is_ok(),
        "best-effort is a class the kernel accepts"
    );
    assert_eq!(class_and_data(current()), (IOPRIO_CLASS_BE, 3));

    assert!(set_io_priority(self_pid(), "idle", 0).is_ok());
    assert_eq!(class_and_data(current()), (IOPRIO_CLASS_IDLE, 0));

    // `realtime` is deliberately not exercised: the kernel checks CAP_SYS_ADMIN
    // for that class, and these tests stay unprivileged.

    let (class, data) = class_and_data(before);
    let _ = set_io_priority(
        self_pid(),
        match class {
            IOPRIO_CLASS_IDLE => "idle",
            _ => "best-effort",
        },
        data,
    );
}

#[test]
fn the_none_class_leaves_the_io_priority_untouched() {
    let _guard = ioprio_lock();
    if !require_ioprio_support() {
        return;
    }

    // Put the process in a class we can recognise, then ask for `none`.
    assert!(set_io_priority(self_pid(), "best-effort", 5).is_ok());
    let before = current();

    assert!(
        set_io_priority(self_pid(), "none", 0).is_ok(),
        "an unapplicable class is not an error"
    );
    assert_eq!(
        current(),
        before,
        "`none` is the 'nothing was set' reading, so writing it would replace \
         the process' I/O priority instead of restoring the default"
    );
    assert_ne!(
        class_and_data(current()).0,
        0,
        "the process must not be left in class none"
    );

    let _ = set_io_priority(self_pid(), "best-effort", 4);
}
