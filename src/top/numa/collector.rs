// NUMA monitoring - data collector
//
// Collects NUMA topology, per-node memory, access statistics,
// memory bandwidth estimation, and per-process NUMA memory distribution.
//
// Memory bandwidth uses a two-layer fallback:
//   Layer 1: numastat delta (hit/miss/local/other change rate)
//   Layer 2: /proc/vmstat (numa_hit/miss/local/other)

use std::collections::HashMap;
use std::fs;
use std::path::Path;

use crate::collector::procfs::parse_meminfo;
use crate::collector::sysfs::{
    detect_numa_cpu_mapping, detect_numa_nodes, parse_cpu_list, read_hugepages_for_node,
};
use crate::collector::zero_copy::{HeapBufferReader, ProcDirScanner, ZeroCopyReader};

/// Maximum number of top-N processes to track for NUMA memory distribution
const DEFAULT_TOP_N: usize = 20;

/// Ticks between per-process `numa_maps` scans.
///
/// Each scan makes the kernel walk the page table of the top-N processes, which
/// costs tens of milliseconds on large-RSS processes — by far the most
/// expensive thing this collector does. Sampling every tick therefore produces
/// a periodic stall that dwarfs everything else; every 10 ticks keeps the
/// per-process view useful while cutting the average cost by ~10x.
pub const DEFAULT_PROC_INTERVAL: u32 = 10;

/// NUMA topology information (collected once at startup)
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct NumaTopology {
    pub num_nodes: usize,
    /// Per-node CPU list (node_id, cpu_ids)
    pub node_cpus: Vec<(usize, Vec<usize>)>,
    /// Distance matrix: distance[i][j] = distance from node i to node j
    pub distance_matrix: Vec<Vec<u32>>,
}

/// Per-node memory information
#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
pub struct NodeMemInfo {
    pub node_id: usize,
    pub mem_total_kb: u64,
    pub mem_free_kb: u64,
    pub mem_used_kb: u64,
    pub active_kb: u64,
    pub inactive_kb: u64,
    pub anon_pages_kb: u64,
    pub file_pages_kb: u64,
    pub slab_kb: u64,
    pub slab_reclaimable_kb: u64,
    pub slab_unreclaim_kb: u64,
    pub mapped_kb: u64,
    pub dirty_kb: u64,
    pub writeback_kb: u64,
    pub kernel_stack_kb: u64,
    pub page_tables_kb: u64,
    pub shmem_kb: u64,
}

impl NodeMemInfo {
    pub fn usage_pct(&self) -> f64 {
        if self.mem_total_kb > 0 {
            self.mem_used_kb as f64 / self.mem_total_kb as f64 * 100.0
        } else {
            0.0
        }
    }
}

/// Per-node NUMA access statistics (from numastat)
#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
pub struct NodeNumaStat {
    pub node_id: usize,
    pub numa_hit: u64,
    pub numa_miss: u64,
    pub numa_foreign: u64,
    pub interleave_hit: u64,
    pub local_node: u64,
    pub other_node: u64,
}

/// Per-node NUMA access rate (delta per interval)
#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
pub struct NodeNumaRate {
    pub node_id: usize,
    pub hit_per_sec: f64,
    pub miss_per_sec: f64,
    pub foreign_per_sec: f64,
    pub local_per_sec: f64,
    pub other_per_sec: f64,
    /// Local access ratio: local / (local + other)
    pub local_pct: f64,
}

/// Per-node hugepages information
#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
pub struct NodeHugepages {
    pub node_id: usize,
    pub size_kb: u64,
    pub total: u64,
    pub free: u64,
    pub surplus: u64,
}

impl NodeHugepages {
    pub fn used(&self) -> u64 {
        self.total.saturating_sub(self.free)
    }
    pub fn usage_pct(&self) -> f64 {
        if self.total > 0 {
            self.used() as f64 / self.total as f64 * 100.0
        } else {
            0.0
        }
    }
}

