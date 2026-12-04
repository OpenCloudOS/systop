// Homepage data collector
//
// Aggregates summary data from all sub-module collectors.
// Includes process list collection for the bottom half of homepage.

use std::collections::VecDeque;
use std::fs;
use std::io;
use std::sync::Arc;

use crate::collector::zero_copy::HeapBufferReader;

use crate::collector::psi::PsiCollector;
use crate::collector::sysfs::{CpuTopology, read_all_cpu_topologies};
use crate::top::cg::collector::CgroupCollector;
use crate::top::cpu::collector::{CpuCollector, CpuUsage};
use crate::top::io::collector::IoCollector;
use crate::top::irq::collector::{IrqCollector, SoftIrqCollector};
use crate::top::mem::collector::MemCollector;
use crate::top::msr::collector::MsrCollector;
use crate::top::net::collector::NetCollector;
use crate::top::numa::collector::NumaCollector;
use crate::top::vmm::collector::VmmCollector;

// Re-export process types from the process module (uses fallback backend: task_iter > procfs)
pub use super::process::{ProcessCollector, ProcessInfo, ProcessSortField, ProcessViewMode};

const HISTORY_LEN: usize = 60;

/// Kdump (crash kernel) status — probed once at startup
#[derive(Debug, Clone, Default)]
pub struct KdumpStatus {
    /// Whether a crash kernel is loaded (from /sys/kernel/kexec_crash_loaded)
    pub crash_loaded: bool,
    /// Crash kernel reserved memory size in bytes (from /sys/kernel/kexec_crash_size)
    pub crash_size_bytes: u64,
    /// The crashkernel= boot parameter value (from /proc/cmdline), empty if not set
    pub crashkernel_param: String,
    /// Whether kdumpctl/kdump service is active (systemctl is-active kdump)
    pub service_active: bool,
}

impl KdumpStatus {
    /// Probe kdump status from sysfs/procfs (one-shot, called at startup)
    pub fn probe() -> Self {
        let crash_loaded = fs::read_to_string("/sys/kernel/kexec_crash_loaded")
            .ok()
            .and_then(|s| s.trim().parse::<u32>().ok())
            .map(|v| v == 1)
            .unwrap_or(false);

        let crash_size_bytes = fs::read_to_string("/sys/kernel/kexec_crash_size")
            .ok()
            .and_then(|s| s.trim().parse::<u64>().ok())
            .unwrap_or(0);

        let crashkernel_param = fs::read_to_string("/proc/cmdline")
            .ok()
            .and_then(|cmdline| {
                cmdline
                    .split_whitespace()
                    .find(|p| p.starts_with("crashkernel="))
                    .map(|p| p.trim_start_matches("crashkernel=").to_string())
            })
            .unwrap_or_default();

        // Check if kdump service is active via systemctl (best-effort)
        let service_active = std::process::Command::new("systemctl")
            .args(["is-active", "--quiet", "kdump"])
            .status()
            .map(|s| s.success())
            .unwrap_or(false);

        Self {
            crash_loaded,
            crash_size_bytes,
            crashkernel_param,
            service_active,
        }
    }
}

#[derive(Debug, Clone)]
pub struct SystemInfo {
    pub hostname: String,
    pub kernel_version: String,
    pub arch: String,
    pub boot_time_secs: f64,
}

impl SystemInfo {
    pub fn collect() -> Self {
        let hostname = fs::read_to_string("/proc/sys/kernel/hostname")
            .unwrap_or_else(|_| "unknown".to_string())
            .trim()
            .to_string();
        let kernel_version = fs::read_to_string("/proc/version")
            .ok()
            .and_then(|s| s.split_whitespace().nth(2).map(|v| v.to_string()))
            .unwrap_or_else(|| "unknown".to_string());
        let arch = std::env::consts::ARCH.to_string();
        let boot_time_secs = fs::read_to_string("/proc/uptime")
            .ok()
            .and_then(|s| {
                s.split_whitespace()
                    .next()
                    .and_then(|v| v.parse::<f64>().ok())
            })
            .unwrap_or(0.0);
        Self {
            hostname,
            kernel_version,
            arch,
            boot_time_secs,
        }
    }

    pub fn uptime_str(&self) -> String {
        let secs = fs::read_to_string("/proc/uptime")
            .ok()
            .and_then(|s| {
                s.split_whitespace()
                    .next()
                    .and_then(|v| v.parse::<f64>().ok())
            })
            .unwrap_or(self.boot_time_secs);
        let total_secs = secs as u64;
        let days = total_secs / 86400;
        let hours = (total_secs % 86400) / 3600;
        let mins = (total_secs % 3600) / 60;
        if days > 0 {
            format!("{}d {}h {}m", days, hours, mins)
        } else if hours > 0 {
            format!("{}h {}m", hours, mins)
        } else {
            format!("{}m", mins)
        }
    }
}

