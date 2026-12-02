// Memory monitoring - data collector
//
// Optimized memory data collection with enhanced NUMA, hugepage,
// vmstat page-fault statistics, and DirectMap information.

use std::io;
use std::path::Path;

use crate::collector::procfs::parse_meminfo;
use crate::collector::sysfs::{detect_numa_nodes, read_hugepages_for_node};
use crate::collector::zero_copy::HeapBufferReader;

/// Hugepage info per size
#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
pub struct HugepagesInfo {
    pub size_kb: u64,
    pub total: u64,
    pub free: u64,
    pub surplus: u64,
}

impl HugepagesInfo {
    pub fn used(&self) -> u64 {
        self.total.saturating_sub(self.free)
    }

    pub fn size_human(&self) -> String {
        if self.size_kb >= 1048576 {
            format!("{}GB", self.size_kb / 1048576)
        } else if self.size_kb >= 1024 {
            format!("{}MB", self.size_kb / 1024)
        } else {
            format!("{}KB", self.size_kb)
        }
    }
}

/// Global hugepage statistics from /proc/meminfo
#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
pub struct GlobalHugepages {
    pub hugepages_total: u64,
    pub hugepages_free: u64,
    pub hugepages_rsvd: u64,
    pub hugepages_surp: u64,
    pub hugepagesize_kb: u64,
    pub hugetlb_kb: u64,
    pub anon_hugepages_kb: u64,
    pub shmem_hugepages_kb: u64,
    pub file_hugepages_kb: u64,
}

/// VM statistics from /proc/vmstat (cumulative counters + delta)
#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
pub struct VmstatInfo {
    // Page fault counters (delta per interval)
    pub pgfault_delta: u64,
    pub pgmajfault_delta: u64,
    // Swap activity (delta)
    pub pswpin_delta: u64,
    pub pswpout_delta: u64,
    // Page allocation (delta)
    pub pgalloc_delta: u64,
    pub pgfree_delta: u64,
    // Page reclaim (delta)
    pub pgsteal_kswapd_delta: u64,
    pub pgsteal_direct_delta: u64,
    pub pgscan_kswapd_delta: u64,
    pub pgscan_direct_delta: u64,
    // Miscellaneous
    pub pgrotated_delta: u64,
    pub pglazyfreed_delta: u64,
    pub oom_kill_total: u64,
    // THP (Transparent Huge Pages) stats (delta)
    pub thp_fault_alloc_delta: u64,
    pub thp_fault_fallback_delta: u64,
    pub thp_collapse_alloc_delta: u64,
    pub thp_collapse_alloc_failed_delta: u64,
    pub thp_split_page_delta: u64,
    // Compaction (delta)
    pub compact_stall_delta: u64,
    pub compact_success_delta: u64,
    pub compact_fail_delta: u64,
}

/// Raw vmstat counters (cumulative values for delta computation)
#[derive(Debug, Clone, Default)]
struct VmstatRaw {
    pgfault: u64,
    pgmajfault: u64,
    pswpin: u64,
    pswpout: u64,
    pgalloc_normal: u64,
    pgalloc_dma32: u64,
    pgfree: u64,
    pgsteal_kswapd: u64,
    pgsteal_direct: u64,
    pgscan_kswapd: u64,
    pgscan_direct: u64,
    pgrotated: u64,
    pglazyfreed: u64,
    oom_kill: u64,
    thp_fault_alloc: u64,
    thp_fault_fallback: u64,
    thp_collapse_alloc: u64,
    thp_collapse_alloc_failed: u64,
    thp_split_page: u64,
    compact_stall: u64,
    compact_success: u64,
    compact_fail: u64,
}

/// NUMA node memory information
#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
pub struct NumaNodeMemory {
    pub node_id: usize,
    pub total: u64,
    pub used: u64,
    pub free: u64,
    pub shared: u64,
    pub buffers: u64,
    pub cached: u64,
    pub buff_cache: u64,
    pub available: u64,
    pub active: u64,
    pub inactive: u64,
    pub active_anon: u64,
    pub inactive_anon: u64,
    pub active_file: u64,
    pub inactive_file: u64,
    pub slab: u64,
    pub s_reclaimable: u64,
    pub s_unreclaim: u64,
    pub kernel_stack: u64,
    pub page_tables: u64,
    pub dirty: u64,
    pub writeback: u64,
    pub file_pages: u64,
    pub mapped: u64,
    pub anon_pages: u64,
    pub shmem: u64,
    pub hugepages: Vec<HugepagesInfo>,
    // New fields
    pub cma_total: u64,
    pub cma_free: u64,
    pub directmap_4k: u64,
    pub directmap_2m: u64,
    pub directmap_1g: u64,
    pub swap_total: u64,
    pub swap_free: u64,
    pub vmalloc_used: u64,
}

