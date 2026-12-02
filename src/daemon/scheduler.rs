// Publish-Subscribe task scheduler for daemon mode
//
// Abstracts collection tasks into schedulable units with
// time budgeting and event-driven monitoring. Each monitoring
// module implements CollectTask to participate in the scheduled
// collection cycle. Tasks are sorted by priority (lower value =
// higher priority, executed first). Priority for regular modules
// is determined by their order in --modules (1-based index).

use std::time::{Duration, Instant};

/// Handle passed to cooperative collection, allowing tasks to check budget
/// and yield CPU during long-running loops.
pub struct BudgetHandle {
    /// Budget exhausted flag (set before calling collect_cooperative)
    pub over_budget: bool,
    /// Number of yields performed during this collection
    yield_count: u32,
}

impl BudgetHandle {
    fn new(over_budget: bool) -> Self {
        Self {
            over_budget,
            yield_count: 0,
        }
    }

    /// Check if the task should yield CPU. Call this periodically inside
    /// long-running loops (e.g. every N PIDs) to be a good citizen.
    ///
    /// Returns `true` if a yield was performed.
    #[inline]
    pub fn maybe_yield(&mut self) -> bool {
        if !self.over_budget {
            return false;
        }
        self.do_yield();
        true
    }

    /// Unconditionally yield CPU once.
    #[inline]
    fn do_yield(&mut self) {
        self.yield_count += 1;
        cpu_yield();
    }

    /// Number of yields performed so far in this collection.
    pub fn yield_count(&self) -> u32 {
        self.yield_count
    }
}

/// Trait for a collection sub-task (each module implements this)
pub trait CollectTask {
    /// Unique task name (e.g. "cpu", "mem", "irq")
    fn name(&self) -> &str;

    /// Priority: lower value = higher priority (executed first).
    /// Tasks are sorted by priority before scheduling.
    /// Negative values are allowed for tasks that must always run
    /// before any regular module with priority >= 1.
    fn priority(&self) -> i32;

    /// Execute the collection; returns Ok(()) or Err on failure
    fn collect(&mut self) -> anyhow::Result<()>;

    /// Cooperative collection with budget awareness.
    ///
    /// When the cycle is over-budget, the scheduler calls this instead of
    /// `collect()`. The task receives a [`BudgetHandle`] that it can use
    /// to periodically yield CPU during long-running loops.
    ///
    /// Default implementation: yield once before collection, then delegate
    /// to `collect()`. Override for fine-grained intra-task yielding.
    fn collect_cooperative(&mut self, handle: &mut BudgetHandle) -> anyhow::Result<()> {
        // Default: yield once up-front, then run the full collection.
        if handle.over_budget {
            handle.do_yield();
        }
        self.collect()
    }

    /// Serialize current data snapshot for daemon recording.
    /// Returns None if snapshot is not supported.
    fn snapshot(&self) -> Option<Vec<u8>> {
        None
    }

    /// Module ID for recording (None for non-recordable tasks)
    fn module_id(&self) -> Option<u8> {
        None
    }
}

/// Per-task execution statistics
pub struct TaskStats {
    pub name: String,
    pub last_duration_us: u64,
    pub avg_duration_us: u64,
    pub max_duration_us: u64,
    pub skip_count: u64,
    pub total_runs: u64,
    /// Number of cooperative yields in the last collection (0 = normal collect)
    pub last_yield_count: u32,
    /// Total cooperative yields across all runs
    pub total_yield_count: u64,
}

impl TaskStats {
    fn new(name: &str) -> Self {
        Self {
            name: name.to_string(),
            last_duration_us: 0,
            avg_duration_us: 0,
            max_duration_us: 0,
            skip_count: 0,
            total_runs: 0,
            last_yield_count: 0,
            total_yield_count: 0,
        }
    }
}

/// Event published after each task completes, is skipped, or runs over budget
pub enum TaskEvent {
    Completed {
        task_name: String,
        duration: Duration,
    },
    /// Task ran after budget was exhausted (yield-then-collect)
    CompletedOverBudget {
        task_name: String,
        duration: Duration,
        /// Number of cooperative yields performed during this collection
        yield_count: u32,
    },
    Skipped {
        task_name: String,
        reason: SkipReason,
    },
}

pub enum SkipReason {
    CollectError(String),
}

/// Subscriber trait: receives task events for monitoring/budget control
pub trait TaskSubscriber {
    fn on_task_event(&mut self, event: &TaskEvent);