#[derive(Debug, Clone, Default)]
#[allow(dead_code)] // Reserved: fields populated for future dashboard use
pub struct CpuSummary {
    pub cpu_count: usize,
    pub socket_count: usize,
    pub core_count: usize,
    pub thread_count: usize,
    pub avg_total: f64,
    pub avg_user: f64,
    pub avg_nice: f64,
    pub avg_system: f64,
    pub avg_iowait: f64,
    pub avg_irq: f64,
    pub avg_softirq: f64,
    pub avg_steal: f64,
    pub avg_idle: f64,
    pub avg_guest: f64,
    pub avg_freq_mhz: f64,
    pub max_freq_mhz: f64,
    pub freq_scale_pct: f64,
    pub per_cpu_usage: Vec<f64>,
}

/// PRC (Process) summary - atop style
#[derive(Debug, Clone, Default)]
pub struct PrcSummary {
    /// System CPU time in seconds (all CPUs combined delta)
    pub sys_time_secs: f64,
    /// User CPU time in seconds (all CPUs combined delta)
    pub user_time_secs: f64,
    /// Total number of processes
    pub num_proc: u32,
    /// Threads running
    pub num_trun: u32,
    /// Threads sleeping interruptible
    pub num_tslpi: u32,
    /// Threads sleeping uninterruptible
    pub num_tslpu: u32,
    /// Zombie processes
    pub num_zombie: u32,
    /// Process forks (clones) per interval
    pub clones_delta: u64,
    /// Processes exited per interval
    pub exit_delta: u64,
}

/// CPL (CPU Load) summary - atop style
#[derive(Debug, Clone, Default)]
pub struct CplSummary {
    /// Context switches per interval
    pub csw_delta: u64,
    /// Total interrupts per interval (from /proc/stat)
    pub intr_delta: u64,
}

/// Per-NUMA-node hugepage information for a specific page size
#[derive(Debug, Clone, Default)]
pub struct NodeHugepageInfo {
    pub size_label: String, // e.g. "2M", "1G"
    pub total: u64,
    pub free: u64,
}

/// Per-NUMA-node hugepage summary
#[derive(Debug, Clone, Default)]
pub struct NumaNodeHugepages {
    pub node_id: usize,
    pub pages: Vec<NodeHugepageInfo>, // one entry per hugepage size
}

#[derive(Debug, Clone, Default)]
pub struct MemSummary {
    pub total_kb: u64,
    pub used_kb: u64,
    pub available_kb: u64,
    pub buffers_kb: u64,
    pub cached_kb: u64,
    pub slab_kb: u64,
    pub dirty_kb: u64,
}

#[derive(Debug, Clone, Default)]
#[allow(dead_code)] // Reserved: fields populated for future dashboard use
pub struct VmmSummary {
    pub vm_count: usize,
    pub total_vcpus: usize,
    pub total_rss_kb: u64,
    pub top_exit_vms: Vec<(String, f64)>,
    pub total_exit_rate: f64,
    pub hugepage_vm_count: usize,
    pub total_hugepage_kb: u64,
}

#[derive(Debug, Clone, Default)]
pub struct IrqSummary {
    pub total_irq_delta: u64,
    pub top_irq: Option<(String, u64)>,
    pub softirq_rates: Vec<(String, u64)>,
}

/// NUMA summary for homepage
#[derive(Debug, Clone, Default)]
pub struct NumaHomeSummary {
    pub num_nodes: usize,
    pub local_pct: f64,
    pub total_hit_per_sec: f64,
    pub total_miss_per_sec: f64,
    pub node_usage: Vec<(usize, f64)>,
    /// Per-NUMA-node hugepage details (moved from MemSummary)
    pub numa_hugepages: Vec<NumaNodeHugepages>,
}

/// NET summary for homepage
#[derive(Debug, Clone, Default)]
#[allow(dead_code)] // Reserved: fields populated for future dashboard use
pub struct NetHomeSummary {
    /// Total number of interfaces (excluding lo)
    pub iface_count: usize,
    /// Aggregate RX bytes/s across all interfaces
    pub total_rx_bytes_per_sec: f64,
    /// Aggregate TX bytes/s across all interfaces
    pub total_tx_bytes_per_sec: f64,
    /// Aggregate RX packets/s
    pub total_rx_pkts_per_sec: f64,
    /// Aggregate TX packets/s
    pub total_tx_pkts_per_sec: f64,
    /// Top interface by throughput (name, rx+tx bytes/s)
    pub top_iface: Option<(String, f64)>,
    /// TCP retransmit rate
    pub tcp_retrans_rate: f64,
    /// TCP current established
    pub tcp_curr_estab: u64,
    /// Sockets used
    pub sockets_used: u64,
    /// softnet_stat backlog drops/s across CPUs
    pub softnet_dropped_rate: f64,
    /// softnet_stat time_squeeze/s across CPUs
    pub softnet_squeeze_rate: f64,
}

