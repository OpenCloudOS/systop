// VMM monitoring - data collector
//
// Collects VM information including hugepage usage, vCPU topology,
// and KVM exit statistics with exit rate calculation.
// Uses high-performance direct /proc reading instead of sysinfo.

use std::collections::HashMap;
use std::io;
use std::time::Instant;

use super::kvm_stats::{KvmStatsCollector, StatsCache};
use crate::collector::procfs::{
    read_proc_pid_anon_hugepages_kb, read_proc_pid_cmdline_full, read_proc_pid_comm,
    read_proc_pid_stat, read_proc_pid_statm, read_proc_pid_status, read_proc_tid_cpus_allowed_list,
    read_proc_tid_stat, scan_task_tids,
};
use crate::collector::zero_copy::ZeroCopyReader;

/// Lightweight PID wrapper (replaces sysinfo::Pid)
// `Pid` has hand-written Serialize/Deserialize below (it is a newtype over a
// private field), so it must not also derive them.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Pid(u32);

impl Pid {
    #[inline]
    pub fn from_u32(v: u32) -> Self {
        Self(v)
    }

    #[inline]
    pub fn as_u32(self) -> u32 {
        self.0
    }
}

impl From<u32> for Pid {
    fn from(v: u32) -> Self {
        Self(v)
    }
}

impl From<usize> for Pid {
    fn from(v: usize) -> Self {
        Self(v as u32)
    }
}

impl From<Pid> for usize {
    fn from(p: Pid) -> usize {
        p.0 as usize
    }
}

impl std::fmt::Display for Pid {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.0)
    }
}

impl serde::Serialize for Pid {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        self.0.serialize(s)
    }
}

impl<'de> serde::Deserialize<'de> for Pid {
    fn deserialize<D: serde::de::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let v = u32::deserialize(d)?;
        Ok(Pid(v))
    }
}

/// VM statistics with enhanced fields
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct VmStats {
    pub pid: Pid,
    pub uuid: String,
    pub name: String,
    pub vcpu_count: usize,
    pub user_cpu: f32,
    pub kernel_cpu: f32,
    /// vCPU 线程总 CPU（utime + stime），单位：单核 100%
    pub vcpu_usage: f32,
    /// vCPU 线程中真正在 guest 内运行的时间（gtime），单位：单核 100%
    pub vcpu_guest_usage: f32,
    pub memory_bytes: u64,
    pub rss_kb: u64,
    // Hugepage info
    pub hugepage_total_kb: u64,
    pub hugetlb_kb: u64,
    // KVM exit stats
    pub exit_stats_delta: HashMap<String, u64>,
    pub exit_rate: f64, // exits per second
    // vCPU thread info
    pub vcpu_threads: Vec<VcpuThread>,
    /// QEMU 进程内除 vCPU 之外的线程（主线程、iothread、RCU、worker 等）
    pub other_threads: Vec<VcpuThread>,
    /// BPF（tracepoint/kvm/kvm_exit）统计的退出原因分解，按 delta 降序。
    /// tracer 不可用时为空，此时只有 debugfs 的 6 个计数器可用。
    pub exit_reasons: Vec<ExitReasonStat>,
}

impl VmStats {
    /// QEMU 进程总 CPU 占用（用户态 + 内核态），单位：单核 100%
    pub fn total_cpu(&self) -> f32 {
        self.user_cpu + self.kernel_cpu
    }

    /// Hypervisor（宿主机侧）开销，与 vmtop 的 `%HYP` 同义：
    /// vCPU 线程花在宿主机上的时间 = Σ(utime − gtime + stime)，单位：单核 100%
    ///
    /// 即 vCPU 线程总 CPU 中，真正跑 guest 之外的部分（KVM 退出路径 +
    /// QEMU 用户态设备模拟）。多 vCPU 累加，可超过 100。
    ///
    /// gtime 由内核在 utime 中重复计入，进程级与线程级读取时刻不同，
    /// 瞬时可能出现 gtime 略大于 utime，故夹到 0。
    pub fn hypervisor_usage(&self) -> f32 {
        (self.vcpu_usage - self.vcpu_guest_usage).max(0.0)
    }