/// Bandwidth source indicator
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum BandwidthSource {
    Unavailable,
    Numastat,
    Vmstat,
}

impl BandwidthSource {
    pub fn label(&self) -> &str {
        match self {
            BandwidthSource::Unavailable => "n/a",
            BandwidthSource::Numastat => "numastat",
            BandwidthSource::Vmstat => "vmstat",
        }
    }
}

/// Per-process NUMA memory distribution
#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
pub struct ProcessNumaInfo {
    pub pid: u32,
    pub comm: String,
    pub rss_kb: u64,
    pub policy: String,
    /// Per-node page count from numa_maps
    pub node_pages: Vec<(usize, u64)>,
    pub total_pages: u64,
    pub huge_pages: u64,
    pub anon_pages: u64,
    pub file_pages: u64,
    /// Local ratio: pages on CPU-local node / total pages (0-100)
    pub local_ratio: f64,
    pub cpus_allowed: String,
}

/// Overall NUMA summary
#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
pub struct NumaSummary {
    pub local_pct: f64,
    pub total_hit_per_sec: f64,
    pub total_miss_per_sec: f64,
}

/// NUMA data collector
pub struct NumaCollector {
    reader: HeapBufferReader,
    numastat_reader: ZeroCopyReader,
    proc_scanner: ProcDirScanner,
    pub topology: NumaTopology,
    pub node_mem: Vec<NodeMemInfo>,
    pub node_rates: Vec<NodeNumaRate>,
    pub node_hugepages: Vec<Vec<NodeHugepages>>,
    pub proc_numa: Vec<ProcessNumaInfo>,
    pub summary: NumaSummary,
    pub bw_source: BandwidthSource,
    pub top_n: usize,
    prev_numastat: Vec<NodeNumaStat>,
    curr_numastat: Vec<NodeNumaStat>,
    collect_count: u64,
    proc_tick: u32,
    proc_interval: u32,
    pid_rss_cache: Vec<(u32, u64, String)>,
    /// Skip per-process numa_maps collection. Reading /proc/{pid}/numa_maps triggers
    /// the kernel's show_numa_map() → gather_pte_stats(), which walks the entire page table
    /// of each process. This is extremely expensive for large-RSS processes.
    /// Set to true when only node-level NUMA summary is needed (e.g. homepage).
    pub skip_proc_numa_maps: bool,
    /// Whether any view currently displays `proc_numa`. The Overview and
    /// Hugepages views never render it, so scanning for it there is pure waste.
    want_proc_numa: bool,
    /// Set when `want_proc_numa` flips on, so switching to the Processes view
    /// refreshes immediately instead of showing up to `proc_interval` ticks of
    /// stale data.
    proc_force: bool,
}

impl NumaCollector {
    pub fn new(skip_proc_numa_maps: bool) -> Self {
        let node_ids = detect_numa_nodes().unwrap_or_else(|_| vec![0]);
        let topology = Self::collect_topology(&node_ids);
        let num_nodes = node_ids.len();
        let empty_stat: Vec<NodeNumaStat> = node_ids
            .iter()
            .map(|&id| NodeNumaStat {
                node_id: id,
                ..Default::default()
            })
            .collect();

        Self {
            reader: HeapBufferReader::new(16384),
            numastat_reader: ZeroCopyReader::new(),
            proc_scanner: ProcDirScanner::new(),
            topology,
            node_mem: Vec::with_capacity(num_nodes),
            node_rates: Vec::with_capacity(num_nodes),
            node_hugepages: Vec::with_capacity(num_nodes),
            proc_numa: Vec::new(),
            summary: NumaSummary::default(),
            bw_source: BandwidthSource::Unavailable,
            top_n: DEFAULT_TOP_N,
            prev_numastat: empty_stat.clone(),
            curr_numastat: empty_stat,
            collect_count: 0,
            proc_tick: 0,
            proc_interval: DEFAULT_PROC_INTERVAL,
            pid_rss_cache: Vec::new(),
            skip_proc_numa_maps,
            want_proc_numa: true,
            proc_force: false,
        }
    }

