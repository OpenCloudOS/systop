// Process collector for homepage
//
// Uses ProcessBackend trait abstraction to collect process data.
// Homepage uses Auto backend preference: task_iter > procfs.
use std::collections::HashMap;
use std::fs;
use std::sync::Arc;

use crate::collector::process_backend::{
    BackendPreference, ProcSupplement, ProcessBackend, ProcessBackendSelector,
};
// Homepage uses Auto backend preference for best performance

/// Comparator over two process rows.
type ProcessCmp = Box<dyn Fn(&ProcessInfo, &ProcessInfo) -> std::cmp::Ordering>;

/// Every process-table column is sortable; `s` walks [`Self::ORDER`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProcessSortField {
    Pid,
    User,
    Cpu,
    SysCpu,
    UsrCpu,
    Guest,
    Mem,
    Rss,
    Virt,
    State,
    Nice,
    Threads,
    CpuNr,
    IoRead,
    IoWrite,
    Command,
    /// Read + write combined. Not a table column: the IO module sorts its
    /// process view by total IO, so it never appears in [`Self::ORDER`].
    Io,
}

impl ProcessSortField {
    /// Columns in table order, so cycling follows what the user sees.
    const ORDER: [ProcessSortField; 16] = [
        ProcessSortField::Pid,
        ProcessSortField::User,
        ProcessSortField::Cpu,
        ProcessSortField::SysCpu,
        ProcessSortField::UsrCpu,
        ProcessSortField::Guest,
        ProcessSortField::Mem,
        ProcessSortField::Rss,
        ProcessSortField::Virt,
        ProcessSortField::State,
        ProcessSortField::Nice,
        ProcessSortField::Threads,
        ProcessSortField::CpuNr,
        ProcessSortField::IoRead,
        ProcessSortField::IoWrite,
        ProcessSortField::Command,
    ];

    pub fn label(&self) -> &'static str {
        match self {
            ProcessSortField::Pid => "PID",
            ProcessSortField::User => "USER",
            ProcessSortField::Cpu => "CPU%",
            ProcessSortField::SysCpu => "SYSCPU",
            ProcessSortField::UsrCpu => "USRCPU",
            ProcessSortField::Guest => "GUEST",
            ProcessSortField::Mem => "MEM%",
            ProcessSortField::Rss => "RSS",
            ProcessSortField::Virt => "VIRT",
            ProcessSortField::State => "S",
            ProcessSortField::Nice => "NI",
            ProcessSortField::Threads => "THR",
            ProcessSortField::CpuNr => "CPUNR",
            ProcessSortField::IoRead => "IO_R",
            ProcessSortField::IoWrite => "IO_W",
            ProcessSortField::Command => "COMMAND",
            ProcessSortField::Io => "IO",
        }
    }

    pub fn next(self) -> ProcessSortField {
        let i = Self::ORDER.iter().position(|f| *f == self).unwrap_or(0);
        Self::ORDER[(i + 1) % Self::ORDER.len()]
    }

    /// Ascending comparison: smallest first, alphabetical for text columns.
    fn cmp_asc(self) -> ProcessCmp {
        use std::cmp::Ordering;
        match self {
            ProcessSortField::Pid => Box::new(|a, b| a.pid.cmp(&b.pid)),
            ProcessSortField::User => Box::new(|a, b| a.user.cmp(&b.user)),
            ProcessSortField::Cpu => {
                Box::new(|a, b| a.cpu_pct.partial_cmp(&b.cpu_pct).unwrap_or(Ordering::Equal))
            }
            ProcessSortField::SysCpu => Box::new(|a, b| {
                a.cpu_sys_pct
                    .partial_cmp(&b.cpu_sys_pct)
                    .unwrap_or(Ordering::Equal)
            }),
            ProcessSortField::UsrCpu => Box::new(|a, b| {
                a.cpu_user_pct
                    .partial_cmp(&b.cpu_user_pct)
                    .unwrap_or(Ordering::Equal)
            }),
            ProcessSortField::Guest => Box::new(|a, b| {
                a.cpu_guest_pct
                    .partial_cmp(&b.cpu_guest_pct)
                    .unwrap_or(Ordering::Equal)
            }),
            ProcessSortField::Mem => {
                Box::new(|a, b| a.mem_pct.partial_cmp(&b.mem_pct).unwrap_or(Ordering::Equal))
            }
            ProcessSortField::Rss => Box::new(|a, b| a.rss_kb.cmp(&b.rss_kb)),
            ProcessSortField::Virt => Box::new(|a, b| a.virt_kb.cmp(&b.virt_kb)),
            ProcessSortField::State => Box::new(|a, b| a.state.cmp(&b.state)),
            ProcessSortField::Nice => Box::new(|a, b| a.nice.cmp(&b.nice)),
            ProcessSortField::Threads => Box::new(|a, b| a.threads.cmp(&b.threads)),
            ProcessSortField::CpuNr => Box::new(|a, b| a.processor.cmp(&b.processor)),
            ProcessSortField::IoRead => Box::new(|a, b| a.io_read_bytes.cmp(&b.io_read_bytes)),
            ProcessSortField::IoWrite => Box::new(|a, b| a.io_write_bytes.cmp(&b.io_write_bytes)),
            ProcessSortField::Command => Box::new(|a, b| a.command.cmp(&b.command)),
            ProcessSortField::Io => Box::new(|a, b| {
                (a.io_read_bytes + a.io_write_bytes).cmp(&(b.io_read_bytes + b.io_write_bytes))
            }),
        }
    }

    /// Columns whose interesting end is the top: the busy / big rows first.
    fn big_first(self) -> bool {
        matches!(
            self,
            ProcessSortField::Cpu
                | ProcessSortField::SysCpu
                | ProcessSortField::UsrCpu
                | ProcessSortField::Guest
                | ProcessSortField::Mem
                | ProcessSortField::Rss
                | ProcessSortField::Virt
                | ProcessSortField::Threads
                | ProcessSortField::IoRead
                | ProcessSortField::IoWrite
                | ProcessSortField::Io
        )
    }

    /// Whether `reverse` (the `S` key) leaves this column largest-first.
    pub fn descending(self, reverse: bool) -> bool {
        self.big_first() ^ reverse
    }
}