/// DISK summary for homepage
#[derive(Debug, Clone, Default)]
pub struct DiskHomeSummary {
    /// Total number of block devices
    pub dev_count: usize,
    /// Aggregate read IOPS
    pub total_r_iops: f64,
    /// Aggregate write IOPS
    pub total_w_iops: f64,
    /// Aggregate read bytes/s
    pub total_r_bytes_per_sec: f64,
    /// Aggregate write bytes/s
    pub total_w_bytes_per_sec: f64,
    /// Top device by utilization (name, util%)
    pub top_dev: Option<(String, f64)>,
}

/// MSR/PMC summary for homepage
#[derive(Debug, Clone, Default)]
pub struct MsrHomeSummary {
    /// Whether at least one PMC counter is actually being collected
    pub available: bool,
    /// Data source label ("perf_event", "/dev/msr", "unavailable")
    pub source: String,
    /// Whether the cycles/instructions pair was opened
    pub pipeline_available: bool,
    /// Whether cache reference/miss events were opened
    pub llc_available: bool,
    /// Platform-provided short label for that rate (`llcmiss` on x86,
    /// `llmiss` / `cachemiss` on arm64).
    pub ll_label: String,
    /// Whether branch/branch-miss events were opened
    pub branch_available: bool,
    /// Whether stall decomposition is supported
    pub stalled_available: bool,
    /// Average IPC across all CPUs
    pub avg_ipc: f64,
    /// Average LLC miss rate (%)
    pub avg_llc_miss_rate: f64,
    /// Average branch miss rate (%)
    pub avg_branch_miss_rate: f64,
    /// Average stalled frontend (%)
    pub avg_stalled_frontend_pct: f64,
    /// Average stalled backend (%)
    pub avg_stalled_backend_pct: f64,
}

/// Cgroup/container summary for homepage [G] panel.
#[derive(Debug, Clone, Default)]
pub struct CgroupHomeSummary {
    /// Whether any container cgroups were detected (panel hidden otherwise).
    pub has_containers: bool,
    pub cgroup_count: usize,
    pub container_count: usize,
    pub throttled_count: usize,
    pub oom_recent: u64,
    /// Most-throttled container (name, throttle%).
    pub top_throttle: Option<(String, f64)>,
    /// Highest-CPU container (name, cpu%).
    pub top_cpu: Option<(String, f64)>,
}

/// PSI (pressure stall) summary for homepage. Percentages are avg10 (0..100).
#[derive(Debug, Clone, Default)]
pub struct PsiHomeSummary {
    /// Whether /proc/pressure/* is available on this kernel.
    pub available: bool,
    pub cpu_some10: f32,
    pub mem_some10: f32,
    pub mem_full10: f32,
    pub io_some10: f32,
    pub io_full10: f32,
}

#[derive(Debug, Clone, Default)]
pub struct LoadAverage {
    pub one: f64,
    pub five: f64,
    pub fifteen: f64,
}

impl LoadAverage {
    pub fn read_with(reader: &mut HeapBufferReader) -> Self {
        match reader.pread_file_str("/proc/loadavg") {
            Ok(s) => {
                let parts: Vec<&str> = s.split_whitespace().collect();
                if parts.len() >= 3 {
                    LoadAverage {
                        one: parts[0].parse().unwrap_or(0.0),
                        five: parts[1].parse().unwrap_or(0.0),
                        fifteen: parts[2].parse().unwrap_or(0.0),
                    }
                } else {
                    LoadAverage::default()
                }
            }
            Err(_) => LoadAverage::default(),
        }
    }
}

// Process data types and collector are now in super::process module
// (uses fallback backend: task_iter > eBPF > procfs)

/// Point-in-time snapshot of the homepage, published by the background
/// collector and rendered by the UI thread. Mirrors the renderable fields of
/// `HomeCollector` so `view::render_home` can read it without the live collector.
#[derive(Clone)]
pub struct HomeSnapshot {
    pub sys_info: SystemInfo,
    pub load_avg: LoadAverage,
    pub kdump_status: KdumpStatus,
    pub cpu_summary: CpuSummary,
    pub prc_summary: PrcSummary,
    pub cpl_summary: CplSummary,
    pub psi_summary: PsiHomeSummary,
    pub numa_summary: NumaHomeSummary,
    pub net_summary: NetHomeSummary,
    pub disk_summary: DiskHomeSummary,
    pub msr_summary: MsrHomeSummary,
    pub vmm_summary: VmmSummary,
    pub cgroup_summary: CgroupHomeSummary,
    pub irq_summary: IrqSummary,
    pub mem_summary: MemSummary,
    pub proc_sort: ProcessSortField,
    /// `S` flips the sort column's natural direction.
    pub proc_sort_rev: bool,
    pub proc_collector: ProcSnapshot,
}

/// Renderable subset of `ProcessCollector`.
#[derive(Clone)]
pub struct ProcSnapshot {
    /// Every collected process, sorted by the active sort field.
    ///
    /// Shared with the collector via `Arc`, so the table shows all of them.
    pub all: Arc<Vec<ProcessInfo>>,
    pub view_mode: ProcessViewMode,
    pub backend: String,
}

