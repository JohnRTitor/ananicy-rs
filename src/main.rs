#[cfg(not(any(feature = "bpf", feature = "netlink")))]
compile_error!("At least one event source feature ('bpf' or 'netlink') must be enabled.");

/// Serializes binary-level tests that replace the process-global cgroup manager
/// or swap rule/config state. Two different locks here used to let them race.
#[cfg(test)]
pub(crate) static TEST_CGROUP_STATE_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

use {
    ananicy_core::{process::Process, rules::SharedRules},
    ananicy_platform::LinuxPlatform,
    std::process::{exit, id},
    tracing::{debug, info},
};

use {
    cli::{Args, Commands},
    std::sync::{Arc, atomic::AtomicBool, mpsc},
    tracing::{error, warn},
};

mod cli;
mod debug;
mod disks;
mod dump;
mod ipc;
mod memstats;
mod monitor;
mod panics;
mod runtime;
mod signals;
mod startup;
mod systemd;

fn main() {
    panics::install();
    let args = Args::parse();
    let systemd_mode = systemd::resolve(
        args.systemd_request(),
        systemd::SystemdEnvironment::from_process(),
    );
    // The systemd integration (sd_notify, journald logging) is only linked in
    // when the `systemd` cargo feature is enabled.
    let systemd_supported = cfg!(feature = "systemd");
    let is_systemd = systemd_supported && systemd_mode.is_enabled();
    let systemd_status = if systemd_supported {
        systemd_mode.description()
    } else {
        "disabled (built without the `systemd` feature)"
    };
    // Force trace-level logging for the whole `debug` action before
    // dispatching to a sub-action so the debug module's diagnostics
    // are actually emitted.
    let force_trace = matches!(args.command, Some(Commands::Debug { .. }));

    let (config_path, config_dir_path) = startup::resolve_config_paths(&args);

    let (config, config_err, config_diagnostics, latnice_supported) =
        startup::load_config(&config_path);

    let log_reload_handle = match startup::init_logging(
        config.get().loglevel.clone(),
        args.verbose,
        force_trace,
        is_systemd,
    ) {
        Ok(handle) => handle,
        Err(e) => {
            eprintln!("Failed to initialize logging: {}", e);
            exit(1);
        }
    };
    let log_level_override =
        startup::log_level_override(&config.get().loglevel, args.verbose, force_trace);

    debug!("Systemd integration: {}", systemd_status);

    startup::log_config(&config, config_err, &config_diagnostics, latnice_supported);

    if args.force_remove_semaphore {
        ipc::force_remove_semaphore();
    }

    if args.reload {
        ipc::request_reload();
    }

    if args.daemon && !is_systemd {
        warn!("Daemon mode requested but not fully implemented. Running in foreground.");
    }

    info!("Ananicy Rs {}", env!("CARGO_PKG_VERSION"));

    // Detection only: the X3D driver mode is a persistent kernel setting, so it
    // is applied further down, once the daemon has committed to running.
    let aliases = startup::load_topology_aliases();
    let rules_obj = startup::load_rules(config.clone(), &config_dir_path);

    if let Some(Commands::Dump { sub_action }) = &args.command {
        dump::run(sub_action, &rules_obj);
        return;
    }

    // Like `dump`, the `debug` action runs after config/rules
    // initialization but exits before the root check and daemon startup.
    if let Some(Commands::Debug { sub_action }) = &args.command {
        debug::run(
            sub_action
                .as_ref()
                .expect("a `debug` without a sub-action is refused while parsing"),
            systemd_status,
        );
        return;
    }

    match &args.command {
        Some(Commands::Start) => info!("Starting ananicy-rs daemon"),
        Some(Commands::Unknown(action)) => {
            error!("Unknown action requested: {}", action);
            exit(1);
        }
        _ => return,
    }

    if rustix::process::getuid().as_raw() != 0 {
        error!("This program must be run as root");
        exit(1);
    }

    // Before anything is built on top of them, so the figure below is the rule
    // set's own cost and not this process' plus the event sources'.
    memstats::report("loading the rules");

    let _ipc_guard = match ipc::check_singleton() {
        Ok(guard) => guard,
        Err(e) => {
            error!("IPC Singleton check failed: {}", e);
            exit(1);
        }
    };

    let (tx, rx) = mpsc::channel::<Process>();
    // Shared between the worker, which reads it for every process, and the signal
    // handler, which replaces it on `SIGUSR1`. That is what lets `--reload` pick
    // up rule changes without a restart.
    let rules = SharedRules::new(rules_obj);
    let platform = Arc::new(LinuxPlatform::new());
    let shutdown_flag = Arc::new(AtomicBool::new(false));

    if args.manual_scanning {
        info!(
            "Manual scanning flag set; lowering Ananicy nice value to 19 \
             (periodic refresh runs regardless)."
        );
        // The main thread's TID is its PID. An empty slice would make
        // set_priority iterate nothing and return Ok without a syscall.
        // Run before spawning daemon threads so they inherit the nice value.
        let pid = id() as i32;
        let _ = ananicy_platform::priority::set_priority(pid, &[pid], 19);
        info!("Checking frequency set to {}", config.get().check_freq);
    }

    if let Err(e) = signals::install(
        signals::Reload::new(
            config.clone(),
            config_path.clone(),
            config_dir_path.clone(),
            rules.clone(),
            log_reload_handle,
            log_level_override,
        ),
        shutdown_flag.clone(),
        tx.clone(),
    ) {
        error!("Failed to install signal handlers: {}", e);
        error!(
            "Without them `systemctl reload` would terminate this daemon, and a \
             stop would skip the clean shutdown. Refusing to start."
        );
        ipc::unlink_singleton();
        exit(1);
    }

    // Every exit path above this line leaves the machine as it was; from here on
    // the daemon owns the X3D mode and restores it on the way out.
    let saved_x3d_mode = startup::apply_x3d_mode(&config);

    // Only the running daemon has use for this, so `dump` and `debug` skip it —
    // the same place the original Ananicy ran its version of the check.
    disks::check_disk_schedulers_if_enabled(config.get().check_disks_schedulers);

    if args.memory_stats {
        memstats::start_periodic(shutdown_flag.clone());
    }

    runtime::run(
        config.clone(),
        rules,
        platform,
        aliases,
        runtime::ProcessEvents {
            rx,
            tx,
            shutdown: shutdown_flag,
        },
        runtime::RunOptions {
            manual_scanning: args.manual_scanning,
            cgroup_realtime_workaround: config.get().cgroup_realtime_workaround,
            bpf_min_us: args.bpf_min_us,
            is_systemd,
            saved_x3d_mode,
            benchmark: args.benchmark,
            benchmark_count: args.benchmark_count,
            verbose: args.verbose,
        },
    );
}
