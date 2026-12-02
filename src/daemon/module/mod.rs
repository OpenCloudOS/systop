// Module data collection pipeline
//
// Contains:
// - async_io: buffered file writer (core I/O primitive)
// - storage: rotating file storage with age-based cleanup
// - recorder: binary data recorder (serializes module snapshots)
// - player: data player for replay (reads recorded files)
// - process_collector: daemon-mode process data collector

pub mod block;
pub mod config;
pub mod markers;
pub mod pipeline;
pub mod player;
pub mod process_collector;
pub mod recorder;
pub mod replay;
pub(crate) mod runtime;
pub mod storage;

use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};

use self::config::ModuleConfig;
use super::StatusReporter;
use super::component::DaemonComponent;
use super::config::{DaemonConfig, DaemonTomlConfig};

/// Return the only data file written into a test storage directory.
#[cfg(test)]
pub(crate) fn single_file_in(dir: &Path) -> PathBuf {
    fs::read_dir(dir)
        .expect("readdir")
        .next()
        .expect("one file")
        .expect("entry")
        .path()
}

// ============================================================================
// ModuleHost — Module daemon component
// ============================================================================

/// Module daemon component — owns the main collection loop.
///
/// `run()` blocks the daemon's main thread executing `runtime::run_loop`
/// until `RUNNING` flips false. `start()` and `stop()` are no-ops because
/// the loop owns its lifetime within `run()`.
pub struct ModuleHost {
    module_config: ModuleConfig,
    /// Data output directory, re-checked by the preflight write probe.
    output_dir: PathBuf,
}

impl DaemonComponent for ModuleHost {
    fn name(&self) -> &'static str {
        "module"
    }

    /// Confirm the data directory can actually receive data BEFORE
    /// daemonize().
    ///
    /// A full disk must abort startup while stderr still reaches the
    /// terminal: in background mode stdio is redirected to /dev/null once
    /// daemonize() runs, and in foreground mode the "Daemon started"
    /// banner is already on screen by the time the recorder thread hits
    /// its first ENOSPC. Creating a file alone does not allocate a data
    /// block, so the probe writes and fsyncs a full page.
    fn preflight(&mut self) -> Result<()> {
        probe_storage_writable(&self.output_dir)
    }

    fn run(&mut self, config: &DaemonConfig) -> Result<()> {
        runtime::run_loop(config, &self.module_config)
    }
}

/// Verify that `output_dir` accepts real writes, not just file creation.
///
/// Creating a file succeeds on a full filesystem (metadata only). Writing
/// and fsyncing a 4 KiB page forces block allocation, turning ENOSPC,
/// read-only mounts and permission problems into an immediate startup
/// error instead of a silently dead recorder.
fn probe_storage_writable(output_dir: &Path) -> Result<()> {
    use std::io::Write as _;

    fs::create_dir_all(output_dir)
        .with_context(|| format!("failed to create output directory: {:?}", output_dir))?;

    let probe = output_dir.join(".write-probe");
    let mut f = fs::File::create(&probe)
        .with_context(|| format!("cannot create files under {:?}", output_dir))?;
    let written = f.write_all(&[0u8; 4096]).and_then(|_| f.sync_all());
    drop(f);
    let _ = fs::remove_file(&probe);

    written.with_context(|| {
        format!(
            "data directory {:?} cannot accept writes (disk full or read-only?)",
            output_dir
        )
    })
}

/// Construct a module component when at least one module is configured.
pub fn build(config: &DaemonConfig) -> Result<Option<Box<dyn DaemonComponent>>> {
    let Some(module_config) = config.module_config() else {
        return Ok(None);
    };
    if module_config.modules.is_empty() {
        return Ok(None);
    }
    Ok(Some(Box::new(ModuleHost {
        module_config: module_config.clone(),
        output_dir: config.output_dir.clone(),
    })))
}

// ============================================================================
// StatusReporter implementation
// ============================================================================

/// Module status reporter for `daemon status` output.
pub struct StatusReporterImpl;