    /// How many ticks to skip between per-process `numa_maps` scans.
    pub fn set_proc_interval(&mut self, interval: u32) {
        self.proc_interval = interval.clamp(1, 3600);
    }

    /// Enable or disable the expensive per-process scan.
    ///
    /// Turning it on forces a refresh on the next tick, so switching to the
    /// Processes view never shows stale data for a whole interval.
    pub fn set_want_proc_numa(&mut self, want: bool) {
        if want && !self.want_proc_numa {
            self.proc_force = true;
        }
        self.want_proc_numa = want;
    }

    fn collect_topology(node_ids: &[usize]) -> NumaTopology {
        // Use shared NUMA CPU mapping detection
        let mapping = detect_numa_cpu_mapping()
            .unwrap_or_else(|_| node_ids.iter().map(|&nid| (nid, Vec::new())).collect());
        let node_cpus: Vec<(usize, Vec<usize>)> = mapping
            .into_iter()
            .map(|(nid, cpus)| (nid, cpus.into_iter().map(|c| c as usize).collect()))
            .collect();

        // Read distance matrix (unique to NUMA view)
        let mut distance_matrix = Vec::new();
        for &(nid, _) in &node_cpus {
            let dist_path = format!("/sys/devices/system/node/node{}/distance", nid);
            let distances = fs::read_to_string(&dist_path)
                .ok()
                .map(|s| {
                    s.split_whitespace()
                        .filter_map(|v| v.parse::<u32>().ok())
                        .collect::<Vec<u32>>()
                })
                .unwrap_or_default();
            distance_matrix.push(distances);
        }
        NumaTopology {
            num_nodes: node_cpus.len(),
            node_cpus,
            distance_matrix,
        }
    }

    pub fn collect(&mut self) -> anyhow::Result<()> {
        self.collect_node_memory()?;
        self.collect_numastat();
        self.collect_hugepages();
        self.collect_count += 1;
        if self.collect_count >= 2 {
            self.compute_rates();
        }
        // Skipped entirely while no view displays it, and rate-limited even
        // then: this is the whole cost of the module.
        if !self.skip_proc_numa_maps && self.want_proc_numa {
            self.proc_tick += 1;
            if self.proc_force || self.proc_tick >= self.proc_interval || self.collect_count <= 1 {
                self.proc_tick = 0;
                self.proc_force = false;
                self.collect_top_processes();
                self.collect_proc_numa_maps();
            }
        }
        Ok(())
    }

    fn collect_node_memory(&mut self) -> std::io::Result<()> {
        self.node_mem.clear();
        for &(nid, _) in &self.topology.node_cpus {
            let meminfo_path = format!("/sys/devices/system/node/node{}/meminfo", nid);
            if !Path::new(&meminfo_path).exists() {
                continue;
            }
            let meminfo = parse_meminfo(&mut self.reader, &meminfo_path)?;
            let get = |key: &str| -> u64 {
                meminfo
                    .get(&format!("Node {} {}", nid, key))
                    .or_else(|| meminfo.get(key))
                    .copied()
                    .unwrap_or(0)
            };
            let total = get("MemTotal");
            let free = get("MemFree");
            self.node_mem.push(NodeMemInfo {
                node_id: nid,
                mem_total_kb: total,
                mem_free_kb: free,
                mem_used_kb: total.saturating_sub(free),
                active_kb: get("Active"),
                inactive_kb: get("Inactive"),
                anon_pages_kb: get("AnonPages"),
                file_pages_kb: get("FilePages"),
                slab_kb: get("Slab"),
                slab_reclaimable_kb: get("SReclaimable"),
                slab_unreclaim_kb: get("SUnreclaim"),
                mapped_kb: get("Mapped"),
                dirty_kb: get("Dirty"),
                writeback_kb: get("Writeback"),
                kernel_stack_kb: get("KernelStack"),
                page_tables_kb: get("PageTables"),
                shmem_kb: get("Shmem"),
            });
        }
        Ok(())
    }

