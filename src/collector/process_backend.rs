// Process collection backend abstraction layer
//
// Defines the ProcessBackend trait for two-layer fallback:
//   Layer 0: task_iter (BPF iter/task, kernel-side enumeration) - Linux 5.8+
//   Layer 1: /proc direct read - always-available fallback
//
// All layers share a common /proc/{pid}/stat supplement for RSS/VIRT/state/threads.

use std::collections::HashMap;
use std::fmt;

use super::procfs::{
    read_proc_pid_cmdline_short, read_proc_pid_status, uid_to_username as procfs_uid_to_username,
};

/// Raw process data from a backend.
/// Fields are Option because different backends provide different subsets.
#[derive(Debug, Clone, Default)]
pub struct RawProcessData {
    pub pid: u32,
    /// Thread group ID (process ID). For eBPF backend, this is set from BPF map.
    /// For procfs backend, tgid == pid (it only enumerates processes).
    pub tgid: Option<u32>,
    pub uid: Option<u32>,
    /// User CPU time in clock ticks (from /proc/stat)
    pub cpu_utime_ticks: Option<u64>,
    /// System CPU time in clock ticks
    pub cpu_stime_ticks: Option<u64>,
    /// Disk read bytes (cumulative)
    pub io_read_bytes: Option<u64>,
    /// Disk write bytes (cumulative)
    pub io_write_bytes: Option<u64>,
    pub nice: Option<i32>,
    /// Short command name (16~32 bytes from comm/ac_comm)
    pub comm: Option<String>,
    /// Process start time (clock ticks since boot)
    pub starttime: Option<u64>,
    // --- Fields from /proc/{pid}/stat supplement ---
    pub rss_pages: Option<u64>,
    pub vsize_bytes: Option<u64>,
    pub state: Option<char>,
    pub threads: Option<u32>,
    /// Last CPU the process was running on (from /proc/{pid}/stat field 38)
    pub processor: Option<u32>,
    /// Guest CPU time in clock ticks (from /proc/{pid}/stat field 43)
    /// NOTE: the kernel already includes guest_time in utime, so to get
    /// pure user-space time you must subtract guest_time from utime.
    pub guest_time_ticks: Option<u64>,
    // --- Network I/O (from /proc/{pid}/net/dev, namespace-level, cumulative) ---
    /// Network receive bytes (cumulative, all interfaces)
    pub net_rx_bytes: Option<u64>,
    /// Network transmit bytes (cumulative, all interfaces)
    pub net_tx_bytes: Option<u64>,
    /// Network receive packets (cumulative, all interfaces)
    pub net_rx_packets: Option<u64>,
    /// Network transmit packets (cumulative, all interfaces)
    pub net_tx_packets: Option<u64>,
    // --- Delay accounting fields (all in nanoseconds, cumulative) ---
    /// CPU run-queue delay (ns) — time waiting for CPU while runnable (v1+)
    pub cpu_delay_total: Option<u64>,
    /// Block IO delay (ns) — time waiting for sync block IO (v1+)
    pub blkio_delay_total: Option<u64>,
    /// Swap-in delay (ns) — time waiting for page fault IO (v1+)
    pub swapin_delay_total: Option<u64>,
    /// Memory reclaim delay (ns) — time waiting for memory reclaim (v7+, kernel 2.6.32+)
    pub freepages_delay_total: Option<u64>,
    /// Thrashing delay (ns) — time waiting for thrashing page (v8+, kernel 4.20+)
    pub thrashing_delay_total: Option<u64>,
    /// Compaction delay (ns) — time waiting for memory compaction (v10+, kernel 5.13+)
    pub compact_delay_total: Option<u64>,
    /// Write-protect copy delay (ns) — COW fault delay (v12+, kernel 6.4+)
    pub wpcopy_delay_total: Option<u64>,
    /// IRQ/SoftIRQ delay (ns) — time in IRQ context (v13+, kernel 6.6+)
    pub irq_delay_total: Option<u64>,
    // --- Context switches ---
    /// Voluntary context switches (cumulative)
    pub nvcsw: Option<u64>,
    /// Involuntary context switches (cumulative)
    pub nivcsw: Option<u64>,
    /// Whether this entry represents a thread (from collect_raw_threads).
    /// When true, supplement_stat reads /proc/{tgid}/task/{tid}/stat (thread-level)
    /// even when pid == tgid (main thread), avoiding the process-level aggregated
    /// values from /proc/{pid}/stat that would cause double-counting.
    pub is_thread_view: bool,
}

/// Backend selection preference
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BackendPreference {
    Auto,
    TaskIter,
    Procfs,
}

impl fmt::Display for BackendPreference {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            BackendPreference::Auto => write!(f, "auto"),
            BackendPreference::TaskIter => write!(f, "task_iter"),
            BackendPreference::Procfs => write!(f, "procfs"),
        }
    }
}

