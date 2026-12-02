// CPU topology - data collector
//
// Builds a static hardware-topology tree from sysfs
// (Socket -> NUMA -> Die -> CCX(L3) -> Core -> Thread) and overlays live
// per-CPU utilization sampled through the existing `CpuCollector`.
//
// CCX/CCD are not labelled directly by sysfs; the CCX level is derived from the
// L3 cache sharing domain (`cache/index*/shared_cpu_list` with level == 3).
// Any level that does not subdivide its parent on this machine is collapsed so
// the tree stays readable across very different CPUs.

use std::collections::BTreeMap;
use std::io;

use serde::{Deserialize, Serialize};

use crate::collector::sysfs::{self, CpuCacheInfo, detect_online_cpu_count, read_cpu_topology};
use crate::collector::zero_copy::ZeroCopyReader;
use crate::top::cpu::collector::{CpuCollector, CpuUsage};

/// Sentinel CCX id used when a CPU has no discoverable L3 domain; keeps the
/// level constant within a parent so it collapses instead of fanning out.
const CCX_NONE: usize = usize::MAX;

/// Per-CPU topology facts derived from sysfs.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CpuTopoFull {
    pub cpu_id: usize,
    pub socket_id: usize,
    pub die_id: usize,
    pub cluster_id: Option<usize>,
    pub core_id: usize,
    pub numa_node: usize,
    /// Derived L3-sharing group id (min CPU of the L3 domain), or `CCX_NONE`.
    pub ccx_id: usize,
    pub online: bool,
}

/// Hierarchy level of a topology node, from machine root down to a logical CPU.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum TopoLevel {
    Socket,
    Numa,
    Die,
    Ccx,
    Core,
    Thread,
}

impl TopoLevel {
    /// Full ordered list of candidate levels, outermost first.
    pub fn order() -> &'static [TopoLevel] {
        &[
            TopoLevel::Socket,
            TopoLevel::Numa,
            TopoLevel::Die,
            TopoLevel::Ccx,
            TopoLevel::Core,
            TopoLevel::Thread,
        ]
    }

    fn key(&self, c: &CpuTopoFull) -> usize {
        match self {
            TopoLevel::Socket => c.socket_id,
            TopoLevel::Numa => c.numa_node,
            TopoLevel::Die => c.die_id,
            TopoLevel::Ccx => c.ccx_id,
            TopoLevel::Core => c.core_id,
            TopoLevel::Thread => c.cpu_id,
        }
    }
}

/// A node in the topology tree. Leaves carry a single logical CPU (or a core
/// when SMT is disabled); inner nodes aggregate their descendants.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TopoNode {
    pub level: TopoLevel,
    /// Display label (e.g. "Socket 0", "CCX #1", "CPU 12").
    pub label: String,
    /// All leaf logical CPUs under this node, sorted.
    pub cpus: Vec<usize>,
    /// Caches whose sharing domain equals this node's CPU set.
    pub caches: Vec<CpuCacheInfo>,
    pub children: Vec<TopoNode>,
}

/// Machine-level counts shown in the overview bar.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct TopoSummary {
    pub sockets: usize,
    pub numa_nodes: usize,
    pub dies: usize,
    pub ccx: usize,
    pub cores: usize,
    pub threads: usize,
}

/// Result of building the static tree.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TopoTree {
    /// Top-level socket nodes.
    pub roots: Vec<TopoNode>,
    /// Levels actually shown on this machine (degenerate ones removed).
    pub active_levels: Vec<TopoLevel>,
    pub summary: TopoSummary,
}

impl TopoTree {
    /// Total number of node rows (one display line per node).
    pub fn line_count(&self) -> usize {
        fn count(node: &TopoNode) -> usize {
            1 + node.children.iter().map(count).sum::<usize>()
        }
        self.roots.iter().map(count).sum()
    }
}

/// CPU topology collector: static tree + live utilization overlay.
pub struct TopoCollector {
    cpu: CpuCollector,
    /// Static hardware tree, built once at construction.
    pub tree: TopoTree,
    /// Latest per-CPU usage, indexed by position (looked up via `cpu_util`).
    pub usages: Vec<CpuUsage>,
}

