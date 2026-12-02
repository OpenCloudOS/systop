// IRQ statistics structures and file readers

use anyhow::Result;
use std::collections::HashMap;
use std::fs;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use crate::collector::zero_copy::HeapBufferReader;

/// Interrupt statistics
#[derive(Debug, Default, Clone, serde::Serialize, serde::Deserialize)]
pub struct IrqStats {
    pub counts: Vec<u64>,
    pub name: String,
}

/// SoftIRQ statistics
#[derive(Debug, Default, Clone, serde::Serialize, serde::Deserialize)]
pub struct SoftIrqStats {
    pub counts: Vec<u64>,
}

/// Optimized /proc/interrupts reader
pub fn read_interrupts() -> Result<HashMap<String, IrqStats>> {
    // /proc/interrupts can be large on many-core systems (320 CPUs → ~1.9 MB).
    // Reuse one big buffer across calls: allocating + zeroing a few MB per
    // tick (and doubling it several times) is pure overhead.
    thread_local! {
        static READER: std::cell::RefCell<HeapBufferReader> =
            std::cell::RefCell::new(HeapBufferReader::new(1 << 20));
    }
    READER.with(|r| {
        let mut reader = r.borrow_mut();
        let content = reader.read_file("/proc/interrupts")?;
        Ok(parse_interrupts(content))
    })
}

/// Pure parser for /proc/interrupts content.
pub fn parse_interrupts(content: &[u8]) -> HashMap<String, IrqStats> {
    // Pre-allocate hashmap with expected size
    let mut irq_map = HashMap::with_capacity(256);

    // Use memchr for fast line splitting
    let mut pos = 0;
    let mut line_num = 0;

    while pos < content.len() {
        // Find next newline
        let end = memchr::memchr(b'\n', &content[pos..])
            .map(|p| pos + p)
            .unwrap_or(content.len());

        // Skip header line
        if line_num == 0 {
            pos = end + 1;
            line_num += 1;
            continue;
        }

        // Process line in-place without allocation
        let line = &content[pos..end];
        if line.is_empty() {
            pos = end + 1;
            continue;
        }

        // Fast IRQ number parsing
        let mut irq_end = 0;
        while irq_end < line.len() && line[irq_end] != b':' {
            irq_end += 1;
        }
        if irq_end == 0 {
            pos = end + 1;
            continue;
        }

        // Parse counts with fast number parsing
        let mut counts = Vec::with_capacity(256);
        let mut num_start = irq_end + 1;
        while num_start < line.len() {
            while num_start < line.len() && line[num_start].is_ascii_whitespace() {
                num_start += 1;
            }

            let mut num_end = num_start;
            while num_end < line.len() && (line[num_end] == b',' || line[num_end].is_ascii_digit())
            {
                num_end += 1;
            }

            if num_start == num_end {
                break;
            }

            // Fast u64 parsing without string allocation
            let mut value: u64 = 0;
            for &c in &line[num_start..num_end] {
                if c != b',' {
                    value = value * 10 + (c - b'0') as u64;
                }
            }
            counts.push(value);

            num_start = num_end;
        }

        // Extract device name
        let name_start = num_start;
        let name = String::from_utf8_lossy(&line[name_start..])
            .trim()
            .to_string();

        if !name.is_empty() && !counts.is_empty() {
            irq_map.insert(
                String::from_utf8_lossy(&line[..irq_end]).trim().to_string(),
                IrqStats { counts, name },
            );
        }

        pos = end + 1;
        line_num += 1;
    }

    irq_map
}

/// Optimized /proc/softirqs reader
pub fn read_soft_interrupts() -> Result<HashMap<String, SoftIrqStats>> {
    let mut reader = HeapBufferReader::new(8192);
    let content = reader.read_file("/proc/softirqs")?;
    Ok(parse_softirqs(content))
}

/// Pure parser for /proc/softirqs content.
pub fn parse_softirqs(content: &[u8]) -> HashMap<String, SoftIrqStats> {
    // Pre-allocate hashmap with expected size
    let mut softirq_map = HashMap::with_capacity(32);

    // Use memchr for fast line splitting
    let mut pos = 0;

    while pos < content.len() {
        // Find next newline
        let end = memchr::memchr(b'\n', &content[pos..])
            .map(|p| pos + p)
            .unwrap_or(content.len());

        // Process line in-place without allocation
        let line = &content[pos..end];
        if line.is_empty() {
            pos = end + 1;
            continue;
        }

        // Fast softirq name parsing
        let mut name_end = 0;
        while name_end < line.len() && line[name_end] != b':' {
            name_end += 1;
        }
        if name_end == 0 {
            pos = end + 1;
            continue;
        }

        // Parse counts with fast number parsing
        let mut counts = Vec::with_capacity(256);
        let mut num_start = name_end + 1;
        while num_start < line.len() {
            while num_start < line.len() && line[num_start].is_ascii_whitespace() {
                num_start += 1;
            }

            let mut num_end = num_start;
            while num_end < line.len() && (line[num_end] == b',' || line[num_end].is_ascii_digit())
            {
                num_end += 1;
            }

            if num_start == num_end {
                break;
            }

            // Fast u64 parsing without string allocation
            let mut value: u64 = 0;
            for &c in &line[num_start..num_end] {
                if c != b',' {
                    value = value * 10 + (c - b'0') as u64;
                }
            }
            counts.push(value);

            num_start = num_end;
        }

        // Extract softirq name
        let name = String::from_utf8_lossy(&line[..name_end])
            .trim()
            .to_string();

        if !name.is_empty() && !counts.is_empty() {
            softirq_map.insert(name, SoftIrqStats { counts });
        }

        pos = end + 1;
    }

    softirq_map
}