    /// QEMU 进程里非 vCPU 线程（主循环、iothread、RCU、SPICE/VNC worker、
    /// migration 等）的 CPU 占用，单位：单核 100%
    ///
    /// = 进程总 CPU − vCPU 线程 CPU。进程级与线程级计数来自同一次采集，
    /// 但仍是两个独立读数，瞬时可能相减为负，故夹到 0。
    pub fn other_threads_usage(&self) -> f32 {
        (self.total_cpu() - self.vcpu_usage).max(0.0)
    }
}

/// vCPU thread info
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct VcpuThread {
    pub tid: u32,
    pub name: String,
    pub cpu_affinity: String,
    /// 线程总 CPU（utime + stime），单位：单核 100%
    pub cpu_usage: f32,
    /// 线程在 guest 内运行的时间（gtime），单位：单核 100%
    pub guest_usage: f32,
    /// 是否为 vCPU 线程（false = 主线程 / iothread / worker 等）
    pub is_vcpu: bool,
}

impl VcpuThread {
    /// Hypervisor（宿主机侧）开销 = CPU − guest，与 vmtop `%HYP` 同义，单位：单核 100%
    pub fn host_usage(&self) -> f32 {
        (self.cpu_usage - self.guest_usage).max(0.0)
    }
}

/// One KVM exit reason measured by the BPF tracer (`tracepoint/kvm/kvm_exit`).
///
/// Empty when the tracer is unavailable — the debugfs counters in
/// `exit_stats_delta` then remain the only source of exit information.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct ExitReasonStat {
    /// Decoded reason, e.g. `IRQ`, `SYS64`, `WFx` (aarch64).
    pub name: String,
    /// Exits with this reason since the previous sample.
    pub delta: u64,
    /// `delta` per second.
    pub rate: f64,
}

/// Debug file information for detailed view
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct DebugFileInfo {
    pub name: String,
    pub current_value: u64,
    pub delta_value: u64,
    pub rate: f64, // per second
}

/// Snapshot of /proc/{pid}/stat CPU times (in clock ticks)
#[derive(Clone, Copy, Default)]
struct ProcCpuTimes {
    utime: u64,
    stime: u64,
    /// Guest CPU time (field 43, clock ticks). 内核将其重复计入 `utime`，
    /// 故对 vCPU 线程恒有 `utime >= gtime`。
    gtime: u64,
}

/// VMM data collector — high-performance, sysinfo-free
pub struct VmmCollector {
    pub kvm_collector: KvmStatsCollector,
    pub stats_cache: StatsCache,
    prev_cpu_times: HashMap<Pid, ProcCpuTimes>,
    prev_thread_cpu: HashMap<u32, ProcCpuTimes>,
    prev_exit_stats_detail: HashMap<Pid, HashMap<String, u64>>,
    /// 每个 VM 上一次 debug 文件快照的时刻，用于计算真实的 rate 间隔
    prev_debug_snapshot_time: HashMap<Pid, Instant>,
    /// 可选的 BPF 退出原因采集器（加载失败则为 None，自动降级到 debugfs）
    #[cfg(feature = "ebpf")]
    exit_tracer: Option<crate::top::vmm::kvm_exit::KvmExitTracer>,
    #[allow(dead_code)] // Reserved for future zero-copy optimization
    reader: ZeroCopyReader,
    last_collect_time: Instant,
    interval_secs: f64,
    clk_tck: f64,
    // Cached results
    pub vm_stats: Vec<VmStats>,
}