    fn collect_numastat(&mut self) {
        std::mem::swap(&mut self.prev_numastat, &mut self.curr_numastat);
        for stat in &mut self.curr_numastat {
            let path = format!("/sys/devices/system/node/node{}/numastat", stat.node_id);
            if let Ok(content) = self.numastat_reader.read_file(&path) {
                for line in content.lines() {
                    let parts: Vec<&str> = line.split_whitespace().collect();
                    if parts.len() >= 2 {
                        let val = parts[1].parse::<u64>().unwrap_or(0);
                        match parts[0] {
                            "numa_hit" => stat.numa_hit = val,
                            "numa_miss" => stat.numa_miss = val,
                            "numa_foreign" => stat.numa_foreign = val,
                            "interleave_hit" => stat.interleave_hit = val,
                            "local_node" => stat.local_node = val,
                            "other_node" => stat.other_node = val,
                            _ => {}
                        }
                    }
                }
            }
        }
    }

    fn collect_hugepages(&mut self) {
        self.node_hugepages.clear();
        for &(nid, _) in &self.topology.node_cpus {
            let hp_infos = read_hugepages_for_node(nid);
            let node_hps: Vec<NodeHugepages> = hp_infos
                .into_iter()
                .map(|hp| NodeHugepages {
                    node_id: nid,
                    size_kb: hp.size_kb,
                    total: hp.total,
                    free: hp.free,
                    surplus: hp.surplus,
                })
                .collect();
            self.node_hugepages.push(node_hps);
        }
    }

    fn compute_rates(&mut self) {
        self.node_rates.clear();
        let mut total_hit: f64 = 0.0;
        let mut total_miss: f64 = 0.0;
        let mut total_local: f64 = 0.0;
        let mut total_other: f64 = 0.0;
        let mut has_data = false;

        for (curr, prev) in self.curr_numastat.iter().zip(self.prev_numastat.iter()) {
            let d_hit = curr.numa_hit.wrapping_sub(prev.numa_hit) as f64;
            let d_miss = curr.numa_miss.wrapping_sub(prev.numa_miss) as f64;
            let d_foreign = curr.numa_foreign.wrapping_sub(prev.numa_foreign) as f64;
            let d_local = curr.local_node.wrapping_sub(prev.local_node) as f64;
            let d_other = curr.other_node.wrapping_sub(prev.other_node) as f64;
            if d_hit > 0.0 || d_local > 0.0 {
                has_data = true;
            }
            let total_acc = d_local + d_other;
            let local_pct = if total_acc > 0.0 {
                d_local / total_acc * 100.0
            } else {
                100.0
            };
            self.node_rates.push(NodeNumaRate {
                node_id: curr.node_id,
                hit_per_sec: d_hit,
                miss_per_sec: d_miss,
                foreign_per_sec: d_foreign,
                local_per_sec: d_local,
                other_per_sec: d_other,
                local_pct,
            });
            total_hit += d_hit;
            total_miss += d_miss;
            total_local += d_local;
            total_other += d_other;
        }

        self.bw_source = if has_data {
            BandwidthSource::Numastat
        } else {
            BandwidthSource::Vmstat
        };
        let total_acc = total_local + total_other;
        self.summary = NumaSummary {
            local_pct: if total_acc > 0.0 {
                total_local / total_acc * 100.0
            } else {
                100.0
            },
            total_hit_per_sec: total_hit,
            total_miss_per_sec: total_miss,
        };
    }

    fn collect_top_processes(&mut self) {
        self.pid_rss_cache.clear();
        // Use ProcDirScanner for efficient PID enumeration
        let pids = self.proc_scanner.scan_pids();
        let mut buf = [0u8; 512];
        for pid in pids {
            let rel_path = format!("{}/stat\0", pid);
            if let Ok(content_str) = self
                .proc_scanner
                .pread_relative_str(rel_path.as_bytes(), &mut buf)
                && let Some((rss_kb, comm)) = parse_proc_stat_quick(content_str)
                && rss_kb > 0
            {
                self.pid_rss_cache.push((pid, rss_kb, comm));
            }
        }
        self.pid_rss_cache.sort_unstable_by(|a, b| b.1.cmp(&a.1));
        self.pid_rss_cache.truncate(self.top_n);
    }