impl TopoCollector {
    pub fn new() -> io::Result<Self> {
        let cpu_count = detect_online_cpu_count()?;
        let (cpus, caches) = read_topology(cpu_count);
        let tree = build_topo_tree(&cpus, &caches);

        Ok(Self {
            cpu: CpuCollector::new()?,
            tree,
            usages: Vec::new(),
        })
    }

    /// Sample live per-CPU utilization for this tick.
    pub fn collect(&mut self) -> io::Result<()> {
        let usages = self.cpu.collect()?;
        self.usages = usages.to_vec();
        Ok(())
    }
}

/// Read per-CPU topology facts and caches from sysfs.
fn read_topology(cpu_count: usize) -> (Vec<CpuTopoFull>, Vec<(usize, Vec<CpuCacheInfo>)>) {
    let mut reader = ZeroCopyReader::new();
    let mut cpus = Vec::with_capacity(cpu_count);
    let mut caches = Vec::with_capacity(cpu_count);

    for cpu_id in 0..cpu_count {
        let base = match read_cpu_topology(&mut reader, cpu_id) {
            Ok(t) => t,
            Err(_) => break,
        };
        let cpu_caches = sysfs::read_cpu_caches(cpu_id);
        let ccx_id = l3_group_id(&cpu_caches);

        cpus.push(CpuTopoFull {
            cpu_id,
            socket_id: base.physical_package_id,
            die_id: sysfs::read_die_id(cpu_id).unwrap_or(0),
            cluster_id: sysfs::read_cluster_id(cpu_id),
            core_id: base.core_id,
            numa_node: base.numa_node,
            ccx_id,
            online: base.online,
        });
        caches.push((cpu_id, cpu_caches));
    }

    (cpus, caches)
}

/// Derive a CCX id from a CPU's caches: the smallest CPU id sharing its L3.
fn l3_group_id(caches: &[CpuCacheInfo]) -> usize {
    caches
        .iter()
        .find(|c| c.level == 3)
        .and_then(|c| c.shared_cpus.iter().min().copied())
        .unwrap_or(CCX_NONE)
}

/// Build the collapsed topology tree from per-CPU facts (pure).
///
/// A level is kept only when it subdivides its parent somewhere on the machine;
/// this is decided by comparing cumulative distinct group counts.
pub fn build_topo_tree(cpus: &[CpuTopoFull], caches: &[(usize, Vec<CpuCacheInfo>)]) -> TopoTree {
    let summary = compute_summary(cpus);
    let active_levels = active_levels(cpus);
    let unique_caches = dedup_caches(caches);

    let indices: Vec<usize> = (0..cpus.len()).collect();
    let roots = build_level(cpus, &indices, &active_levels, 0, &unique_caches);

    TopoTree {
        roots,
        active_levels,
        summary,
    }
}

/// Cumulative distinct group count after grouping by `levels[..=depth]`.
fn cumulative_distinct(cpus: &[CpuTopoFull], levels: &[TopoLevel]) -> usize {
    let mut keys: Vec<Vec<usize>> = cpus
        .iter()
        .map(|c| levels.iter().map(|l| l.key(c)).collect())
        .collect();
    keys.sort();
    keys.dedup();
    keys.len()
}

/// Select the levels that actually subdivide the machine. Socket is always
/// shown; each deeper level is kept only if it increases the group count.
fn active_levels(cpus: &[CpuTopoFull]) -> Vec<TopoLevel> {
    if cpus.is_empty() {
        return vec![TopoLevel::Socket];
    }
    let mut active = Vec::new();
    let mut prefix = Vec::new();
    let mut prev_count = 0;
    for &level in TopoLevel::order() {
        prefix.push(level);
        let count = cumulative_distinct(cpus, &prefix);
        if level == TopoLevel::Socket || count > prev_count {
            active.push(level);
            prev_count = count;
        } else {
            // Drop this level from the prefix so it doesn't affect deeper keys.
            prefix.pop();
        }
    }
    active
}

