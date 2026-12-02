use std::collections::HashMap;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use anyhow::{Result, bail};

use crate::daemon::config::DaemonConfig;
use crate::daemon::module::config::ModuleConfig;
use crate::daemon::process::RUNNING;
use crate::daemon::scheduler::{
    BudgetGuard, BudgetHandle, CollectTask, TaskScheduler, write_with_yield,
};
use crate::daemon::util::sleep_interruptible;
use crate::framework::MonitorModule;

use super::pipeline::PipelineSnapshot;
use super::process_collector::DaemonProcessCollector;
use super::recorder::{DataRecorder, ModuleId, RecorderOptions};
use super::storage::StorageConfig;

// ============================================================================
// ModuleCollectTask — adapter from MonitorModule to CollectTask
// ============================================================================

/// Wrapper that adapts a MonitorModule into a CollectTask
struct ModuleCollectTask {
    module: Box<dyn MonitorModule>,
    module_id: ModuleId,
    priority: i32,
}

impl CollectTask for ModuleCollectTask {
    fn name(&self) -> &str {
        self.module.name()
    }

    fn priority(&self) -> i32 {
        self.priority
    }

    fn collect(&mut self) -> Result<()> {
        self.module.collect()
    }

    fn collect_cooperative(&mut self, handle: &mut BudgetHandle) -> Result<()> {
        // Bridge BudgetHandle into a yield closure for MonitorModule.
        // The closure calls handle.maybe_yield() each time the module
        // reaches a natural break point in its collection loop.
        let mut yield_fn = || {
            handle.maybe_yield();
        };
        self.module.collect_cooperative(&mut yield_fn)
    }

    fn snapshot(&self) -> Option<Vec<u8>> {
        self.module.snapshot()
    }

    fn module_id(&self) -> Option<u8> {
        Some(self.module_id as u8)
    }
}

// ============================================================================
// Module creation
// ============================================================================

/// Create monitoring modules based on config
fn create_modules(module_config: &ModuleConfig) -> Vec<(Box<dyn MonitorModule>, ModuleId, String)> {
    let mut modules = Vec::new();

    for name in &module_config.modules {
        let result: Option<(Box<dyn MonitorModule>, ModuleId)> = match name.as_str() {
            "cpu" => crate::top::cpu::new(None)
                .ok()
                .map(|m| (Box::new(m) as Box<dyn MonitorModule>, ModuleId::Cpu)),
            "mem" => crate::top::mem::new()
                .ok()
                .map(|m| (Box::new(m) as Box<dyn MonitorModule>, ModuleId::Memory)),
            "irq" => Some((
                Box::new(crate::top::irq::new(None)) as Box<dyn MonitorModule>,
                ModuleId::Irq,
            )),
            "net" => Some((
                Box::new(crate::top::net::new()) as Box<dyn MonitorModule>,
                ModuleId::Net,
            )),
            "io" => Some((
                Box::new(crate::top::io::new()) as Box<dyn MonitorModule>,
                ModuleId::Io,
            )),
            "vmm" => Some((
                Box::new(crate::top::vmm::new(module_config.tick)) as Box<dyn MonitorModule>,
                ModuleId::Vmm,
            )),
            "msr" => Some((
                Box::new(crate::top::msr::new()) as Box<dyn MonitorModule>,
                ModuleId::Msr,
            )),
            "process" | "proc" => Some((
                Box::new(DaemonProcessCollector::new()) as Box<dyn MonitorModule>,
                ModuleId::Process,
            )),
            _ => {
                log::warn!("unknown module: {}", name);
                None
            }
        };

        if let Some(m) = result {
            modules.push((m.0, m.1, name.to_lowercase()));
        }
    }

    modules
}

// ============================================================================
// Module interval helpers
// ============================================================================

/// Compute module bit mask from module list
fn compute_module_mask(modules: &[String]) -> u32 {
    let mut mask = 0u32;
    for name in modules {
        if let Some(id) = ModuleId::from_name(name) {
            mask |= 1 << (id as u32);
        }
    }
    mask
}

