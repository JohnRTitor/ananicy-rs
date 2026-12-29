use {
    ananicy_core::{process::Process, spawn_named_thread},
    ananicy_platform::{procfs::ProcfsScanner, x3d::X3DMode},
    std::{process::exit, thread::JoinHandle},
};

use {
    std::{
        cell::Cell,
        sync::{Arc, atomic::AtomicBool, mpsc::Sender},
        thread,
        time::{Duration, Instant},
    },
    tracing::{error, info, warn},
};

/// Rate limit for the two recovery paths. The state is per path, but the
/// decision is one testable operation so the throttle cannot be accidentally
/// split from the scan it guards.
struct RecoveryThrottle {
    last: Cell<Option<Instant>>,
}

impl RecoveryThrottle {
    fn new() -> Self {
        Self {
            last: Cell::new(None),
        }
    }

    /// True only when a full `/proc` scan is due; calling this marks that scan
    /// as scheduled so repeated losses cannot each start one.
    fn due(&self, now: Instant) -> bool {
        let due = self
            .last
            .get()
            .is_none_or(|at| now.duration_since(at) >= Duration::from_secs(60));
        if due {
            self.last.set(Some(now));
        }
        due
    }
}

/// Announces readiness only once an event source is running. Kept as a helper
/// so both backends use the same point in their startup sequence.
#[cfg(feature = "systemd")]
fn notify_ready(is_systemd: bool) {
    if is_systemd {
        info!("Event source is live; notifying systemd of readiness");
        let _ = sd_notify::notify(&[sd_notify::NotifyState::Ready]);
    }
}

#[cfg(not(feature = "systemd"))]
fn notify_ready(_is_systemd: bool) {}

// `bpf_min_us` and `verbose` are only read by the eBPF backend, so they are
// unused in a netlink build.
#[cfg_attr(not(feature = "bpf"), allow(unused_variables))]
pub(crate) fn run(
    tx: Sender<Process>,
    shutdown_flag: Arc<AtomicBool>,
    worker_handle: JoinHandle<(usize, Duration)>,
    saved_x3d_mode: Option<X3DMode>,
    bpf_min_us: Option<u32>,
    verbose: bool,
    is_systemd: bool,
) {
    #[cfg(feature = "bpf")]
    {
        use {ananicy_bpf::BpfMonitor, std::sync::atomic::Ordering};
        info!("Attempting to start BPF monitor...");
        // Not `while` in a way that re-runs the initial scan. The netlink path
        // below guards its own with `is_first`; this one did not, so a perf
        // buffer that kept failing was followed by a full `/proc` walk every
        // second — a `/proc` walk per restart, from a loop whose whole purpose
        // is to recover from a failure.
        let mut is_first = true;
        let throttle = RecoveryThrottle::new();
        let ready_notified = Arc::new(AtomicBool::new(false));
        loop {
            match BpfMonitor::new(bpf_min_us, verbose) {
                Ok(mut bpf) => {
                    info!("BPF monitor successfully started.");
                    let tx_clone = tx.clone();
                    if is_first {
                        is_first = false;
                        let tx_scan = tx.clone();
                        info!("Running initial procfs full scan");
                        // Not fatal: this is a head start, and the unconditional
                        // periodic scan covers the same ground. Losing it delays
                        // tuning by one interval, not startup.
                        if let Err(e) = spawn_named_thread!("ananicy-init", move || {
                            ProcfsScanner::full_scan(tx_scan);
                            // The one point where the footprint is at its largest:
                            // the rule set, the BPF maps and a pass over every
                            // process in one go. Reported so a limit that is too
                            // low for it is visible at start-up.
                            crate::memstats::report("the initial procfs scan");
                        }) {
                            warn!("{e}");
                        }
                    }

                    // Both callbacks run inside the listener: READY only when
                    // events can actually be delivered, and recovery while it
                    // is still running rather than after a shutdown return.
                    let notified = Arc::clone(&ready_notified);
                    let on_ready = move || {
                        if !notified.swap(true, Ordering::Relaxed) {
                            notify_ready(is_systemd);
                        }
                    };
                    let tx_loss = tx.clone();
                    let on_loss = || {
                        if throttle.due(Instant::now()) {
                            warn!("BPF perf buffer lost events; rescanning /proc");
                            // A full /proc walk reads two files per process.
                            // Doing it inside the perf poll loop would drop
                            // more events, so keep the polling thread free.
                            let tx_scan = tx_loss.clone();
                            if let Err(e) = spawn_named_thread!("ananicy-loss-scan", move || {
                                ProcfsScanner::full_scan(tx_scan);
                                crate::memstats::report("a BPF loss recovery scan");
                            }) {
                                warn!("Could not start BPF loss recovery scan: {e}");
                            }
                        }
                    };
                    bpf.listen(tx_clone, shutdown_flag.clone(), on_ready, on_loss);

                    if shutdown_flag.load(Ordering::SeqCst) {
                        return finish(tx, worker_handle, saved_x3d_mode, is_systemd);
                    }
                    warn!("BPF monitor exited unexpectedly, restarting...");
                    thread::sleep(Duration::from_secs(1));
                }
                Err(e) => {
                    warn!(
                        "Failed to start BPF monitor: {}. Falling back to Netlink.",
                        e
                    );
                    break;
                }
            }
        }
    }

    #[cfg(feature = "netlink")]
    {
        use ananicy_platform::netlink::NetlinkMonitor;
        info!("Attempting to start Netlink monitor...");
        // The same guard the BPF path uses, and for the same reason: this loop
        // is also a recovery path, and a recovery that re-walks all of `/proc`
        // on every attempt is worse than the failure it is recovering from.
        let mut is_first = true;
        let throttle = RecoveryThrottle::new();
        let ready_notified = Arc::new(std::sync::atomic::AtomicBool::new(false));
        loop {
            match NetlinkMonitor::new() {
                Ok(mut nl) => {
                    info!("Netlink monitor successfully started.");
                    let tx_clone = tx.clone();
                    if is_first {
                        is_first = false;
                        let tx_scan = tx.clone();
                        info!("Running initial procfs full scan");
                        if let Err(e) = spawn_named_thread!("ananicy-init", move || {
                            ProcfsScanner::full_scan(tx_scan);
                            crate::memstats::report("the initial procfs scan");
                        }) {
                            warn!("{e}");
                        }
                    }

                    let notified = Arc::clone(&ready_notified);
                    let on_ready = move || {
                        if !notified.swap(true, std::sync::atomic::Ordering::Relaxed) {
                            notify_ready(is_systemd);
                        }
                    };
                    if let Err(e) = nl.listen(tx_clone.clone(), shutdown_flag.clone(), on_ready) {
                        if throttle.due(Instant::now()) {
                            warn!("Netlink error: {}. Rescanning and reconnecting...", e);
                            ProcfsScanner::full_scan(tx_clone.clone());
                            crate::memstats::report("a netlink error recovery scan");
                        }
                        thread::sleep(Duration::from_secs(1));
                        continue;
                    }

                    drop(tx);
                    drop(tx_clone);
                    finish_join(worker_handle, saved_x3d_mode, is_systemd);
                    break;
                }
                Err(e) => {
                    error!("Failed to start Netlink monitor: {}. Exiting.", e);
                    // This can be reached from the reconnect loop while the
                    // worker is live. Join it before touching any cgroup.
                    shutdown_flag.store(true, std::sync::atomic::Ordering::SeqCst);
                    let _ = worker_handle.join();
                    restore_x3d(saved_x3d_mode, "on netlink monitor failure");
                    crate::runtime::cleanup_on_failure(is_systemd);
                    crate::ipc::unlink_singleton();
                    exit(1);
                }
            }
        }
    }

    #[cfg(not(feature = "netlink"))]
    {
        error!("No event monitor available. Exiting.");
        // This block is also reached in a BPF-only build when the BPF monitor
        // fails to start. The worker is already live, so stop and join it
        // before reconciling cgroups.
        shutdown_flag.store(true, std::sync::atomic::Ordering::SeqCst);
        let _ = worker_handle.join();
        restore_x3d(saved_x3d_mode, "on startup failure");
        crate::runtime::cleanup_on_failure(is_systemd);
        crate::ipc::unlink_singleton();
        exit(1);
    }
}

