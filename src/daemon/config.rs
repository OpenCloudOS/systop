// Daemon configuration types and parsing
//
// All config structs (DaemonConfig, PmuConfig, TOML config)
// and helper functions for loading and parsing configuration.

use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

#[cfg(feature = "module")]
pub use super::module::config::{ModuleConfig, ModuleTomlConfig};
#[cfg(feature = "pmu")]
pub use super::pmu::config::{PmuConfig, PmuTomlConfig, RingReaderMode, resolve_pmu_config};
#[cfg(feature = "trigger")]
pub use super::trigger::{TriggerConfig, TriggerTomlConfig};

pub use crate::collector::sysfs::parse_cpu_set;

/// Daemon configuration parsed from CLI arguments
#[derive(Debug, Clone, Serialize)]
pub struct DaemonConfig {
    /// PID file path
    pub pid_file: PathBuf,
    /// Whether to run in foreground (skip daemonize)
    pub foreground: bool,
    /// Clean existing data files in the output directory before starting.
    pub clean: bool,
    /// Output directory for data files
    pub output_dir: PathBuf,
    /// Log level filter string (default: "info")
    pub log_level: String,
    /// Log directory path (None = log to stderr)
    pub log_dir: Option<PathBuf>,
    /// Path to the TOML config file used to start the daemon
    pub config_file: Option<PathBuf>,
    /// Module data collection configuration
    #[cfg(feature = "module")]
    pub module_config: Option<ModuleConfig>,
    /// PMU profiling config (None if disabled)
    #[cfg(feature = "pmu")]
    pub pmu_config: Option<PmuConfig>,
    /// Trigger subsystem config (None if trigger is disabled)
    #[cfg(feature = "trigger")]
    pub trigger_config: Option<TriggerConfig>,
    #[cfg(feature = "timeline")]
    pub taskstate_config: Option<super::timeline::taskstate::config::TaskstateConfig>,
}

/// TOML configuration file structure for daemon mode.
///
/// Config is organized into sections for readability:
/// - `[common]`  — global daemon settings (intervals, output, logging, etc.)
/// - `[module]`  — module data collection (which modules, per-module intervals)
/// - `[pmu]`     — PMU profiling (sampling frequency, event, rotation)
/// - `[trigger]` — eBPF trigger / alerting rules
///
/// All fields are optional — CLI arguments take precedence over config file values,
/// and config file values take precedence over built-in defaults.
#[derive(Debug, Deserialize, Default)]
#[serde(default, deny_unknown_fields)]
pub struct DaemonTomlConfig {
    /// Common / global daemon settings
    pub common: Option<CommonTomlConfig>,

    /// Module data collection settings
    #[cfg(feature = "module")]
    pub module: Option<ModuleTomlConfig>,

    /// PMU profiling configuration
    #[cfg(feature = "pmu")]
    pub pmu: Option<PmuTomlConfig>,

    /// eBPF trigger (alerting) configuration
    #[cfg(feature = "trigger")]
    pub trigger: Option<TriggerTomlConfig>,
    #[cfg(feature = "timeline")]
    pub timeline: Option<super::timeline::taskstate::config::TaskstateTomlConfig>,
    #[cfg(not(feature = "timeline"))]
    pub timeline: Option<toml::Table>,
}

/// Helper methods for convenient field access across sections.
impl DaemonTomlConfig {
    pub fn common(&self) -> Option<&CommonTomlConfig> {
        self.common.as_ref()
    }

    #[cfg(feature = "module")]
    pub fn module(&self) -> Option<&ModuleTomlConfig> {
        self.module.as_ref()
    }

    #[cfg(feature = "pmu")]
    pub fn pmu(&self) -> Option<&PmuTomlConfig> {
        self.pmu.as_ref()
    }
}

impl DaemonConfig {
    #[cfg(feature = "module")]
    pub fn has_modules(&self) -> bool {
        self.module_config
            .as_ref()
            .is_some_and(|config| !config.modules.is_empty())
    }

    #[cfg(feature = "pmu")]
    pub fn has_pmu(&self) -> bool {
        self.pmu_config.is_some()
    }

    #[cfg(feature = "module")]
    pub fn module_config(&self) -> Option<&ModuleConfig> {
        self.module_config.as_ref()
    }

    #[cfg(feature = "pmu")]
    pub fn pmu_config(&self) -> Option<&PmuConfig> {
        self.pmu_config.as_ref()
    }

    #[cfg(feature = "trigger")]
    pub fn trigger_config(&self) -> Option<&TriggerConfig> {
        self.trigger_config.as_ref()
    }