/// Get the default collection interval in seconds for a given module.
pub(crate) fn default_interval_sec(module_name: &str) -> u64 {
    match module_name {
        "mem" => 60,              // Memory changes slowly
        "irq" => 10,              // Interrupt stats, moderate change rate
        "net" => 10,              // Network statistics
        "io" => 10,               // Disk statistics
        "vmm" => 60,              // Heavy: walks QEMU processes
        "msr" => 10,              // Perf counters
        "process" | "proc" => 60, // Heavy: walks all PIDs
        _ => 1,                   // Unknown modules: every tick
    }
}

/// Compute the collection interval in ticks for a given module.
///
/// Resolution order:
///   1. User-specified `--module-interval cpu=5` → 5 seconds
///   2. Module's built-in default (see `default_interval_sec`)
///
/// The result is expressed in base ticks:
///   interval_ticks = interval_sec * 1000 / base_interval_ms
fn compute_interval_ticks(
    module_name: &str,
    module_intervals: &HashMap<String, u64>,
    base_interval_ms: u64,
) -> u64 {
    let interval_sec = if let Some(&user_sec) = module_intervals.get(module_name) {
        user_sec
    } else {
        default_interval_sec(module_name)
    };

    if interval_sec == 0 || base_interval_ms == 0 {
        return 1;
    }
    let tick = interval_sec * 1000;
    let ticks = tick / base_interval_ms;
    ticks.max(1)
}

// ============================================================================
// Probing — trial collection for storage estimation
// ============================================================================