    /// Reset per-cycle state
    fn reset_cycle(&mut self);
}

/// Collection time budget configuration
///
/// Uses clock_gettime(CLOCK_MONOTONIC) to avoid wall-clock jumps
/// from NTP / PTP adjustments.
pub struct CollectBudget {
    /// Maximum allowed collection time per cycle (us granularity)
    /// Configurable range: 10us ~ 1000us, default 500us
    max_collect_time_us: u64,
    /// Cycle start time
    start: libc::timespec,
}

impl CollectBudget {
    pub fn new(max_collect_time_us: u64) -> Self {
        let max_us = max_collect_time_us.clamp(1, 1000);
        Self {
            max_collect_time_us: max_us,
            start: libc::timespec {
                tv_sec: 0,
                tv_nsec: 0,
            },
        }
    }

    /// Mark the start of a collection cycle
    pub fn start(&mut self) {
        unsafe {
            libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut self.start);
        }
    }

    /// Check if time budget is exhausted
    pub fn is_exhausted(&self) -> bool {
        self.elapsed_us() >= self.max_collect_time_us
    }

    /// Get elapsed time in microseconds since collection started
    pub fn elapsed_us(&self) -> u64 {
        let mut now = libc::timespec {
            tv_sec: 0,
            tv_nsec: 0,
        };
        unsafe {
            libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut now);
        }
        let delta_s = (now.tv_sec - self.start.tv_sec) as u64;
        let delta_ns = if now.tv_nsec >= self.start.tv_nsec {
            (now.tv_nsec - self.start.tv_nsec) as u64
        } else {
            // Handle nanosecond underflow
            (1_000_000_000 + now.tv_nsec - self.start.tv_nsec) as u64
        };
        delta_s.saturating_mul(1_000_000) + delta_ns / 1_000
    }
}

/// BudgetGuard subscribes to task events for logging and alerting
pub struct BudgetGuard {
    /// Accumulated cost per cycle
    cycle_cost_us: u64,
    /// Threshold percentage for warning log
    warn_threshold_pct: f64,
    /// Budget reference
    max_budget_us: u64,
}

impl BudgetGuard {
    pub fn new(max_budget_us: u64, warn_threshold_pct: f64) -> Self {
        Self {
            cycle_cost_us: 0,
            warn_threshold_pct,
            max_budget_us,
        }
    }
}

impl TaskSubscriber for BudgetGuard {
    fn on_task_event(&mut self, event: &TaskEvent) {
        match event {
            TaskEvent::Completed {
                task_name,
                duration,
            } => {
                let us = duration.as_micros() as u64;
                self.cycle_cost_us += us;
                log::trace!("task '{}' completed in {}us", task_name, us);

                let pct = self.cycle_cost_us as f64 / self.max_budget_us as f64;
                if pct >= self.warn_threshold_pct {
                    log::debug!(
                        "budget usage {:.0}% after task '{}' ({}us / {}us)",
                        pct * 100.0,
                        task_name,
                        self.cycle_cost_us,
                        self.max_budget_us
                    );
                }
            }
            TaskEvent::CompletedOverBudget {
                task_name,
                duration,
                yield_count,
            } => {
                let us = duration.as_micros() as u64;
                self.cycle_cost_us += us;
                log::info!(
                    "task '{}' completed over-budget in {}us ({} yields)",
                    task_name,
                    us,
                    yield_count
                );
            }
            TaskEvent::Skipped { task_name, reason } => match reason {
                SkipReason::CollectError(e) => {
                    log::warn!("task '{}' skipped: {}", task_name, e);
                }
            },
        }
    }

    fn reset_cycle(&mut self) {
        self.cycle_cost_us = 0;
    }
}

/// Summary of a single collection cycle
pub struct CycleSummary {
    pub total_tasks: u32,
    pub completed: u32,
    pub total_duration_us: u64,
    pub is_partial: bool,
    /// Number of tasks skipped due to interval alignment (not an error)
    pub interval_skipped: u32,
}

/// The central scheduler (Publisher) that orchestrates collection tasks.
///
/// All tasks live in a single `tasks` list sorted by priority.
/// The highest-priority task runs first, before any budget is
/// consumed, so it won't be affected by budget constraints.
pub struct TaskScheduler {
    tasks: Vec<Box<dyn CollectTask>>,
    subscribers: Vec<Box<dyn TaskSubscriber>>,
    stats: Vec<TaskStats>,
    budget: CollectBudget,
    /// Whether budget enforcement is enabled (disabled for benchmarks)
    budget_enabled: bool,
    /// Whether to yield CPU between stages
    yield_between_stages: bool,
    /// Per-task collection interval in ticks (1 = every cycle).
    /// Index corresponds to tasks[]. Default 1 for all tasks.
    task_intervals: Vec<u64>,
    /// Current cycle counter (monotonically increasing)
    cycle_count: u64,
}