impl NumaNodeMemory {
    pub fn has_hugepages(&self) -> bool {
        self.hugepages.iter().any(|hp| hp.total > 0)
    }
}

/// Memory collector
pub struct MemCollector {
    reader: HeapBufferReader,
    numa_nodes: Vec<usize>,
    // Cached results
    pub numa_info: Vec<NumaNodeMemory>,
    pub global_hugepages: GlobalHugepages,
    pub vmstat: VmstatInfo,
    pub total_mem_kb: u64,
    // Internal state for delta computation
    prev_vmstat: Option<VmstatRaw>,
}

impl MemCollector {
    pub fn new() -> io::Result<Self> {
        let numa_nodes = detect_numa_nodes()?;
        // Read total memory from /proc/meminfo
        let mut reader = HeapBufferReader::new(16384);
        let proc_meminfo = parse_meminfo(&mut reader, "/proc/meminfo")?;
        let total_mem_kb = proc_meminfo.get("MemTotal").copied().unwrap_or(0);

        Ok(Self {
            reader,
            numa_nodes,
            numa_info: Vec::new(),
            global_hugepages: GlobalHugepages::default(),
            vmstat: VmstatInfo::default(),
            total_mem_kb,
            prev_vmstat: None,
        })
    }

    /// Collect all memory data
    pub fn collect(&mut self) -> io::Result<()> {
        self.collect_numa_info()?;
        self.collect_vmstat()?;
        Ok(())
    }

    /// Cooperative collection: yields CPU between phases.
    pub fn collect_cooperative(&mut self, yield_fn: &mut dyn FnMut()) -> io::Result<()> {
        self.collect_numa_info()?;
        yield_fn();
        self.collect_vmstat()?;
        Ok(())
    }

    fn collect_numa_info(&mut self) -> io::Result<()> {
        let proc_meminfo = parse_meminfo(&mut self.reader, "/proc/meminfo")?;
        self.numa_info.clear();

        // Extract global hugepage info from /proc/meminfo
        let get_global = |key: &str| -> u64 { proc_meminfo.get(key).copied().unwrap_or(0) };
        self.global_hugepages = GlobalHugepages {
            hugepages_total: get_global("HugePages_Total"),
            hugepages_free: get_global("HugePages_Free"),
            hugepages_rsvd: get_global("HugePages_Rsvd"),
            hugepages_surp: get_global("HugePages_Surp"),
            hugepagesize_kb: get_global("Hugepagesize"),
            hugetlb_kb: get_global("Hugetlb"),
            anon_hugepages_kb: get_global("AnonHugePages"),
            shmem_hugepages_kb: get_global("ShmemHugePages"),
            file_hugepages_kb: get_global("FileHugePages"),
        };

        for &node_id in &self.numa_nodes {
            let meminfo_path = format!("/sys/devices/system/node/node{}/meminfo", node_id);
            let node_info = if Path::new(&meminfo_path).exists() {
                parse_meminfo(&mut self.reader, &meminfo_path)?
            } else {
                proc_meminfo.clone()
            };

            let get_node = |key: &str| -> u64 {
                node_info
                    .get(&format!("Node {} {}", node_id, key))
                    .or_else(|| node_info.get(key))
                    .copied()
                    .unwrap_or(0)
            };

            let get_proc = |key: &str| -> u64 { proc_meminfo.get(key).copied().unwrap_or(0) };

            let total = get_node("MemTotal");
            let free = get_node("MemFree");
            let buffers = get_proc("Buffers");
            let cached = get_proc("Cached");
            let s_reclaimable = get_proc("SReclaimable");
            let buff_cache = buffers + cached + s_reclaimable;
            let available = get_proc("MemAvailable");
            let used = total.saturating_sub(free).saturating_sub(buff_cache);

            // Read hugepages from sysfs
            let hp_nodes = read_hugepages_for_node(node_id);
            let hugepages: Vec<HugepagesInfo> = hp_nodes
                .into_iter()
                .map(|hp| HugepagesInfo {
                    size_kb: hp.size_kb,
                    total: hp.total,
                    free: hp.free,
                    surplus: hp.surplus,
                })
                .collect();

            self.numa_info.push(NumaNodeMemory {
                node_id,
                total,
                used,
                free,
                shared: get_node("Shmem"),
                buffers,
                cached,
                buff_cache,
                available,
                active: get_node("Active"),
                inactive: get_node("Inactive"),
                active_anon: get_proc("Active(anon)"),
                inactive_anon: get_proc("Inactive(anon)"),
                active_file: get_proc("Active(file)"),
                inactive_file: get_proc("Inactive(file)"),
                slab: get_node("Slab"),
                s_reclaimable,
                s_unreclaim: get_proc("SUnreclaim"),
                kernel_stack: get_node("KernelStack"),
                page_tables: get_node("PageTables"),
                dirty: get_node("Dirty"),
                writeback: get_node("Writeback"),
                file_pages: get_node("FilePages"),
                mapped: get_node("Mapped"),
                anon_pages: get_node("AnonPages"),
                shmem: get_node("Shmem"),
                hugepages,
                cma_total: get_proc("CmaTotal"),
                cma_free: get_proc("CmaFree"),
                directmap_4k: get_proc("DirectMap4k"),
                directmap_2m: get_proc("DirectMap2M"),
                directmap_1g: get_proc("DirectMap1G"),
                swap_total: get_proc("SwapTotal"),
                swap_free: get_proc("SwapFree"),
                vmalloc_used: get_proc("VmallocUsed"),
            });
        }

        Ok(())
    }