/// Main daemon collection loop
pub(crate) fn run_loop(config: &DaemonConfig, module_config: &ModuleConfig) -> Result<()> {
    // Create data recorder only when modules are configured
    let mut data_recorder = {
        let storage_config = StorageConfig {
            output_dir: config.output_dir.clone(),
            prefix: "systop".to_string(),
            extension: "dat".to_string(),
            rotate_interval_sec: module_config.data_rotate_interval_sec,
            max_age_sec: module_config.max_age_sec,
            max_total_bytes: module_config.max_total_bytes,
        };
        let module_mask = compute_module_mask(&module_config.modules);
        Some(DataRecorder::new(
            storage_config,
            module_config.tick as u32,
            module_mask,
            RecorderOptions {
                compress: module_config.compress,
                block_threshold_bytes: (module_config.block_size_kb.saturating_mul(1024)) as usize,
                queue_capacity: module_config.queue_capacity,
            },
        )?)
    };

    // Create task scheduler
    let mut task_scheduler = TaskScheduler::new(module_config.max_collect_time_us);
    task_scheduler.set_yield_between_stages(true);

    // Add budget guard subscriber
    let budget_guard = BudgetGuard::new(module_config.max_collect_time_us, 0.8);
    task_scheduler.add_subscriber(Box::new(budget_guard));

    // Create and add monitoring module tasks with per-module intervals
    {
        let modules = create_modules(module_config);
        let base_interval_ms = module_config.tick;

        for (idx, (module, module_id, cli_name)) in modules.into_iter().enumerate() {
            let priority = (idx as i32) + 1;
            let task = ModuleCollectTask {
                module,
                module_id,
                priority,
            };

            let interval_ticks = compute_interval_ticks(
                &cli_name,
                &module_config.module_intervals,
                base_interval_ms,
            );

            log::info!(
                "Module '{}': priority={}, collect every {} ticks ({}s){}",
                cli_name,
                priority,
                interval_ticks,
                interval_ticks * base_interval_ms / 1000,
                if module_config.module_intervals.contains_key(&cli_name) {
                    " [user-specified]"
                } else {
                    ""
                },
            );

            task_scheduler.add_task_with_interval(Box::new(task), interval_ticks);
        }
    }

    let interval = Duration::from_millis(module_config.tick);
    let mut cycle_count: u64 = 0;

    log::info!("Daemon loop started, interval={}ms", module_config.tick);

    while RUNNING.load(Ordering::SeqCst) {
        let cycle_start = Instant::now();

        // Run one collection cycle via task scheduler
        let summary = task_scheduler.run_cycle();
        cycle_count += 1;

        // Record snapshots from module tasks
        if let Some(ref mut recorder) = data_recorder {
            write_with_yield(|| record_module_snapshots(&task_scheduler, recorder))?;
        }

        // Log cycle summary periodically
        if cycle_count.is_multiple_of(60) || summary.is_partial {
            log::debug!(
                "Cycle #{}: {}/{} tasks completed in {}us (interval_skipped={}){}",
                cycle_count,
                summary.completed,
                summary.total_tasks,
                summary.total_duration_us,
                summary.interval_skipped,
                if summary.is_partial { " [PARTIAL]" } else { "" }
            );

            for stat in task_scheduler.task_stats() {
                if stat.total_runs > 0 {
                    log::debug!(
                        "  task '{}': avg={}us, max={}us, skipped={}, runs={}",
                        stat.name,
                        stat.avg_duration_us,
                        stat.max_duration_us,
                        stat.skip_count,
                        stat.total_runs
                    );
                }
            }
        }

        // Persist recorder counters for `daemon status`, which runs in a
        // separate process and can only reach them through the filesystem.
        if cycle_count.is_multiple_of(60)
            && let Some(ref recorder) = data_recorder
        {
            write_recorder_stats(&config.output_dir, &recorder.stats());
        }

        // Rotation: compressed recordings rotate on the worker thread (where
        // the pending block is flushed first); the legacy layout rotates
        // here. Either way the call is cheap and never touches the disk in
        // compressed mode.
        if let Some(ref mut recorder) = data_recorder {
            recorder.maybe_rotate_by_time()?;
        }

        // Sleep for remaining interval time
        let elapsed = cycle_start.elapsed();
        if elapsed < interval {
            sleep_interruptible(interval - elapsed);
        }
    }

    // Finalize the tail block, fsync and join the recorder thread.
    if let Some(ref mut recorder) = data_recorder {
        recorder.shutdown()?;
        let stats = recorder.stats();
        write_recorder_stats(&config.output_dir, &stats);
        if stats.dropped > 0 {
            log::warn!(
                "Recorder dropped {} snapshot(s): the queue filled up because                  compression or the disk could not keep up",
                stats.dropped
            );
        }
        log::info!(
            "Daemon completed {} cycles, {} total records, {} block(s),              {} -> {} bytes ({:.1}x)",
            cycle_count,
            recorder.total_records,
            stats.blocks,
            stats.raw_bytes,
            stats.stored_bytes,
            stats.compression_ratio()
        );
    } else {
        log::info!(
            "Daemon completed {} cycles (no module data collection)",
            cycle_count
        );
    }

    Ok(())
}

/// Record module snapshots from scheduler tasks to the data recorder
fn record_module_snapshots(scheduler: &TaskScheduler, recorder: &mut DataRecorder) -> Result<()> {
    let snapshots = scheduler.collect_snapshots();
    for (module_id_raw, data) in snapshots {
        if let Some(module_id) = ModuleId::from_u8(module_id_raw) {
            // Ownership moves into the queue; no copy on the hot path.
            recorder.record(module_id, data)?;
        }
    }
    Ok(())
}

/// Persist recorder counters where `daemon status` can find them.
///
/// The status command runs in a separate process, so the only channel is the
/// filesystem. The file lives next to the data, hidden, so rotation's
/// prefix-based cleanup never matches it.
fn write_recorder_stats(output_dir: &std::path::Path, stats: &PipelineSnapshot) {
    use std::io::Write as _;

    let path = output_dir.join(".recorder.stats");
    let Ok(mut f) = std::fs::File::create(&path) else {
        return;
    };
    let _ = writeln!(f, "records={}", stats.records);
    let _ = writeln!(f, "blocks={}", stats.blocks);
    let _ = writeln!(f, "raw_bytes={}", stats.raw_bytes);
    let _ = writeln!(f, "stored_bytes={}", stats.stored_bytes);
    let _ = writeln!(f, "dropped={}", stats.dropped);
}