impl TaskScheduler {
    /// Create a new TaskScheduler
    pub fn new(max_collect_time_us: u64) -> Self {
        Self {
            tasks: Vec::new(),
            subscribers: Vec::new(),
            stats: Vec::new(),
            budget: CollectBudget::new(max_collect_time_us),
            budget_enabled: true,
            yield_between_stages: true,
            task_intervals: Vec::new(),
            cycle_count: 0,
        }
    }

    /// Set whether to yield CPU between task stages
    pub fn set_yield_between_stages(&mut self, enabled: bool) {
        self.yield_between_stages = enabled;
    }

    /// Add a collection task with a custom interval in ticks.
    /// `interval_ticks = 1` means every cycle, `5` means every 5th cycle.
    ///
    /// Tasks are kept sorted by priority (lower value = higher priority).
    /// This means high-priority tasks (e.g. with priority 0) are
    /// always executed first, before the budget is consumed.
    pub fn add_task_with_interval(&mut self, task: Box<dyn CollectTask>, interval_ticks: u64) {
        let interval = interval_ticks.max(1);
        let prio = task.priority();
        let stat = TaskStats::new(task.name());

        // Insert in sorted position by priority (stable: same-priority
        // tasks keep insertion order)
        let pos = self
            .tasks
            .iter()
            .position(|t| t.priority() > prio)
            .unwrap_or(self.tasks.len());
        self.stats.insert(pos, stat);
        self.tasks.insert(pos, task);
        self.task_intervals.insert(pos, interval);
    }

    /// Add a subscriber for task events
    pub fn add_subscriber(&mut self, subscriber: Box<dyn TaskSubscriber>) {
        self.subscribers.push(subscriber);
    }

    /// Run one full collection cycle.
    ///
    /// Tasks with `interval_ticks > 1` are only executed when
    /// `cycle_count % interval_ticks == 0`. The scheduler maintains
    /// an internal cycle counter that increments each call.
    pub fn run_cycle(&mut self) -> CycleSummary {
        self.budget.start();
        let cycle = self.cycle_count;
        self.cycle_count += 1;

        let mut completed = 0u32;
        let mut skipped = 0u32;
        let mut interval_skipped = 0u32;

        // Reset subscriber per-cycle state
        for sub in &mut self.subscribers {
            sub.reset_cycle();
        }

        // All tasks sorted by priority. The highest-priority task
        // runs first before budget is consumed.
        // Budget constraints only affect tasks that run after the
        // budget has been exhausted.
        for i in 0..self.tasks.len() {
            // Check per-task interval: skip if this cycle is not aligned
            let interval = self.task_intervals[i];
            if interval > 1 && !cycle.is_multiple_of(interval) {
                interval_skipped += 1;
                continue;
            }

            // Check time budget before each task
            let over_budget = self.budget_enabled && self.budget.is_exhausted();

            let start = Instant::now();
            let result = if over_budget {
                // Over budget: use cooperative collection (yield-then-collect)
                let mut handle = BudgetHandle::new(true);
                let r = self.tasks[i].collect_cooperative(&mut handle);
                (r, Some(handle.yield_count()))
            } else {
                (self.tasks[i].collect(), None)
            };
            let duration = start.elapsed();

            let event = match result {
                (Ok(()), Some(yield_count)) => {
                    completed += 1;
                    TaskEvent::CompletedOverBudget {
                        task_name: self.tasks[i].name().to_string(),
                        duration,
                        yield_count,
                    }
                }
                (Ok(()), None) => {
                    completed += 1;
                    TaskEvent::Completed {
                        task_name: self.tasks[i].name().to_string(),
                        duration,
                    }
                }
                (Err(e), _) => {
                    skipped += 1;
                    self.stats[i].skip_count += 1;
                    TaskEvent::Skipped {
                        task_name: self.tasks[i].name().to_string(),
                        reason: SkipReason::CollectError(e.to_string()),
                    }
                }
            };

            // Update per-task statistics
            self.update_stats(i, &event);

            // Publish event to all subscribers
            self.publish_event(&event);

            // Yield CPU between stages
            if self.yield_between_stages && i + 1 < self.tasks.len() {
                inter_stage_yield();
            }
        }

        CycleSummary {
            total_tasks: self.tasks.len() as u32,
            completed,
            total_duration_us: self.budget.elapsed_us(),
            is_partial: skipped > 0,
            interval_skipped,
        }
    }