    /// Parse /proc/vmstat and compute deltas from previous collection
    fn collect_vmstat(&mut self) -> io::Result<()> {
        let content = self.reader.read_file_str("/proc/vmstat")?;
        let raw = parse_vmstat(content);

        // First collection has no baseline → all deltas remain 0.
        if let Some(ref prev) = self.prev_vmstat {
            self.vmstat = vmstat_deltas(prev, &raw);
        }

        self.prev_vmstat = Some(raw);
        Ok(())
    }
}

/// Parse cumulative counters from `/proc/vmstat` content (pure).
fn parse_vmstat(content: &str) -> VmstatRaw {
    let mut raw = VmstatRaw::default();
    for line in content.lines() {
        let mut parts = line.split_whitespace();
        let key = match parts.next() {
            Some(k) => k,
            None => continue,
        };
        let val: u64 = match parts.next().and_then(|v| v.parse().ok()) {
            Some(v) => v,
            None => continue,
        };
        match key {
            "pgfault" => raw.pgfault = val,
            "pgmajfault" => raw.pgmajfault = val,
            "pswpin" => raw.pswpin = val,
            "pswpout" => raw.pswpout = val,
            "pgalloc_normal" => raw.pgalloc_normal = val,
            "pgalloc_dma32" => raw.pgalloc_dma32 = val,
            "pgfree" => raw.pgfree = val,
            "pgsteal_kswapd" => raw.pgsteal_kswapd = val,
            "pgsteal_direct" => raw.pgsteal_direct = val,
            "pgscan_kswapd" => raw.pgscan_kswapd = val,
            "pgscan_direct" => raw.pgscan_direct = val,
            "pgrotated" => raw.pgrotated = val,
            "pglazyfreed" => raw.pglazyfreed = val,
            "oom_kill" => raw.oom_kill = val,
            "thp_fault_alloc" => raw.thp_fault_alloc = val,
            "thp_fault_fallback" => raw.thp_fault_fallback = val,
            "thp_collapse_alloc" => raw.thp_collapse_alloc = val,
            "thp_collapse_alloc_failed" => raw.thp_collapse_alloc_failed = val,
            "thp_split_page" => raw.thp_split_page = val,
            "compact_stall" => raw.compact_stall = val,
            "compact_success" => raw.compact_success = val,
            "compact_fail" => raw.compact_fail = val,
            _ => {}
        }
    }
    raw
}

