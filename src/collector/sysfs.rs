// /sys filesystem reader
//
// Provides utilities for reading sysfs entries commonly used
// in system monitoring:
// - NUMA node detection and memory info
// - CPU topology (socket, core, thread)
// - CPU frequency
// - Network device enumeration
// - Block device enumeration
// - Hugepages info per NUMA node

use std::fs;
use std::io;
use std::path::Path;

use anyhow::{Context, Result as AnyhowResult};

use super::zero_copy::ZeroCopyReader;

/// Detect available NUMA node IDs by scanning /sys/devices/system/node/
pub fn detect_numa_nodes() -> io::Result<Vec<usize>> {
    let numa_path = Path::new("/sys/devices/system/node");
    if !numa_path.exists() {
        return Ok(vec![0]);
    }

    let mut nodes = Vec::new();
    for entry in fs::read_dir(numa_path)? {
        let entry = entry?;
        let name = entry.file_name();
        let name_str = name.to_string_lossy();

        if let Some(id_str) = name_str.strip_prefix("node")
            && let Ok(id) = id_str.parse::<usize>()
        {
            nodes.push(id);
        }
    }

    nodes.sort_unstable();
    if nodes.is_empty() {
        nodes.push(0);
    }

    Ok(nodes)
}

/// Detect NUMA node → CPU mapping from sysfs.
///
/// Returns a sorted Vec of (node_id, cpu_list) pairs.
/// If NUMA is not available, returns a single node 0 with all online CPUs.
/// This is the single authoritative implementation for NUMA topology detection.
pub fn detect_numa_cpu_mapping() -> AnyhowResult<Vec<(usize, Vec<u32>)>> {
    let numa_path = Path::new("/sys/devices/system/node");
    if !numa_path.exists() {
        let cpus = detect_online_cpus()?;
        return Ok(vec![(0, cpus)]);
    }

    let mut nodes = Vec::new();
    for entry in fs::read_dir(numa_path)
        .map_err(|e| anyhow::anyhow!("failed to read /sys/devices/system/node: {}", e))?
    {
        let entry = entry?;
        let name = entry.file_name();
        let name_str = name.to_string_lossy();

        if let Some(id_str) = name_str.strip_prefix("node")
            && let Ok(node_id) = id_str.parse::<usize>()
        {
            let cpulist_path = entry.path().join("cpulist");
            let cpus = match fs::read_to_string(&cpulist_path) {
                Ok(content) => parse_cpu_list(content.trim())?,
                Err(_) => Vec::new(),
            };
            if !cpus.is_empty() {
                nodes.push((node_id, cpus));
            }
        }
    }

    nodes.sort_by_key(|&(nid, _)| nid);

    if nodes.is_empty() {
        let cpus = detect_online_cpus()?;
        nodes.push((0, cpus));
    }

    Ok(nodes)
}

/// Read online CPU IDs from /sys/devices/system/cpu/online
///
/// Returns a sorted Vec of online CPU IDs.
pub fn detect_online_cpus() -> AnyhowResult<Vec<u32>> {
    let content = fs::read_to_string("/sys/devices/system/cpu/online")
        .map_err(|e| anyhow::anyhow!("failed to read /sys/devices/system/cpu/online: {}", e))?;
    parse_cpu_list(content.trim())
}

/// CPU topology information
#[derive(Debug, Clone, Default)]
pub struct CpuTopology {
    pub cpu_id: usize,
    pub physical_package_id: usize, // Socket ID
    pub core_id: usize,
    pub numa_node: usize,
    pub online: bool,
}