#[derive(Debug, Clone)]
pub struct ProcessInfo {
    pub pid: u32,
    /// Thread group ID (process ID). For thread view, this groups threads.
    pub tgid: u32,
    pub user: String,
    /// Total CPU% (user + system + guest), relative to one CPU core (100% = 1 core fully used)
    pub cpu_pct: f64,
    /// User-space CPU% (relative to one CPU core, excluding guest)
    pub cpu_user_pct: f64,
    /// System/kernel CPU% (relative to one CPU core)
    pub cpu_sys_pct: f64,
    /// Guest CPU% (time running a virtual CPU, already included in user time by kernel)
    pub cpu_guest_pct: f64,
    pub mem_pct: f64,
    pub rss_kb: u64,
    pub virt_kb: u64,
    pub state: char,
    pub nice: i32,
    pub command: String,
    pub io_read_bytes: u64,
    pub io_write_bytes: u64,
    pub threads: u32,
    /// Last CPU the process was running on
    pub processor: u32,
}

/// Display mode: process-level (default) or thread-level
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProcessViewMode {
    /// Show processes (aggregate threads by tgid)
    Process,
    /// Show individual threads
    Thread,
}

impl ProcessViewMode {
    pub fn label(&self) -> &'static str {
        match self {
            ProcessViewMode::Process => "process",
            ProcessViewMode::Thread => "thread",
        }
    }

    pub fn toggle(&self) -> Self {
        match self {
            ProcessViewMode::Process => ProcessViewMode::Thread,
            ProcessViewMode::Thread => ProcessViewMode::Process,
        }
    }
}

pub struct ProcessCollector {
    /// The active process collection backend (always procfs for homepage)
    backend: Box<dyn ProcessBackend>,
    /// Common /proc supplement utilities (uid cache, cmdline cache)
    supplement: ProcSupplement,
    /// Previous CPU (utime, stime, guest_time, starttime) per process for delta calculation
    prev_times: HashMap<u32, (u64, u64, u64, u64)>,
    /// Previous IO bytes per process for delta calculation
    prev_io: HashMap<u32, (u64, u64)>,
    /// Previous total CPU ticks from /proc/stat (all CPUs combined: user+nice+system+idle+iowait+irq+softirq+steal)
    prev_total_cpu_ticks: u64,
    /// Number of online CPUs (from /proc/stat cpu<N> lines)
    nrcpu: u32,
    /// Total system memory in KB (for mem% calculation)
    total_mem_kb: u64,
    /// The full collection for the current view mode, sorted by the active
    /// sort field (thread view keeps threads grouped under their process).
    ///
    /// Shared with snapshots via `Arc`, so publishing costs a refcount bump
    /// rather than a deep copy of every process — which is why the table can
    /// show every process instead of a capped top-N.
    ///
    /// Lookups that must find a process regardless of rank (the detail view)
    /// and counts that must cover the host (the PRC state counts) read this.
    /// The CPU affinity filter is *not* applied here; it is a display-time
    /// filter, like the text filter.
    pub all: Arc<Vec<ProcessInfo>>,
    /// Total number of processes found
    pub task_total: u32,
    /// Number of running processes
    pub task_running: u32,
    /// Display mode: process or thread view
    pub view_mode: ProcessViewMode,
    /// Raw thread-level data before aggregation (only used when eBPF backend)
    thread_data: Vec<ProcessInfo>,
    /// CPU filter: only show processes whose last-used CPU (processor field)
    /// is in the given CPU set. None means no filter.
    pub cpu_filter: Option<Vec<usize>>,
}