/// Calculate delta between two IRQ readings
pub fn calculate_delta(
    old: &HashMap<String, IrqStats>,
    new: &HashMap<String, IrqStats>,
    cpu_filter: Option<&[usize]>,
) -> Vec<(String, u64)> {
    let mut deltas = Vec::new();
    for (irq, new_stats) in new {
        // On the first reading there is no baseline for this IRQ. Report a 0
        // delta instead of dropping the entry, so the table still lists every
        // interrupt (with zero deltas) rather than appearing empty.
        let delta: u64 = match old.get(irq) {
            Some(old_stats) => match cpu_filter {
                Some(cpus) => cpus
                    .iter()
                    .filter_map(|&cpu| {
                        let n = new_stats.counts.get(cpu)?;
                        let o = old_stats.counts.get(cpu)?;
                        Some(n.saturating_sub(*o))
                    })
                    .sum(),
                None => new_stats
                    .counts
                    .iter()
                    .zip(old_stats.counts.iter())
                    .map(|(n, o)| n.saturating_sub(*o))
                    .sum(),
            },
            None => 0,
        };
        deltas.push((irq.clone(), delta));
    }
    deltas
}

/// Calculate delta between two SoftIRQ readings
pub fn calculate_softirq_delta(
    old: &HashMap<String, SoftIrqStats>,
    new: &HashMap<String, SoftIrqStats>,
    cpu_filter: Option<&[usize]>,
) -> Vec<(String, u64)> {
    let mut deltas = Vec::new();
    for (softirq, new_stats) in new {
        // Same baseline handling as `calculate_delta`: no previous reading
        // means a 0 delta, not a missing row.
        let delta: u64 = match old.get(softirq) {
            Some(old_stats) => match cpu_filter {
                Some(cpus) => cpus
                    .iter()
                    .filter_map(|&cpu| {
                        let n = new_stats.counts.get(cpu)?;
                        let o = old_stats.counts.get(cpu)?;
                        Some(n.saturating_sub(*o))
                    })
                    .sum(),
                None => new_stats
                    .counts
                    .iter()
                    .zip(old_stats.counts.iter())
                    .map(|(n, o)| n.saturating_sub(*o))
                    .sum(),
            },
            None => 0,
        };
        deltas.push((softirq.clone(), delta));
    }
    deltas
}

/// Cache for the IRQ affinity maps.
///
/// `smp_affinity_list` / `effective_affinity_list` only change when an IRQ is
/// re-balanced, but reading them costs **two file reads per IRQ directory**
/// (~1000 reads on a 320-CPU host, measured ~9 ms/tick). Refresh on demand
/// with a TTL instead of every tick.
pub struct AffinityCache {
    smp: HashMap<String, String>,
    effective: HashMap<String, String>,
    updated: Option<Instant>,
    ttl: Duration,
}

impl AffinityCache {
    pub fn new(ttl: Duration) -> Self {
        Self {
            smp: HashMap::new(),
            effective: HashMap::new(),
            updated: None,
            ttl,
        }
    }

    /// Refresh both maps when they are missing or older than the TTL.
    /// Returns `true` when new data was read.
    pub fn refresh_if_stale(&mut self) -> bool {
        let stale = match self.updated {
            None => true,
            Some(t) => t.elapsed() >= self.ttl,
        };
        if !stale {
            return false;
        }
        self.smp = get_affinity_map();
        self.effective = get_effective_affinity_map();
        self.updated = Some(Instant::now());
        true
    }

    pub fn smp(&self) -> &HashMap<String, String> {
        &self.smp
    }

    pub fn effective(&self) -> &HashMap<String, String> {
        &self.effective
    }
}