/// Read CPU topology for a specific CPU
pub fn read_cpu_topology(reader: &mut ZeroCopyReader, cpu_id: usize) -> io::Result<CpuTopology> {
    let base = format!("/sys/devices/system/cpu/cpu{}", cpu_id);

    let package_id = reader
        .read_u64(&format!("{}/topology/physical_package_id", base))
        .unwrap_or(0) as usize;

    let core_id = reader
        .read_u64(&format!("{}/topology/core_id", base))
        .unwrap_or(0) as usize;

    // Determine NUMA node by checking which node contains this CPU
    let numa_node = detect_cpu_numa_node(cpu_id).unwrap_or(0);

    // CPU 0 is always online
    let online = if cpu_id == 0 {
        true
    } else {
        reader
            .read_u64(&format!("{}/online", base))
            .map(|v| v == 1)
            .unwrap_or(true)
    };

    Ok(CpuTopology {
        cpu_id,
        physical_package_id: package_id,
        core_id,
        numa_node,
        online,
    })
}

/// Read all CPU topologies
pub fn read_all_cpu_topologies() -> io::Result<Vec<CpuTopology>> {
    let mut reader = ZeroCopyReader::new();
    let cpu_count = detect_online_cpu_count()?;
    let mut topologies = Vec::with_capacity(cpu_count);

    for cpu_id in 0..cpu_count {
        match read_cpu_topology(&mut reader, cpu_id) {
            Ok(topo) => topologies.push(topo),
            Err(_) => break, // Stop at first missing CPU
        }
    }

    Ok(topologies)
}

/// Read a single-line topology attribute as a string, trimmed.
/// Returns None when the attribute file is absent (older kernels / other archs).
fn read_topology_attr(cpu_id: usize, attr: &str) -> Option<String> {
    let path = format!("/sys/devices/system/cpu/cpu{}/topology/{}", cpu_id, attr);
    fs::read_to_string(path)
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

/// Read the die id for a CPU (`topology/die_id`).
///
/// Exposed on multi-die packages (Intel Sapphire Rapids, AMD via kernel).
/// Absent on many platforms → caller treats missing as die 0.
pub fn read_die_id(cpu_id: usize) -> Option<usize> {
    read_topology_attr(cpu_id, "die_id").and_then(|s| s.parse().ok())
}

/// Read the cluster id for a CPU (`topology/cluster_id`, kernel 5.16+).
///
/// Represents a CPU cluster sharing L2 (Intel) or an intra-die group.
/// `None` when the kernel does not expose it.
pub fn read_cluster_id(cpu_id: usize) -> Option<usize> {
    read_topology_attr(cpu_id, "cluster_id").and_then(|s| s.parse().ok())
}

/// Read the SMT thread siblings of a CPU (`topology/thread_siblings_list`).
///
/// Returns the sorted logical CPU ids that share a physical core with `cpu_id`
/// (including itself). Falls back to `[cpu_id]` when unavailable.
pub fn read_thread_siblings(cpu_id: usize) -> Vec<usize> {
    read_topology_attr(cpu_id, "thread_siblings_list")
        .and_then(|s| parse_cpu_list(&s).ok())
        .map(|v| v.into_iter().map(|c| c as usize).collect::<Vec<_>>())
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| vec![cpu_id])
}

/// Kind of a CPU cache, as reported by sysfs `cache/indexN/type`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize, Default)]
pub enum CacheKind {
    Data,
    Instruction,
    Unified,
    #[default]
    Unknown,
}

impl CacheKind {
    /// Short label for display (e.g. "L1d", "L1i", "L2").
    pub fn suffix(&self) -> &'static str {
        match self {
            CacheKind::Data => "d",
            CacheKind::Instruction => "i",
            CacheKind::Unified | CacheKind::Unknown => "",
        }
    }
}

/// One cache level of a CPU, read from `/sys/.../cpuN/cache/indexK/`.
#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
pub struct CpuCacheInfo {
    pub level: u8,
    pub kind: CacheKind,
    pub size_kb: u64,
    /// Logical CPUs sharing this cache instance.
    pub shared_cpus: Vec<usize>,
}