impl VmmCollector {
    pub fn new(tick: u64) -> Self {
        let clk_tck = unsafe { libc::sysconf(libc::_SC_CLK_TCK) } as f64;
        Self {
            kvm_collector: KvmStatsCollector::new(),
            stats_cache: StatsCache::new(256),
            prev_cpu_times: HashMap::with_capacity(64),
            prev_thread_cpu: HashMap::with_capacity(256),
            prev_exit_stats_detail: HashMap::new(),
            prev_debug_snapshot_time: HashMap::new(),
            #[cfg(feature = "ebpf")]
            exit_tracer: Self::load_exit_tracer(),
            reader: ZeroCopyReader::new(),
            last_collect_time: Instant::now(),
            interval_secs: tick as f64 / 1000.0,
            clk_tck,
            vm_stats: Vec::new(),
        }
    }

    /// Try to enable the BPF exit-reason tracer.
    ///
    /// Debugfs only exposes a handful of exit counters, so the tracer is a
    /// strict improvement; when it cannot load (no permission, no
    /// `kvm/kvm_exit` tracepoint, unsupported arch) we log once and keep the
    /// debugfs counters as the fallback. `SYSTOP_KVM_EXIT_TRACE=off` disables
    /// it explicitly.
    #[cfg(feature = "ebpf")]
    fn load_exit_tracer() -> Option<crate::top::vmm::kvm_exit::KvmExitTracer> {
        let disabled = std::env::var("SYSTOP_KVM_EXIT_TRACE")
            .map(|v| matches!(v.to_lowercase().as_str(), "0" | "off" | "no" | "false"))
            .unwrap_or(false);
        if disabled {
            log::info!("KVM exit BPF tracer disabled by SYSTOP_KVM_EXIT_TRACE");
            return None;
        }

        match crate::top::vmm::kvm_exit::KvmExitTracer::load() {
            Ok(tracer) => {
                log::info!("KVM exit BPF tracer attached to tracepoint kvm/kvm_exit");
                Some(tracer)
            }
            Err(e) => {
                log::warn!("KVM exit BPF tracer unavailable, falling back to debugfs: {e:#}");
                None
            }
        }
    }

