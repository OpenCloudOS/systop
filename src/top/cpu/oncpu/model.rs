// Data shared by the per-CPU eBPF runtime query and its UI.

use std::collections::HashMap;

/// `/proc/stat` cumulative jiffies for one CPU.
/// Guest time is already folded into `user` / `nice` by the kernel.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ProcTicks {
    pub user: u64,
    pub nice: u64,
    pub system: u64,
    pub idle: u64,
    pub iowait: u64,
    pub irq: u64,
    pub softirq: u64,
    pub steal: u64,
}

impl ProcTicks {
    pub fn total(&self) -> u64 {
        self.user
            + self.nice
            + self.system
            + self.idle
            + self.iowait
            + self.irq
            + self.softirq
            + self.steal
    }
}

/// Cumulative runtime observed by the BPF program at one sampling instant.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RuntimeSample {
    /// TID → cumulative runtime (ns) on the selected CPU, including
    /// switch-out accounting done by BPF.
    pub cumulative: HashMap<u32, u64>,
    /// TID currently running on the selected CPU (0 means idle).
    pub current_tid: u32,
    /// When that TID switched in, in CLOCK_MONOTONIC ns.
    pub current_started_ns: u64,
    /// Sampling instant, in CLOCK_MONOTONIC ns.
    pub now_ns: u64,
    /// `/proc/stat` cumulative counters for the selected CPU.
    pub proc_ticks: Option<ProcTicks>,
}

/// Process metadata resolved from procfs for one TID reported by BPF.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TaskMeta {
    pub tgid: u32,
    pub ppid: u32,
    /// Thread-group leader start time, used to guard PID reuse.
    pub starttime: u64,
    pub user: String,
    pub command: String,
    pub state: char,
    pub nice: i32,
    pub total_threads: u32,
}

/// Supplies process metadata for TIDs with non-zero runtime in the interval.
pub trait MetaResolver: Send {
    fn resolve(&mut self, tid: u32) -> Option<TaskMeta>;
}

/// One process row for the selected CPU.
#[derive(Debug, Clone, PartialEq)]
pub struct OnCpuProcess {
    pub tgid: u32,
    pub ppid: u32,
    /// Thread-group leader start time. Together with `tgid` this is stable
    /// across PID reuse and is used by the UI to keep its selected row.
    pub starttime: u64,
    pub user: String,
    pub command: String,
    pub state: char,
    pub nice: i32,
    /// TIDs of this process that ran on the selected CPU in the interval.
    pub running_threads: usize,
    pub total_threads: u32,
    /// Runtime on the selected CPU as a percentage of one logical core.
    pub cpu_pct: f64,
}

/// Snapshot published by the query worker for one UI generation.
#[derive(Debug, Clone, PartialEq)]
pub struct OnCpuSnapshot {
    pub cpu_id: usize,
    pub generation: u64,
    pub rows: Vec<OnCpuProcess>,
    /// True after the first runtime sample established a baseline.
    pub sampled: bool,
    /// `/proc/stat` busy percentage (100 - idle), over the same interval.
    pub total_pct: Option<f64>,
    /// Sum of all BPF-attributed task CPU% (equals the sum of row CPU%).
    pub tasks_pct: f64,
    /// Same-window /proc/stat state percentages: user+nice and
    /// system+irq+softirq, plus their component states.
    pub usr_pct: f64,
    pub sys_pct: f64,
    pub user_pct: f64,
    pub nice_pct: f64,
    pub system_pct: f64,
    pub irq_pct: f64,
    pub softirq_pct: f64,
    pub idle_pct: f64,
    /// Non-task components included in `total_pct`.
    pub iowait_pct: f64,
    pub steal_pct: f64,
    /// BPF load/attach or map-read failure.
    pub error: Option<String>,
}