/// Parse a sysfs cache `type` value into a `CacheKind` (pure).
pub fn parse_cache_kind(s: &str) -> CacheKind {
    match s.trim() {
        "Data" => CacheKind::Data,
        "Instruction" => CacheKind::Instruction,
        "Unified" => CacheKind::Unified,
        _ => CacheKind::Unknown,
    }
}

/// Parse a sysfs cache `size` value (e.g. "32K", "1M", "512") into KiB (pure).
///
/// sysfs conventionally uses K/M/G suffixes (powers of 1024); a bare number is
/// treated as bytes and rounded down to KiB.
pub fn parse_cache_size_kb(s: &str) -> u64 {
    let s = s.trim();
    if s.is_empty() {
        return 0;
    }
    let (num, mult_kb): (&str, u64) = match s.chars().last() {
        Some('K') | Some('k') => (&s[..s.len() - 1], 1),
        Some('M') | Some('m') => (&s[..s.len() - 1], 1024),
        Some('G') | Some('g') => (&s[..s.len() - 1], 1024 * 1024),
        _ => {
            // Bare byte count → KiB.
            return s.parse::<u64>().unwrap_or(0) / 1024;
        }
    };
    num.trim().parse::<u64>().unwrap_or(0) * mult_kb
}

/// Read all cache levels for a CPU from `/sys/devices/system/cpu/cpuN/cache/index*/`.
///
/// Returns caches sorted by (level, kind). Empty when cache sysfs is absent.
pub fn read_cpu_caches(cpu_id: usize) -> Vec<CpuCacheInfo> {
    let cache_dir = format!("/sys/devices/system/cpu/cpu{}/cache", cpu_id);
    let dir = Path::new(&cache_dir);
    if !dir.exists() {
        return Vec::new();
    }

    let mut caches = Vec::new();
    let entries = match fs::read_dir(dir) {
        Ok(e) => e,
        Err(_) => return caches,
    };

    for entry in entries.flatten() {
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        if !name_str.starts_with("index") {
            continue;
        }
        let base = entry.path();

        let level = fs::read_to_string(base.join("level"))
            .ok()
            .and_then(|s| s.trim().parse::<u8>().ok())
            .unwrap_or(0);
        let kind = fs::read_to_string(base.join("type"))
            .map(|s| parse_cache_kind(&s))
            .unwrap_or(CacheKind::Unknown);
        let size_kb = fs::read_to_string(base.join("size"))
            .map(|s| parse_cache_size_kb(&s))
            .unwrap_or(0);
        let shared_cpus = fs::read_to_string(base.join("shared_cpu_list"))
            .ok()
            .and_then(|s| parse_cpu_list(s.trim()).ok())
            .map(|v| v.into_iter().map(|c| c as usize).collect::<Vec<_>>())
            .unwrap_or_default();

        caches.push(CpuCacheInfo {
            level,
            kind,
            size_kb,
            shared_cpus,
        });
    }

    caches.sort_by_key(|c| (c.level, c.kind as u8));
    caches
}

/// Detect the number of online CPUs
pub fn detect_online_cpu_count() -> io::Result<usize> {
    // Read /sys/devices/system/cpu/online using ZeroCopyReader (format: "0-127" or "0-3,8-11")
    let mut reader = ZeroCopyReader::new();
    let content = reader.read_file("/sys/devices/system/cpu/online")?;
    let content = content.trim();
    parse_cpu_count_from_range(content)
}

