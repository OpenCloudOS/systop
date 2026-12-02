// PMU (Performance Monitoring Unit) profiling subsystem.

pub mod allocator;
pub mod config;
pub mod convert;
pub mod core;
pub mod status;

pub mod eventfd;
pub mod flame;
pub mod intern;
pub(crate) mod metadata;
pub mod perf;
pub mod ps;
pub mod reuse;
pub mod sched;
pub(crate) mod startup;
pub(crate) mod symbol;
pub mod task_event_index;
pub mod thread;
pub mod unwinder;
pub mod util;
pub mod view;

use std::path::Path;

use anyhow::{Context, Result};

use self::core::profiler::PmuProfiler;
use super::StatusReporter;
use super::component::{DaemonComponent, StartContext};
use super::config::{DaemonConfig, DaemonTomlConfig};

// ============================================================================
// Pmu — PMU daemon component
// ============================================================================

/// PMU daemon component — wraps the profiler lifecycle.
///
/// `start()` runs `decide_startup_mode` + `start_profiler` after the
/// daemon process has finished its double-fork; the profiler then drives
/// its own background sampler threads. `stop()` drops the profiler,
/// which performs the existing graceful shutdown via `Drop`.
pub struct Pmu {
    profiler: Option<PmuProfiler>,
    config: DaemonConfig,
    /// `.pmu` reuse decision made during `preflight()` (pre-daemonize) and
    /// consumed by `start()` (post-daemonize). The opened file descriptor is
    /// inherited across `daemonize()`'s double-fork.
    startup_mode: Option<startup::PmuStartupMode>,
}

impl DaemonComponent for Pmu {
    fn name(&self) -> &'static str {
        "pmu"
    }

    /// Validate `.pmu` reuse BEFORE daemonize so an incompatible config (or
    /// an open failure) surfaces to the terminal with a non-zero exit code,
    /// instead of dying silently in the daemonized grandchild whose
    /// stdout/stderr are redirected to `/dev/null`.
    fn preflight(&mut self) -> Result<()> {
        let mode = startup::decide_startup_mode(&self.config).map_err(|e| {
            log::error!("{:#}", e);
            eprintln!("systop: {:#}", e);
            eprintln!(
                "to start fresh, re-run with --clean; existing files are kept untouched at {}",
                self.config.output_dir.display()
            );
            e.context("PMU file reuse failed (see error above)")
        })?;

        if let Some(pmu_cfg) = self.config.pmu_config() {
            // On reuse the file in play is the existing one found on disk,
            // not the path this run would have generated. Printing the
            // generated name read as though a second `.pmu` had been
            // created — which on a 10 GiB ring looks like the disk just
            // doubled.
            let (tag, path) = match mode.reused_path() {
                Some(existing) => ("[REUSED]", existing),
                None => ("[NEW]", pmu_cfg.output_path.as_path()),
            };
            println!("  pmu · file {} {}", tag, path.display());
            if mode.is_reused() {
                println!("  reusing existing .pmu");
                if pmu_cfg.output_path.as_path() != path {
                    println!(
                        "  note: [pmu].output = {} is not used while reusing; \
                         it takes effect on the next fresh start (--clean)",
                        pmu_cfg.output_path.display()
                    );
                }
            }
        }

        self.startup_mode = Some(mode);
        Ok(())
    }

    fn start(&mut self, _ctx: &mut StartContext) -> Result<()> {
        // `preflight()` already validated reuse and stored the mode. Fall back
        // to a fresh decision only if it was somehow skipped (keeps behaviour
        // correct even if the lifecycle order changes).
        let mode = match self.startup_mode.take() {
            Some(mode) => mode,
            None => startup::decide_startup_mode(&self.config)?,
        };

        let profiler = startup::start_profiler(&self.config, mode)
            .context("PMU profiler initialization failed")?;
        #[cfg(feature = "timeline")]
        if let Some(profiler) = &profiler {
            _ctx.pmu_session = Some(profiler.taskstate_session());
        }
        self.profiler = profiler;
        Ok(())
    }

    fn stop(self: Box<Self>) -> Result<()> {
        if self.profiler.is_some() {
            log::info!("Shutting down PMU profiler...");
            drop(self.profiler);
        }
        Ok(())
    }
}