impl Default for ProcessCollector {
    fn default() -> Self {
        Self::new()
    }
}

impl ProcessCollector {
    pub fn new() -> Self {
        Self::with_preference(BackendPreference::Auto)
    }

    /// Return the name of the active process collection backend
    pub fn backend_name(&self) -> &str {
        self.backend.name()
    }

    /// Create with a specific backend preference (used by IO and other sub-modules).
    pub fn with_preference(preference: BackendPreference) -> Self {
        let total_mem_kb = fs::read_to_string("/proc/meminfo")
            .ok()
            .and_then(|s| {
                s.lines()
                    .find(|l| l.starts_with("MemTotal:"))
                    .and_then(|l| l.split_whitespace().nth(1))
                    .and_then(|v| v.parse::<u64>().ok())
            })
            .unwrap_or(1);

        let backend = ProcessBackendSelector::select(preference);

        Self {
            backend,
            supplement: ProcSupplement::new(),
            prev_times: HashMap::with_capacity(512), // (utime, stime, guest_time, starttime)
            prev_io: HashMap::with_capacity(512),
            prev_total_cpu_ticks: 0,
            nrcpu: 1,
            total_mem_kb,
            all: Arc::new(Vec::new()),
            task_total: 0,
            task_running: 0,
            view_mode: ProcessViewMode::Process,
            thread_data: Vec::new(),
            cpu_filter: None,
        }
    }

    pub fn collect(&mut self) {
        self.collect_inner(&mut || {});
    }

    /// Cooperative collection: calls `yield_fn` every 100 PIDs to let
    /// the scheduler yield CPU in over-budget situations.
    pub fn collect_cooperative(&mut self, yield_fn: &mut dyn FnMut()) {
        self.collect_inner(yield_fn);
    }

    /// Read the aggregate "cpu" line from /proc/stat to get total CPU ticks
    /// across all CPUs (user + nice + system + idle + iowait + irq + softirq + steal).
    /// Also counts cpu<N> lines to determine nrcpu.
    /// Returns (total_ticks, nrcpu).
    fn read_proc_stat_cpu() -> (u64, u32) {
        let content = match fs::read_to_string("/proc/stat") {
            Ok(c) => c,
            Err(_) => return (0, 1),
        };
        let mut total: u64 = 0;
        let mut nrcpu: u32 = 0;
        for line in content.lines() {
            if line.starts_with("cpu ") {
                // "cpu  user nice system idle iowait irq softirq steal guest guest_nice"
                // Sum all fields (fields[1..]) for total ticks.
                // We exclude guest/guest_nice as they are already included in user/nice.
                let fields: Vec<&str> = line.split_whitespace().collect();
                if fields.len() >= 9 {
                    for f in &fields[1..9] {
                        // user nice system idle iowait irq softirq steal
                        total += f.parse::<u64>().unwrap_or(0);
                    }
                }
            } else if line.starts_with("cpu")
                && line.as_bytes().get(3).is_some_and(|b| b.is_ascii_digit())
            {
                nrcpu += 1;
            }
        }
        (total, nrcpu.max(1))
    }