/// Parse CPU list string like "0-3,5,7-9" into a sorted, deduplicated Vec of CPU IDs.
///
/// This is the single authoritative implementation for CPU list parsing.
/// All modules should use this function instead of maintaining their own.
pub fn parse_cpu_list(s: &str) -> AnyhowResult<Vec<u32>> {
    let mut cpus = Vec::new();
    for part in s.split(',') {
        let part = part.trim();
        if part.is_empty() {
            continue;
        }
        if let Some(dash) = part.find('-') {
            let start: u32 = part[..dash]
                .trim()
                .parse()
                .with_context(|| format!("invalid CPU number in range '{}'", part))?;
            let end: u32 = part[dash + 1..]
                .trim()
                .parse()
                .with_context(|| format!("invalid CPU number in range '{}'", part))?;
            if start > end {
                anyhow::bail!(
                    "invalid CPU range '{}': start ({}) > end ({})",
                    part,
                    start,
                    end
                );
            }
            for cpu in start..=end {
                cpus.push(cpu);
            }
        } else {
            let cpu: u32 = part
                .parse()
                .with_context(|| format!("invalid CPU id: '{}'", part))?;
            cpus.push(cpu);
        }
    }
    cpus.sort_unstable();
    cpus.dedup();
    Ok(cpus)
}

/// Parse a CPU set string and return as `Vec<usize>`.
///
/// Thin wrapper over `parse_cpu_list` that converts `u32` → `usize`
/// and rejects empty results.
pub fn parse_cpu_set(s: &str) -> AnyhowResult<Vec<usize>> {
    let s = s.trim();
    if s.is_empty() {
        return Ok(vec![]);
    }
    let cpus = parse_cpu_list(s)?
        .into_iter()
        .map(|c| c as usize)
        .collect::<Vec<usize>>();
    if cpus.is_empty() {
        anyhow::bail!("CPU set is empty");
    }
    Ok(cpus)
}

/// Parse CPU count from a range string like "0-127" or "0-3,8-11"
fn parse_cpu_count_from_range(range: &str) -> io::Result<usize> {
    parse_cpu_list(range)
        .map(|cpus| {
            if cpus.is_empty() {
                0
            } else {
                *cpus.last().unwrap() as usize + 1
            }
        })
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))
}

/// Detect which NUMA node a CPU belongs to
fn detect_cpu_numa_node(cpu_id: usize) -> io::Result<usize> {
    let numa_path = Path::new("/sys/devices/system/node");
    if !numa_path.exists() {
        return Ok(0);
    }

    for entry in fs::read_dir(numa_path)? {
        let entry = entry?;
        let name = entry.file_name();
        let name_str = name.to_string_lossy();

        if let Some(node_id_str) = name_str.strip_prefix("node")
            && let Ok(node_id) = node_id_str.parse::<usize>()
        {
            let cpulist_path = entry.path().join("cpulist");
            if let Ok(cpulist) = fs::read_to_string(&cpulist_path)
                && cpu_in_range(cpu_id, cpulist.trim())
            {
                return Ok(node_id);
            }
        }
    }

    Ok(0)
}

/// Check if a CPU ID falls within a CPU range string (e.g., "0-31,64-95")
fn cpu_in_range(cpu_id: usize, range: &str) -> bool {
    for part in range.split(',') {
        let part = part.trim();
        if let Some(dash_pos) = part.find('-') {
            let start = part[..dash_pos].parse::<usize>().unwrap_or(0);
            let end = part[dash_pos + 1..].parse::<usize>().unwrap_or(0);
            if cpu_id >= start && cpu_id <= end {
                return true;
            }
        } else if let Ok(cpu) = part.parse::<usize>()
            && cpu == cpu_id
        {
            return true;
        }
    }
    false
}

/// CPU frequency information
#[derive(Debug, Clone, Default)]
pub struct CpuFreqInfo {
    pub cpu_id: usize,
    pub cur_freq_khz: u64,
    pub min_freq_khz: u64,
    pub max_freq_khz: u64,
}

/// Read CPU frequency for a specific CPU
pub fn read_cpu_freq(reader: &mut ZeroCopyReader, cpu_id: usize) -> io::Result<CpuFreqInfo> {
    let base = format!("/sys/devices/system/cpu/cpu{}/cpufreq", cpu_id);

    Ok(CpuFreqInfo {
        cpu_id,
        cur_freq_khz: reader
            .read_u64(&format!("{}/scaling_cur_freq", base))
            .unwrap_or(0),
        min_freq_khz: reader
            .read_u64(&format!("{}/scaling_min_freq", base))
            .unwrap_or(0),
        max_freq_khz: reader
            .read_u64(&format!("{}/scaling_max_freq", base))
            .unwrap_or(0),
    })
}

