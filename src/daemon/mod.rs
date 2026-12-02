// Daemon mode module
//
// Provides background data collection with:
// - Daemonize (fork + setsid)
// - Signal handling (SIGTERM graceful exit)
// - PID file management
// - Pub-Sub task scheduling with time budgeting
// - PMU hotspot profiling
// - Rotating file storage

// Format placeholders and reserved interfaces keep these quiet in normal
// builds; use `make dead-code` to audit dead code explicitly.
#![allow(dead_code)]
#![allow(unused_imports)]

// --- Sub-modules: internal implementation ---
pub mod component;
pub mod config;
mod dryrun;
pub(crate) mod mapping;
mod process;
mod runtime;
mod status;
mod util;
pub mod writer;

// --- Sub-modules: domain components ---
#[cfg(feature = "module")]
pub mod module;
#[cfg(feature = "pmu")]
pub mod pmu;
pub mod scheduler;
#[cfg(feature = "timeline")]
pub mod timeline;
#[cfg(feature = "trigger")]
pub mod trigger;

// --- Re-exports: public API for daemon module ---
pub use component::DaemonComponent;
pub use config::{DaemonConfig, load_toml_config};
pub use dryrun::run_dryrun;
#[cfg(feature = "module")]
pub use module::replay::run_replay_with_markers;
pub use runtime::start_daemon;
pub use status::{StopMode, daemon_status, stop_daemon};

// ============================================================================
// StatusReporter trait — unified interface for daemon status contributions
// ============================================================================

/// Trait for daemon subsystems that contribute to `daemon status` output.
///
/// Each feature-gated subsystem implements this trait so that `daemon status`
/// can print config sections, runtime stats, and file details without
/// knowing about individual subsystems.
pub trait StatusReporter {
    /// Print the TOML config section(s) for this subsystem.
    fn print_toml_config(&self, toml: &config::DaemonTomlConfig);

    /// Print runtime statistics. Return true if anything was printed.
    fn print_runtime_stats(&self, output_dir: &str, uptime_secs: u64, pid: i32) -> bool;

    /// Print details for a single data file, if this subsystem owns it.
    /// Return true if the file was handled.
    fn print_file_details(&self, path: &std::path::Path, name: &str) -> bool;
}

/// Create the status reporter for each compiled-in subsystem.
///
/// Keep the cfg gates in this single factory so callers stay feature-agnostic.
#[cfg_attr(
    not(any(
        feature = "module",
        feature = "pmu",
        feature = "trigger",
        feature = "timeline"
    )),
    allow(unused_mut)
)]
pub(crate) fn create_status_reporters() -> Vec<Box<dyn StatusReporter>> {
    let mut reporters: Vec<Box<dyn StatusReporter>> = Vec::new();

    #[cfg(feature = "module")]
    reporters.push(Box::new(module::StatusReporterImpl));
    #[cfg(feature = "pmu")]
    reporters.push(Box::new(pmu::StatusReporterImpl));
    #[cfg(feature = "trigger")]
    reporters.push(Box::new(trigger::StatusReporterImpl));
    #[cfg(feature = "timeline")]
    reporters.push(Box::new(timeline::taskstate::StatusReporterImpl));

    reporters
}

// --- Component registry: feature-gated section renderers (legacy, migrating to StatusReporter) ---
//
//
pub(crate) fn print_extra_toml_sections(toml: &config::DaemonTomlConfig) {
    for reporter in create_status_reporters() {
        reporter.print_toml_config(toml);
    }
}

/// Print runtime statistics from all compiled-in subsystems.
pub(crate) fn print_runtime_stats(output_dir: &str, uptime_secs: u64, pid: i32) {
    let mut printed = false;
    for reporter in create_status_reporters() {
        if reporter.print_runtime_stats(output_dir, uptime_secs, pid) && !printed {
            println!();
            printed = true;
        }
    }
}

/// Print file details for a single data file from all compiled-in subsystems.
///
/// Returns true if any subsystem handled the file.
pub(crate) fn print_file_details(path: &std::path::Path, name: &str) -> bool {
    create_status_reporters()
        .iter()
        .any(|r| r.print_file_details(path, name))
}

/// Collect every daemon component declared by the active feature set.
///
/// Order is significant: components are started in this order and stopped
/// in reverse. Keeping the registry centralised here is the only place
/// where component-related `#[cfg]` gates appear in daemon's public flow.
pub(crate) fn collect_components(
    config: &DaemonConfig,
) -> anyhow::Result<Vec<Box<dyn DaemonComponent>>> {
    #[allow(unused_mut)]
    let mut components: Vec<Box<dyn DaemonComponent>> = Vec::new();

    #[cfg(feature = "pmu")]
    if let Some(c) = pmu::build(config)? {
        components.push(c);
    }
    #[cfg(feature = "timeline")]
    if let Some(c) = timeline::taskstate::build(config)? {
        components.push(c);
    }
    #[cfg(feature = "trigger")]
    if let Some(c) = trigger::build(config)? {
        components.push(c);
    }
    #[cfg(feature = "module")]
    if let Some(c) = module::build(config)? {
        components.push(c);
    }
    let _ = config;

    Ok(components)
}