    /// Collect all VM data using direct /proc reading
    pub fn collect(&mut self) -> io::Result<()> {
        let elapsed = self.last_collect_time.elapsed().as_secs_f64();
        let interval = if elapsed > 0.0 {
            elapsed
        } else {
            self.interval_secs
        };
        self.last_collect_time = Instant::now();

        let kvm_pids = self.kvm_collector.scan_kvm_pids();

        let mut vm_stats = Vec::with_capacity(kvm_pids.len());

        for pid in &kvm_pids {
            let pid_num = pid.as_u32() as usize;

            // Read command line for VM info
            let cmdline = Self::read_cmdline(pid_num);
            let (uuid, name, vcpu_count) = Self::extract_vm_info_from_cmdline(&cmdline);

            // KVM stats
            let current_stats = self.kvm_collector.collect_stats(*pid);
            // First sample of a VM: without a baseline the "delta" would be the
            // process-lifetime counter, shown as a huge one-interval spike (or
            // as e.g. 150% CPU for a VM that just started 1.5 s ago). Report
            // zeros instead, like the BPF tracer's primed guard.
            let delta_stats = match self.stats_cache.get(pid) {
                Some(prev_stats) => self
                    .kvm_collector
                    .calculate_delta(&current_stats, prev_stats),
                None => HashMap::new(),
            };

            // Exit rate
            let total_exits = delta_stats.get("exits").copied().unwrap_or(0);
            let exit_rate = total_exits as f64 / interval;

            // Read hugepage info from /proc/{pid}/status
            let (hugepage_total_kb, hugetlb_kb) = Self::read_hugepage_info(pid_num);

            // Read RSS and memory
            let (rss_kb, mem_bytes) = Self::read_memory_info(pid_num);

            // 进程级 CPU 时间必须紧贴线程扫描读取：两者相减得到 OTHER%，
            // 若中间隔着 cmdline / KVM debugfs（每个 VM 上百个文件）/ smaps，
            // 两个采样窗口会错位，出现 vCPU% > CPU% 的假象。
            let cur_times = Self::read_proc_stat_times(pid_num);
            let prev_times = self.prev_cpu_times.get(pid).copied();

            // No baseline yet (VM just discovered / restarted): the delta over
            // the whole process lifetime would be reported as one interval of
            // usage. Show 0 until the second sample.
            let (user_cpu, kernel_cpu) = match prev_times {
                Some(prev) => {
                    let user_delta_ticks = cur_times.utime.saturating_sub(prev.utime);
                    let sys_delta_ticks = cur_times.stime.saturating_sub(prev.stime);
                    let pct =
                        |ticks: u64| (ticks as f64 / (interval * self.clk_tck) * 100.0) as f32;
                    (pct(user_delta_ticks), pct(sys_delta_ticks))
                }
                None => (0.0, 0.0),
            };

            // QEMU 进程内所有线程，按 vCPU / 非 vCPU 分类
            let (vcpu_threads, other_threads) = self.collect_threads(pid_num, interval);

            // vCPU total usage & guest (in-guest) usage
            let vcpu_usage: f32 = vcpu_threads.iter().map(|t| t.cpu_usage).sum();
            let vcpu_guest_usage: f32 = vcpu_threads.iter().map(|t| t.guest_usage).sum();

            vm_stats.push(VmStats {
                pid: *pid,
                uuid,
                name,
                vcpu_count,
                user_cpu,
                kernel_cpu,
                vcpu_usage,
                vcpu_guest_usage,
                memory_bytes: mem_bytes,
                rss_kb,
                hugepage_total_kb,
                hugetlb_kb,
                exit_stats_delta: delta_stats,
                exit_rate,
                vcpu_threads,
                other_threads,
                exit_reasons: Vec::new(),
            });

            self.prev_cpu_times.insert(*pid, cur_times);
            self.stats_cache.insert(*pid, current_stats);
        }

        self.stats_cache.cleanup(&kvm_pids);
        self.kvm_collector.cleanup_cache(&kvm_pids);

        // Cleanup stale thread CPU cache
        let active_tids: std::collections::HashSet<u32> = vm_stats
            .iter()
            .flat_map(|vm| {
                vm.vcpu_threads
                    .iter()
                    .chain(vm.other_threads.iter())
                    .map(|t| t.tid)
            })
            .collect();
        self.prev_thread_cpu
            .retain(|tid, _| active_tids.contains(tid));

        // BPF 退出原因分解（tracer 不可用时保持为空，视图自动回退到 debugfs）
        #[cfg(feature = "ebpf")]
        {
            if let Some(tracer) = self.exit_tracer.as_mut() {
                let by_pid = tracer.sample(interval);
                for vm in vm_stats.iter_mut() {
                    vm.exit_reasons = by_pid.get(&vm.pid.as_u32()).cloned().unwrap_or_default();
                }
            }
        }

        self.vm_stats = vm_stats;

        Ok(())
    }

    /// Debug files for **every** VM, keyed by pid.
    ///
    /// The daemon records without a UI, so nothing ever selects a VM there;
    /// collecting only the "detailed" pid meant recordings carried no debug
    /// files at all. Collecting all of them costs one `get_debug_files` pass
    /// per VM and keeps replay complete.
    pub fn collect_all_debug_files(&mut self) -> HashMap<Pid, Vec<DebugFileInfo>> {
        let pids: Vec<Pid> = self.vm_stats.iter().map(|v| v.pid).collect();
        let mut out = HashMap::with_capacity(pids.len());
        for pid in pids {
            out.insert(pid, self.get_debug_files(pid));
        }
        out
    }

