// CPU monitoring - data collector
//
// Optimized CPU statistics collection using pread() and pre-allocated buffers.
// Supports per-CPU usage, frequency, and topology information.

use std::io;

use serde::{Deserialize, Serialize};

use crate::collector::procfs::parse_proc_stat_bytes;
use crate::collector::sysfs::{
    CpuTopology, detect_online_cpu_count, read_cpu_freq, read_cpu_topology,
};
use crate::collector::zero_copy::HeapBufferReader;
use crate::collector::zero_copy::ZeroCopyReader;

/// Raw CPU time counters from /proc/stat
#[derive(Debug, Clone, Default)]
pub struct CpuStat {
    pub cpu_id: usize,
    pub user: u64,
    pub nice: u64,
    pub system: u64,
    pub idle: u64,
    pub iowait: u64,
    pub irq: u64,
    pub softirq: u64,
    pub steal: u64,
    pub guest: u64,
    pub guest_nice: u64,
}

impl CpuStat {
    /// Total CPU time, consistent with top/htop.
    /// Note: guest and guest_nice are already included in user and nice by the kernel,
    /// so they must NOT be added again here.
    #[inline]
    fn total(&self) -> u64 {
        self.user
            + self.nice
            + self.system
            + self.idle
            + self.iowait
            + self.irq
            + self.softirq
            + self.steal
    }

    /// Time spent doing anything but idling, i.e. `100% - %id` in top's terms.
    ///
    /// Like top, iowait counts as *used*: top's per-state line sums to 100%
    /// with `wa` as its own entry, so the complementary utilization figure
    /// (100 − %id) includes it. `iowait` is still reported separately for
    /// anyone who wants it broken out.
    #[inline]
    fn busy(&self) -> u64 {
        self.total() - self.idle
    }
}

/// Computed CPU usage percentages
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct CpuUsage {
    pub cpu_id: usize,
    pub total: f64,
    pub user: f64,
    pub nice: f64,
    pub system: f64,
    pub irq: f64,
    pub softirq: f64,
    pub iowait: f64,
    pub steal: f64,
    pub guest: f64,
    pub guest_nice: f64,
    pub idle: f64,
    // Extended info
    pub freq_mhz: f64,
    pub max_freq_mhz: f64,
    pub topology: Option<CpuTopologyInfo>,
}

/// CPU topology summary
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct CpuTopologyInfo {
    pub socket_id: usize,
    pub core_id: usize,
    pub numa_node: usize,
    pub online: bool,
}

/// CPU data collector using optimized file reading
pub struct CpuCollector {
    reader: HeapBufferReader,
    freq_reader: ZeroCopyReader,
    prev_stats: Vec<CpuStat>,
    cpu_count: usize,
    topologies: Vec<CpuTopology>,
    // Pre-allocated output buffer
    usages: Vec<CpuUsage>,
}

impl CpuCollector {
    pub fn new() -> io::Result<Self> {
        let cpu_count = detect_online_cpu_count()?;
        let topologies = Self::load_topologies(cpu_count);

        Ok(Self {
            // A cpuN line with 10-digit counters is ~110 bytes; leave room
            // for the first non-cpu line that terminates the CPU section.
            reader: HeapBufferReader::new((cpu_count * 160).max(16384)),
            freq_reader: ZeroCopyReader::new(),
            prev_stats: Vec::with_capacity(cpu_count),
            cpu_count,
            topologies,
            usages: Vec::with_capacity(cpu_count),
        })
    }

    fn load_topologies(cpu_count: usize) -> Vec<CpuTopology> {
        let mut reader = ZeroCopyReader::new();
        let mut topos = Vec::with_capacity(cpu_count);
        for cpu_id in 0..cpu_count {
            match read_cpu_topology(&mut reader, cpu_id) {
                Ok(topo) => topos.push(topo),
                Err(_) => break,
            }
        }
        topos
    }

    /// Read CPU stats using pread for zero-copy
    fn read_stats(&mut self) -> io::Result<Vec<CpuStat>> {
        self.read_stats_from("/proc/stat")
    }

    /// Retry with a larger buffer until the whole `cpuN` section fits.
    /// Stops at the first non-cpu line so the huge `intr` line is never read.
    fn read_stats_from(&mut self, path: &str) -> io::Result<Vec<CpuStat>> {
        const MAX_STAT_BYTES: usize = 4 * 1024 * 1024;
        loop {
            let cap = self.reader.capacity();
            let content = self.reader.pread_file(path)?;
            if content.len() < cap || stat_cpu_section_complete(content) || cap >= MAX_STAT_BYTES {
                return Ok(parse_cpu_stats(content));
            }
            self.reader.grow();
        }
    }

    /// Read CPU frequency for a given CPU
    fn read_freq(&mut self, cpu_id: usize) -> (f64, f64) {
        match read_cpu_freq(&mut self.freq_reader, cpu_id) {
            Ok(info) => (
                info.cur_freq_khz as f64 / 1000.0,
                info.max_freq_khz as f64 / 1000.0,
            ),
            Err(_) => (0.0, 0.0),
        }
    }