    /// A CLI `true` wins; otherwise fall back to the TOML flag or the default.
    fn merge_flag(cli: bool, toml: Option<bool>, default: bool) -> bool {
        if cli { true } else { toml.unwrap_or(default) }
    }

    pub fn from_toml(toml: &DaemonTomlConfig, options: DaemonStartOptions) -> Result<Self> {
        #[cfg(not(feature = "timeline"))]
        anyhow::ensure!(
            toml.timeline
                .as_ref()
                .and_then(|table| table.get("enabled"))
                .is_none_or(|enabled| enabled.as_bool() == Some(false)),
            "timeline is not compiled in; rebuild with --features timeline"
        );
        let output_dir = toml
            .common()
            .and_then(|c| c.output_dir.as_ref())
            .map(PathBuf::from)
            .unwrap_or(options.default_output_dir);

        let foreground = Self::merge_flag(
            options.foreground,
            toml.common().and_then(|c| c.foreground),
            false,
        );
        let clean = Self::merge_flag(options.clean, toml.common().and_then(|c| c.clean), false);

        #[cfg(feature = "pmu")]
        let pmu_config = resolve_pmu_config(toml, &output_dir)?;
        #[cfg(feature = "timeline")]
        let taskstate_config =
            super::timeline::taskstate::config::resolve(toml.timeline.as_ref(), &output_dir)?;
        #[cfg(feature = "timeline")]
        if taskstate_config.is_some() {
            let pmu = pmu_config
                .as_ref()
                .context("timeline requires [pmu].enabled = true")?;
            anyhow::ensure!(
                pmu.mmap_events,
                "timeline requires [pmu].mmap_events = true"
            );
        }

        Ok(Self {
            #[cfg(feature = "timeline")]
            taskstate_config,
            #[cfg(feature = "module")]
            module_config: resolve_module_config(toml),
            pid_file: options.pid_file,
            foreground,
            clean,
            #[cfg(feature = "pmu")]
            pmu_config,
            #[cfg(feature = "trigger")]
            trigger_config: resolve_trigger_config(toml.trigger.as_ref(), &output_dir),
            output_dir,
            log_level: toml
                .common()
                .and_then(|c| c.log_level.clone())
                .unwrap_or_else(|| "info".to_string()),
            log_dir: toml
                .common()
                .and_then(|c| c.log_dir.as_ref().map(PathBuf::from)),
            config_file: Some(
                std::fs::canonicalize(&options.config_path)
                    .unwrap_or_else(|_| options.config_path.clone()),
            ),
        })
    }
}

pub struct DaemonStartOptions {
    pub config_path: PathBuf,
    pub pid_file: PathBuf,
    pub foreground: bool,
    pub clean: bool,
    pub default_output_dir: PathBuf,
}

#[cfg(feature = "module")]
fn resolve_module_config(toml: &DaemonTomlConfig) -> Option<ModuleConfig> {
    // Delegate to the canonical resolver so defaults live in exactly one
    // place (this used to be a verbatim copy that drifted over time).
    crate::daemon::module::config::resolve_module_config(toml)
}

#[cfg(feature = "trigger")]
fn resolve_trigger_config(
    toml: Option<&TriggerTomlConfig>,
    output_dir: &Path,
) -> Option<TriggerConfig> {
    let toml = toml?;
    if !toml.enabled.unwrap_or(false) {
        return None;
    }

    let rule_names: Vec<String> = toml
        .rules
        .as_ref()?
        .iter()
        .filter(|r| r.enabled.unwrap_or(true))
        .map(|r| r.name.clone())
        .collect();
    if rule_names.is_empty() {
        return None;
    }

    let output = toml
        .output
        .as_ref()
        .map(PathBuf::from)
        .unwrap_or_else(|| output_dir.join("trigger.log"));
    let max_size = toml
        .max_size
        .as_ref()
        .and_then(|s| super::trigger::parse_size_string(s).ok())
        .unwrap_or(10 * 1024 * 1024);
    let rules = rule_names
        .iter()
        .map(|name| {
            let toml_rule = toml
                .rules
                .as_ref()
                .and_then(|rules| rules.iter().find(|r| r.name == *name));
            super::trigger::TriggerRuleConfig {
                name: name.clone(),
                enabled: true,
                threshold_us: toml_rule.and_then(|r| r.threshold_us).or(Some(10_000)),
                filter_comm: toml_rule.and_then(|r| r.filter_comm.clone()),
                exclude_comm: toml_rule.and_then(|r| r.exclude_comm.clone()),
                rate_limit: toml_rule.and_then(|r| r.rate_limit),
                script: toml_rule.and_then(|r| r.script.as_ref()).map(PathBuf::from),
                syscall_ids: toml_rule
                    .and_then(|r| r.syscall_ids.clone())
                    .filter(|v| !v.is_empty()),
            }
        })
        .collect();

    Some(TriggerConfig {
        output,
        max_size,
        max_files: toml.max_files.unwrap_or(5),
        rate_limit: toml.rate_limit.unwrap_or(100),
        script: toml.script.as_ref().map(PathBuf::from),
        script_timeout_sec: toml.script_timeout_sec.unwrap_or(10),
        script_max_concurrent: toml.script_max_concurrent.unwrap_or(4),
        rules,
    })
}

