use std::fmt::{Display, Formatter, Result};

use {
    std::{fs, io, path::Path, sync::Arc},
    tracing::{error, info, warn},
};

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum LogLevel {
    Trace,
    Debug,
    #[default]
    Info,
    Warn,
    Error,
    Critical,
}

impl LogLevel {
    fn parse_with_status(s: &str) -> (Self, bool) {
        match s.to_lowercase().as_str() {
            "trace" => (LogLevel::Trace, true),
            "debug" => (LogLevel::Debug, true),
            "info" => (LogLevel::Info, true),
            "warn" => (LogLevel::Warn, true),
            "error" => (LogLevel::Error, true),
            "critical" | "fatal" => (LogLevel::Critical, true),
            _ => (LogLevel::Info, false),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConfigDiagnostic {
    Info(String),
    Warn(String),
    Error(String),
}

impl ConfigDiagnostic {
    pub fn emit(&self) {
        match self {
            Self::Info(message) => info!("{}", message),
            Self::Warn(message) => warn!("{}", message),
            Self::Error(message) => error!("{}", message),
        }
    }
}

impl From<&LogLevel> for tracing::Level {
    fn from(val: &LogLevel) -> Self {
        match val {
            LogLevel::Trace => tracing::Level::TRACE,
            LogLevel::Debug => tracing::Level::DEBUG,
            LogLevel::Info => tracing::Level::INFO,
            LogLevel::Warn => tracing::Level::WARN,
            LogLevel::Error | LogLevel::Critical => tracing::Level::ERROR,
        }
    }
}

impl Display for LogLevel {
    fn fmt(&self, f: &mut Formatter<'_>) -> Result {
        match self {
            LogLevel::Trace => write!(f, "trace"),
            LogLevel::Debug => write!(f, "debug"),
            LogLevel::Info => write!(f, "info"),
            LogLevel::Warn => write!(f, "warn"),
            LogLevel::Error => write!(f, "error"),
            LogLevel::Critical => write!(f, "critical"),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ForeignCpuWeightPolicy {
    /// Keep writing `cpu.weight` to foreign cgroups silently (root can write,
    /// though systemd may overwrite the value on reload or property updates).
    Allow,
    /// Write `cpu.weight` best-effort and emit one warning per foreign cgroup
    /// path explaining that systemd owns it and may overwrite the value.
    #[default]
    Warn,
    /// Refuse to write `cpu.weight` outside the delegated cgroup subtree.
    Skip,
}

impl ForeignCpuWeightPolicy {
    fn parse_with_status(s: &str) -> (Self, bool) {
        match s.to_lowercase().as_str() {
            "allow" => (Self::Allow, true),
            "warn" => (Self::Warn, true),
            "skip" => (Self::Skip, true),
            _ => (Self::Warn, false),
        }
    }
}

impl Display for ForeignCpuWeightPolicy {
    fn fmt(&self, f: &mut Formatter<'_>) -> Result {
        match self {
            Self::Allow => write!(f, "allow"),
            Self::Warn => write!(f, "warn"),
            Self::Skip => write!(f, "skip"),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfigSnapshot {
    pub check_freq: u32,
    /// Whether to report the block devices whose I/O scheduler will not honour
    /// the `ioclass` and `ionice` a rule asks for. From the original Ananicy.
    pub check_disks_schedulers: bool,
    pub cgroup_load: bool,
    pub type_load: bool,
    pub rule_load: bool,
    pub apply_nice: bool,
    pub apply_latnice: bool,
    pub apply_ioclass: bool,
    pub apply_ionice: bool,
    pub apply_sched: bool,
    pub apply_oom_score_adj: bool,
    pub apply_cgroups: bool,
    pub apply_cpuset: bool,
    /// Whether a `nice` value is mirrored into the `cpu.weight` of the cgroup the
    /// process already belongs to. That write lands on a cgroup, not on a
    /// process, so it affects every other task in it; see the documentation.
    pub apply_cpu_weight_from_nice: bool,
    /// Policy for the nice → `cpu.weight` mirror when the target cgroup is
    /// outside the delegated v2 subtree (`allow`, `warn`, or `skip`).
    pub foreign_cgroup_cpu_weight_policy: ForeignCpuWeightPolicy,
    pub cgroup_realtime_workaround: bool,
    pub x3d_mode: String,
    pub log_applied_rule: bool,
    pub loglevel: LogLevel,
}

impl Default for ConfigSnapshot {
    fn default() -> Self {
        Self {
            check_freq: 60,
            check_disks_schedulers: true,
            cgroup_load: true,
            type_load: true,
            rule_load: true,
            apply_nice: true,
            apply_latnice: true,
            apply_ioclass: true,
            apply_ionice: true,
            apply_sched: true,
            apply_oom_score_adj: true,
            apply_cgroups: true,
            apply_cpuset: true,
            apply_cpu_weight_from_nice: true,
            foreign_cgroup_cpu_weight_policy: ForeignCpuWeightPolicy::default(),
            cgroup_realtime_workaround: true,
            x3d_mode: "auto".to_string(),
            log_applied_rule: false,
            loglevel: LogLevel::default(),
        }
    }
}

impl ConfigSnapshot {
    pub fn parse_file<P: AsRef<Path>>(path: P) -> io::Result<Self> {
        let (snapshot, diagnostics) = Self::parse_file_with_diagnostics(path)?;
        for diagnostic in &diagnostics {
            diagnostic.emit();
        }
        Ok(snapshot)
    }

    pub fn parse_file_with_diagnostics<P: AsRef<Path>>(
        path: P,
    ) -> io::Result<(Self, Vec<ConfigDiagnostic>)> {
        let content = fs::read_to_string(&path)?;
        let mut config = Self::default();
        let mut diagnostics = Vec::new();

        for line in content.lines() {
            let line = line.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }

            if let Some((key, value)) = line.split_once('=') {
                let key = key.trim();
                let value = value.trim();

                match key {
                    "check_freq" => {
                        // A zero interval is rejected rather than stored. The
                        // reference accepts it and then waits zero seconds, so
                        // `--manual-scanning` performs a full `/proc` walk in a
                        // tight loop — a core burner that looks like a working
                        // daemon. This daemon has always substituted 60 at the
                        // point of use; refusing the value says so at start-up,
                        // where an operator editing the file will see it.
                        match value.parse() {
                            Ok(0) => diagnostics.push(ConfigDiagnostic::Error(
                                "Invalid check_freq value: 0 (the full scan interval must be \
                                 at least 1 second)"
                                    .to_string(),
                            )),
                            Ok(freq) => config.check_freq = freq,
                            Err(_) => diagnostics.push(ConfigDiagnostic::Error(format!(
                                "Invalid check_freq value: {}",
                                value
                            ))),
                        }
                    }
                    "cgroup_load" => config.cgroup_load = value == "true",
                    "check_disks_schedulers" => config.check_disks_schedulers = value == "true",
                    "type_load" => config.type_load = value == "true",
                    "rule_load" => config.rule_load = value == "true",
                    "apply_nice" => config.apply_nice = value == "true",
                    "apply_latnice" => config.apply_latnice = value == "true",
                    "apply_ioclass" => config.apply_ioclass = value == "true",
                    "apply_ionice" => config.apply_ionice = value == "true",
                    "apply_sched" => config.apply_sched = value == "true",
                    "apply_oom_score_adj" => config.apply_oom_score_adj = value == "true",
                    "apply_cgroup" => config.apply_cgroups = value == "true",
                    "apply_cpuset" => config.apply_cpuset = value == "true",
                    "apply_cpu_weight_from_nice" => {
                        config.apply_cpu_weight_from_nice = value == "true"
                    }
                    "foreign_cgroup_cpu_weight_policy" => {
                        let (policy, valid) = ForeignCpuWeightPolicy::parse_with_status(value);
                        config.foreign_cgroup_cpu_weight_policy = policy;
                        if !valid {
                            diagnostics.push(ConfigDiagnostic::Warn(format!(
                                "Unknown foreign_cgroup_cpu_weight_policy '{}', falling back to warn",
                                value
                            )));
                        }
                    }
                    "cgroup_realtime_workaround" => {
                        config.cgroup_realtime_workaround = value == "true"
                    }
                    "x3d_mode" => config.x3d_mode = value.to_string(),
                    "log_applied_rule" => config.log_applied_rule = value == "true",
                    "loglevel" => {
                        let (level, valid) = LogLevel::parse_with_status(value);
                        config.loglevel = level;
                        if !valid {
                            diagnostics.push(ConfigDiagnostic::Warn(format!(
                                "Unknown loglevel '{}', falling back to info",
                                value
                            )));
                        }
                    }
                    _ => diagnostics.push(ConfigDiagnostic::Warn(format!(
                        "Unknown config key: {}",
                        key
                    ))),
                }
            }
        }

        Ok((config, diagnostics))
    }

    pub fn to_config_string(&self) -> String {
        format!(
            "# Generated by ananicy-rs\n\
            apply_nice={}\n\
            apply_sched={}\n\
            apply_ionice={}\n\
            apply_oom_score_adj={}\n\
            apply_latnice={}\n\
            log_applied_rule={}\n\
            cgroup_load={}\n\
            type_load={}\n\
            rule_load={}\n\
            cgroup_realtime_workaround={}\n\
            apply_cgroup={}\n\
            apply_cpuset={}\n\
            apply_cpu_weight_from_nice={}\n\
            foreign_cgroup_cpu_weight_policy={}\n\
            x3d_mode={}\n\
            loglevel={}\n\
            check_freq={}\n\
            check_disks_schedulers={}\n",
            self.apply_nice,
            self.apply_sched,
            self.apply_ionice,
            self.apply_oom_score_adj,
            self.apply_latnice,
            self.log_applied_rule,
            self.cgroup_load,
            self.type_load,
            self.rule_load,
            self.cgroup_realtime_workaround,
            self.apply_cgroups,
            self.apply_cpuset,
            self.apply_cpu_weight_from_nice,
            self.foreign_cgroup_cpu_weight_policy,
            self.x3d_mode,
            self.loglevel,
            self.check_freq,
            self.check_disks_schedulers
        )
    }
}

/// Thread-safe configuration manager
pub struct Config {
    snapshot: arc_swap::ArcSwap<ConfigSnapshot>,
}

impl Config {
    pub fn new(snapshot: ConfigSnapshot) -> Self {
        Self {
            snapshot: arc_swap::ArcSwap::from_pointee(snapshot),
        }
    }

    pub fn load_file<P: AsRef<Path>>(path: P, latnice_supported: bool) -> io::Result<Self> {
        let (config, diagnostics) = Self::load_file_with_diagnostics(path, latnice_supported)?;
        for diagnostic in &diagnostics {
            diagnostic.emit();
        }
        Ok(config)
    }

    pub fn load_file_with_diagnostics<P: AsRef<Path>>(
        path: P,
        latnice_supported: bool,
    ) -> io::Result<(Self, Vec<ConfigDiagnostic>)> {
        let path = path.as_ref();
        let mut diagnostics = Vec::new();
        let mut snapshot = match ConfigSnapshot::parse_file_with_diagnostics(path) {
            Ok((snapshot, parse_diagnostics)) => {
                diagnostics.extend(parse_diagnostics);
                snapshot
            }
            Err(ref e) if e.kind() == io::ErrorKind::NotFound => {
                diagnostics.push(ConfigDiagnostic::Info(format!(
                    "Configuration file {} does not exist; using defaults",
                    path.display()
                )));
                let mut snapshot = ConfigSnapshot::default();
                if !latnice_supported {
                    snapshot.apply_latnice = false;
                }

                let config_string = snapshot.to_config_string();
                diagnostics.push(ConfigDiagnostic::Info(format!(
                    "Default config:\n{}",
                    config_string
                )));
                diagnostics.push(ConfigDiagnostic::Info(format!(
                    "Writing default config to {}",
                    path.display()
                )));

                if let Some(parent) = path.parent()
                    && !parent.exists()
                    && let Err(create_err) = fs::create_dir_all(parent)
                {
                    diagnostics.push(ConfigDiagnostic::Error(format!(
                        "Cannot create config directory {}: {}",
                        parent.display(),
                        create_err
                    )));
                }

                if let Err(write_err) = fs::write(path, config_string) {
                    diagnostics.push(ConfigDiagnostic::Error(format!(
                        "Cannot write config to {}: {}",
                        path.display(),
                        write_err
                    )));
                }
                snapshot
            }
            Err(e) => return Err(e),
        };

        if !latnice_supported {
            snapshot.apply_latnice = false;
        }
        Ok((Self::new(snapshot), diagnostics))
    }

    pub fn get(&self) -> arc_swap::Guard<Arc<ConfigSnapshot>> {
        self.snapshot.load()
    }

    pub fn reload_file<P: AsRef<Path>>(&self, path: P, latnice_supported: bool) -> io::Result<()> {
        let diagnostics = self.reload_file_with_diagnostics(path, latnice_supported)?;
        for diagnostic in &diagnostics {
            diagnostic.emit();
        }
        Ok(())
    }

    pub fn reload_file_with_diagnostics<P: AsRef<Path>>(
        &self,
        path: P,
        latnice_supported: bool,
    ) -> io::Result<Vec<ConfigDiagnostic>> {
        let (mut snapshot, diagnostics) = ConfigSnapshot::parse_file_with_diagnostics(path)?;
        if !latnice_supported {
            snapshot.apply_latnice = false;
        }
        self.snapshot.store(Arc::new(snapshot));
        Ok(diagnostics)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_snapshot_enables_the_whole_daemon() {
        let config = ConfigSnapshot::default();
        assert_eq!(config.check_freq, 60);
        assert!(
            config.check_disks_schedulers,
            "the original Ananicy shipped the check enabled"
        );
        assert_eq!(config.x3d_mode, "auto");
        assert!(config.apply_nice);
        assert!(config.apply_latnice);
        assert!(config.apply_sched);
        assert!(config.apply_ioclass);
        assert!(config.apply_ionice);
        assert!(config.apply_oom_score_adj);
        assert!(config.apply_cgroups);
        assert!(config.apply_cpuset);
        assert!(config.apply_cpu_weight_from_nice);
        assert_eq!(
            config.foreign_cgroup_cpu_weight_policy,
            ForeignCpuWeightPolicy::Warn
        );
        assert!(config.cgroup_load);
        assert!(config.type_load);
        assert!(config.rule_load);
        assert!(config.cgroup_realtime_workaround);
        assert!(!config.log_applied_rule);
        assert_eq!(config.loglevel, LogLevel::Info);
    }

    #[test]
    fn load_writes_defaults_if_missing() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("missing.conf");
        let _config = Config::load_file(&path, true).unwrap();
        assert!(
            path.exists(),
            "load_file should write default config if it doesn't exist"
        );
        let content = fs::read_to_string(&path).unwrap();
        assert!(content.contains("cgroup_realtime_workaround=true"));
    }

    #[test]
    fn load_writes_defaults_into_a_missing_directory() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("nested/deeper/ananicy.conf");

        Config::load_file(&path, true).unwrap();

        assert!(path.exists());
    }

    #[test]
    fn generated_defaults_honour_an_unsupported_latnice() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("missing.conf");

        let (config, diagnostics) = Config::load_file_with_diagnostics(&path, false).unwrap();

        assert!(!config.get().apply_latnice);
        assert!(
            config.get().apply_nice,
            "the other flags keep their default"
        );
        assert!(
            diagnostics.iter().any(|d| matches!(
                d,
                ConfigDiagnostic::Info(message) if message.contains("does not exist")
            )),
            "falling back to defaults is reported: {diagnostics:?}"
        );
        let written = fs::read_to_string(&path).unwrap();
        assert!(
            written.contains("apply_latnice=false"),
            "the generated file must not request an unsupported attribute: {written}"
        );
    }

    #[test]
    fn reload_disables_latnice_if_unsupported() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("reload.conf");
        fs::write(&path, "apply_latnice=true\n").unwrap();

        let config = Config::load_file(&path, true).unwrap();
        assert!(config.get().apply_latnice);

        // Reload but simulate kernel not supporting latnice anymore
        config.reload_file(&path, false).unwrap();
        assert!(
            !config.get().apply_latnice,
            "Reload should disable apply_latnice if unsupported"
        );
    }

    #[test]
    fn loglevel_parsing_is_case_insensitive_and_knows_legacy_aliases() {
        for (input, expected) in [
            ("trace", LogLevel::Trace),
            ("DEBUG", LogLevel::Debug),
            ("Info", LogLevel::Info),
            ("warn", LogLevel::Warn),
            ("error", LogLevel::Error),
            ("critical", LogLevel::Critical),
            ("CRITICAL", LogLevel::Critical),
            ("fatal", LogLevel::Critical),
            ("FATAL", LogLevel::Critical),
        ] {
            assert_eq!(LogLevel::parse_with_status(input), (expected, true));
        }
    }

    #[test]
    fn unknown_loglevel_falls_back_to_info_and_is_reported() {
        assert_eq!(
            LogLevel::parse_with_status("unknown_level"),
            (LogLevel::Info, false)
        );
        assert_eq!(
            LogLevel::parse_with_status(""),
            (LogLevel::Info, false),
            "an empty value is not a valid level"
        );
    }

    #[test]
    fn loglevel_display_round_trips_through_the_parser() {
        for level in [
            LogLevel::Trace,
            LogLevel::Debug,
            LogLevel::Info,
            LogLevel::Warn,
            LogLevel::Error,
            LogLevel::Critical,
        ] {
            let (parsed, valid) = LogLevel::parse_with_status(&level.to_string());
            assert!(valid, "{level} must be parseable");
            assert_eq!(parsed, level);
        }
    }
}