    /// Get all debug files for a VM with rate calculation
    pub fn get_debug_files(&mut self, pid: Pid) -> Vec<DebugFileInfo> {
        // 采样间隔必须是「本 VM 上一次 debug 快照到现在」的时间，不能用
        // `last_collect_time.elapsed()`：collect_all_debug_files() 紧跟在
        // collect() 之后调用，那个值只是本轮采集自身的耗时（几十毫秒），
        // 会把 rate 放大几十倍。
        let now = Instant::now();
        let interval = match self.prev_debug_snapshot_time.get(&pid) {
            Some(prev) => {
                let elapsed = now.duration_since(*prev).as_secs_f64();
                if elapsed > 0.01 {
                    elapsed
                } else {
                    self.interval_secs
                }
            }
            // 首次快照：Delta 是累计值，rate 无意义，用 tick 兜底
            None => self.interval_secs,
        };
        self.prev_debug_snapshot_time.insert(pid, now);

        let all_files = self.kvm_collector.collect_all_files(pid);
        let mut files = Vec::with_capacity(all_files.len());

        for (file_name, current_value) in all_files {
            // First time this file is seen there is no baseline: the "delta"
            // would be the full cumulative counter (e.g. `exits` since boot)
            // and the rate would divide it by one interval. Report zeros.
            let (delta_value, rate) = match self
                .prev_exit_stats_detail
                .get(&pid)
                .and_then(|s| s.get(&file_name))
                .copied()
            {
                Some(prev_value) => {
                    let delta = current_value.saturating_sub(prev_value);
                    (delta, delta as f64 / interval)
                }
                None => (0, 0.0),
            };

            files.push(DebugFileInfo {
                name: file_name.clone(),
                current_value,
                delta_value,
                rate,
            });

            self.prev_exit_stats_detail
                .entry(pid)
                .or_default()
                .insert(file_name, current_value);
        }

        // 按 delta 降序：真正变化的计数器排到最前面。readdir 顺序是随机的，
        // 正在增长的计数器（如 irq/sys64/fp_asimd）常常被挤到可视区之外，
        // 看起来就变成「只有 exits 在涨，其它都没动」。
        files.sort_by(|a, b| {
            b.delta_value
                .cmp(&a.delta_value)
                .then_with(|| a.name.cmp(&b.name))
        });

        files
    }

    /// Read utime and stime from /proc/{pid}/stat
    fn read_proc_stat_times(pid: usize) -> ProcCpuTimes {
        if let Some(stat) = read_proc_pid_stat(pid as u32) {
            ProcCpuTimes {
                utime: stat.utime,
                stime: stat.stime,
                gtime: stat.guest_time,
            }
        } else {
            ProcCpuTimes::default()
        }
    }

    /// Read /proc/{pid}/cmdline and split into args
    fn read_cmdline(pid: usize) -> Vec<String> {
        read_proc_pid_cmdline_full(pid as u32).unwrap_or_default()
    }

    /// Extract VM info (uuid, name, vcpu_count) from command line args
    fn extract_vm_info_from_cmdline(cmd: &[String]) -> (String, String, usize) {
        let mut uuid = String::new();
        let mut name = String::new();
        let mut vcpu_count = 0;

        for (i, arg) in cmd.iter().enumerate() {
            if arg == "-uuid" && i + 1 < cmd.len() {
                uuid = cmd[i + 1].clone();
            }
            if arg == "-name" && i + 1 < cmd.len() {
                let n = &cmd[i + 1];
                // Handle "guest=name,..." format
                if let Some(guest_name) = n.strip_prefix("guest=") {
                    name = guest_name
                        .split(',')
                        .next()
                        .unwrap_or(guest_name)
                        .to_string();
                } else {
                    name = n.split(',').next().unwrap_or(n).to_string();
                }
            }
            if arg == "-smp" && i + 1 < cmd.len() {
                let smp = &cmd[i + 1];
                // Parse "N" or "N,cores=X,threads=Y,sockets=Z"
                vcpu_count = smp
                    .split(',')
                    .next()
                    .and_then(|s| s.parse().ok())
                    .unwrap_or(0);
            }
        }

        if uuid.is_empty() {
            // Fallback: try to get process name from /proc/{pid}/comm
            uuid = "unknown".to_string();
        }
        if name.is_empty() {
            name = uuid.clone();
        }

        (uuid, name, vcpu_count)
    }