    /// Collect CPU data: usage + frequency + topology
    pub fn collect(&mut self) -> io::Result<&[CpuUsage]> {
        let curr_stats = self.read_stats()?;

        if self.prev_stats.is_empty() {
            self.prev_stats = curr_stats;
            self.usages.clear();
            return Ok(&self.usages);
        }

        self.usages.clear();

        // Compute usages from deltas (no &mut self borrow needed here)
        let prev = &self.prev_stats;
        let topologies = &self.topologies;
        let mut usages: Vec<CpuUsage> = Vec::with_capacity(curr_stats.len());

        for (curr, prev) in curr_stats.iter().zip(prev.iter()) {
            let mut usage = compute_cpu_usage(prev, curr);

            // Add topology info (no &mut self needed)
            if let Some(topo) = topologies.get(curr.cpu_id) {
                usage.topology = Some(CpuTopologyInfo {
                    socket_id: topo.physical_package_id,
                    core_id: topo.core_id,
                    numa_node: topo.numa_node,
                    online: topo.online,
                });
            }

            usages.push(usage);
        }

        // Now add frequency info (needs &mut self for freq_reader)
        for usage in &mut usages {
            let (cur_freq, max_freq) = self.read_freq(usage.cpu_id);
            usage.freq_mhz = cur_freq;
            usage.max_freq_mhz = max_freq;
        }

        self.prev_stats = curr_stats;
        self.usages = usages;
        Ok(&self.usages)
    }

    pub fn cpu_count(&self) -> usize {
        self.cpu_count
    }
}

/// Map raw /proc/stat counters into per-CPU `CpuStat` snapshots (pure).
fn parse_cpu_stats(content: &[u8]) -> Vec<CpuStat> {
    parse_proc_stat_bytes(content)
        .into_iter()
        .map(|(cpu_id, v)| CpuStat {
            cpu_id,
            user: v[0],
            nice: v[1],
            system: v[2],
            idle: v[3],
            iowait: v[4],
            irq: v[5],
            softirq: v[6],
            steal: v[7],
            guest: v[8],
            guest_nice: v[9],
        })
        .collect()
}

/// True once the first line after the `cpuN` block is present.
fn stat_cpu_section_complete(content: &[u8]) -> bool {
    content
        .split(|&b| b == b'\n')
        .any(|line| !line.is_empty() && !line.starts_with(b"cpu"))
}