    /// Internal implementation shared by both `collect` and `collect_cooperative`.
    fn collect_inner(&mut self, yield_fn: &mut dyn FnMut()) {
        // Compute per_cpu_delta from /proc/stat total ticks, matching atop.
        //
        // atop uses:
        //   availcpu = sum of all CPU fields from /proc/stat "cpu" line (delta)
        //   per_cpu_delta = availcpu / nrcpu
        //   cpu% = (process_utime + process_stime) * 100 / per_cpu_delta
        //
        // Because both the process ticks (/proc/{pid}/stat) and the system ticks
        // (/proc/stat) come from the same kernel clock source, there is no
        // wall-clock vs kernel-tick drift that could cause CPU% > 100% for a
        // single thread.  This eliminates the need for any clamp hacks.
        let (cur_total_cpu_ticks, nrcpu) = Self::read_proc_stat_cpu();
        self.nrcpu = nrcpu;
        let per_cpu_delta = if self.prev_total_cpu_ticks > 0 {
            let total_delta = cur_total_cpu_ticks.saturating_sub(self.prev_total_cpu_ticks);
            total_delta as f64 / nrcpu as f64
        } else {
            0.0
        };
        self.prev_total_cpu_ticks = cur_total_cpu_ticks;

        // Collect raw process data from the backend.
        // In thread view mode, use thread-level collection (if supported).
        let raw_data = match self.view_mode {
            ProcessViewMode::Thread => match self.backend.collect_raw_threads() {
                Ok(data) => data,
                Err(e) => {
                    log::warn!("Process backend thread collect failed: {}", e);
                    return;
                }
            },
            ProcessViewMode::Process => match self.backend.collect_raw() {
                Ok(data) => data,
                Err(e) => {
                    log::warn!("Process backend collect failed: {}", e);
                    return;
                }
            },
        };

        self.supplement.begin_cycle();

        let mut new_procs = Vec::with_capacity(raw_data.len());
        let mut running = 0u32;

        for (idx, mut raw) in raw_data.into_iter().enumerate() {
            // Yield CPU every 10 PIDs to avoid monopolizing CPU in daemon mode
            if idx > 0 && idx % 10 == 0 {
                yield_fn();
            }

            // Supplement with /proc/{pid}/stat data (RSS, VIRT, state, threads, etc.)
            if !self.supplement.supplement_stat(&mut raw) {
                continue; // process no longer exists
            }

            let pid = raw.pid;
            let state = raw.state.unwrap_or('?');
            if state == 'R' {
                running += 1;
            }

            let utime = raw.cpu_utime_ticks.unwrap_or(0);
            let stime = raw.cpu_stime_ticks.unwrap_or(0);
            let guest_time = raw.guest_time_ticks.unwrap_or(0);
            let starttime = raw.starttime.unwrap_or(0);
            let rss_pages = raw.rss_pages.unwrap_or(0);
            let vsize = raw.vsize_bytes.unwrap_or(0);
            let nice = raw.nice.unwrap_or(0);
            let threads_from_proc = raw.threads.unwrap_or(1);

            // In thread view, each entry is a single thread.  /proc/{tgid}/task/{tid}/stat
            // reports num_threads for the entire process (e.g. 32 for a 32-thread process),
            // but for CPU% clamping we need the thread count of THIS entry (always 1).
            // This matches atop's photoproc.c:359 where it sets curthr->gen.nthr = 1.
            let threads = if self.view_mode == ProcessViewMode::Thread {
                1
            } else {
                threads_from_proc
            };

            let rss_kb = rss_pages * 4096 / 1024;
            let virt_kb = vsize / 1024;

            // CPU% delta calculation (atop-style).
            //
            // per_cpu_delta = /proc/stat total ticks delta / nrcpu, representing
            // one CPU core's worth of ticks in this interval.
            // cpu_pct = (utime+stime delta) / per_cpu_delta * 100
            //
            // Sanity checks (matching atop's calcdiff + priproc):
            //   1. If utime/stime delta > totusedcpu (all CPUs total ticks delta),
            //      the kernel returned bogus values → reset to 0.
            //      (atop: deviate.c:521-524 "particular kernel versions sometimes
            //      supply a smaller amount for consumed CPU-ticks")
            //   2. total must not exceed nrcpu * 100% (all cores fully used)
            //   3. total must not exceed nthr * 100% (a process/thread can't use
            //      more CPU than it has threads)
            //
            // NOTE: The kernel includes guest_time inside utime, so it stays
            // part of the user percentage (as in top).
            // cpu_user_pct = utime delta / per_cpu_delta * 100  (guest included)
            // cpu_guest_pct = guest_time delta / per_cpu_delta * 100 (subset of user)
            let total_cpu_delta = per_cpu_delta * nrcpu as f64; // = totusedcpu in atop terms
            let (cpu_pct, cpu_user_pct, cpu_sys_pct, cpu_guest_pct) = if per_cpu_delta > 0.0 {
                if let Some(&(prev_utime, prev_stime, prev_guest, prev_st)) =
                    self.prev_times.get(&pid)
                {
                    if prev_st == starttime {
                        let mut u_delta = utime.saturating_sub(prev_utime) as f64;
                        let mut s_delta = stime.saturating_sub(prev_stime) as f64;
                        let mut g_delta = guest_time.saturating_sub(prev_guest) as f64;

                        // Sanity check matching atop's calcdiff():
                        // If a single task's utime or stime delta exceeds the total
                        // system CPU ticks, the kernel returned nonsensical values.
                        // Reset to 0 (atop resets to 1, but 0 is safer for display).
                        if u_delta > total_cpu_delta {
                            u_delta = 0.0;
                            g_delta = 0.0;
                        }
                        if s_delta > total_cpu_delta {
                            s_delta = 0.0;
                        }

                        // Same convention as `top`: guest time stays inside the
                        // user figure (the kernel already folded it into utime),
                        // and `guest` below is the in-guest subset of it.
                        let user = u_delta / per_cpu_delta * 100.0;
                        let sys = s_delta / per_cpu_delta * 100.0;
                        let guest = g_delta / per_cpu_delta * 100.0;
                        let mut total = (u_delta + s_delta) / per_cpu_delta * 100.0;

                        // Sanity clamp matching atop's priproc():
                        // A process can't use more CPU than all cores combined.
                        let max_pct = 100.0 * self.nrcpu as f64;
                        if total > max_pct {
                            total = max_pct;
                        }
                        // A process/thread can't use more CPU than its thread count.
                        // In thread view, threads=1 (set above), so this caps at 100%.
                        let thr_max = 100.0 * threads as f64;
                        if total > thr_max {
                            total = thr_max;
                        }

                        // Scale sub-components proportionally if total was clamped
                        let raw_total = user + guest + sys;
                        if raw_total > 0.0 && total < raw_total {
                            let scale = total / raw_total;
                            (total, user * scale, sys * scale, guest * scale)
                        } else {
                            (total, user, sys, guest)
                        }
                    } else {
                        (0.0, 0.0, 0.0, 0.0)
                    }
                } else {
                    (0.0, 0.0, 0.0, 0.0)
                }
            } else {
                (0.0, 0.0, 0.0, 0.0)
            };

            let mem_pct = if self.total_mem_kb > 0 {
                rss_kb as f64 / self.total_mem_kb as f64 * 100.0
            } else {
                0.0
            };

            self.prev_times
                .insert(pid, (utime, stime, guest_time, starttime));

            // IO delta calculation
            let io_r_total = raw.io_read_bytes.unwrap_or(0);
            let io_w_total = raw.io_write_bytes.unwrap_or(0);
            let (prev_r, prev_w) = self
                .prev_io
                .get(&pid)
                .copied()
                .unwrap_or((io_r_total, io_w_total));
            self.prev_io.insert(pid, (io_r_total, io_w_total));
            let io_read_bytes = io_r_total.saturating_sub(prev_r);
            let io_write_bytes = io_w_total.saturating_sub(prev_w);

            // Processor (last CPU the process ran on)
            let processor = raw.processor.unwrap_or(0);

            // Resolve user and command
            let uid = raw.uid.unwrap_or(0);
            let user = self.supplement.uid_to_username(uid);
            let comm = raw.comm.as_deref().unwrap_or("?");
            let tgid = raw.tgid.unwrap_or(pid);
            // In thread view, show the thread name (comm from /proc/{tgid}/task/{tid}/stat)
            // In process view, show the full command line (cmdline from /proc/{pid}/cmdline)
            let command = if self.view_mode == ProcessViewMode::Thread && tgid != pid {
                format!("├─{}", comm)
            } else {
                self.supplement.get_cmdline(pid, comm)
            };

            new_procs.push(ProcessInfo {
                pid,
                tgid: raw.tgid.unwrap_or(pid),
                user,
                cpu_pct,
                cpu_user_pct,
                cpu_sys_pct,
                cpu_guest_pct,
                mem_pct,
                rss_kb,
                virt_kb,
                state,
                nice,
                command,
                io_read_bytes,
                io_write_bytes,
                threads: threads_from_proc, // store the real thread count for display
                processor,
            });
        }

        self.supplement.end_cycle();
        self.task_total = new_procs.len() as u32;
        self.task_running = running;

        // Store thread-level data and aggregate to process-level if needed
        self.thread_data = new_procs;
        self.apply_view_mode();

        // Cleanup stale prev_times and prev_io entries periodically
        if self.prev_times.len() > self.all.len() * 2 {
            let pids: std::collections::HashSet<u32> =
                self.thread_data.iter().map(|p| p.pid).collect();
            self.prev_times.retain(|pid, _| pids.contains(pid));
            self.prev_io.retain(|pid, _| pids.contains(pid));
        }
    }