    fn collect_proc_numa_maps(&mut self) {
        self.proc_numa.clear();
        for &(pid, rss_kb, ref comm) in &self.pid_rss_cache {
            let cpus_allowed = read_cpus_allowed_fast(pid, &self.proc_scanner);
            let mut node_pages: HashMap<usize, u64> = HashMap::new();
            let mut total_pages: u64 = 0;
            let mut huge_pages: u64 = 0;
            let mut anon_pages: u64 = 0;
            let mut file_pages: u64 = 0;
            let mut policy = String::from("default");

            // Read numa_maps (can be large, use fs::read_to_string for now)
            let numa_path_str = format!("/proc/{}/numa_maps", pid);
            if let Ok(content) = fs::read_to_string(&numa_path_str) {
                for line in content.lines() {
                    let parts: Vec<&str> = line.split_whitespace().collect();
                    if parts.len() < 2 {
                        continue;
                    }
                    if policy == "default" && parts.len() >= 2 {
                        let p = parts[1];
                        if p == "interleave" || p == "bind" || p == "preferred" {
                            policy = p.to_string();
                        }
                    }
                    for part in &parts[2..] {
                        if part.starts_with('N') && part.contains('=') {
                            if let Some(eq_pos) = part.find('=')
                                && let (Ok(nid), Ok(pages)) = (
                                    part[1..eq_pos].parse::<usize>(),
                                    part[eq_pos + 1..].parse::<u64>(),
                                )
                            {
                                *node_pages.entry(nid).or_insert(0) += pages;
                                total_pages += pages;
                            }
                        } else if let Some(v) = part.strip_prefix("huge=") {
                            huge_pages += v.parse::<u64>().unwrap_or(0);
                        } else if let Some(v) = part.strip_prefix("anon=") {
                            anon_pages += v.parse::<u64>().unwrap_or(0);
                        } else if part.starts_with("mapped=")
                            && let Some(eq) = part.find('=')
                        {
                            file_pages += part[eq + 1..].parse::<u64>().unwrap_or(0);
                        }
                    }
                }
            }

            let local_ratio = calculate_local_ratio(&node_pages, &cpus_allowed, &self.topology);
            let mut node_pages_vec: Vec<(usize, u64)> = node_pages.into_iter().collect();
            node_pages_vec.sort_by_key(|&(nid, _)| nid);

            self.proc_numa.push(ProcessNumaInfo {
                pid,
                comm: comm.clone(),
                rss_kb,
                policy,
                node_pages: node_pages_vec,
                total_pages,
                huge_pages,
                anon_pages,
                file_pages,
                local_ratio,
                cpus_allowed,
            });
        }
    }
}

// ============================================================================
// Helper functions
// ============================================================================

fn parse_proc_stat_quick(content: &str) -> Option<(u64, String)> {
    let comm_start = content.find('(')?;
    let comm_end = content.rfind(')')?;
    let comm = content[comm_start + 1..comm_end].to_string();
    let rest = &content[comm_end + 2..];
    let fields: Vec<&str> = rest.split_whitespace().collect();
    // RSS is field index 21 after ")" (state=0, ppid=1, ... rss=21)
    if fields.len() > 21 {
        let rss_pages = fields[21].parse::<u64>().unwrap_or(0);
        return Some((rss_pages * 4, comm)); // 4KB pages
    }
    None
}

fn read_cpus_allowed_fast(pid: u32, scanner: &ProcDirScanner) -> String {
    let mut buf = [0u8; 2048];
    let rel_path = format!("{}/status\0", pid);
    if let Ok(content) = scanner.pread_relative_str(rel_path.as_bytes(), &mut buf) {
        for line in content.lines() {
            if line.starts_with("Cpus_allowed_list:") {
                return line
                    .split(':')
                    .nth(1)
                    .map(|s| s.trim().to_string())
                    .unwrap_or_default();
            }
        }
    }
    String::new()
}