/// `[common]` section — global daemon settings.
#[derive(Debug, Deserialize, Default)]
#[serde(default)]
pub struct CommonTomlConfig {
    /// Output directory for data files
    pub output_dir: Option<String>,
    /// Maximum collection time per cycle in microseconds (10~1000)
    pub max_collect_time_us: Option<u64>,
    /// Run in foreground (don't daemonize)
    pub foreground: Option<bool>,
    /// Log level (error, warn, info, debug, trace)
    pub log_level: Option<String>,
    /// Log directory (when set, logs are written to files instead of stderr)
    pub log_dir: Option<String>,
    /// Clean existing data files in the output directory before starting
    pub clean: Option<bool>,
    /// Hard upper bound on mimalloc's total arena memory, in MiB.
    ///
    /// When set (> 0) the daemon pre-reserves one arena per NUMA node,
    /// splits this budget equally across nodes, and sets mimalloc's
    /// `disallow_os_alloc`, so the allocator can never request more OS
    /// memory than reserved. WARNING: if the live working set exceeds
    /// the budget, allocations fail and — with `panic = "abort"` — the
    /// daemon exits. Size it with headroom above
    /// the observed steady-state RSS. `0`/unset = no hard cap.
    ///
    /// Incompatible with `[pmu].live_dwarf_unwind = true`: DWARF unwind
    /// allocates per-sample stack copies and callchain storage, which can
    /// exceed the budget and abort the daemon. When live DWARF unwind is
    /// enabled this cap is ignored automatically.
    pub arena_max_mb: Option<u64>,
}

/// Parse a CPU set string like "1,3,4,9-16" into a sorted Vec of CPU IDs.
///
/// Supported formats:
///   - Single CPU:  "3"        → [3]
///   - List:        "1,3,4"    → [1, 3, 4]
///   - Range:       "9-16"     → [9, 10, 11, 12, 13, 14, 15, 16]
///   - Mixed:       "1,3,4,9-16" → [1, 3, 4, 9, 10, 11, 12, 13, 14, 15, 16]

/// Load and parse a TOML configuration file.
pub fn load_toml_config(path: &Path) -> Result<DaemonTomlConfig> {
    let content = fs::read_to_string(path)
        .with_context(|| format!("failed to read config file: {:?}", path))?;
    let config: DaemonTomlConfig = toml::from_str(&content)
        .map_err(|error| anyhow::anyhow!("failed to parse config file {:?}: {}", path, error))?;
    Ok(config)
}

#[cfg(all(test, not(feature = "timeline")))]
mod timeline_feature_tests {
    use super::*;

    #[test]
    fn rejects_timeline_when_feature_is_unavailable() {
        let config = toml::from_str("[timeline]\nenabled=true\ntarget_pids=[1]").unwrap();
        let error = DaemonConfig::from_toml(
            &config,
            DaemonStartOptions {
                config_path: "test.toml".into(),
                pid_file: "test.pid".into(),
                foreground: true,
                clean: false,
                default_output_dir: "test-output".into(),
            },
        )
        .unwrap_err();
        assert!(error.to_string().contains("timeline is not compiled in"));
    }
}

#[cfg(test)]
mod merge_flag_tests {
    use super::DaemonConfig;

    #[test]
    fn cli_true_wins_then_toml_then_default() {
        assert!(DaemonConfig::merge_flag(true, Some(false), false));
        assert!(DaemonConfig::merge_flag(true, None, false));
        assert!(!DaemonConfig::merge_flag(false, Some(false), true));
        assert!(DaemonConfig::merge_flag(false, Some(true), false));
        assert!(DaemonConfig::merge_flag(false, None, true));
        assert!(!DaemonConfig::merge_flag(false, None, false));
    }
}