    /// Toggle between process and thread view mode
    pub fn toggle_view_mode(&mut self) {
        self.view_mode = self.view_mode.toggle();
        // Clear prev_times on view switch: process-view stores process-level
        // aggregated utime/stime (from /proc/{pid}/stat) while thread-view stores
        // per-thread values (from /proc/{tgid}/task/{tid}/stat). Mixing these in
        // delta calculation produces wildly incorrect CPU% on the first collection
        // after a switch. Clearing forces a fresh baseline (first collection shows 0%).
        self.prev_times.clear();
        self.prev_io.clear();
        self.apply_view_mode();
    }

    /// Apply current view mode: aggregate threads into processes or show raw
    /// threads.
    ///
    /// Publishes the *full* collection to `all`. The display list in
    /// `processes` is rebuilt afterwards by `sort_by`, which applies the CPU
    /// filter and the top-N cap — so `all` always keeps every collected row.
    fn apply_view_mode(&mut self) {
        let full = match self.view_mode {
            ProcessViewMode::Thread => self.thread_view_rows(),
            ProcessViewMode::Process => Self::aggregate_by_tgid(&self.thread_data),
        };
        self.task_total = full.len() as u32;
        self.task_running = full.iter().filter(|p| p.state == 'R').count() as u32;
        self.all = Arc::new(full);
    }