fn calculate_local_ratio(
    node_pages: &HashMap<usize, u64>,
    cpus_allowed: &str,
    topology: &NumaTopology,
) -> f64 {
    if node_pages.is_empty() {
        return 0.0;
    }
    let allowed_cpus: Vec<usize> = parse_cpu_list(cpus_allowed)
        .unwrap_or_default()
        .into_iter()
        .map(|c| c as usize)
        .collect();
    let mut local_nodes: std::collections::HashSet<usize> = std::collections::HashSet::new();
    for &(nid, ref cpus) in &topology.node_cpus {
        for &cpu in &allowed_cpus {
            if cpus.contains(&cpu) {
                local_nodes.insert(nid);
                break;
            }
        }
    }
    if local_nodes.is_empty() {
        return 100.0;
    }
    let total: u64 = node_pages.values().sum();
    if total == 0 {
        return 0.0;
    }
    let local: u64 = node_pages
        .iter()
        .filter(|(nid, _)| local_nodes.contains(nid))
        .map(|(_, p)| p)
        .sum();
    local as f64 / total as f64 * 100.0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn proc_stat_quick_extracts_rss_and_comm() {
        // pid (comm) then 22 fields; index 21 after ')' is rss in pages.
        // state=R(0) ... rss=100(21). Pages are reported as 4KB each → 400 KB.
        let mut after = String::from("R");
        for _ in 0..20 {
            after.push_str(" 0");
        }
        after.push_str(" 100"); // field index 21 = rss pages
        let stat = format!("4242 (my proc) {}", after);
        let (rss_kb, comm) = parse_proc_stat_quick(&stat).expect("parsed");
        assert_eq!(comm, "my proc");
        assert_eq!(rss_kb, 400);
    }

    #[test]
    fn proc_stat_quick_none_when_too_few_fields() {
        assert!(parse_proc_stat_quick("1 (x) R 0 0").is_none());
    }

    fn topo() -> NumaTopology {
        NumaTopology {
            num_nodes: 2,
            node_cpus: vec![(0, vec![0, 1]), (1, vec![2, 3])],
            distance_matrix: vec![],
        }
    }

    #[test]
    fn local_ratio_partial() {
        let mut pages = HashMap::new();
        pages.insert(0usize, 30u64);
        pages.insert(1usize, 70u64);
        // Allowed on node 0 CPUs only → 30/100 = 30% local.
        let r = calculate_local_ratio(&pages, "0,1", &topo());
        assert!((r - 30.0).abs() < 1e-9, "got {}", r);
    }

    #[test]
    fn local_ratio_all_nodes_local() {
        let mut pages = HashMap::new();
        pages.insert(0usize, 30u64);
        pages.insert(1usize, 70u64);
        let r = calculate_local_ratio(&pages, "0-3", &topo());
        assert!((r - 100.0).abs() < 1e-9, "got {}", r);
    }

    #[test]
    fn local_ratio_empty_pages_is_zero() {
        assert_eq!(calculate_local_ratio(&HashMap::new(), "0", &topo()), 0.0);
    }

    /// The per-process scan is the module's whole cost, so it must not run at
    /// all while no view displays it.
    #[test]
    fn proc_scan_is_skipped_while_no_view_needs_it() {
        let mut c = NumaCollector::new(false);
        c.set_want_proc_numa(false);
        for _ in 0..5 {
            c.collect().unwrap();
        }
        assert!(
            c.proc_numa.is_empty(),
            "scanned {} processes with no view open",
            c.proc_numa.len()
        );
    }

    #[test]
    fn proc_interval_is_clamped() {
        let mut c = NumaCollector::new(false);
        c.set_proc_interval(0);
        assert!(c.proc_interval >= 1);
        c.set_proc_interval(u32::MAX);
        assert!(c.proc_interval <= 3600);
    }
}