/// Hugepages information for a NUMA node
#[derive(Debug, Clone, Default)]
pub struct HugepagesNodeInfo {
    pub node_id: usize,
    pub size_kb: u64,
    pub total: u64,
    pub free: u64,
    pub surplus: u64,
}

/// Read hugepages information for a NUMA node using ZeroCopyReader
pub fn read_hugepages_for_node(node_id: usize) -> Vec<HugepagesNodeInfo> {
    let hugepages_path = format!("/sys/devices/system/node/node{}/hugepages", node_id);
    let path = Path::new(&hugepages_path);

    if !path.exists() {
        return Vec::new();
    }

    let mut hugepages = Vec::new();
    let mut reader = ZeroCopyReader::new();

    if let Ok(entries) = fs::read_dir(path) {
        for entry in entries.flatten() {
            let name = entry.file_name();
            let name_str = name.to_string_lossy();

            if let Some(size_str) = name_str.strip_prefix("hugepages-")
                && let Some(size_str) = size_str.strip_suffix("kB")
                && let Ok(size_kb) = size_str.parse::<u64>()
            {
                let dir_path = entry.path();

                let total = reader
                    .read_u64(&dir_path.join("nr_hugepages").to_string_lossy())
                    .unwrap_or(0);

                let free = reader
                    .read_u64(&dir_path.join("free_hugepages").to_string_lossy())
                    .unwrap_or(0);

                let surplus = reader
                    .read_u64(&dir_path.join("surplus_hugepages").to_string_lossy())
                    .unwrap_or(0);

                hugepages.push(HugepagesNodeInfo {
                    node_id,
                    size_kb,
                    total,
                    free,
                    surplus,
                });
            }
        }
    }

    hugepages.sort_by_key(|hp| hp.size_kb);
    hugepages
}

/// List all network device names from /sys/class/net/
pub fn list_net_devices() -> io::Result<Vec<String>> {
    let mut devices = Vec::new();
    let net_path = Path::new("/sys/class/net");

    if net_path.exists() {
        for entry in fs::read_dir(net_path)? {
            let entry = entry?;
            let name = entry.file_name().to_string_lossy().to_string();
            // Skip loopback
            if name != "lo" {
                devices.push(name);
            }
        }
    }

    devices.sort();
    Ok(devices)
}

/// Check if a network device is virtual (tap, veth, bridge, etc.)
pub fn is_virtual_net_device(name: &str) -> bool {
    name.starts_with("tap")
        || name.starts_with("veth")
        || name.starts_with("br")
        || name.starts_with("virbr")
        || name.starts_with("docker")
        || name.starts_with("vnet")
}

/// List all block device names from /sys/block/
pub fn list_block_devices() -> io::Result<Vec<String>> {
    let mut devices = Vec::new();
    let block_path = Path::new("/sys/block");

    if block_path.exists() {
        for entry in fs::read_dir(block_path)? {
            let entry = entry?;
            let name = entry.file_name().to_string_lossy().to_string();
            devices.push(name);
        }
    }

    devices.sort();
    Ok(devices)
}