impl ProcSnapshot {
    pub fn backend_name(&self) -> &str {
        &self.backend
    }
}

pub struct HomeCollector {
    cpu_collector: CpuCollector,
    mem_collector: MemCollector,
    vmm_collector: Option<VmmCollector>,
    irq_collector: IrqCollector,
    softirq_collector: SoftIrqCollector,
    numa_collector: NumaCollector,
    net_collector: NetCollector,
    io_collector: IoCollector,
    msr_collector: MsrCollector,
    psi_collector: PsiCollector,
    cg_collector: CgroupCollector,
    pub proc_collector: ProcessCollector,
    pub proc_sort: ProcessSortField,
    pub proc_sort_rev: bool,
    pub sys_info: SystemInfo,
    /// Reusable reader for /proc/stat and /proc/loadavg
    stat_reader: HeapBufferReader,
    loadavg_reader: HeapBufferReader,

    pub cpu_topologies: Vec<CpuTopology>,
    pub cpu_summary: CpuSummary,
    pub prc_summary: PrcSummary,
    pub cpl_summary: CplSummary,
    pub mem_summary: MemSummary,
    pub vmm_summary: VmmSummary,
    pub irq_summary: IrqSummary,
    pub numa_summary: NumaHomeSummary,
    pub net_summary: NetHomeSummary,
    pub disk_summary: DiskHomeSummary,
    pub msr_summary: MsrHomeSummary,
    pub psi_summary: PsiHomeSummary,
    pub cgroup_summary: CgroupHomeSummary,
    pub kdump_status: KdumpStatus,
    pub load_avg: LoadAverage,
    pub cpu_history: VecDeque<f64>,
    pub mem_history: VecDeque<f64>,
    pub irq_history: VecDeque<f64>,
    pub psi_cpu_history: VecDeque<f64>,
    pub psi_mem_history: VecDeque<f64>,
    pub psi_io_history: VecDeque<f64>,

    /// Previous /proc/stat counters for PRC/CPL delta calculation
    prev_stat_processes: u64,
    prev_stat_ctxt: u64,
    prev_stat_intr: u64,
    prev_stat_sys_ticks: u64,
    prev_stat_user_ticks: u64,
    tick_hz: f64,
    /// Interval in ms (used for proc IO elapsed calculation)
    tick: u64,
}

impl HomeCollector {
    pub fn new(tick: u64) -> io::Result<Self> {
        let tick_hz = unsafe { libc::sysconf(libc::_SC_CLK_TCK) } as f64;

        // Homepage uses Auto backend preference for best performance.
        // Falls back: task_iter > procfs.
        let proc_collector = ProcessCollector::new();

        Ok(Self {
            cpu_collector: CpuCollector::new()?,
            mem_collector: MemCollector::new()?,
            vmm_collector: Some(VmmCollector::new(tick)),
            irq_collector: IrqCollector::new(None),
            softirq_collector: SoftIrqCollector::new(None),
            numa_collector: NumaCollector::new(true),
            net_collector: NetCollector::new().with_softnet_detail(false),
            io_collector: IoCollector::new(),
            msr_collector: MsrCollector::new(),
            psi_collector: PsiCollector::new(),
            cg_collector: CgroupCollector::with_top_n(200),
            proc_collector,
            proc_sort: ProcessSortField::Cpu,
            proc_sort_rev: false,
            sys_info: SystemInfo::collect(),
            stat_reader: HeapBufferReader::new(32768), // /proc/stat can be large on many-core systems
            loadavg_reader: HeapBufferReader::new(256),

            cpu_topologies: read_all_cpu_topologies().unwrap_or_default(),
            cpu_summary: CpuSummary::default(),
            prc_summary: PrcSummary::default(),
            cpl_summary: CplSummary::default(),
            mem_summary: MemSummary::default(),
            vmm_summary: VmmSummary::default(),
            irq_summary: IrqSummary::default(),
            numa_summary: NumaHomeSummary::default(),
            net_summary: NetHomeSummary::default(),
            disk_summary: DiskHomeSummary::default(),
            msr_summary: MsrHomeSummary::default(),
            psi_summary: PsiHomeSummary::default(),
            cgroup_summary: CgroupHomeSummary::default(),
            kdump_status: KdumpStatus::probe(),
            load_avg: LoadAverage::default(),
            cpu_history: VecDeque::with_capacity(HISTORY_LEN),
            mem_history: VecDeque::with_capacity(HISTORY_LEN),
            irq_history: VecDeque::with_capacity(HISTORY_LEN),
            psi_cpu_history: VecDeque::with_capacity(HISTORY_LEN),
            psi_mem_history: VecDeque::with_capacity(HISTORY_LEN),
            psi_io_history: VecDeque::with_capacity(HISTORY_LEN),

            prev_stat_processes: 0,
            prev_stat_ctxt: 0,
            prev_stat_intr: 0,
            prev_stat_sys_ticks: 0,
            prev_stat_user_ticks: 0,
            tick_hz: if tick_hz > 0.0 { tick_hz } else { 100.0 },
            tick,
        })
    }