impl StatusReporter for StatusReporterImpl {
    fn print_toml_config(&self, toml: &DaemonTomlConfig) {
        let Some(module) = toml.module() else {
            return;
        };
        if let Some(interval) = module.tick {
            println!("  Interval:    {}ms", interval);
        }
        if let Some(ref enabled) = module.enabled {
            if enabled.is_empty() {
                println!("  Modules:     (none)");
            } else {
                let has_all = enabled.iter().any(|m| m.eq_ignore_ascii_case("all"));
                let display_modules: Vec<&str> = if has_all {
                    vec!["cpu", "mem", "irq", "net", "io", "vmm", "msr", "process"]
                } else {
                    enabled.iter().map(|s| s.as_str()).collect()
                };
                println!("  Modules:     {}", display_modules.join(", "));
            }
        } else {
            println!("  Modules:     (none)");
        }
        if let Some(ref intervals) = module.intervals
            && !intervals.is_empty()
        {
            let mut sorted: Vec<_> = intervals.iter().collect();
            sorted.sort_by_key(|(k, _)| (*k).clone());
            let parts: Vec<String> = sorted
                .iter()
                .map(|(k, v)| format!("{}={}s", k, v))
                .collect();
            println!("  Mod intervals: {}", parts.join(", "));
        }
        let rotate_min = module.data_rotate_min.unwrap_or(30);
        let max_age_h = module.max_age_hours.unwrap_or(24);
        let max_total_mb = module.max_total_mb.unwrap_or(0);
        let budget = if max_total_mb == 0 {
            "unlimited size".to_string()
        } else {
            format!("max {}MiB total", max_total_mb)
        };
        println!(
            "  Rotation:    every {}min, expire after {}h, {}",
            rotate_min, max_age_h, budget
        );
    }

    fn print_runtime_stats(&self, output_dir: &str, _uptime_secs: u64, _pid: i32) -> bool {
        // Recorder counters are persisted by the daemon next to the data
        // (see `runtime::write_recorder_stats`); status runs in its own
        // process, so the file is the only channel.
        let path = std::path::Path::new(output_dir).join(".recorder.stats");
        let Ok(content) = std::fs::read_to_string(&path) else {
            return false;
        };

        let value = |key: &str| -> u64 {
            content
                .lines()
                .find_map(|l| l.strip_prefix(key).and_then(|v| v.strip_prefix('=')))
                .and_then(|v| v.parse().ok())
                .unwrap_or(0)
        };

        let records = value("records");
        let blocks = value("blocks");
        let raw = value("raw_bytes");
        let stored = value("stored_bytes");
        let dropped = value("dropped");

        if records == 0 && blocks == 0 {
            return false;
        }

        println!(
            "  Recording:   {} record(s) in {} block(s)",
            records, blocks
        );
        if stored > 0 {
            println!(
                "  Compression: {} -> {} bytes ({:.1}x)",
                raw,
                stored,
                raw as f64 / stored as f64
            );
        }
        if dropped > 0 {
            println!("  Dropped:     {} snapshot(s)", dropped);
        }
        true
    }

    fn print_file_details(&self, _path: &std::path::Path, _name: &str) -> bool {
        // Module does not own any file types for detailed inspection
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn probe_succeeds_and_cleans_up_in_writable_directory() {
        let dir = tempfile::tempdir().expect("tempdir");
        probe_storage_writable(dir.path()).expect("writable directory must pass");
        assert!(
            !dir.path().join(".write-probe").exists(),
            "probe file must be removed"
        );
    }

    #[test]
    fn probe_rejects_path_that_is_a_regular_file() {
        let dir = tempfile::tempdir().expect("tempdir");
        let file = dir.path().join("not-a-dir");
        fs::write(&file, b"x").expect("write");
        assert!(probe_storage_writable(&file).is_err());
    }

    #[test]
    fn probe_rejects_missing_parent_directory() {
        // A path whose parent does not exist and cannot be created.
        let bad = Path::new("/proc/definitely/not/writable");
        assert!(probe_storage_writable(bad).is_err());
    }
}