#[allow(dead_code)]
fn finish(
    tx: Sender<Process>,
    worker_handle: JoinHandle<(usize, Duration)>,
    saved_x3d_mode: Option<X3DMode>,
    is_systemd: bool,
) {
    drop(tx);
    finish_join(worker_handle, saved_x3d_mode, is_systemd);
}

/// Shutdown is one convergence path: the worker has stopped, so nothing can
/// move another PID into a cgroup while we reconcile it. Cleanup and the
/// STOPPING notification therefore belong here, not on the signal thread.
#[cfg_attr(not(feature = "systemd"), allow(unused_variables))]
fn finish_join(
    worker_handle: JoinHandle<(usize, Duration)>,
    saved_x3d_mode: Option<X3DMode>,
    is_systemd: bool,
) {
    match worker_handle.join() {
        Ok((count, duration)) => {
            info!("Summary:");
            info!(
                "{} processes processed, ran for {} seconds",
                count,
                format_elapsed(duration)
            );
        }
        Err(e) => error!("Worker thread panicked: {:?}", e),
    }
    crate::runtime::cleanup_cgroups_on_shutdown();
    #[cfg(feature = "systemd")]
    if is_systemd {
        let _ = sd_notify::notify(&[sd_notify::NotifyState::Stopping]);
    }
    restore_x3d(saved_x3d_mode, "on shutdown");
}

/// `HH:MM:SS.ffffff`, the shape `ananicy-cpp` prints its runtime in, so both
/// daemons' shutdown summaries can be compared at a glance.
fn format_elapsed(duration: Duration) -> String {
    let seconds = duration.as_secs();
    format!(
        "{:02}:{:02}:{:02}.{:06}",
        seconds / 3600,
        (seconds % 3600) / 60,
        seconds % 60,
        duration.subsec_micros()
    )
}

pub(crate) fn restore_x3d(saved_x3d_mode: Option<X3DMode>, reason: &str) {
    if let Some(mode) = saved_x3d_mode
        && ananicy_platform::x3d::set_driver_mode(mode)
    {
        info!("Restored X3D mode {}", reason);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recovery_scans_are_throttled() {
        let base = Instant::now();
        let throttle = RecoveryThrottle::new();
        assert!(throttle.due(base), "the first loss schedules a scan");
        assert!(!throttle.due(base + Duration::from_secs(59)));
        assert!(
            !throttle.due(base + Duration::from_secs(59)),
            "a repeated loss inside the window must not schedule another scan"
        );
        assert!(throttle.due(base + Duration::from_secs(60)));
    }

    #[test]
    fn elapsed_is_reported_as_hours_minutes_and_microseconds() {
        assert_eq!(format_elapsed(Duration::ZERO), "00:00:00.000000");
        assert_eq!(
            format_elapsed(Duration::from_micros(45_110_643)),
            "00:00:45.110643"
        );
        assert_eq!(
            format_elapsed(Duration::from_secs(3661) + Duration::from_micros(500_000)),
            "01:01:01.500000"
        );
    }
}