    pub fn collect(&mut self) -> anyhow::Result<()> {
        let usages = self.cpu_collector.collect()?.to_vec();
        self.aggregate_cpu(&usages);
        self.mem_collector.collect()?;
        self.aggregate_mem();
        if let Some(ref mut vmm) = self.vmm_collector {
            let _ = vmm.collect();
        }
        self.aggregate_vmm();
        let _ = self.irq_collector.collect();
        let _ = self.softirq_collector.collect();
        self.aggregate_irq();
        // NUMA collection (lightweight, runs every tick)
        let _ = self.numa_collector.collect();
        self.aggregate_numa();
        // NET collection (lightweight, runs every tick)
        let _ = self.net_collector.collect();
        self.aggregate_net();
        // IO collection (lightweight, runs every tick)
        let _ = self.io_collector.collect();
        self.aggregate_io();
        // MSR collection (runs every tick)
        let _ = self.msr_collector.collect();
        self.aggregate_msr();
        // PSI collection (lightweight, runs every tick)
        let psi_interval = self.tick as f64 / 1000.0;
        let _ = self.psi_collector.collect(psi_interval);
        self.aggregate_psi();
        // Cgroup collection (bounded tree walk, runs every tick)
        let _ = self.cg_collector.collect();
        self.aggregate_cgroup();
        self.load_avg = LoadAverage::read_with(&mut self.loadavg_reader);
        // Process collection: every tick (same as all other modules)
        self.proc_collector.collect();
        self.proc_collector
            .sort_by(self.proc_sort, self.proc_sort_rev, 0);
        // After the process collection so the PRC counts describe this tick
        // instead of the previous one.
        self.collect_prc_cpl();

        // Feed process IO data from ProcessCollector to IoCollector
        // to avoid duplicate /proc/{pid}/io traversal.
        let proc_io_elapsed = self.tick as f64 / 1000.0;
        self.io_collector
            .update_proc_io_from_processes(&self.proc_collector.all, proc_io_elapsed);
        self.push_history();
        Ok(())
    }

    fn aggregate_cpu(&mut self, usages: &[CpuUsage]) {
        let cpu_count = self.cpu_collector.cpu_count();
        let n = usages.len().max(1) as f64;
        let mut sockets = std::collections::HashSet::new();
        let mut cores = std::collections::HashSet::new();
        for topo in &self.cpu_topologies {
            sockets.insert(topo.physical_package_id);
            cores.insert((topo.physical_package_id, topo.core_id));
        }
        // Compute average frequency and max frequency
        let avg_freq_mhz = usages.iter().map(|u| u.freq_mhz).sum::<f64>() / n;
        let max_freq_mhz = usages.iter().map(|u| u.max_freq_mhz).fold(0.0f64, f64::max);
        let freq_scale_pct = if max_freq_mhz > 0.0 {
            avg_freq_mhz / max_freq_mhz * 100.0
        } else {
            100.0
        };

        self.cpu_summary = CpuSummary {
            cpu_count,
            socket_count: sockets.len().max(1),
            core_count: cores.len().max(1),
            thread_count: cpu_count,
            avg_total: usages.iter().map(|u| u.total).sum::<f64>() / n,
            avg_user: usages.iter().map(|u| u.user).sum::<f64>() / n,
            avg_nice: usages.iter().map(|u| u.nice).sum::<f64>() / n,
            avg_system: usages.iter().map(|u| u.system).sum::<f64>() / n,
            avg_iowait: usages.iter().map(|u| u.iowait).sum::<f64>() / n,
            avg_irq: usages.iter().map(|u| u.irq).sum::<f64>() / n,
            avg_softirq: usages.iter().map(|u| u.softirq).sum::<f64>() / n,
            avg_steal: usages.iter().map(|u| u.steal).sum::<f64>() / n,
            avg_idle: usages.iter().map(|u| u.idle).sum::<f64>() / n,
            avg_guest: usages.iter().map(|u| u.guest).sum::<f64>() / n,
            avg_freq_mhz,
            max_freq_mhz,
            freq_scale_pct,
            per_cpu_usage: usages.iter().map(|u| u.total).collect(),
        };
    }

