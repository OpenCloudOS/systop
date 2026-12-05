// Per-CPU receive-path diagnostics: /proc/net/softnet_stat, net.core sysctls,
// NAPI sysfs knobs, NET_RX softirq rate, per-CPU si% and ksoftirqd / threaded
// NAPI kthread CPU usage.
//
// softnet_stat layout (hex, one row per online CPU):
//   0 processed  1 dropped  2 time_squeeze  3-8 unused
//   9 received_rps = RPS IPI wakeups (2.6.35+)  10 flow_limit_count (3.11+)
//   11 backlog_len  12 cpu id (5.10+)  13 input_qlen  14 process_qlen (6.x)
// Older kernels lack the cpu id column, so rows map onto the online CPU list.

use std::collections::HashMap;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use std::fs::File;
use std::io;
use std::os::unix::io::AsRawFd;

const SYSCTL_TTL: Duration = Duration::from_secs(10);
const ONLINE_TTL: Duration = Duration::from_secs(10);
const NAPI_CONF_TTL: Duration = Duration::from_secs(10);
const THREAD_DISCOVERY_TTL: Duration = Duration::from_secs(30);
const THREAD_SCAN_FALLBACK_TTL: Duration = Duration::from_secs(300);

const SQUEEZE_STREAK: u32 = 3;
const IMBALANCE_STREAK: u32 = 3;
const SATURATED_STREAK: u32 = 3;
const IMBALANCE_MIN_PPS: f64 = 50_000.0;
const IMBALANCE_SHARE: f64 = 0.5;
const IMBALANCE_MIN_CPUS: u32 = 4;
const KSOFTIRQD_OVERLOAD_PCT: f64 = 50.0;
const THREAD_SATURATED_PCT: f64 = 90.0;
const HOT_SI_PCT: f64 = 1.0;
const HOT_NET_RX: f64 = 1000.0;

/// One pread per procfs file; grows the buffer if a large CPU count fills it.
struct ProcReader {
    buf: Vec<u8>,
}

impl ProcReader {
    fn new(capacity: usize) -> Self {
        Self {
            buf: vec![0u8; capacity],
        }
    }

    fn read(&mut self, path: &str) -> io::Result<&str> {
        let file = File::open(path)?;
        loop {
            let n = unsafe {
                libc::pread(
                    file.as_raw_fd(),
                    self.buf.as_mut_ptr().cast(),
                    self.buf.len(),
                    0,
                )
            };
            if n < 0 {
                return Err(io::Error::last_os_error());
            }
            if (n as usize) < self.buf.len() {
                return std::str::from_utf8(&self.buf[..n as usize])
                    .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e));
            }
            self.buf.resize(self.buf.len() * 2, 0);
        }
    }
}

// ============================================================================
// Snapshot data
// ============================================================================

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct SoftnetCpu {
    pub cpu: u32,
    pub processed: f64,
    pub dropped: f64,
    pub time_squeeze: f64,
    pub received_rps: f64,
    pub flow_limit: f64,
    pub backlog_len: Option<u32>,
    /// NET_RX softirq invocations per second.
    pub net_rx: f64,
    pub si_pct: Option<f64>,
    pub ksoftirqd_pct: Option<f64>,
}