    /// Thread view rows: every thread, with the leader thread (pid == tgid)
    /// carrying the process-wide totals so the first line of each thread group
    /// shows the whole process. Matches htop's thread view behavior.
    fn thread_view_rows(&self) -> Vec<ProcessInfo> {
        let mut rows = self.thread_data.clone();

        // Build per-tgid aggregates
        let mut agg_map: HashMap<u32, (f64, f64, f64, f64, f64, u64, u64, u64, u64, char)> =
            HashMap::new();
        for t in &rows {
            let entry = agg_map
                .entry(t.tgid)
                .or_insert((0.0, 0.0, 0.0, 0.0, 0.0, 0, 0, 0, 0, 'S'));
            entry.0 += t.cpu_pct; // total cpu%
            entry.1 += t.cpu_user_pct; // user cpu%
            entry.2 += t.cpu_sys_pct; // sys cpu%
            entry.3 += t.cpu_guest_pct; // guest cpu%
            entry.4 = entry.4.max(t.mem_pct); // mem% (shared address space)
            entry.5 = entry.5.max(t.rss_kb); // rss (shared)
            entry.6 = entry.6.max(t.virt_kb); // virt (shared)
            entry.7 += t.io_read_bytes; // io read
            entry.8 += t.io_write_bytes; // io write
            if t.state == 'R' {
                entry.9 = 'R'; // any thread running → process running
            }
        }

        // Replace leader thread values with aggregates
        for p in rows.iter_mut() {
            if p.pid == p.tgid
                && let Some(agg) = agg_map.get(&p.tgid)
            {
                p.cpu_pct = agg.0;
                p.cpu_user_pct = agg.1;
                p.cpu_sys_pct = agg.2;
                p.cpu_guest_pct = agg.3;
                p.mem_pct = agg.4;
                p.rss_kb = agg.5;
                p.virt_kb = agg.6;
                p.io_read_bytes = agg.7;
                p.io_write_bytes = agg.8;
                p.state = agg.9;
            }
        }
        rows
    }

    /// Aggregate thread-level ProcessInfo into process-level by grouping on tgid.
    /// For non-eBPF backends where tgid == pid, this is essentially a no-op passthrough.
    fn aggregate_by_tgid(threads: &[ProcessInfo]) -> Vec<ProcessInfo> {
        use std::collections::HashMap;

        let mut map: HashMap<u32, ProcessInfo> = HashMap::with_capacity(threads.len());

        for t in threads {
            let tgid = t.tgid;
            if let Some(existing) = map.get_mut(&tgid) {
                // Aggregate: sum CPU%, MEM%, IO; take max RSS/VIRT (shared address space);
                // keep the leader's state/user/command; sum threads
                existing.cpu_pct += t.cpu_pct;
                existing.cpu_user_pct += t.cpu_user_pct;
                existing.cpu_sys_pct += t.cpu_sys_pct;
                existing.cpu_guest_pct += t.cpu_guest_pct;
                // RSS/VIRT: all threads in a process share the same address space,
                // use the max observed value (should all be the same, but threads
                // that have /proc/{tid}/stat may report slightly different rss)
                existing.rss_kb = existing.rss_kb.max(t.rss_kb);
                existing.virt_kb = existing.virt_kb.max(t.virt_kb);
                existing.mem_pct = existing.mem_pct.max(t.mem_pct);
                existing.io_read_bytes += t.io_read_bytes;
                existing.io_write_bytes += t.io_write_bytes;
                existing.threads += 1;
                // Processor: use the one from the most CPU-active thread
                if t.cpu_pct > existing.cpu_pct - (existing.cpu_pct - t.cpu_pct) {
                    // Keep the processor of the thread with the highest individual CPU%
                    // (this is a simplification; just use the last seen processor)
                }
                // If any thread is Running, mark the process as Running
                if t.state == 'R' {
                    existing.state = 'R';
                }
            } else {
                let mut proc_info = t.clone();
                proc_info.pid = tgid; // Display the tgid as the PID
                // Keep the original threads count from /proc/{pid}/stat.
                // Only reset to 1 if threads is 0 (shouldn't happen, but defensive).
                if proc_info.threads == 0 {
                    proc_info.threads = 1;
                }
                map.insert(tgid, proc_info);
            }
        }

        map.into_values().collect()
    }

