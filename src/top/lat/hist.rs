// Latency histogram math: log2 bucket aggregation and percentile estimation.
//
// Buckets follow the bcc/bpftrace log2 convention so operators can cross-read:
// slot `i` counts events with latency in [2^(i-1), 2^i) microseconds (slot 0 is
// [0, 1) us). This module is independent of eBPF so it can be unit-tested.

/// Number of log2 slots (matches MAX_SLOTS in the BPF programs).
pub const NUM_SLOTS: usize = 64;

/// One labelled histogram for a single sampling interval.
#[derive(Debug, Clone)]
pub struct HistSeries {
    /// Human label, e.g. "sda read", "global".
    pub label: String,
    /// Per-slot counts (log2 microsecond buckets), delta over the interval.
    pub buckets: [u64; NUM_SLOTS],
}

impl HistSeries {
    pub fn new(label: String, buckets: [u64; NUM_SLOTS]) -> Self {
        Self { label, buckets }
    }

    /// Total number of events across all slots.
    pub fn count(&self) -> u64 {
        self.buckets.iter().sum()
    }

    /// Upper bound (microseconds) of slot `i`: 2^i. Slot 0 upper bound is 1.
    pub fn slot_upper_us(slot: usize) -> u64 {
        if slot == 0 {
            1
        } else if slot >= 63 {
            u64::MAX
        } else {
            1u64 << slot
        }
    }

    /// Estimate the p-th percentile (0..100) in microseconds via cumulative
    /// distribution over the log2 buckets (bucket-granular approximation).
    pub fn percentile_us(&self, p: f64) -> u64 {
        let total = self.count();
        if total == 0 {
            return 0;
        }
        let target = (total as f64 * p / 100.0).ceil() as u64;
        let mut cum = 0u64;
        for (slot, &c) in self.buckets.iter().enumerate() {
            cum += c;
            if cum >= target {
                return Self::slot_upper_us(slot);
            }
        }
        Self::slot_upper_us(NUM_SLOTS - 1)
    }

    /// Highest non-empty slot's upper bound (approximate max), in microseconds.
    pub fn max_us(&self) -> u64 {
        for slot in (0..NUM_SLOTS).rev() {
            if self.buckets[slot] > 0 {
                return Self::slot_upper_us(slot);
            }
        }
        0
    }

    /// Render the histogram as a compact Unicode sparkline using log-scaled
    /// heights. Empty/leading/trailing zero slots beyond the data are trimmed
    /// to the [min_slot, max_slot] populated range for readability.
    pub fn sparkline(&self) -> String {
        const BARS: [char; 8] = ['▁', '▂', '▃', '▄', '▅', '▆', '▇', '█'];
        let max = self.buckets.iter().copied().max().unwrap_or(0);
        if max == 0 {
            return String::new();
        }
        // Show slots 0..=highest populated slot (capped to 40 for width).
        let hi = (0..NUM_SLOTS)
            .rev()
            .find(|&s| self.buckets[s] > 0)
            .unwrap_or(0);
        let hi = hi.min(39);
        let max_log = ((max + 1) as f64).ln();
        (0..=hi)
            .map(|s| {
                let v = self.buckets[s];
                if v == 0 {
                    BARS[0]
                } else {
                    let frac = ((v + 1) as f64).ln() / max_log;
                    let idx =
                        ((frac * (BARS.len() - 1) as f64).round() as usize).min(BARS.len() - 1);
                    BARS[idx]
                }
            })
            .collect()
    }
}

/// Format a microsecond latency value into a human-readable string.
pub fn format_latency_us(us: u64) -> String {
    if us == u64::MAX {
        "∞".to_string()
    } else if us >= 1_000_000 {
        format!("{:.1}s", us as f64 / 1_000_000.0)
    } else if us >= 1_000 {
        format!("{:.1}ms", us as f64 / 1_000.0)
    } else {
        format!("{}µs", us)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn series_from(pairs: &[(usize, u64)]) -> HistSeries {
        let mut b = [0u64; NUM_SLOTS];
        for &(slot, c) in pairs {
            b[slot] = c;
        }
        HistSeries::new("test".to_string(), b)
    }

    #[test]
    fn test_count_and_max() {
        let s = series_from(&[(3, 10), (10, 5)]);
        assert_eq!(s.count(), 15);
        assert_eq!(s.max_us(), 1 << 10);
    }

    #[test]
    fn test_percentile() {
        // 90 events at slot 3 (<=8us), 10 at slot 13 (<=8192us)
        let s = series_from(&[(3, 90), (13, 10)]);
        // p50 falls in slot 3
        assert_eq!(s.percentile_us(50.0), 1 << 3);
        // p99 falls in slot 13 (the tail)
        assert_eq!(s.percentile_us(99.0), 1 << 13);
    }

    #[test]
    fn test_empty() {
        let s = series_from(&[]);
        assert_eq!(s.count(), 0);
        assert_eq!(s.percentile_us(99.0), 0);
        assert_eq!(s.max_us(), 0);
        assert_eq!(s.sparkline(), "");
    }

    #[test]
    fn test_format_latency() {
        assert_eq!(format_latency_us(500), "500µs");
        assert_eq!(format_latency_us(1500), "1.5ms");
        assert_eq!(format_latency_us(2_000_000), "2.0s");
    }
}