impl BackendPreference {
    pub fn from_str(s: &str) -> Self {
        match s.to_lowercase().as_str() {
            "task_iter" | "taskiter" | "iter" => BackendPreference::TaskIter,
            "procfs" | "proc" => BackendPreference::Procfs,
            _ => BackendPreference::Auto,
        }
    }
}

/// Trait for process data collection backends.
pub trait ProcessBackend: Send {
    /// Backend name for logging
    fn name(&self) -> &str;
    /// Test if this backend is available on the current system.
    fn available(&self) -> bool;
    /// Collect raw process data for all active processes.
    fn collect_raw(&mut self) -> anyhow::Result<Vec<RawProcessData>>;
    /// Collect raw thread-level data (one entry per thread).
    /// Default implementation falls back to collect_raw() (process-level only).
    fn collect_raw_threads(&mut self) -> anyhow::Result<Vec<RawProcessData>> {
        self.collect_raw()
    }
    /// Cleanup resources
    fn cleanup(&mut self) {}
}

/// Common utilities for /proc/{pid}/stat supplement reading.
pub struct ProcSupplement {
    uid_cache: HashMap<u32, String>,
    cmdline_cache: HashMap<u32, String>,
    seen_pids: Vec<u32>,
}

impl Default for ProcSupplement {
    fn default() -> Self {
        Self::new()
    }
}

impl ProcSupplement {
    pub fn new() -> Self {
        Self {
            uid_cache: HashMap::with_capacity(64),
            cmdline_cache: HashMap::with_capacity(512),
            seen_pids: Vec::with_capacity(512),
        }
    }

    pub fn begin_cycle(&mut self) {
        self.seen_pids.clear();
    }

    pub fn end_cycle(&mut self) {
        if self.cmdline_cache.len() > self.seen_pids.len() * 2 {
            self.seen_pids.sort_unstable();
            self.cmdline_cache
                .retain(|pid, _| self.seen_pids.binary_search(pid).is_ok());
        }
    }

    /// Supplement a RawProcessData with fields from /proc/{pid}/stat (or /proc/{tgid}/task/{tid}/stat for threads).
    /// Returns false if the process/thread no longer exists.
    ///
    /// **Optimization**: When the BPF task_iter backend has already provided most
    /// fields (utime, stime, state, nice, threads, starttime, vsize, processor,
    /// guest_time), this function only reads /proc for the few missing fields
    /// (typically just rss_pages), avoiding the full /proc/{pid}/stat pread
    /// syscall for the majority of processes.
    pub fn supplement_stat(&mut self, data: &mut RawProcessData) -> bool {
        let pid = data.pid;
        let tgid = data.tgid.unwrap_or(pid);
        self.seen_pids.push(pid);

        // Check if all /proc/stat fields are already populated (e.g. from BPF task_iter).
        // If so, we can skip the expensive /proc/{pid}/stat pread entirely —
        // only fall through if at least one stat field is missing.
        let need_stat = data.comm.is_none()
            || data.state.is_none()
            || data.cpu_utime_ticks.is_none()
            || data.cpu_stime_ticks.is_none()
            || data.nice.is_none()
            || data.threads.is_none()
            || data.starttime.is_none()
            || data.vsize_bytes.is_none()
            || data.rss_pages.is_none()
            || data.processor.is_none()
            || data.guest_time_ticks.is_none();

        if need_stat {
            // Use centralized /proc/{pid}/stat parser
            use super::procfs::{read_proc_pid_stat, read_proc_tid_stat};

            // Choose the correct /proc path based on context:
            // - Thread view (is_thread_view=true): always use /proc/{tgid}/task/{tid}/stat
            //   to get per-thread utime/stime/processor values, even for the main thread
            //   (tid==tgid). Using /proc/{pid}/stat for the main thread would return
            //   process-level aggregated values (thread_group_cputime), causing
            //   double-counting when aggregating thread CPU% and identical CPUNR.
            // - Process view (is_thread_view=false, pid==tgid): use /proc/{pid}/stat
            //   to get process-level aggregated values (matching top/htop behavior).
            let stat = if data.is_thread_view || pid != tgid {
                read_proc_tid_stat(tgid, pid)
            } else {
                read_proc_pid_stat(pid)
            };

            let stat = match stat {
                Some(s) => s,
                None => return false,
            };

            if data.comm.is_none() {
                data.comm = Some(stat.comm);
            }
            if data.state.is_none() {
                data.state = Some(stat.state);
            }
            if data.cpu_utime_ticks.is_none() {
                data.cpu_utime_ticks = Some(stat.utime);
            }
            if data.cpu_stime_ticks.is_none() {
                data.cpu_stime_ticks = Some(stat.stime);
            }
            if data.nice.is_none() {
                data.nice = Some(stat.nice);
            }
            if data.threads.is_none() {
                data.threads = Some(stat.num_threads);
            }
            if data.starttime.is_none() {
                data.starttime = Some(stat.starttime);
            }
            if data.vsize_bytes.is_none() {
                data.vsize_bytes = Some(stat.vsize);
            }
            if data.rss_pages.is_none() {
                data.rss_pages = Some(stat.rss);
            }
            if data.processor.is_none() {
                data.processor = Some(stat.processor);
            }
            if data.guest_time_ticks.is_none() {
                data.guest_time_ticks = Some(stat.guest_time);
            }
        }

        // Supplement uid and tgid from /proc status if needed.
        let need_uid = data.uid.is_none();
        let need_tgid = data.tgid.is_none() || data.tgid == Some(0);
        if need_uid || need_tgid {
            let status_pid = if pid != tgid { tgid } else { pid };
            let status = read_proc_pid_status(status_pid);
            if need_uid {
                data.uid = status.uid;
            }
            if need_tgid {
                data.tgid = status.tgid.or(Some(pid));
            }
        }

        true
    }