    /// Collect PRC (process summary) and CPL (cpu load) data from /proc/stat
    fn collect_prc_cpl(&mut self) {
        let stat_content = match self.stat_reader.read_file_str("/proc/stat") {
            Ok(c) => c,
            Err(_) => return,
        };

        let mut cur_processes: u64 = 0;
        let mut cur_ctxt: u64 = 0;
        let mut cur_intr: u64 = 0;
        let mut cur_sys_ticks: u64 = 0;
        let mut cur_user_ticks: u64 = 0;

        for line in stat_content.lines() {
            if line.starts_with("cpu ") {
                // Parse aggregate cpu line for sys/user ticks
                let fields: Vec<&str> = line.split_whitespace().collect();
                if fields.len() >= 8 {
                    cur_user_ticks = fields[1].parse::<u64>().unwrap_or(0)
                        + fields[2].parse::<u64>().unwrap_or(0); // user + nice
                    cur_sys_ticks = fields[3].parse::<u64>().unwrap_or(0); // system
                }
            } else if line.starts_with("processes ") {
                cur_processes = line
                    .split_whitespace()
                    .nth(1)
                    .and_then(|v| v.parse().ok())
                    .unwrap_or(0);
            } else if line.starts_with("ctxt ") {
                cur_ctxt = line
                    .split_whitespace()
                    .nth(1)
                    .and_then(|v| v.parse().ok())
                    .unwrap_or(0);
            } else if line.starts_with("intr ") {
                // First field after "intr" is the total interrupt count
                cur_intr = line
                    .split_whitespace()
                    .nth(1)
                    .and_then(|v| v.parse().ok())
                    .unwrap_or(0);
            }
        }

        // Compute deltas
        let clones_delta = cur_processes.saturating_sub(self.prev_stat_processes);
        let csw_delta = cur_ctxt.saturating_sub(self.prev_stat_ctxt);
        let intr_delta = cur_intr.saturating_sub(self.prev_stat_intr);
        let sys_tick_delta = cur_sys_ticks.saturating_sub(self.prev_stat_sys_ticks);
        let user_tick_delta = cur_user_ticks.saturating_sub(self.prev_stat_user_ticks);

        // Update prev values
        self.prev_stat_processes = cur_processes;
        self.prev_stat_ctxt = cur_ctxt;
        self.prev_stat_intr = cur_intr;
        self.prev_stat_sys_ticks = cur_sys_ticks;
        self.prev_stat_user_ticks = cur_user_ticks;

        // Compute process state counts from the full collection.
        let procs = &*self.proc_collector.all;
        let num_proc = self.proc_collector.task_total;
        let num_trun = self.proc_collector.task_running;
        let num_zombie = procs.iter().filter(|p| p.state == 'Z').count() as u32;
        let num_tslpi = procs.iter().filter(|p| p.state == 'S').count() as u32;
        let num_tslpu = procs.iter().filter(|p| p.state == 'D').count() as u32;

        // PRC summary
        self.prc_summary = PrcSummary {
            sys_time_secs: sys_tick_delta as f64 / self.tick_hz,
            user_time_secs: user_tick_delta as f64 / self.tick_hz,
            num_proc,
            num_trun,
            num_tslpi,
            num_tslpu,
            num_zombie,
            clones_delta,
            exit_delta: 0, // Exit count requires tracking /proc/stat procs_running or separate tracking
        };

        // CPL summary
        self.cpl_summary = CplSummary {
            csw_delta,
            intr_delta,
        };
    }

    fn aggregate_mem(&mut self) {
        let nodes = &self.mem_collector.numa_info;
        if nodes.is_empty() {
            return;
        }
        let total_kb: u64 = nodes.iter().map(|n| n.total).sum();
        let available_kb: u64 = nodes.iter().map(|n| n.available).sum();
        let buffers_kb: u64 = nodes.iter().map(|n| n.buffers).sum();
        let cached_kb: u64 = nodes.iter().map(|n| n.cached).sum();
        let slab_kb: u64 = nodes.iter().map(|n| n.slab).sum();
        let dirty_kb: u64 = nodes.iter().map(|n| n.dirty).sum();
        let used_kb = total_kb.saturating_sub(available_kb);
        self.mem_summary = MemSummary {
            total_kb,
            used_kb,
            available_kb,
            buffers_kb,
            cached_kb,
            slab_kb,
            dirty_kb,
        };
    }

    fn aggregate_vmm(&mut self) {
        let vms = match &self.vmm_collector {
            Some(vmm) => &vmm.vm_stats,
            None => return,
        };
        let vm_count = vms.len();
        let total_vcpus: usize = vms.iter().map(|v| v.vcpu_count).sum();
        let total_rss_kb: u64 = vms.iter().map(|v| v.rss_kb).sum();
        let mut sorted: Vec<_> = vms.iter().collect();
        sorted.sort_by(|a, b| {
            b.exit_rate
                .partial_cmp(&a.exit_rate)
                .unwrap_or(std::cmp::Ordering::Equal)
        });
        let top_exit_vms: Vec<(String, f64)> = sorted
            .iter()
            .take(3)
            .filter(|v| v.exit_rate > 0.0)
            .map(|v| (v.name.clone(), v.exit_rate))
            .collect();
        let total_exit_rate: f64 = vms.iter().map(|v| v.exit_rate).sum();
        let hugepage_vm_count = vms
            .iter()
            .filter(|v| v.hugetlb_kb > 0 || v.hugepage_total_kb > 0)
            .count();
        let total_hugepage_kb: u64 = vms.iter().map(|v| v.hugetlb_kb + v.hugepage_total_kb).sum();
        self.vmm_summary = VmmSummary {
            vm_count,
            total_vcpus,
            total_rss_kb,
            top_exit_vms,
            total_exit_rate,
            hugepage_vm_count,
            total_hugepage_kb,
        };
    }