    /// Sort the collection. `reverse` flips the column's natural direction
    /// (the `S` key).
    ///
    /// `max_count` of 0 keeps every process, which is what the live views use.
    /// A non-zero value truncates the collection to that many rows — only the
    /// snapshot tool passes one, to bound the size of the file it writes.
    pub fn sort_by(&mut self, field: ProcessSortField, reverse: bool, max_count: usize) {
        let asc = field.cmp_asc();
        let cmp: ProcessCmp = if field.descending(reverse) {
            Box::new(move |a, b| asc(b, a))
        } else {
            asc
        };

        // `make_mut` only clones when the UI thread still holds the previous
        // snapshot; right after a collect the Arc is exclusive, so this is free.
        let list = Arc::make_mut(&mut self.all);
        match self.view_mode {
            ProcessViewMode::Process => list.sort_by(|a, b| cmp(a, b)),
            ProcessViewMode::Thread => Self::sort_threads_grouped(list, &cmp),
        }
        if max_count > 0 && list.len() > max_count {
            list.truncate(max_count);
        }
    }

    /// Whether a row survives the CPU affinity filter (no filter keeps everything).
    ///
    /// Applied at display time, so filtered-out rows stay findable.
    pub fn cpu_matches(filter: &Option<Vec<usize>>, p: &ProcessInfo) -> bool {
        match filter {
            Some(cpus) if !cpus.is_empty() => cpus.contains(&(p.processor as usize)),
            _ => true,
        }
    }