    /// Resolve uid to username, with caching.
    pub fn uid_to_username(&mut self, uid: u32) -> String {
        if let Some(name) = self.uid_cache.get(&uid) {
            return name.clone();
        }
        let name = procfs_uid_to_username(uid);
        self.uid_cache.insert(uid, name.clone());
        name
    }

    /// Get cached or read cmdline for a process.
    pub fn get_cmdline(&mut self, pid: u32, fallback_comm: &str) -> String {
        if let Some(cached) = self.cmdline_cache.get(&pid) {
            return cached.clone();
        }
        let cmd = read_proc_pid_cmdline_short(pid).unwrap_or_else(|| fallback_comm.to_string());
        self.cmdline_cache.insert(pid, cmd.clone());
        cmd
    }
}

// All /proc/{pid} reading helpers (read_proc_uid_tgid, read_cmdline,
// lookup_username, parse_u64) have been consolidated into
// crate::collector::procfs (per-PID API section).

// ============================================================================
// Backend Availability Detection
// ============================================================================

/// Status of a single backend's availability
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BackendStatus {
    /// Backend is available and working
    Available,
    /// Backend is not available (with reason)
    Unavailable,
    /// Backend is a stub / not yet implemented
    NotImplemented,
}

impl fmt::Display for BackendStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            BackendStatus::Available => write!(f, "ok"),
            BackendStatus::Unavailable => write!(f, "n/a"),
            BackendStatus::NotImplemented => write!(f, "stub"),
        }
    }
}

/// Availability status of all process collection backends
#[derive(Debug, Clone)]
pub struct BackendAvailability {
    pub task_iter: BackendStatus,
    pub task_iter_reason: String,
    pub procfs: BackendStatus,
    /// Which backend is actually active
    pub active_backend: String,
}

impl BackendAvailability {
    /// Probe all backends and return their availability status
    pub fn probe() -> Self {
        use super::task_iter_backend::TaskIterBackend;

        // Task iter probe — requires Linux 5.8+ with BPF iter support
        let task_iter_backend = TaskIterBackend::new();
        let (task_iter, task_iter_reason) = if task_iter_backend.available() {
            (
                BackendStatus::Available,
                "bpf iter/task, direct kernel enumeration".to_string(),
            )
        } else {
            let reason = task_iter_backend.unavail_reason().to_string();
            if reason.contains("compiled without") || reason.contains("disabled") {
                (BackendStatus::NotImplemented, reason)
            } else {
                (BackendStatus::Unavailable, reason)
            }
        };

        // Procfs is always available
        let procfs = BackendStatus::Available;

        Self {
            task_iter,
            task_iter_reason,
            procfs,
            active_backend: String::new(), // will be set after backend selection
        }
    }
}

// ============================================================================
// ProcessBackendSelector
// ============================================================================

use super::procfs_backend::ProcfsBackend;
use super::task_iter_backend::TaskIterBackend;

pub struct ProcessBackendSelector;

impl ProcessBackendSelector {
    /// Try backends in priority order: task_iter > procfs
    pub fn select(preference: BackendPreference) -> Box<dyn ProcessBackend> {
        match preference {
            BackendPreference::Auto => Self::auto_select(),
            BackendPreference::TaskIter => {
                let b = TaskIterBackend::new();
                if b.available() {
                    log::info!("Process backend: {} (forced)", b.name());
                    return Box::new(b);
                }
                log::warn!(
                    "task_iter backend not available: {}, falling back to auto-detect",
                    b.unavail_reason()
                );
                Self::auto_select()
            }
            BackendPreference::Procfs => {
                let b = ProcfsBackend::new();
                log::info!("Process backend: {} (forced)", b.name());
                Box::new(b)
            }
        }
    }

    fn auto_select() -> Box<dyn ProcessBackend> {
        // Layer 0: Try task_iter (BPF iter/task, Linux 5.8+)
        let task_iter = TaskIterBackend::new();
        if task_iter.available() {
            log::info!("Process backend: {} (auto)", task_iter.name());
            return Box::new(task_iter);
        }
        // Layer 1: /proc fallback
        let procfs = ProcfsBackend::new();
        log::info!("Process backend: {} (fallback)", procfs.name());
        Box::new(procfs)
    }
}