    fn aggregate_irq(&mut self) {
        let total_irq_delta: u64 = self.irq_collector.deltas.iter().map(|(_, d)| d).sum();
        let top_irq = self.irq_collector.deltas.first().map(|(name, delta)| {
            let desc = self
                .irq_collector
                .irq_data
                .get(name)
                .map(|s| {
                    if s.name.is_empty() {
                        name.clone()
                    } else {
                        format!("{} ({})", name, s.name)
                    }
                })
                .unwrap_or_else(|| name.clone());
            (desc, *delta)
        });
        let mut softirq_rates: Vec<(String, u64)> = self.softirq_collector.deltas.clone();
        softirq_rates.sort_by(|a, b| b.1.cmp(&a.1));
        softirq_rates.truncate(6);
        self.irq_summary = IrqSummary {
            total_irq_delta,
            top_irq,
            softirq_rates,
        };
    }

    fn aggregate_numa(&mut self) {
        let nc = &self.numa_collector;
        let node_usage: Vec<(usize, f64)> = nc
            .node_mem
            .iter()
            .map(|nm| (nm.node_id, nm.usage_pct()))
            .collect();

        // Build per-NUMA-node hugepage details from numa_collector
        let numa_hugepages: Vec<NumaNodeHugepages> = nc
            .node_hugepages
            .iter()
            .map(|node_hps| {
                let node_id = node_hps.first().map(|h| h.node_id).unwrap_or(0);
                let pages: Vec<NodeHugepageInfo> = node_hps
                    .iter()
                    .filter(|hp| hp.total > 0)
                    .map(|hp| {
                        let size_label = if hp.size_kb >= 1048576 {
                            format!("{}G", hp.size_kb / 1048576)
                        } else if hp.size_kb >= 1024 {
                            format!("{}M", hp.size_kb / 1024)
                        } else {
                            format!("{}K", hp.size_kb)
                        };
                        NodeHugepageInfo {
                            size_label,
                            total: hp.total,
                            free: hp.free,
                        }
                    })
                    .collect();
                NumaNodeHugepages { node_id, pages }
            })
            .collect();

        self.numa_summary = NumaHomeSummary {
            num_nodes: nc.topology.num_nodes,
            local_pct: nc.summary.local_pct,
            total_hit_per_sec: nc.summary.total_hit_per_sec,
            total_miss_per_sec: nc.summary.total_miss_per_sec,
            node_usage,
            numa_hugepages,
        };
    }

    fn aggregate_net(&mut self) {
        let nc = &self.net_collector;
        let iface_count = nc.interfaces.iter().filter(|i| i.name != "lo").count();

        // Find top interface by total throughput
        let top_iface = nc
            .interfaces
            .iter()
            .filter(|i| i.name != "lo")
            .max_by(|a, b| {
                let a_total = a.rates.rx_bytes_per_sec + a.rates.tx_bytes_per_sec;
                let b_total = b.rates.rx_bytes_per_sec + b.rates.tx_bytes_per_sec;
                a_total
                    .partial_cmp(&b_total)
                    .unwrap_or(std::cmp::Ordering::Equal)
            })
            .map(|i| {
                (
                    i.name.clone(),
                    i.rates.rx_bytes_per_sec + i.rates.tx_bytes_per_sec,
                )
            });

        self.net_summary = NetHomeSummary {
            iface_count,
            total_rx_bytes_per_sec: nc.total_rx_bytes_per_sec,
            total_tx_bytes_per_sec: nc.total_tx_bytes_per_sec,
            total_rx_pkts_per_sec: nc.total_rx_pkts_per_sec,
            total_tx_pkts_per_sec: nc.total_tx_pkts_per_sec,
            top_iface,
            tcp_retrans_rate: nc.tcp_stats.retrans_rate,
            tcp_curr_estab: nc.tcp_stats.curr_estab,
            sockets_used: nc.sock_stats.sockets_used,
            softnet_dropped_rate: nc.softnet().total.dropped,
            softnet_squeeze_rate: nc.softnet().total.time_squeeze,
        };
    }

    fn aggregate_io(&mut self) {
        let ic = &self.io_collector;
        let devs: Vec<_> = ic.devices.iter().filter(|d| !d.is_partition).collect();
        let dev_count = devs.len();

        // Find top device by utilization
        let top_dev = devs
            .iter()
            .max_by(|a, b| {
                a.metrics
                    .util_pct
                    .partial_cmp(&b.metrics.util_pct)
                    .unwrap_or(std::cmp::Ordering::Equal)
            })
            .map(|d| (d.name.clone(), d.metrics.util_pct));

        self.disk_summary = DiskHomeSummary {
            dev_count,
            total_r_iops: ic.total_r_iops,
            total_w_iops: ic.total_w_iops,
            total_r_bytes_per_sec: ic.total_r_bytes_per_sec,
            total_w_bytes_per_sec: ic.total_w_bytes_per_sec,
            top_dev,
        };
    }