/// Compute usage percentages from two raw snapshots of the same CPU (pure).
///
/// Topology and frequency are I/O-derived and added by the caller; this
/// function only does the delta arithmetic so it can be tested in isolation.
fn compute_cpu_usage(prev: &CpuStat, curr: &CpuStat) -> CpuUsage {
    let total_delta = curr.total().saturating_sub(prev.total()) as f64;
    if total_delta == 0.0 {
        return CpuUsage {
            cpu_id: curr.cpu_id,
            ..Default::default()
        };
    }
    let pct = |c: u64, p: u64| (c.saturating_sub(p) as f64 / total_delta) * 100.0;
    CpuUsage {
        cpu_id: curr.cpu_id,
        // Same convention as `top`: `us`/`ni` are the raw user/nice fields,
        // **including** the guest time the kernel folds into them. Verified
        // against top on a KVM host (us = Δuser / Δtotal, e.g. 17.9% where
        // Δ(user−guest)/Δtotal would be 8.6%). `guest`/`guest_nice` below are
        // the in-guest subset of user/nice, not an extra state on top of it.
        user: pct(curr.user, prev.user),
        nice: pct(curr.nice, prev.nice),
        system: pct(curr.system, prev.system),
        irq: pct(curr.irq, prev.irq),
        softirq: pct(curr.softirq, prev.softirq),
        iowait: pct(curr.iowait, prev.iowait),
        steal: pct(curr.steal, prev.steal),
        guest: pct(curr.guest, prev.guest),
        guest_nice: pct(curr.guest_nice, prev.guest_nice),
        idle: pct(curr.idle, prev.idle),
        total: pct(curr.busy(), prev.busy()),
        ..Default::default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_cpu_stats_maps_fields_and_skips_aggregate() {
        let content = b"cpu  1 1 1 1 1 1 1 1 1 1\n\
                        cpu0 1 2 3 4 5 6 7 8 9 10\n\
                        cpu1 11 12 13 14 15 16 17 18 19 20\n";
        let stats = parse_cpu_stats(content);
        assert_eq!(stats.len(), 2);
        assert_eq!(stats[0].cpu_id, 0);
        assert_eq!(stats[0].user, 1);
        assert_eq!(stats[0].guest_nice, 10);
        assert_eq!(stats[1].cpu_id, 1);
        assert_eq!(stats[1].system, 13);
    }

    #[test]
    fn cpu_section_completion_needs_a_non_cpu_line() {
        assert!(!stat_cpu_section_complete(b"cpu  1 1\ncpu0 1 1\n"));
        assert!(stat_cpu_section_complete(b"cpu  1 1\ncpu0 1 1\nintr 1 2\n"));
    }

    #[test]
    fn stat_reader_covers_large_cpu_counts_beyond_the_initial_buffer() {
        for cpus in [384usize, 1024] {
            let mut content = Vec::new();
            content.extend_from_slice(b"cpu  1 1 1 1 1 1 1 1 1 1\n");
            for id in 0..cpus {
                content.extend_from_slice(
                    format!("cpu{id} 1234567890 0 1234567890 1234567890 0 0 0 0 0 0\n").as_bytes(),
                );
            }
            let cpu_section_len = content.len();
            // Simulate the wide `intr` line of a many-CPU host without making
            // the reader pull the whole file into its buffer.
            content.extend_from_slice(b"intr ");
            content.extend(std::iter::repeat_n(b'1', 200_000));
            content.extend_from_slice(b"\nctxt 5\n");
            let path = format!(
                "{}/target/cpu-stat-{cpus}-test.dat",
                env!("CARGO_MANIFEST_DIR")
            );
            std::fs::write(&path, &content).expect("write synthetic stat");

            let mut c = CpuCollector {
                reader: HeapBufferReader::new(8192),
                freq_reader: ZeroCopyReader::new(),
                prev_stats: Vec::new(),
                cpu_count: cpus,
                topologies: Vec::new(),
                usages: Vec::new(),
            };
            let stats = c
                .read_stats_from(&path)
                .unwrap_or_else(|e| panic!("{cpus} CPUs: {e}"));
            let capacity = c.reader.capacity();
            let _ = std::fs::remove_file(&path);

            assert_eq!(stats.len(), cpus, "{cpus} CPU lines were truncated");
            assert_eq!(stats.last().unwrap().cpu_id, cpus - 1);
            assert!(
                capacity >= cpu_section_len,
                "{cpus} CPUs: cap={capacity}, section={cpu_section_len}"
            );
            assert!(
                capacity < content.len(),
                "{cpus} CPUs: the full intr line must not be buffered: cap={capacity}"
            );
            assert!(
                (cpus * 160).max(16384) >= cpu_section_len,
                "{cpus} CPUs: initial buffer formula is too small"
            );
        }
    }

    #[test]
    fn usage_is_zero_when_no_delta() {
        let s = CpuStat {
            cpu_id: 3,
            user: 100,
            idle: 200,
            ..Default::default()
        };
        let u = compute_cpu_usage(&s, &s);
        assert_eq!(u.cpu_id, 3);
        assert_eq!(u.total, 0.0);
        assert_eq!(u.user, 0.0);
    }

    #[test]
    fn usage_half_busy_half_idle() {
        // total delta = 100: 50 system (busy), 50 idle.
        let prev = CpuStat::default();
        let curr = CpuStat {
            system: 50,
            idle: 50,
            ..Default::default()
        };
        let u = compute_cpu_usage(&prev, &curr);
        assert!((u.system - 50.0).abs() < 1e-9);
        assert!((u.idle - 50.0).abs() < 1e-9);
        // busy excludes idle → total == system here.
        assert!((u.total - 50.0).abs() < 1e-9);
    }

    #[test]
    fn usage_counts_guest_as_part_of_user_like_top() {
        // Kernel folds guest into user. delta user=100 of which guest=100.
        // top reports us = Δuser / Δtotal (guest included); guest is the
        // in-guest subset shown alongside, not a state on top of us.
        let prev = CpuStat::default();
        let curr = CpuStat {
            user: 100,
            guest: 100,
            idle: 100,
            ..Default::default()
        };
        // total = user+idle = 200 (guest already inside user, not re-added).
        let u = compute_cpu_usage(&prev, &curr);
        assert!((u.user - 50.0).abs() < 1e-9, "user={}", u.user);
        assert!((u.guest - 50.0).abs() < 1e-9, "guest={}", u.guest);
        assert!((u.idle - 50.0).abs() < 1e-9, "idle={}", u.idle);
        // guest must not push busy above the real work: busy = 100 of 200.
        assert!((u.total - 50.0).abs() < 1e-9, "total={}", u.total);
    }

    #[test]
    fn usage_counts_iowait_as_busy_like_top() {
        // top's 100% - %id includes iowait, so an all-iowait CPU is 100% used.
        let prev = CpuStat::default();
        let curr = CpuStat {
            iowait: 100,
            ..Default::default()
        };
        let u = compute_cpu_usage(&prev, &curr);
        assert!((u.iowait - 100.0).abs() < 1e-9);
        assert!((u.idle - 0.0).abs() < 1e-9);
        assert!((u.total - 100.0).abs() < 1e-9, "total={}", u.total);
    }

    #[test]
    fn usage_busy_is_the_complement_of_idle() {
        // busy + idle == 100% regardless of how the busy time splits.
        let prev = CpuStat::default();
        let curr = CpuStat {
            user: 30,
            system: 10,
            irq: 5,
            iowait: 5,
            idle: 50,
            ..Default::default()
        };
        let u = compute_cpu_usage(&prev, &curr);
        assert!((u.idle - 50.0).abs() < 1e-9);
        assert!((u.total + u.idle - 100.0).abs() < 1e-9, "total={}", u.total);
    }
}