impl SoftnetCpu {
    fn is_active(&self) -> bool {
        self.processed > 0.0
            || self.dropped > 0.0
            || self.time_squeeze > 0.0
            || self.received_rps > 0.0
            || self.flow_limit > 0.0
            || self.backlog_len.unwrap_or(0) > 0
            || self.net_rx > 0.0
            || self.si_pct.unwrap_or(0.0) >= HOT_SI_PCT
            || self.ksoftirqd_pct.unwrap_or(0.0) >= HOT_SI_PCT
    }
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct NetCoreSysctl {
    pub netdev_budget: Option<u64>,
    pub netdev_budget_usecs: Option<u64>,
    pub netdev_max_backlog: Option<u64>,
    pub dev_weight: Option<u64>,
    pub flow_limit_table_len: Option<u64>,
    pub rps_sock_flow_entries: Option<u64>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct NapiIfaceConf {
    pub name: String,
    /// 0 = off, 1 = threaded, 2 = threaded busy-poll (6.17+).
    pub threaded: Option<u8>,
    pub defer_hard_irqs: Option<u64>,
    pub gro_flush_timeout_ns: Option<u64>,
    pub rx_queues: u32,
    pub rps_queues: u32,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct NapiThread {
    pub name: String,
    pub pid: u32,
    pub last_cpu: Option<u32>,
    pub cpu_pct: f64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum FindingLevel {
    Warn,
    Crit,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum FindingKind {
    BacklogDrop,
    TimeSqueeze,
    SoftirqOverload,
    FlowLimit,
    RxImbalance,
    KsoftirqdSaturated,
    NapiThreadSaturated,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct NetFinding {
    pub level: FindingLevel,
    pub kind: FindingKind,
    pub message: String,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct SoftnetStats {
    pub available: bool,
    /// Column count of softnet_stat rows; tells which fields the kernel has.
    pub columns: u8,
    pub online_cpus: u32,
    pub total: SoftnetCpu,
    /// Only CPUs with receive-path activity, sorted by CPU id.
    pub per_cpu: Vec<SoftnetCpu>,
    pub sysctl: NetCoreSysctl,
    pub napi: Vec<NapiIfaceConf>,
    pub napi_threads: Vec<NapiThread>,
    pub findings: Vec<NetFinding>,
}

impl SoftnetStats {
    pub fn has_backlog_len(&self) -> bool {
        self.columns >= 12
    }

    pub fn has_flow_limit(&self) -> bool {
        self.columns >= 11
    }

    pub fn has_rps(&self) -> bool {
        self.columns >= 10
    }
}

// ============================================================================
// Parsers
// ============================================================================

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct SoftnetRaw {
    pub cpu: u32,
    pub processed: u32,
    pub dropped: u32,
    pub time_squeeze: u32,
    pub received_rps: u32,
    pub flow_limit: u32,
    pub backlog_len: Option<u32>,
}

/// Parse softnet_stat. Returns rows and the column count. Rows without a cpu
/// id column are mapped onto `online` by position (falls back to row index).
pub(crate) fn parse_softnet_stat(content: &str, online: &[u32]) -> (Vec<SoftnetRaw>, u8) {
    let mut rows = Vec::new();
    let mut columns = 0u8;
    for (idx, line) in content.lines().enumerate() {
        let fields: Vec<u32> = line
            .split_whitespace()
            .map(|f| u32::from_str_radix(f, 16).unwrap_or(0))
            .collect();
        if fields.len() < 3 {
            continue;
        }
        columns = columns.max(fields.len().min(u8::MAX as usize) as u8);
        let at = |i: usize| fields.get(i).copied();
        let cpu = if fields.len() >= 13 { at(12) } else { None }
            .or_else(|| online.get(idx).copied())
            .unwrap_or(idx as u32);
        rows.push(SoftnetRaw {
            cpu,
            processed: fields[0],
            dropped: fields[1],
            time_squeeze: fields[2],
            received_rps: at(9).unwrap_or(0),
            flow_limit: at(10).unwrap_or(0),
            backlog_len: at(11),
        });
    }
    (rows, columns)
}

/// NET_RX per-CPU counts from /proc/softirqs, keyed by the CPU in the header.
pub(crate) fn parse_net_rx(content: &str) -> Vec<(u32, u64)> {
    let mut lines = content.lines();
    let Some(header) = lines.next() else {
        return Vec::new();
    };
    let cpus: Vec<u32> = header
        .split_whitespace()
        .map(|t| t.trim_start_matches("CPU").parse().unwrap_or(u32::MAX))
        .collect();
    for line in lines {
        let line = line.trim_start();
        if let Some(rest) = line.strip_prefix("NET_RX:") {
            return rest
                .split_whitespace()
                .zip(cpus.iter())
                .filter(|(_, c)| **c != u32::MAX)
                .map(|(v, c)| (*c, v.parse().unwrap_or(0)))
                .collect();
        }
    }
    Vec::new()
}

/// Per-CPU (softirq, total) jiffies from /proc/stat.
pub(crate) fn parse_stat_softirq(content: &str) -> Vec<(u32, u64, u64)> {
    let mut out = Vec::new();
    for line in content.lines() {
        let Some(rest) = line
            .strip_prefix("cpu")
            .filter(|r| r.starts_with(|c: char| c.is_ascii_digit()))
        else {
            if !out.is_empty() {
                break;
            }
            continue;
        };
        let mut it = rest.split_whitespace();
        let Some(Ok(cpu)) = it.next().map(str::parse::<u32>) else {
            continue;
        };
        let vals: Vec<u64> = it.take(8).map(|v| v.parse().unwrap_or(0)).collect();
        if vals.len() < 7 {
            continue;
        }
        out.push((cpu, vals[6], vals.iter().sum()));
    }
    out
}

/// (utime + stime, last cpu) from /proc/<pid>/stat.
pub(crate) fn parse_thread_stat(content: &str) -> Option<(u64, Option<u32>)> {
    let rest = &content[content.rfind(')')? + 1..];
    let f: Vec<&str> = rest.split_whitespace().collect();
    let utime: u64 = f.get(11)?.parse().ok()?;
    let stime: u64 = f.get(12)?.parse().ok()?;
    let cpu = f.get(36).and_then(|c| c.parse().ok());
    Some((utime + stime, cpu))
}

fn mask_is_set(mask: &str) -> bool {
    mask.chars().any(|c| c.is_ascii_hexdigit() && c != '0')
}

#[inline]
fn delta_u32(cur: u32, prev: u32) -> u64 {
    cur.wrapping_sub(prev) as u64
}

/// /proc/softirqs prints `unsigned int`, so wrap at 2^32.
#[inline]
fn delta_counter(cur: u64, prev: u64) -> u64 {
    if cur >= prev {
        cur - prev
    } else if prev <= u32::MAX as u64 {
        (cur + (1u64 << 32)).saturating_sub(prev)
    } else {
        0
    }
}

fn read_opt_u64(path: &str) -> Option<u64> {
    std::fs::read_to_string(path).ok()?.trim().parse().ok()
}

fn read_cpu_online() -> Vec<u32> {
    std::fs::read_to_string("/sys/devices/system/cpu/online")
        .ok()
        .and_then(|s| crate::collector::sysfs::parse_cpu_list(s.trim()).ok())
        .unwrap_or_default()
}

fn clk_tck() -> f64 {
    let v = unsafe { libc::sysconf(libc::_SC_CLK_TCK) };
    if v > 0 { v as f64 } else { 100.0 }
}

fn read_sysctl() -> NetCoreSysctl {
    let core = |k: &str| read_opt_u64(&format!("/proc/sys/net/core/{k}"));
    NetCoreSysctl {
        netdev_budget: core("netdev_budget"),
        netdev_budget_usecs: core("netdev_budget_usecs"),
        netdev_max_backlog: core("netdev_max_backlog"),
        dev_weight: core("dev_weight"),
        flow_limit_table_len: core("flow_limit_table_len"),
        rps_sock_flow_entries: core("rps_sock_flow_entries"),
    }
}

fn read_napi_conf(dev: &str) -> NapiIfaceConf {
    let base = format!("/sys/class/net/{dev}");
    let mut rx_queues = 0;
    let mut rps_queues = 0;
    if let Ok(entries) = std::fs::read_dir(format!("{base}/queues")) {
        for e in entries.flatten() {
            let name = e.file_name();
            let Some(q) = name.to_str() else { continue };
            if !q.starts_with("rx-") {
                continue;
            }
            rx_queues += 1;
            if std::fs::read_to_string(e.path().join("rps_cpus"))
                .map(|m| mask_is_set(&m))
                .unwrap_or(false)
            {
                rps_queues += 1;
            }
        }
    }
    NapiIfaceConf {
        name: dev.to_string(),
        threaded: read_opt_u64(&format!("{base}/threaded")).map(|v| v.min(u8::MAX as u64) as u8),
        defer_hard_irqs: read_opt_u64(&format!("{base}/napi_defer_hard_irqs")),
        gro_flush_timeout_ns: read_opt_u64(&format!("{base}/gro_flush_timeout")),
        rx_queues,
        rps_queues,
    }
}

// ============================================================================
// Kernel thread discovery
// ============================================================================

#[derive(Default)]
struct KThreads {
    ksoftirqd: HashMap<u32, u32>,
    napi: Vec<(u32, String)>,
}

fn classify_kthread(pid: u32, comm: &str, out: &mut KThreads) {
    let comm = comm.trim();
    if let Some(cpu) = comm.strip_prefix("ksoftirqd/") {
        if let Ok(cpu) = cpu.parse() {
            out.ksoftirqd.insert(cpu, pid);
        }
    } else if comm.starts_with("napi/") {
        out.napi.push((pid, comm.to_string()));
    }
}

/// Children of kthreadd (CONFIG_PROC_CHILDREN). None if unavailable or if
/// PID 2 is not kthreadd, which happens inside PID namespaces.
fn discover_via_kthreadd() -> Option<KThreads> {
    if std::fs::read_to_string("/proc/2/comm").ok()?.trim() != "kthreadd" {
        return None;
    }
    let children = std::fs::read_to_string("/proc/2/task/2/children").ok()?;
    let mut out = KThreads::default();
    for pid in children
        .split_whitespace()
        .filter_map(|p| p.parse::<u32>().ok())
    {
        if let Ok(comm) = std::fs::read_to_string(format!("/proc/{pid}/comm")) {
            classify_kthread(pid, &comm, &mut out);
        }
    }
    if out.ksoftirqd.is_empty() {
        return None;
    }
    Some(out)
}

/// Fallback for hosts without CONFIG_PROC_CHILDREN: scan /proc once using
/// getdents64 + openat/pread instead of one `read_dir` allocation per PID.
fn discover_via_scan() -> KThreads {
    use crate::collector::zero_copy::ProcDirScanner;

    let mut scanner = ProcDirScanner::new();
    let mut buf = [0u8; 1024];
    let mut out = KThreads::default();
    for pid in scanner.scan_pids() {
        let path = format!("{pid}/stat\0");
        let Ok(stat) = scanner.pread_relative_str(path.as_bytes(), &mut buf) else {
            continue;
        };
        let (Some(l), Some(r)) = (stat.find('('), stat.rfind(')')) else {
            continue;
        };
        let ppid = stat[r + 1..].split_whitespace().nth(1);
        if ppid == Some("2") || ppid == Some("0") {
            classify_kthread(pid, &stat[l + 1..r], &mut out);
        }
    }
    out
}

// ============================================================================
// Collector
// ============================================================================

#[derive(Default)]
struct Streaks {
    squeeze: u32,
    imbalance: u32,
    ksoftirqd: u32,
    napi_thread: u32,
}

pub struct SoftnetCollector {
    detail: bool,
    softnet_reader: ProcReader,
    softirq_reader: ProcReader,
    stat_reader: ProcReader,
    thread_reader: ProcReader,
    prev_softnet: HashMap<u32, SoftnetRaw>,
    prev_net_rx: HashMap<u32, u64>,
    prev_stat: HashMap<u32, (u64, u64)>,
    /// pid -> (ticks, collection seq)
    prev_thread: HashMap<u32, (u64, u64)>,
    seq: u64,
    clk_tck: f64,
    sysctl: NetCoreSysctl,
    sysctl_at: Option<Instant>,
    online: Vec<u32>,
    online_at: Option<Instant>,
    napi: Vec<NapiIfaceConf>,
    napi_at: Option<Instant>,
    napi_ifaces: Vec<String>,
    kthreads: KThreads,
    kthreads_at: Option<Instant>,
    kthreadd_children: bool,
    streaks: Streaks,
    pub stats: SoftnetStats,
}

impl SoftnetCollector {
    /// `detail = false` reads softnet_stat only (homepage summary).
    pub fn new(detail: bool) -> Self {
        Self {
            detail,
            softnet_reader: ProcReader::new(16384),
            softirq_reader: ProcReader::new(16384),
            stat_reader: ProcReader::new(16384),
            thread_reader: ProcReader::new(1024),
            prev_softnet: HashMap::new(),
            prev_net_rx: HashMap::new(),
            prev_stat: HashMap::new(),
            prev_thread: HashMap::new(),
            seq: 0,
            clk_tck: clk_tck(),
            sysctl: NetCoreSysctl::default(),
            sysctl_at: None,
            online: Vec::new(),
            online_at: None,
            napi: Vec::new(),
            napi_at: None,
            napi_ifaces: Vec::new(),
            kthreads: KThreads::default(),
            kthreads_at: None,
            kthreadd_children: true,
            streaks: Streaks::default(),
            stats: SoftnetStats::default(),
        }
    }

    pub fn set_detail(&mut self, on: bool) {
        self.detail = on;
    }

    /// `phys_ifaces`: physical NICs whose NAPI/RPS knobs are reported.
    pub fn collect(&mut self, dt: f64, phys_ifaces: &[&str]) {
        let dt = if dt > 0.0 { dt } else { 1.0 };
        self.seq += 1;
        let now = Instant::now();
        if self
            .online_at
            .is_none_or(|t| now.duration_since(t) >= ONLINE_TTL)
        {
            self.online = read_cpu_online();
            self.online_at = Some(now);
        }

        let mut cpus = self.collect_softnet(dt);
        self.stats.available = !cpus.is_empty();

        if self.detail {
            self.collect_net_rx(dt, &mut cpus);
            self.collect_si(&mut cpus);
            self.refresh_conf(now, phys_ifaces);
            self.refresh_kthreads(now);
            self.collect_ksoftirqd(dt, &mut cpus);
            self.collect_napi_threads(dt);
        }

        let mut total = SoftnetCpu {
            cpu: u32::MAX,
            ..Default::default()
        };
        for c in cpus.values() {
            total.processed += c.processed;
            total.dropped += c.dropped;
            total.time_squeeze += c.time_squeeze;
            total.received_rps += c.received_rps;
            total.flow_limit += c.flow_limit;
            total.net_rx += c.net_rx;
            if let Some(b) = c.backlog_len {
                total.backlog_len = Some(total.backlog_len.unwrap_or(0) + b);
            }
        }

        let mut per_cpu: Vec<SoftnetCpu> = cpus.into_values().filter(|c| c.is_active()).collect();
        per_cpu.sort_unstable_by_key(|c| c.cpu);

        self.stats.online_cpus = self.prev_softnet.len() as u32;
        self.stats.total = total;
        self.stats.per_cpu = per_cpu;
        self.stats.sysctl = self.sysctl.clone();
        self.stats.napi = if self.detail {
            self.napi.clone()
        } else {
            Vec::new()
        };
        if !self.detail {
            self.stats.napi_threads.clear();
        }
        self.stats.findings = evaluate(&self.stats, &mut self.streaks);
    }

    fn collect_softnet(&mut self, dt: f64) -> HashMap<u32, SoftnetCpu> {
        let mut out = HashMap::new();
        let Ok(content) = self.softnet_reader.read("/proc/net/softnet_stat") else {
            return out;
        };
        let needs_online = content
            .lines()
            .next()
            .is_some_and(|l| l.split_whitespace().count() < 13);
        // CPU hotplug changes the row count before the TTL expires; refresh
        // the row-to-CPU mapping immediately in that case.
        if needs_online && content.lines().count() != self.online.len() {
            self.online = read_cpu_online();
            self.online_at = Some(Instant::now());
        }
        let online: &[u32] = if needs_online { &self.online } else { &[] };
        let (rows, columns) = parse_softnet_stat(content, online);
        self.stats.columns = columns;

        let mut next = HashMap::with_capacity(rows.len());
        for r in rows {
            let mut c = SoftnetCpu {
                cpu: r.cpu,
                backlog_len: r.backlog_len,
                ..Default::default()
            };
            if let Some(p) = self.prev_softnet.get(&r.cpu) {
                let rate = |a: u32, b: u32| delta_u32(a, b) as f64 / dt;
                c.processed = rate(r.processed, p.processed);
                c.dropped = rate(r.dropped, p.dropped);
                c.time_squeeze = rate(r.time_squeeze, p.time_squeeze);
                c.received_rps = rate(r.received_rps, p.received_rps);
                c.flow_limit = rate(r.flow_limit, p.flow_limit);
            }
            next.insert(r.cpu, r);
            out.insert(r.cpu, c);
        }
        self.prev_softnet = next;
        out
    }

    fn collect_net_rx(&mut self, dt: f64, cpus: &mut HashMap<u32, SoftnetCpu>) {
        let Ok(content) = self.softirq_reader.read("/proc/softirqs") else {
            return;
        };
        let rows = parse_net_rx(content);
        let mut next = HashMap::with_capacity(rows.len());
        for (cpu, v) in rows {
            if let (Some(p), Some(c)) = (self.prev_net_rx.get(&cpu), cpus.get_mut(&cpu)) {
                c.net_rx = delta_counter(v, *p) as f64 / dt;
            }
            next.insert(cpu, v);
        }
        self.prev_net_rx = next;
    }

    fn collect_si(&mut self, cpus: &mut HashMap<u32, SoftnetCpu>) {
        let Ok(content) = self.stat_reader.read("/proc/stat") else {
            return;
        };
        let rows = parse_stat_softirq(content);
        let mut next = HashMap::with_capacity(rows.len());
        for (cpu, si, total) in rows {
            if let (Some((psi, ptotal)), Some(c)) = (self.prev_stat.get(&cpu), cpus.get_mut(&cpu)) {
                let dt = total.saturating_sub(*ptotal);
                if dt > 0 {
                    c.si_pct = Some(si.saturating_sub(*psi) as f64 / dt as f64 * 100.0);
                }
            }
            next.insert(cpu, (si, total));
        }
        self.prev_stat = next;
    }

    fn refresh_conf(&mut self, now: Instant, phys_ifaces: &[&str]) {
        if self
            .sysctl_at
            .is_none_or(|t| now.duration_since(t) >= SYSCTL_TTL)
        {
            self.sysctl = read_sysctl();
            self.sysctl_at = Some(now);
        }
        let changed = self.napi_ifaces.len() != phys_ifaces.len()
            || self
                .napi_ifaces
                .iter()
                .zip(phys_ifaces)
                .any(|(a, b)| a != b);
        if changed
            || self
                .napi_at
                .is_none_or(|t| now.duration_since(t) >= NAPI_CONF_TTL)
        {
            self.napi_ifaces = phys_ifaces.iter().map(|s| s.to_string()).collect();
            self.napi = phys_ifaces.iter().map(|d| read_napi_conf(d)).collect();
            self.napi_at = Some(now);
        }
    }

    fn refresh_kthreads(&mut self, now: Instant) {
        let ttl = if self.kthreadd_children {
            THREAD_DISCOVERY_TTL
        } else {
            THREAD_SCAN_FALLBACK_TTL
        };
        if self
            .kthreads_at
            .is_some_and(|t| now.duration_since(t) < ttl)
        {
            return;
        }
        let found = if self.kthreadd_children {
            discover_via_kthreadd()
        } else {
            None
        };
        self.kthreads = match found {
            Some(k) => k,
            None => {
                self.kthreadd_children = false;
                discover_via_scan()
            }
        };
        self.kthreads_at = Some(now);
    }

    /// CPU% of a kthread since the previous collection; None on first sample.
    fn thread_pct(&mut self, pid: u32, dt: f64) -> (Option<f64>, Option<u32>, bool) {
        let path = format!("/proc/{pid}/stat");
        let Some((ticks, cpu)) = self
            .thread_reader
            .read(&path)
            .ok()
            .and_then(parse_thread_stat)
        else {
            self.prev_thread.remove(&pid);
            return (None, None, false);
        };
        let pct = match self.prev_thread.get(&pid) {
            Some(&(prev, seq)) if seq + 1 == self.seq => {
                Some(ticks.saturating_sub(prev) as f64 / self.clk_tck / dt * 100.0)
            }
            _ => None,
        };
        self.prev_thread.insert(pid, (ticks, self.seq));
        (pct, cpu, true)
    }

    /// Only CPUs with receive-path load are sampled, so a 768-core host does
    /// not read 768 stat files per tick. Hysteresis keeps a baseline alive.
    fn collect_ksoftirqd(&mut self, dt: f64, cpus: &mut HashMap<u32, SoftnetCpu>) {
        let targets: Vec<(u32, u32)> = self
            .kthreads
            .ksoftirqd
            .iter()
            .filter(|(cpu, pid)| {
                let hot = cpus.get(cpu).is_some_and(|c| {
                    c.si_pct.unwrap_or(0.0) >= HOT_SI_PCT
                        || c.time_squeeze > 0.0
                        || c.dropped > 0.0
                        || c.net_rx >= HOT_NET_RX
                });
                hot || self
                    .prev_thread
                    .get(pid)
                    .is_some_and(|&(_, s)| s + 1 == self.seq)
            })
            .map(|(c, p)| (*c, *p))
            .collect();
        let mut lost = false;
        for (cpu, pid) in targets {
            let (pct, _, ok) = self.thread_pct(pid, dt);
            lost |= !ok;
            if let Some(c) = cpus.get_mut(&cpu) {
                c.ksoftirqd_pct = pct;
            }
        }
        if lost {
            self.kthreads_at = None;
        }
    }

    fn collect_napi_threads(&mut self, dt: f64) {
        let threads = self.kthreads.napi.clone();
        let mut out = Vec::with_capacity(threads.len());
        let mut lost = false;
        for (pid, name) in threads {
            let (pct, last_cpu, ok) = self.thread_pct(pid, dt);
            lost |= !ok;
            if ok {
                out.push(NapiThread {
                    name,
                    pid,
                    last_cpu,
                    cpu_pct: pct.unwrap_or(0.0),
                });
            }
        }
        out.sort_by(|a, b| b.cpu_pct.total_cmp(&a.cpu_pct).then(a.name.cmp(&b.name)));
        self.stats.napi_threads = out;
        if lost {
            self.kthreads_at = None;
        }
        let live: std::collections::HashSet<u32> = self
            .kthreads
            .ksoftirqd
            .values()
            .copied()
            .chain(self.kthreads.napi.iter().map(|(p, _)| *p))
            .collect();
        self.prev_thread.retain(|p, _| live.contains(p));
    }
}

// ============================================================================
// Diagnosis
// ============================================================================

fn top_cpus(per_cpu: &[SoftnetCpu], key: impl Fn(&SoftnetCpu) -> f64, n: usize) -> String {
    let mut v: Vec<&SoftnetCpu> = per_cpu.iter().filter(|c| key(c) > 0.0).collect();
    v.sort_by(|a, b| key(b).total_cmp(&key(a)));
    let list: Vec<String> = v
        .iter()
        .take(n)
        .map(|c| format!("{}({:.0}/s)", c.cpu, key(c)))
        .collect();
    let more = v.len().saturating_sub(n);
    if more > 0 {
        format!("{} +{more}", list.join(" "))
    } else {
        list.join(" ")
    }
}

fn opt(v: Option<u64>) -> String {
    v.map_or_else(|| "n/a".to_string(), |v| v.to_string())
}

fn bump(streak: &mut u32, hit: bool) -> u32 {
    *streak = if hit { streak.saturating_add(1) } else { 0 };
    *streak
}

fn evaluate(s: &SoftnetStats, st: &mut Streaks) -> Vec<NetFinding> {
    let mut out = Vec::new();
    let t = &s.total;
    let sys = &s.sysctl;

    if t.dropped > 0.0 {
        out.push(NetFinding {
            level: FindingLevel::Crit,
            kind: FindingKind::BacklogDrop,
            message: format!(
                "backlog drop {:.0}/s on CPU {} (netdev_max_backlog={}); RPS/tun/veth traffic queues here",
                t.dropped,
                top_cpus(&s.per_cpu, |c| c.dropped, 4),
                opt(sys.netdev_max_backlog)
            ),
        });
    }

    if bump(&mut st.squeeze, t.time_squeeze > 0.0) >= SQUEEZE_STREAK {
        let overloaded: Vec<String> = s
            .per_cpu
            .iter()
            .filter(|c| {
                c.time_squeeze > 0.0 && c.ksoftirqd_pct.unwrap_or(0.0) >= KSOFTIRQD_OVERLOAD_PCT
            })
            .map(|c| c.cpu.to_string())
            .collect();
        let budget = format!(
            "netdev_budget={} budget_usecs={}",
            opt(sys.netdev_budget),
            opt(sys.netdev_budget_usecs)
        );
        if overloaded.is_empty() {
            out.push(NetFinding {
                level: FindingLevel::Warn,
                kind: FindingKind::TimeSqueeze,
                message: format!(
                    "net_rx_action ran out of budget {:.0}/s on CPU {} ({budget})",
                    t.time_squeeze,
                    top_cpus(&s.per_cpu, |c| c.time_squeeze, 4)
                ),
            });
        } else {
            out.push(NetFinding {
                level: FindingLevel::Crit,
                kind: FindingKind::SoftirqOverload,
                message: format!(
                    "softirq overload: squeeze with ksoftirqd >= {KSOFTIRQD_OVERLOAD_PCT:.0}% on CPU {} ({budget})",
                    overloaded.join(" ")
                ),
            });
        }
    }

    if t.flow_limit > 0.0 {
        out.push(NetFinding {
            level: FindingLevel::Warn,
            kind: FindingKind::FlowLimit,
            message: format!(
                "flow limit hit {:.0}/s on CPU {} (flow_limit_table_len={})",
                t.flow_limit,
                top_cpus(&s.per_cpu, |c| c.flow_limit, 4),
                opt(sys.flow_limit_table_len)
            ),
        });
    }

    let hot = s
        .per_cpu
        .iter()
        .max_by(|a, b| a.processed.total_cmp(&b.processed));
    let share = match hot {
        Some(h) if t.processed >= IMBALANCE_MIN_PPS && s.online_cpus >= IMBALANCE_MIN_CPUS => {
            h.processed / t.processed
        }
        _ => 0.0,
    };
    if bump(&mut st.imbalance, share >= IMBALANCE_SHARE) >= IMBALANCE_STREAK
        && let Some(h) = hot
    {
        let queues: u32 = s.napi.iter().map(|n| n.rx_queues).sum();
        let rps: u32 = s.napi.iter().map(|n| n.rps_queues).sum();
        let hint = if !s.napi.is_empty() && queues <= s.napi.len() as u32 && rps == 0 {
            "; single RX queue without RPS"
        } else {
            "; check IRQ affinity / RSS"
        };
        out.push(NetFinding {
            level: FindingLevel::Warn,
            kind: FindingKind::RxImbalance,
            message: format!(
                "CPU {} handles {:.0}% of {:.0} pkt/s RX processing{hint}",
                h.cpu,
                share * 100.0,
                t.processed
            ),
        });
    }

    let busy_ksoftirqd: Vec<String> = s
        .per_cpu
        .iter()
        .filter(|c| c.ksoftirqd_pct.unwrap_or(0.0) >= THREAD_SATURATED_PCT)
        .map(|c| format!("{}({:.0}%)", c.cpu, c.ksoftirqd_pct.unwrap_or(0.0)))
        .collect();
    if bump(&mut st.ksoftirqd, !busy_ksoftirqd.is_empty()) >= SATURATED_STREAK {
        out.push(NetFinding {
            level: FindingLevel::Warn,
            kind: FindingKind::KsoftirqdSaturated,
            message: format!("ksoftirqd saturated on CPU {}", busy_ksoftirqd.join(" ")),
        });
    }

    let busy_napi: Vec<String> = s
        .napi_threads
        .iter()
        .filter(|t| t.cpu_pct >= THREAD_SATURATED_PCT)
        .map(|t| format!("{}({:.0}%)", t.name, t.cpu_pct))
        .collect();
    if bump(&mut st.napi_thread, !busy_napi.is_empty()) >= SATURATED_STREAK {
        out.push(NetFinding {
            level: FindingLevel::Warn,
            kind: FindingKind::NapiThreadSaturated,
            message: format!("threaded NAPI saturated: {}", busy_napi.join(" ")),
        });
    }

    out
}

#[cfg(test)]
mod tests {
    use super::*;

    const V6_15COL: &str = "\
0000a000 00000002 00000003 00000000 00000000 00000000 00000000 00000000 00000000 00000010 00000001 00000004 00000000 00000003 00000001
00000100 00000000 00000000 00000000 00000000 00000000 00000000 00000000 00000000 00000000 00000000 00000000 00000002 00000000 00000000
";
    const V4_11COL: &str = "\
0000a000 00000002 00000003 00000000 00000000 00000000 00000000 00000000 00000000 00000010 00000001
00000100 00000000 00000000 00000000 00000000 00000000 00000000 00000000 00000000 00000000 00000000
";

    #[test]
    fn proc_reader_handles_large_procfs_files() {
        let mut r = ProcReader::new(16);
        let content = r.read("/proc/net/softnet_stat").expect("read softnet_stat");
        assert!(content.lines().count() > 1);
        assert!(r.buf.len() >= 16);
    }

    #[test]
    fn softnet_new_kernel_uses_cpu_column() {
        let (rows, cols) = parse_softnet_stat(V6_15COL, &[]);
        assert_eq!(cols, 15);
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].cpu, 0);
        assert_eq!(rows[0].processed, 0xa000);
        assert_eq!(rows[0].dropped, 2);
        assert_eq!(rows[0].time_squeeze, 3);
        assert_eq!(rows[0].received_rps, 0x10);
        assert_eq!(rows[0].flow_limit, 1);
        assert_eq!(rows[0].backlog_len, Some(4));
        // Row index 1 belongs to CPU 2 (CPU 1 offline).
        assert_eq!(rows[1].cpu, 2);
    }

    #[test]
    fn softnet_5_10_has_backlog_and_cpu_id() {
        let line = "00000010 00000001 00000002 00000000 00000000 00000000 00000000 00000000 00000000 00000003 00000004 00000005 00000007\n";
        let (rows, cols) = parse_softnet_stat(line, &[]);
        assert_eq!(cols, 13);
        assert_eq!(rows[0].cpu, 7);
        assert_eq!(rows[0].backlog_len, Some(5));
        assert_eq!(rows[0].flow_limit, 4);
        assert_eq!(rows[0].received_rps, 3);
    }

    #[test]
    fn softnet_12_columns_has_backlog_but_no_cpu_id() {
        let line = "00000010 00000001 00000002 00000000 00000000 00000000 00000000 00000000 00000000 00000003 00000004 00000005\n";
        let (rows, cols) = parse_softnet_stat(line, &[1, 4]);
        assert_eq!(cols, 12);
        assert_eq!(rows[0].cpu, 1);
        assert_eq!(rows[0].backlog_len, Some(5));
    }

    #[test]
    fn softnet_old_kernel_maps_rows_to_online_cpus() {
        let (rows, cols) = parse_softnet_stat(V4_11COL, &[0, 5]);
        assert_eq!(cols, 11);
        assert_eq!(rows[1].cpu, 5);
        assert_eq!(rows[0].backlog_len, None);
        let (rows, _) = parse_softnet_stat(V4_11COL, &[]);
        assert_eq!(rows[1].cpu, 1);
    }

    #[test]
    fn softnet_ancient_kernel_without_rps_columns() {
        let content =
            "00000010 00000000 00000001 00000000 00000000 00000000 00000000 00000000 00000000\n";
        let (rows, cols) = parse_softnet_stat(content, &[3]);
        assert_eq!(cols, 9);
        assert_eq!(rows[0].cpu, 3);
        assert_eq!(rows[0].received_rps, 0);
        assert_eq!(rows[0].flow_limit, 0);
    }

    #[test]
    fn u32_counters_wrap() {
        assert_eq!(delta_u32(5, u32::MAX - 4), 10);
        assert_eq!(delta_counter(5, u32::MAX as u64 - 4), 10);
        assert_eq!(delta_counter(10, 4), 6);
        assert_eq!(delta_counter(1, u64::MAX), 0);
    }

    #[test]
    fn net_rx_follows_header_cpu_ids() {
        let content = "                    CPU0       CPU1       CPU3\n\
                       \x20         HI:          0          0          0\n\
                       \x20     NET_RX:         10         20         30\n";
        assert_eq!(parse_net_rx(content), vec![(0, 10), (1, 20), (3, 30)]);
        assert!(parse_net_rx("").is_empty());
    }

    #[test]
    fn stat_softirq_per_cpu() {
        let content = "cpu  1 2 3 4 5 6 7 8 0 0\n\
                       cpu0 10 0 10 70 0 0 10 0 0 0\n\
                       cpu2 1 1 1 1 1 1 1 1 0 0\n\
                       intr 123\n";
        let rows = parse_stat_softirq(content);
        assert_eq!(rows, vec![(0, 10, 100), (2, 1, 8)]);
    }

    #[test]
    fn thread_stat_with_spaces_in_comm() {
        let mut fields = vec!["S"; 40];
        fields[11] = "7";
        fields[12] = "30";
        fields[36] = "4";
        let line = format!("123 (napi/eth 0-81) {}", fields.join(" "));
        assert_eq!(parse_thread_stat(&line), Some((37, Some(4))));
        assert_eq!(parse_thread_stat("garbage"), None);
    }

    #[test]
    fn rps_mask_detection() {
        assert!(!mask_is_set("00000000,00000000\n"));
        assert!(mask_is_set("00000000,00000010\n"));
    }

    #[test]
    fn kthread_classification() {
        let mut k = KThreads::default();
        classify_kthread(10, "ksoftirqd/7\n", &mut k);
        classify_kthread(11, "napi/eth0-8193", &mut k);
        classify_kthread(12, "kworker/0:1", &mut k);
        assert_eq!(k.ksoftirqd.get(&7), Some(&10));
        assert_eq!(k.napi, vec![(11, "napi/eth0-8193".to_string())]);
    }

    fn cpu(id: u32, processed: f64) -> SoftnetCpu {
        SoftnetCpu {
            cpu: id,
            processed,
            ..Default::default()
        }
    }

    fn stats(per_cpu: Vec<SoftnetCpu>) -> SoftnetStats {
        let mut total = SoftnetCpu::default();
        for c in &per_cpu {
            total.processed += c.processed;
            total.dropped += c.dropped;
            total.time_squeeze += c.time_squeeze;
            total.flow_limit += c.flow_limit;
        }
        SoftnetStats {
            available: true,
            columns: 13,
            online_cpus: 8,
            total,
            per_cpu,
            ..Default::default()
        }
    }

    #[test]
    fn drop_is_reported_immediately() {
        let mut c = cpu(3, 10.0);
        c.dropped = 5.0;
        let mut s = stats(vec![c]);
        s.sysctl.netdev_max_backlog = Some(1000);
        let f = evaluate(&s, &mut Streaks::default());
        assert_eq!(f.len(), 1);
        assert_eq!(f[0].kind, FindingKind::BacklogDrop);
        assert_eq!(f[0].level, FindingLevel::Crit);
        assert!(f[0].message.contains("3(5/s)"), "{}", f[0].message);
        assert!(f[0].message.contains("netdev_max_backlog=1000"));
    }

    #[test]
    fn squeeze_needs_a_streak_and_escalates_with_ksoftirqd() {
        let mut c = cpu(1, 10.0);
        c.time_squeeze = 2.0;
        let s = stats(vec![c.clone()]);
        let mut st = Streaks::default();
        assert!(evaluate(&s, &mut st).is_empty());
        assert!(evaluate(&s, &mut st).is_empty());
        let f = evaluate(&s, &mut st);
        assert_eq!(f[0].kind, FindingKind::TimeSqueeze);

        c.ksoftirqd_pct = Some(80.0);
        let f = evaluate(&stats(vec![c]), &mut st);
        assert_eq!(f[0].kind, FindingKind::SoftirqOverload);

        assert!(evaluate(&stats(vec![cpu(1, 10.0)]), &mut st).is_empty());
        assert_eq!(st.squeeze, 0);
    }

    #[test]
    fn imbalance_requires_volume_and_share() {
        let mut st = Streaks::default();
        let skewed = stats(vec![cpu(0, 90_000.0), cpu(1, 10_000.0)]);
        for _ in 0..2 {
            assert!(evaluate(&skewed, &mut st).is_empty());
        }
        let f = evaluate(&skewed, &mut st);
        assert_eq!(f[0].kind, FindingKind::RxImbalance);
        assert!(
            f[0].message.contains("CPU 0 handles 90%"),
            "{}",
            f[0].message
        );

        let mut st = Streaks::default();
        let low = stats(vec![cpu(0, 900.0), cpu(1, 100.0)]);
        for _ in 0..5 {
            assert!(evaluate(&low, &mut st).is_empty());
        }
    }

    #[test]
    fn inactive_cpus_are_not_active() {
        assert!(!SoftnetCpu::default().is_active());
        assert!(cpu(0, 1.0).is_active());
        let mut c = SoftnetCpu::default();
        c.backlog_len = Some(1);
        assert!(c.is_active());
    }
}