    /// Read RSS (KB) and total memory (bytes) from /proc/{pid}/statm
    fn read_memory_info(pid: usize) -> (u64, u64) {
        if let Some(statm) = read_proc_pid_statm(pid as u32) {
            let page_size = 4096u64; // Common page size
            (statm.resident * (page_size / 1024), statm.size * page_size)
        } else {
            (0, 0)
        }
    }

    fn read_hugepage_info(pid: usize) -> (u64, u64) {
        let status = read_proc_pid_status(pid as u32);
        let hugetlb = status.hugetlb_pages_kb.unwrap_or(0);

        // Also try smaps_rollup for AnonHugePages
        let hugepage_total = read_proc_pid_anon_hugepages_kb(pid as u32).unwrap_or(0);

        (hugepage_total, hugetlb)
    }

    /// Enumerate **all** threads of the QEMU process by scanning
    /// `/proc/{pid}/task/`, then split them into vCPU threads and the rest
    /// (main loop, iothread, RCU, SPICE/VNC workers, migration, ...).
    ///
    /// Returns `(vcpu_threads, other_threads)`.
    fn collect_threads(&mut self, pid: usize, interval: f64) -> (Vec<VcpuThread>, Vec<VcpuThread>) {
        // Use centralized getdents64-based task scanner
        let tids = scan_task_tids(pid as u32);
        let mut threads: Vec<VcpuThread> = Vec::with_capacity(tids.len());

        for tid in tids {
            // Read thread name from /proc/{pid}/task/{tid}/comm
            let name = read_proc_pid_comm(tid).unwrap_or_default();

            // Read thread CPU times from /proc/{pid}/task/{tid}/stat
            let cur_times = if let Some(stat) = read_proc_tid_stat(pid as u32, tid) {
                ProcCpuTimes {
                    utime: stat.utime,
                    stime: stat.stime,
                    gtime: stat.guest_time,
                }
            } else {
                ProcCpuTimes::default()
            };

            // Calculate thread CPU usage / guest usage. A thread with no
            // baseline (first sample after the VM appeared, or after the tid
            // cache was pruned) has no window to average over: using zero
            // would report the whole thread lifetime as one interval's usage
            // (e.g. CPU 150% for a vCPU alive 1.5 s). Report 0 instead.
            let (cpu_usage, guest_usage) = match self.prev_thread_cpu.get(&tid).copied() {
                Some(prev) => {
                    let delta_ticks =
                        (cur_times.utime + cur_times.stime).saturating_sub(prev.utime + prev.stime);
                    let guest_delta_ticks = cur_times.gtime.saturating_sub(prev.gtime);
                    let pct =
                        |ticks: u64| (ticks as f64 / (interval * self.clk_tck) * 100.0) as f32;
                    (pct(delta_ticks), pct(guest_delta_ticks))
                }
                None => (0.0, 0.0),
            };

            self.prev_thread_cpu.insert(tid, cur_times);

            // CPU affinity from /proc/{pid}/task/{tid}/status (Cpus_allowed_list)
            let cpu_affinity =
                read_proc_tid_cpus_allowed_list(pid as u32, tid).unwrap_or_else(|| "-".into());

            threads.push(VcpuThread {
                tid,
                name,
                cpu_affinity,
                cpu_usage,
                guest_usage,
                is_vcpu: false, // filled in below
            });
        }

        // QEMU 主线程的 comm 就是进程名（如 `qemu-kvm`），宽松匹配会把它当成
        // vCPU 线程，因此优先用严格匹配（`CPU <n>/KVM`）。
        // 只有当严格匹配一个都没命中时（例如 QEMU 未开 debug-threads，所有线程
        // comm 都相同）才回退到宽松匹配，避免 vCPU% 直接变成 0。
        let strict_hit = threads.iter().any(|t| is_vcpu_thread_name(&t.name, true));
        for t in &mut threads {
            t.is_vcpu = is_vcpu_thread_name(&t.name, strict_hit);
        }

        threads.into_iter().partition(|t| t.is_vcpu)
    }
}