/// Check if a block device is a real disk (not a partition or loop device)
pub fn is_real_block_device(name: &str) -> bool {
    !name.starts_with("loop")
        && !name.starts_with("ram")
        && !name.starts_with("dm-")
        && !name.contains("partition")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_cpu_list() {
        assert_eq!(parse_cpu_list("0-3").unwrap(), vec![0, 1, 2, 3]);
        assert_eq!(parse_cpu_list("0,2,4").unwrap(), vec![0, 2, 4]);
        assert_eq!(parse_cpu_list("0-1,4-5").unwrap(), vec![0, 1, 4, 5]);
        assert_eq!(parse_cpu_list("5").unwrap(), vec![5]);
        assert_eq!(parse_cpu_list("").unwrap(), Vec::<u32>::new());
        assert_eq!(parse_cpu_list(" 1 , 3 ").unwrap(), vec![1, 3]);
        // Dedup test
        assert_eq!(parse_cpu_list("1,1,2").unwrap(), vec![1, 2]);
        // Error cases
        assert!(parse_cpu_list("5-2").is_err());
        assert!(parse_cpu_list("abc").is_err());
    }

    #[test]
    fn test_parse_cpu_count_from_range() {
        assert_eq!(parse_cpu_count_from_range("0-127").unwrap(), 128);
        assert_eq!(parse_cpu_count_from_range("0-3,8-11").unwrap(), 12);
        assert_eq!(parse_cpu_count_from_range("0").unwrap(), 1);
        assert_eq!(parse_cpu_count_from_range("0-1023").unwrap(), 1024);
    }

    #[test]
    fn test_cpu_in_range() {
        assert!(cpu_in_range(0, "0-31"));
        assert!(cpu_in_range(31, "0-31"));
        assert!(!cpu_in_range(32, "0-31"));
        assert!(cpu_in_range(64, "0-31,64-95"));
        assert!(!cpu_in_range(50, "0-31,64-95"));
    }

    #[test]
    fn test_parse_cpu_set() {
        assert_eq!(parse_cpu_set("0-2").unwrap(), vec![0usize, 1, 2]);
        // Empty / whitespace-only input trims to empty and yields an empty set.
        assert_eq!(parse_cpu_set("").unwrap(), Vec::<usize>::new());
        assert_eq!(parse_cpu_set("   ").unwrap(), Vec::<usize>::new());
        // Malformed entries propagate the parse error.
        assert!(parse_cpu_set("3-1").is_err());
    }

    #[test]
    fn test_is_virtual_net_device() {
        assert!(is_virtual_net_device("veth1234"));
        assert!(is_virtual_net_device("br0"));
        assert!(is_virtual_net_device("docker0"));
        assert!(is_virtual_net_device("vnet0"));
        assert!(!is_virtual_net_device("eth0"));
        assert!(!is_virtual_net_device("enp3s0"));
    }

    #[test]
    fn test_is_real_block_device() {
        assert!(is_real_block_device("sda"));
        assert!(is_real_block_device("nvme0n1"));
        assert!(!is_real_block_device("loop0"));
        assert!(!is_real_block_device("ram0"));
        assert!(!is_real_block_device("dm-0"));
    }

    #[test]
    fn test_parse_cache_size_kb() {
        assert_eq!(parse_cache_size_kb("32K"), 32);
        assert_eq!(parse_cache_size_kb("512K"), 512);
        assert_eq!(parse_cache_size_kb("1M"), 1024);
        assert_eq!(parse_cache_size_kb("16M"), 16 * 1024);
        assert_eq!(parse_cache_size_kb("1G"), 1024 * 1024);
        // Bare byte count is converted to KiB (rounded down).
        assert_eq!(parse_cache_size_kb("32768"), 32);
        assert_eq!(parse_cache_size_kb(""), 0);
        assert_eq!(parse_cache_size_kb("garbage"), 0);
    }

    #[test]
    fn test_parse_cache_kind() {
        assert_eq!(parse_cache_kind("Data"), CacheKind::Data);
        assert_eq!(parse_cache_kind("Instruction"), CacheKind::Instruction);
        assert_eq!(parse_cache_kind("Unified"), CacheKind::Unified);
        assert_eq!(parse_cache_kind("weird"), CacheKind::Unknown);
        // Trailing newline from sysfs must be tolerated.
        assert_eq!(parse_cache_kind("Data\n"), CacheKind::Data);
    }
}