/// Compute per-interval deltas between two raw vmstat snapshots (pure).
/// `oom_kill` is reported as a cumulative total, not a delta.
fn vmstat_deltas(prev: &VmstatRaw, curr: &VmstatRaw) -> VmstatInfo {
    VmstatInfo {
        pgfault_delta: curr.pgfault.saturating_sub(prev.pgfault),
        pgmajfault_delta: curr.pgmajfault.saturating_sub(prev.pgmajfault),
        pswpin_delta: curr.pswpin.saturating_sub(prev.pswpin),
        pswpout_delta: curr.pswpout.saturating_sub(prev.pswpout),
        pgalloc_delta: (curr.pgalloc_normal + curr.pgalloc_dma32)
            .saturating_sub(prev.pgalloc_normal + prev.pgalloc_dma32),
        pgfree_delta: curr.pgfree.saturating_sub(prev.pgfree),
        pgsteal_kswapd_delta: curr.pgsteal_kswapd.saturating_sub(prev.pgsteal_kswapd),
        pgsteal_direct_delta: curr.pgsteal_direct.saturating_sub(prev.pgsteal_direct),
        pgscan_kswapd_delta: curr.pgscan_kswapd.saturating_sub(prev.pgscan_kswapd),
        pgscan_direct_delta: curr.pgscan_direct.saturating_sub(prev.pgscan_direct),
        pgrotated_delta: curr.pgrotated.saturating_sub(prev.pgrotated),
        pglazyfreed_delta: curr.pglazyfreed.saturating_sub(prev.pglazyfreed),
        oom_kill_total: curr.oom_kill,
        thp_fault_alloc_delta: curr.thp_fault_alloc.saturating_sub(prev.thp_fault_alloc),
        thp_fault_fallback_delta: curr
            .thp_fault_fallback
            .saturating_sub(prev.thp_fault_fallback),
        thp_collapse_alloc_delta: curr
            .thp_collapse_alloc
            .saturating_sub(prev.thp_collapse_alloc),
        thp_collapse_alloc_failed_delta: curr
            .thp_collapse_alloc_failed
            .saturating_sub(prev.thp_collapse_alloc_failed),
        thp_split_page_delta: curr.thp_split_page.saturating_sub(prev.thp_split_page),
        compact_stall_delta: curr.compact_stall.saturating_sub(prev.compact_stall),
        compact_success_delta: curr.compact_success.saturating_sub(prev.compact_success),
        compact_fail_delta: curr.compact_fail.saturating_sub(prev.compact_fail),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn vmstat_parse_picks_known_keys_ignores_rest() {
        let content = "pgfault 1000\n\
                       nr_free_pages 999999\n\
                       pgmajfault 42\n\
                       pgalloc_normal 500\n\
                       pgalloc_dma32 30\n\
                       oom_kill 3\n\
                       garbage_line\n\
                       not_a_number xyz\n";
        let raw = parse_vmstat(content);
        assert_eq!(raw.pgfault, 1000);
        assert_eq!(raw.pgmajfault, 42);
        assert_eq!(raw.pgalloc_normal, 500);
        assert_eq!(raw.pgalloc_dma32, 30);
        assert_eq!(raw.oom_kill, 3);
    }

    #[test]
    fn vmstat_deltas_subtract_and_combine_pgalloc() {
        let prev = VmstatRaw {
            pgfault: 100,
            pgalloc_normal: 10,
            pgalloc_dma32: 5,
            oom_kill: 2,
            ..Default::default()
        };
        let curr = VmstatRaw {
            pgfault: 350,
            pgalloc_normal: 40,
            pgalloc_dma32: 25,
            oom_kill: 4,
            ..Default::default()
        };
        let d = vmstat_deltas(&prev, &curr);
        assert_eq!(d.pgfault_delta, 250);
        // pgalloc = (40+25) - (10+5) = 50
        assert_eq!(d.pgalloc_delta, 50);
        // oom_kill reported cumulatively, not as a delta
        assert_eq!(d.oom_kill_total, 4);
    }

    #[test]
    fn vmstat_deltas_saturate_on_counter_reset() {
        let prev = VmstatRaw {
            pgfault: 1000,
            ..Default::default()
        };
        let curr = VmstatRaw {
            pgfault: 10,
            ..Default::default()
        };
        let d = vmstat_deltas(&prev, &curr);
        assert_eq!(d.pgfault_delta, 0);
    }
}