    fn publish_event(&mut self, event: &TaskEvent) {
        for sub in &mut self.subscribers {
            sub.on_task_event(event);
        }
    }

    fn update_stats(&mut self, task_idx: usize, event: &TaskEvent) {
        let (duration, yield_count) = match event {
            TaskEvent::Completed { duration, .. } => (Some(duration), 0),
            TaskEvent::CompletedOverBudget {
                duration,
                yield_count,
                ..
            } => (Some(duration), *yield_count),
            TaskEvent::Skipped { .. } => (None, 0),
        };
        if let Some(duration) = duration {
            let us = duration.as_micros() as u64;
            let stat = &mut self.stats[task_idx];
            stat.last_duration_us = us;
            stat.total_runs += 1;
            stat.max_duration_us = stat.max_duration_us.max(us);
            stat.last_yield_count = yield_count;
            stat.total_yield_count += yield_count as u64;
            // Exponential moving average
            stat.avg_duration_us = (stat.avg_duration_us * 7 + us) / 8;
        }
    }

    /// Get per-task statistics for budget analysis
    pub fn task_stats(&self) -> &[TaskStats] {
        &self.stats
    }

    /// Collect snapshots from tasks that were executed this cycle.
    /// Only returns data from tasks whose interval aligned with the
    /// most recent cycle. Returns Vec of (module_id, snapshot_data).
    pub fn collect_snapshots(&self) -> Vec<(u8, Vec<u8>)> {
        let mut snapshots = Vec::new();
        // cycle_count was already incremented in run_cycle, so the
        // cycle that just ran is (cycle_count - 1).
        let last_cycle = self.cycle_count.saturating_sub(1);
        for (i, task) in self.tasks.iter().enumerate() {
            let interval = self.task_intervals[i];
            // Only snapshot tasks that actually ran this cycle
            if interval > 1 && !last_cycle.is_multiple_of(interval) {
                continue;
            }
            if let (Some(mid), Some(data)) = (task.module_id(), task.snapshot()) {
                snapshots.push((mid, data));
            }
        }
        snapshots
    }
}

/// Yield CPU between collection stages
///
/// Called between each task's collection to avoid continuous CPU occupation
/// that would cause vCPU steal in full-sell virtualization scenarios.
fn inter_stage_yield() {
    cpu_yield();
}

// ============================================================================
// Public yield utilities
// ============================================================================

/// Voluntary CPU yield using `std::thread::yield_now()`.
///
/// This is the core yield primitive used throughout the daemon to avoid
/// continuous CPU occupation. All write paths (module data, trigger log)
/// call this after completing an I/O operation.
///
/// Uses the Rust standard library `std::thread::yield_now()` which
/// delegates to the platform-specific yield mechanism:
/// - Linux (x86_64 / aarch64 / riscv64): `sched_yield(2)`
/// - Other POSIX: `sched_yield(2)`
///
/// This is portable across all architectures Rust supports (including ARM).
#[inline]
pub fn cpu_yield() {
    std::thread::yield_now();
}

/// Execute a write operation and yield CPU afterwards.
///
/// This is a generic wrapper that ensures every disk write in daemon mode
/// is followed by a voluntary CPU yield. This prevents long write bursts
/// from monopolizing the CPU, which is critical in virtualized environments
/// where systop shares physical cores with guest vCPUs.
///
/// Uses `std::thread::yield_now()` for cross-platform compatibility
/// (x86_64, aarch64, riscv64, etc.).
///
/// # Arguments
/// * `write_fn` - The write operation closure. Returns `anyhow::Result<T>`.
///
/// # Returns
/// The result of the write operation (yield happens regardless of success/failure).
///
/// # Example
/// ```ignore
/// write_with_yield(|| recorder.record(module_id, &data))?;
/// write_with_yield(|| writer.write_event(&event))?;
/// ```
#[inline]
pub fn write_with_yield<T, F>(write_fn: F) -> anyhow::Result<T>
where
    F: FnOnce() -> anyhow::Result<T>,
{
    let result = write_fn();
    cpu_yield();
    result
}