fn compute_summary(cpus: &[CpuTopoFull]) -> TopoSummary {
    let distinct = |f: &dyn Fn(&CpuTopoFull) -> Vec<usize>| {
        let mut v: Vec<Vec<usize>> = cpus.iter().map(f).collect();
        v.sort();
        v.dedup();
        v.len()
    };
    TopoSummary {
        sockets: distinct(&|c| vec![c.socket_id]),
        numa_nodes: distinct(&|c| vec![c.numa_node]),
        dies: distinct(&|c| vec![c.socket_id, c.die_id]),
        ccx: distinct(&|c| {
            vec![
                c.socket_id,
                if c.ccx_id == CCX_NONE {
                    c.socket_id
                } else {
                    c.ccx_id
                },
            ]
        }),
        cores: distinct(&|c| vec![c.socket_id, c.core_id]),
        threads: cpus.len(),
    }
}

/// Recursively group `indices` by the active level at `depth`.
fn build_level(
    cpus: &[CpuTopoFull],
    indices: &[usize],
    levels: &[TopoLevel],
    depth: usize,
    caches: &[CpuCacheInfo],
) -> Vec<TopoNode> {
    if depth >= levels.len() {
        return Vec::new();
    }
    let level = levels[depth];

    // Preserve ascending key order for stable display.
    let mut groups: BTreeMap<usize, Vec<usize>> = BTreeMap::new();
    for &idx in indices {
        groups.entry(level.key(&cpus[idx])).or_default().push(idx);
    }

    let mut nodes = Vec::with_capacity(groups.len());
    for (seq, (key, group_indices)) in groups.into_iter().enumerate() {
        let mut cpu_set: Vec<usize> = group_indices.iter().map(|&i| cpus[i].cpu_id).collect();
        cpu_set.sort_unstable();

        let children = build_level(cpus, &group_indices, levels, depth + 1, caches);
        let node_caches = caches_for(&cpu_set, caches);

        nodes.push(TopoNode {
            level,
            label: label_for(level, key, seq, &cpus[group_indices[0]]),
            cpus: cpu_set,
            caches: node_caches,
            children,
        });
    }
    nodes
}

fn label_for(level: TopoLevel, key: usize, seq: usize, sample: &CpuTopoFull) -> String {
    match level {
        TopoLevel::Socket => format!("Socket {}", key),
        TopoLevel::Numa => format!("NUMA {}", key),
        TopoLevel::Die => format!("Die {}", key),
        // ccx_id is a synthetic min-CPU id; show a stable per-parent index and
        // annotate the cluster id when the kernel exposes one.
        TopoLevel::Ccx => match sample.cluster_id {
            Some(cl) => format!("CCX #{} (cluster {})", seq, cl),
            None => format!("CCX #{}", seq),
        },
        TopoLevel::Core => format!("Core {}", key),
        TopoLevel::Thread => format!("CPU {}", key),
    }
}

/// Deduplicate caches across all CPUs by (level, kind, sorted sharing domain).
fn dedup_caches(caches: &[(usize, Vec<CpuCacheInfo>)]) -> Vec<CpuCacheInfo> {
    let mut seen: BTreeMap<(u8, u8, Vec<usize>), CpuCacheInfo> = BTreeMap::new();
    for (_, list) in caches {
        for c in list {
            let mut shared = c.shared_cpus.clone();
            shared.sort_unstable();
            seen.entry((c.level, c.kind as u8, shared))
                .or_insert_with(|| {
                    let mut cc = c.clone();
                    cc.shared_cpus.sort_unstable();
                    cc
                });
        }
    }
    seen.into_values().collect()
}