/// Construct a PMU component if PMU is configured. Profiler initialization
/// is deferred to `start()` so the heavy mmap-backed setup runs after
/// `daemonize()` completes its double-fork.
pub fn build(config: &DaemonConfig) -> Result<Option<Box<dyn DaemonComponent>>> {
    if config.pmu_config().is_none() {
        return Ok(None);
    }
    Ok(Some(Box::new(Pmu {
        profiler: None,
        config: config.clone(),
        startup_mode: None,
    })))
}

// ============================================================================
// StatusReporter implementation
// ============================================================================

/// PMU status reporter for `daemon status` output.
pub struct StatusReporterImpl;

impl StatusReporter for StatusReporterImpl {
    fn print_toml_config(&self, toml: &DaemonTomlConfig) {
        let Some(pmu) = toml.pmu() else {
            println!("  PMU:         disabled");
            return;
        };
        let enabled = pmu.enabled.unwrap_or(false);
        if !enabled {
            println!("  PMU:         disabled");
            return;
        }
        let mode = pmu.mode.as_deref().unwrap_or("freq");
        let event = pmu.event.as_deref().unwrap_or("cycles");
        if mode == "period" {
            let period = pmu.period.unwrap_or(10_000_000);
            println!(
                "  PMU:         enabled (sampling: period={} (period mode), event={})",
                period, event
            );
        } else {
            let freq = pmu.freq.unwrap_or(99);
            println!(
                "  PMU:         enabled (sampling: {}Hz (freq mode), event={})",
                freq, event
            );
        }
        if let Some(total_mb) = pmu.ring_buffer_total_mb {
            println!("  PMU ringbuf: {}MB total", total_mb);
        }
        if let Some(ringbuf_kb) = pmu.perf_ringbuf_kb {
            println!("  PMU perf rb: {}KB/CPU", ringbuf_kb);
        }
        let chunk_size_kb = pmu.chunk_size_kb.unwrap_or(16).max(1);
        if chunk_size_kb >= 1024 && chunk_size_kb % 1024 == 0 {
            println!("  PMU chunk:   {}MB/chunk", chunk_size_kb / 1024);
        } else {
            println!("  PMU chunk:   {}KB/chunk", chunk_size_kb);
        }
        if pmu.live_dwarf_unwind.unwrap_or(false) {
            let stack_size = pmu.dwarf_stack_size.unwrap_or(8192);
            println!("  DWARF unwind: enabled (stack_size={})", stack_size);
        }
        println!(
            "  Exclude:     idle={} kernel={} user={} hv={} guest={} host={}",
            if pmu.exclude_idle.unwrap_or(true) {
                "yes"
            } else {
                "no"
            },
            if pmu.exclude_kernel.unwrap_or(false) {
                "yes"
            } else {
                "no"
            },
            if pmu.exclude_user.unwrap_or(false) {
                "yes"
            } else {
                "no"
            },
            if pmu.exclude_hv.unwrap_or(false) {
                "yes"
            } else {
                "no"
            },
            if pmu.exclude_guest.unwrap_or(false) {
                "yes"
            } else {
                "no"
            },
            if pmu.exclude_host.unwrap_or(false) {
                "yes"
            } else {
                "no"
            },
        );
        if let Some(ref target_cpus) = pmu.target_cpus {
            println!("  Target CPUs:  {}", target_cpus);
        }
        if let Some(ref target_pids) = pmu.target_pids
            && !target_pids.is_empty()
        {
            let pids_str: Vec<String> = target_pids.iter().map(|p| p.to_string()).collect();
            println!("  Target PIDs:  {}", pids_str.join(", "));
        }
    }

    fn print_runtime_stats(&self, output_dir: &str, uptime_secs: u64, pid: i32) -> bool {
        status::print_pmu_runtime_stats_from_header(output_dir, uptime_secs, pid);
        true
    }

    fn print_file_details(&self, path: &Path, name: &str) -> bool {
        if !name.ends_with(".pmu") || !name.starts_with("pmu-") {
            return false;
        }
        status::print_pmu_file_details(path, name);
        true
    }
}