    /// Sort threads in grouped mode, in place: threads of the same process stay
    /// together, process groups are ordered by their aggregated values, and
    /// threads within a group are ordered by their own values.
    fn sort_threads_grouped(
        list: &mut Vec<ProcessInfo>,
        cmp: &dyn Fn(&ProcessInfo, &ProcessInfo) -> std::cmp::Ordering,
    ) {
        use std::collections::HashMap;

        // Aggregate each tgid so groups can be ordered by the whole process.
        let mut agg: HashMap<u32, ProcessInfo> = HashMap::new();
        for t in list.iter() {
            let entry = agg.entry(t.tgid).or_insert(ProcessInfo {
                pid: t.tgid,
                tgid: t.tgid,
                user: String::new(),
                cpu_pct: 0.0,
                cpu_user_pct: 0.0,
                cpu_sys_pct: 0.0,
                cpu_guest_pct: 0.0,
                mem_pct: 0.0,
                rss_kb: 0,
                virt_kb: 0,
                state: 'S',
                nice: 0,
                command: String::new(),
                io_read_bytes: 0,
                io_write_bytes: 0,
                threads: 0,
                processor: 0,
            });
            entry.cpu_pct += t.cpu_pct;
            entry.cpu_user_pct += t.cpu_user_pct;
            entry.cpu_sys_pct += t.cpu_sys_pct;
            entry.cpu_guest_pct += t.cpu_guest_pct;
            entry.mem_pct = entry.mem_pct.max(t.mem_pct);
            entry.rss_kb = entry.rss_kb.max(t.rss_kb);
            entry.virt_kb = entry.virt_kb.max(t.virt_kb);
            entry.io_read_bytes += t.io_read_bytes;
            entry.io_write_bytes += t.io_write_bytes;
            if t.state == 'R' {
                entry.state = 'R';
            }
        }

        // Rank groups by their aggregate, so a single sort can keep threads
        // adjacent while ordering the groups.
        let mut groups: Vec<ProcessInfo> = agg.into_values().collect();
        groups.sort_by(|a, b| cmp(a, b));
        let rank: HashMap<u32, usize> = groups
            .iter()
            .enumerate()
            .map(|(i, p)| (p.tgid, i))
            .collect();

        list.sort_by(|a, b| {
            match (rank.get(&a.tgid), rank.get(&b.tgid)) {
                (Some(ra), Some(rb)) if ra != rb => return ra.cmp(rb),
                _ => {}
            }
            // Same group: the leader thread (pid == tgid) heads it, the rest
            // follow in the column's own order.
            match (a.pid == a.tgid, b.pid == b.tgid) {
                (true, false) => std::cmp::Ordering::Less,
                (false, true) => std::cmp::Ordering::Greater,
                _ => cmp(a, b),
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sort_cycles_through_every_column_and_wraps() {
        let mut seen = vec![ProcessSortField::Pid];
        let mut f = ProcessSortField::Pid;
        for _ in 0..ProcessSortField::ORDER.len() - 1 {
            f = f.next();
            seen.push(f);
        }
        assert_eq!(seen.len(), ProcessSortField::ORDER.len());
        for col in ProcessSortField::ORDER {
            assert!(seen.contains(&col), "cycle skipped {col:?}");
        }
        // One more step wraps back to the start.
        assert_eq!(f.next(), ProcessSortField::Pid);
    }

    #[test]
    fn reverse_flips_the_natural_direction() {
        // Busy columns are interesting at the top; identifiers read better ascending.
        assert!(ProcessSortField::Cpu.descending(false));
        assert!(!ProcessSortField::Cpu.descending(true));
        assert!(!ProcessSortField::Pid.descending(false));
        assert!(ProcessSortField::Pid.descending(true));
    }

    fn row(pid: u32, processor: u32) -> ProcessInfo {
        ProcessInfo {
            pid,
            tgid: pid,
            user: String::new(),
            cpu_pct: 0.0,
            cpu_user_pct: 0.0,
            cpu_sys_pct: 0.0,
            cpu_guest_pct: 0.0,
            mem_pct: 0.0,
            rss_kb: 0,
            virt_kb: 0,
            state: 'S',
            nice: 0,
            command: String::new(),
            io_read_bytes: 0,
            io_write_bytes: 0,
            threads: 1,
            processor,
        }
    }

    /// The live views pass no cap, so the table can show every process.
    #[test]
    fn sort_without_a_cap_keeps_every_process() {
        let mut c = ProcessCollector::new();
        c.all = Arc::new(vec![row(3, 0), row(1, 0), row(2, 0)]);
        c.sort_by(ProcessSortField::Pid, false, 0);
        let pids: Vec<u32> = c.all.iter().map(|p| p.pid).collect();
        assert_eq!(pids, vec![1, 2, 3]);
    }

    /// A non-zero cap truncates — only the snapshot tool uses one, to bound
    /// the file it writes.
    #[test]
    fn sort_with_a_cap_truncates_the_collection() {
        let mut c = ProcessCollector::new();
        c.all = Arc::new(vec![row(3, 0), row(1, 0), row(2, 0)]);
        c.sort_by(ProcessSortField::Pid, false, 2);
        assert_eq!(c.all.len(), 2);
    }

    /// The CPU filter is a display-time predicate: it must not delete rows
    /// from the collection, so a filtered-out process stays findable.
    #[test]
    fn cpu_filter_is_a_predicate_not_a_deletion() {
        let mut c = ProcessCollector::new();
        c.all = Arc::new(vec![row(1, 0), row(2, 1)]);
        c.sort_by(ProcessSortField::Pid, false, 0);
        assert_eq!(c.all.len(), 2, "sorting must not drop filtered rows");
        let shown: Vec<u32> = c
            .all
            .iter()
            .filter(|p| ProcessCollector::cpu_matches(&Some(vec![0]), p))
            .map(|p| p.pid)
            .collect();
        assert_eq!(shown, vec![1]);
    }

    /// Thread view keeps each process's threads together, groups are ordered
    /// by their aggregate, and the leader thread heads each group.
    #[test]
    fn thread_view_groups_threads_under_their_process() {
        let mut c = ProcessCollector::new();
        c.view_mode = ProcessViewMode::Thread;
        let mut a1 = row(10, 0);
        a1.tgid = 10;
        a1.cpu_pct = 5.0;
        let mut a2 = row(11, 0);
        a2.tgid = 10;
        let mut b1 = row(20, 0);
        b1.tgid = 20;
        b1.cpu_pct = 1.0;
        c.all = Arc::new(vec![a2, b1, a1]);
        c.sort_by(ProcessSortField::Cpu, false, 0);
        let pids: Vec<u32> = c.all.iter().map(|p| p.pid).collect();
        // Group 10 (5%) outranks group 20 (1%); pid 10 leads its group.
        assert_eq!(pids, vec![10, 11, 20]);
    }
}