/// Get affinity mapping for all IRQs using ZeroCopyReader
pub fn get_affinity_map() -> HashMap<String, String> {
    let irq_dir = PathBuf::from("/proc/irq");
    let mut affinity_map = HashMap::new();
    let mut reader = crate::collector::zero_copy::ZeroCopyReader::new();

    if let Ok(entries) = fs::read_dir(irq_dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            if let Some(irq) = path.file_name().and_then(|n| n.to_str()) {
                let affinity_path = path.join("smp_affinity_list");
                let affinity_path_str = affinity_path.to_string_lossy();
                if let Ok(affinity) = reader.read_file(&affinity_path_str) {
                    affinity_map.insert(irq.to_string(), affinity.trim().to_string());
                }
            }
        }
    }
    affinity_map
}

/// Get effective affinity mapping for all IRQs using ZeroCopyReader
pub fn get_effective_affinity_map() -> HashMap<String, String> {
    let irq_dir = PathBuf::from("/proc/irq");
    let mut affinity_map = HashMap::new();
    let mut reader = crate::collector::zero_copy::ZeroCopyReader::new();

    if let Ok(entries) = fs::read_dir(irq_dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            if let Some(irq) = path.file_name().and_then(|n| n.to_str()) {
                let affinity_path = path.join("effective_affinity_list");
                let affinity_path_str = affinity_path.to_string_lossy();
                if let Ok(affinity) = reader.read_file(&affinity_path_str) {
                    affinity_map.insert(irq.trim().to_string(), affinity.trim().to_string());
                }
            }
        }
    }
    affinity_map
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn affinity_cache_only_refreshes_when_stale() {
        let mut cache = AffinityCache::new(Duration::from_secs(30));
        // No data yet -> must read.
        assert!(cache.refresh_if_stale());
        // Fresh -> the next tick reuses the maps.
        assert!(!cache.refresh_if_stale());
    }

    #[test]
    fn parse_interrupts_counts_and_name() {
        let content = b"           CPU0       CPU1\n\
                          0:        100         50   IO-APIC   2-edge      timer\n\
                         16:       1000       2000   PCI-MSI   eth0\n";
        let map = parse_interrupts(content);
        let timer = map.get("0").expect("irq 0");
        assert_eq!(timer.counts, vec![100, 50]);
        assert!(timer.name.contains("timer"));
        let eth = map.get("16").expect("irq 16");
        assert_eq!(eth.counts, vec![1000, 2000]);
        assert!(eth.name.contains("eth0"));
    }

    #[test]
    fn parse_interrupts_handles_thousands_separators() {
        // Some kernels print comma-grouped counts.
        let content = b"      CPU0\n  24:    1,234,567   PCI-MSI   nvme0q1\n";
        let map = parse_interrupts(content);
        assert_eq!(map.get("24").unwrap().counts, vec![1_234_567]);
    }

    #[test]
    fn parse_softirqs_basic() {
        let content = b"                CPU0       CPU1\n\
                          TIMER:        10         20\n\
                          NET_RX:        5          7\n";
        let map = parse_softirqs(content);
        assert_eq!(map.get("TIMER").unwrap().counts, vec![10, 20]);
        assert_eq!(map.get("NET_RX").unwrap().counts, vec![5, 7]);
    }

    #[test]
    fn delta_sums_all_cpus_and_saturates() {
        let mut old = HashMap::new();
        old.insert(
            "16".to_string(),
            IrqStats {
                counts: vec![100, 200],
                name: "eth0".into(),
            },
        );
        let mut new = HashMap::new();
        new.insert(
            "16".to_string(),
            IrqStats {
                counts: vec![150, 180], // cpu1 went backwards → saturates to 0
                name: "eth0".into(),
            },
        );
        let d = calculate_delta(&old, &new, None);
        assert_eq!(d, vec![("16".to_string(), 50)]);
    }

    #[test]
    fn delta_respects_cpu_filter() {
        let mut old = HashMap::new();
        old.insert(
            "16".to_string(),
            IrqStats {
                counts: vec![10, 20, 30],
                name: "eth0".into(),
            },
        );
        let mut new = HashMap::new();
        new.insert(
            "16".to_string(),
            IrqStats {
                counts: vec![15, 40, 90],
                name: "eth0".into(),
            },
        );
        // Only count CPU2: 90-30 = 60
        let d = calculate_delta(&old, &new, Some(&[2]));
        assert_eq!(d, vec![("16".to_string(), 60)]);
    }

    #[test]
    fn delta_reports_zero_for_irqs_absent_in_old() {
        let old = HashMap::new();
        let mut new = HashMap::new();
        new.insert(
            "99".to_string(),
            IrqStats {
                counts: vec![5],
                name: "x".into(),
            },
        );
        // No baseline yet: the IRQ is still listed, with a 0 delta, so the
        // table is populated on the very first sample instead of looking empty.
        assert_eq!(
            calculate_delta(&old, &new, None),
            vec![("99".to_string(), 0u64)]
        );
    }
}