    fn aggregate_msr(&mut self) {
        let mc = &self.msr_collector;
        let a = mc.availability;
        let usable = mc.source.is_available() && a.any();
        self.msr_summary = MsrHomeSummary {
            available: usable,
            source: mc.source.label().to_string(),
            pipeline_available: usable && a.pipeline(),
            llc_available: usable && a.ll() && mc.platform.labels.ll_ratio_valid,
            ll_label: mc.platform.labels.home_ll.clone(),
            branch_available: usable && a.branch(),
            stalled_available: mc.summary.stalled_supported,
            avg_ipc: mc.summary.avg_ipc,
            avg_llc_miss_rate: mc.summary.avg_llc_miss_rate,
            avg_branch_miss_rate: mc.summary.avg_branch_miss_rate,
            avg_stalled_frontend_pct: mc.summary.avg_stalled_frontend_pct,
            avg_stalled_backend_pct: mc.summary.avg_stalled_backend_pct,
        };
    }

    fn aggregate_psi(&mut self) {
        let p = &self.psi_collector;
        self.psi_summary = PsiHomeSummary {
            available: p.available(),
            cpu_some10: p.cpu.some.avg10,
            mem_some10: p.memory.some.avg10,
            mem_full10: p.memory.full.avg10,
            io_some10: p.io.some.avg10,
            io_full10: p.io.full.avg10,
        };
    }

    fn aggregate_cgroup(&mut self) {
        let cg = &self.cg_collector;
        let top_cpu = cg
            .cgroups
            .iter()
            .filter(|s| s.is_container())
            .max_by(|a, b| {
                a.cpu_pct
                    .partial_cmp(&b.cpu_pct)
                    .unwrap_or(std::cmp::Ordering::Equal)
            })
            .map(|s| (s.container.display_name.clone(), s.cpu_pct));
        let top_throttle = cg
            .cgroups
            .iter()
            .filter(|s| s.throttle_pct > 0.0)
            .max_by(|a, b| {
                a.throttle_pct
                    .partial_cmp(&b.throttle_pct)
                    .unwrap_or(std::cmp::Ordering::Equal)
            })
            .map(|s| (s.container.display_name.clone(), s.throttle_pct));

        self.cgroup_summary = CgroupHomeSummary {
            has_containers: cg.container_count > 0,
            cgroup_count: cg.cgroups.len(),
            container_count: cg.container_count,
            throttled_count: cg.throttled_count,
            oom_recent: cg.oom_total_recent,
            top_throttle,
            top_cpu,
        };
    }

    fn push_history(&mut self) {
        if self.cpu_history.len() >= HISTORY_LEN {
            self.cpu_history.pop_front();
        }
        self.cpu_history.push_back(self.cpu_summary.avg_total);
        if self.mem_history.len() >= HISTORY_LEN {
            self.mem_history.pop_front();
        }
        let mem_pct = if self.mem_summary.total_kb > 0 {
            self.mem_summary.used_kb as f64 / self.mem_summary.total_kb as f64 * 100.0
        } else {
            0.0
        };
        self.mem_history.push_back(mem_pct);
        if self.irq_history.len() >= HISTORY_LEN {
            self.irq_history.pop_front();
        }
        self.irq_history
            .push_back(self.irq_summary.total_irq_delta as f64);

        // PSI history (avg10 some-pressure per resource)
        for (hist, val) in [
            (&mut self.psi_cpu_history, self.psi_summary.cpu_some10),
            (&mut self.psi_mem_history, self.psi_summary.mem_some10),
            (&mut self.psi_io_history, self.psi_summary.io_some10),
        ] {
            if hist.len() >= HISTORY_LEN {
                hist.pop_front();
            }
            hist.push_back(val as f64);
        }
    }

    /// Build a renderable snapshot of the current collected state.
    pub fn snapshot(&self) -> HomeSnapshot {
        HomeSnapshot {
            sys_info: self.sys_info.clone(),
            load_avg: self.load_avg.clone(),
            kdump_status: self.kdump_status.clone(),
            cpu_summary: self.cpu_summary.clone(),
            prc_summary: self.prc_summary.clone(),
            cpl_summary: self.cpl_summary.clone(),
            psi_summary: self.psi_summary.clone(),
            numa_summary: self.numa_summary.clone(),
            net_summary: self.net_summary.clone(),
            disk_summary: self.disk_summary.clone(),
            msr_summary: self.msr_summary.clone(),
            vmm_summary: self.vmm_summary.clone(),
            cgroup_summary: self.cgroup_summary.clone(),
            irq_summary: self.irq_summary.clone(),
            mem_summary: self.mem_summary.clone(),
            proc_sort: self.proc_sort,
            proc_sort_rev: self.proc_sort_rev,
            proc_collector: ProcSnapshot {
                all: Arc::clone(&self.proc_collector.all),
                view_mode: self.proc_collector.view_mode,
                backend: self.proc_collector.backend_name().to_string(),
            },
        }
    }
}