/// 判断线程名是否为 vCPU 线程。
///
/// `strict` = true：只认 `CPU <n>/KVM` / `vcpu<n>` 这类 QEMU 显式命名
/// （libvirt 默认带 `-name ...,debug-threads=on`）。
/// `strict` = false：回退到宽松匹配（comm 含 kvm/vcpu）。
fn is_vcpu_thread_name(name: &str, strict: bool) -> bool {
    let lower = name.to_lowercase();
    if strict {
        (lower.starts_with("cpu ") || lower.starts_with("vcpu")) && lower.contains("kvm")
            || lower.starts_with("vcpu")
    } else {
        lower.contains("kvm") || lower.contains("vcpu")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn vm(total_cpu: f32, vcpu_usage: f32, vcpu_guest_usage: f32) -> VmStats {
        VmStats {
            pid: Pid::from_u32(1),
            uuid: String::new(),
            name: String::new(),
            vcpu_count: 4,
            user_cpu: total_cpu,
            kernel_cpu: 0.0,
            vcpu_usage,
            vcpu_guest_usage,
            memory_bytes: 0,
            rss_kb: 0,
            hugepage_total_kb: 0,
            hugetlb_kb: 0,
            exit_stats_delta: HashMap::new(),
            exit_rate: 0.0,
            vcpu_threads: Vec::new(),
            other_threads: Vec::new(),
            exit_reasons: Vec::new(),
        }
    }

    /// HYP = vCPU 线程 CPU − guest 时间，与 vmtop %HYP 同义（可超过 100）。
    #[test]
    fn hypervisor_usage_counts_host_side_vcpu_time() {
        // vCPU 线程共占 90%，其中 80% 真正在 guest 内 → 10% 是宿主机侧开销
        assert!((vm(0.0, 90.0, 80.0).hypervisor_usage() - 10.0).abs() < 0.001);
        // 全部时间都在 guest 内 → 0
        assert_eq!(vm(0.0, 90.0, 90.0).hypervisor_usage(), 0.0);
        // guest 时间采样可能瞬时超出 vCPU 线程总时间，需夹到 0
        assert_eq!(vm(0.0, 70.0, 72.0).hypervisor_usage(), 0.0);
        assert_eq!(vm(0.0, 0.0, 0.0).hypervisor_usage(), 0.0);
    }

    /// OTHER% = 进程总 CPU − vCPU 线程 CPU（主线程/iothread/worker 等）。
    #[test]
    fn other_threads_usage_counts_non_vcpu_overhead() {
        assert!((vm(100.0, 90.0, 80.0).other_threads_usage() - 10.0).abs() < 0.001);
        // 进程级与线程级读数存在时间差，vcpu 可能瞬时超出，需夹到 0
        assert_eq!(vm(60.0, 70.0, 60.0).other_threads_usage(), 0.0);
        assert_eq!(vm(0.0, 0.0, 0.0).other_threads_usage(), 0.0);
    }

    /// 严格匹配只认 QEMU 显式命名的 vCPU 线程，主线程 `qemu-kvm` 不算。
    #[test]
    fn vcpu_thread_name_detection() {
        assert!(is_vcpu_thread_name("CPU 3/KVM", true));
        assert!(is_vcpu_thread_name("vcpu0", true));
        assert!(!is_vcpu_thread_name("qemu-kvm", true));
        assert!(!is_vcpu_thread_name("iothread", true));
        // 宽松回退（未开 debug-threads 时所有线程 comm 都等于进程名）
        assert!(is_vcpu_thread_name("qemu-kvm", false));
        assert!(!is_vcpu_thread_name("SPICE Worker", false));
    }
}