/// Attach caches whose sharing domain exactly matches this node's CPU set.
fn caches_for(cpu_set: &[usize], caches: &[CpuCacheInfo]) -> Vec<CpuCacheInfo> {
    let mut out: Vec<CpuCacheInfo> = caches
        .iter()
        .filter(|c| c.shared_cpus.as_slice() == cpu_set)
        .cloned()
        .collect();
    out.sort_by_key(|c| (c.level, c.kind as u8));
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cpu(
        cpu_id: usize,
        socket: usize,
        die: usize,
        core: usize,
        numa: usize,
        ccx: usize,
    ) -> CpuTopoFull {
        CpuTopoFull {
            cpu_id,
            socket_id: socket,
            die_id: die,
            cluster_id: None,
            core_id: core,
            numa_node: numa,
            ccx_id: ccx,
            online: true,
        }
    }

    #[test]
    fn degenerate_levels_are_collapsed() {
        // Single socket, single die, no L3 grouping, no SMT: only Socket + Core.
        let cpus = vec![cpu(0, 0, 0, 0, 0, CCX_NONE), cpu(1, 0, 0, 1, 0, CCX_NONE)];
        let levels = active_levels(&cpus);
        assert_eq!(levels, vec![TopoLevel::Socket, TopoLevel::Core]);
    }

    #[test]
    fn smt_adds_thread_level() {
        // Two cores, each with 2 threads (SMT) → Core subdivides into Thread.
        let cpus = vec![
            cpu(0, 0, 0, 0, 0, CCX_NONE),
            cpu(1, 0, 0, 0, 0, CCX_NONE),
            cpu(2, 0, 0, 1, 0, CCX_NONE),
            cpu(3, 0, 0, 1, 0, CCX_NONE),
        ];
        let levels = active_levels(&cpus);
        assert!(levels.contains(&TopoLevel::Thread));
        assert!(levels.contains(&TopoLevel::Core));
        assert!(!levels.contains(&TopoLevel::Die));
    }

    #[test]
    fn ccx_level_appears_when_l3_subdivides_socket() {
        // 4 cpus in one socket, split into two L3 (CCX) domains {0,1} and {2,3}.
        let cpus = vec![
            cpu(0, 0, 0, 0, 0, 0),
            cpu(1, 0, 0, 1, 0, 0),
            cpu(2, 0, 0, 2, 0, 2),
            cpu(3, 0, 0, 3, 0, 2),
        ];
        let levels = active_levels(&cpus);
        assert!(levels.contains(&TopoLevel::Ccx));

        let tree = build_topo_tree(&cpus, &[]);
        // Socket 0 → 2 CCX → 1 core each.
        assert_eq!(tree.roots.len(), 1);
        assert_eq!(tree.roots[0].children.len(), 2);
        assert_eq!(tree.summary.ccx, 2);
    }

    #[test]
    fn caches_attach_to_matching_domain() {
        // Core {0,1} shares L1/L2; CCX {0,1,2,3} shares L3.
        let cpus = vec![
            cpu(0, 0, 0, 0, 0, 0),
            cpu(1, 0, 0, 0, 0, 0),
            cpu(2, 0, 0, 1, 0, 0),
            cpu(3, 0, 0, 1, 0, 0),
        ];
        let l2 = CpuCacheInfo {
            level: 2,
            kind: sysfs::CacheKind::Unified,
            size_kb: 512,
            shared_cpus: vec![0, 1],
        };
        let l3 = CpuCacheInfo {
            level: 3,
            kind: sysfs::CacheKind::Unified,
            size_kb: 16 * 1024,
            shared_cpus: vec![0, 1, 2, 3],
        };
        let caches: Vec<(usize, Vec<CpuCacheInfo>)> = vec![
            (0, vec![l2.clone(), l3.clone()]),
            (1, vec![l2.clone(), l3.clone()]),
            (2, vec![l3.clone()]),
            (3, vec![l3.clone()]),
        ];

        let tree = build_topo_tree(&cpus, &caches);
        let socket = &tree.roots[0];
        // L3 spans the whole socket here (CCX collapsed) → attached to socket.
        assert!(socket.caches.iter().any(|c| c.level == 3));
        // L2 attaches to the core node that owns cpus {0,1}.
        let core_with_l2 = find_node(socket, &[0, 1]).expect("core node {0,1}");
        assert!(core_with_l2.caches.iter().any(|c| c.level == 2));
    }

    fn find_node<'a>(node: &'a TopoNode, cpus: &[usize]) -> Option<&'a TopoNode> {
        if node.cpus == cpus {
            return Some(node);
        }
        node.children.iter().find_map(|c| find_node(c, cpus))
    }
}
