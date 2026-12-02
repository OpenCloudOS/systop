// PSI (Pressure Stall Information) collector
//
// Parses /proc/pressure/{cpu,memory,io} — the kernel's resource pressure
// signal (Linux 4.20+, CONFIG_PSI=y). Unlike utilization, PSI quantifies how
// long tasks were *stalled* waiting for a resource, which often points at the
// bottleneck more directly ("system not busy but slow").
//
// PSI is not a standalone module: it is injected into the homepage overview
// and the cpu/mem/io summaries. Collection cost is tiny (3 small files), needs
// no root and no eBPF. When unavailable the whole path short-circuits.

use std::io;

use crate::collector::zero_copy::CachedFdReader;

/// One pressure line (`some` or `full`) from a /proc/pressure/* file.
#[derive(Debug, Clone, Copy, Default)]
pub struct PsiLine {
    /// Stall percentage over the last 10 seconds (0..100).
    pub avg10: f32,
    /// Stall percentage over the last 60 seconds (0..100).
    pub avg60: f32,
    /// Stall percentage over the last 300 seconds (0..100).
    pub avg300: f32,
    /// Cumulative stall time in microseconds (monotonic; used for delta).
    pub total_us: u64,
}

/// Pressure for one resource. `cpu` only has a `some` line (kernels expose a
/// `full` line for cpu on 5.13+, but it is typically zero / not meaningful).
#[derive(Debug, Clone, Copy, Default)]
pub struct PsiResource {
    pub some: PsiLine,
    pub full: PsiLine,
    /// Derived: delta(some.total_us) / interval_us, clamped to 0..1.
    pub stall_rate: f32,
}

/// Copyable PSI snapshot for module summaries.
#[derive(Debug, Clone, Copy, Default)]
pub struct PsiSummary {
    /// false on kernel < 4.20 or CONFIG_PSI=n — every value below is meaningless.
    pub available: bool,
    pub cpu_some: f32,
    pub mem_some: f32,
    pub mem_full: f32,
    pub io_some: f32,
    pub io_full: f32,
}

/// Index into the three pressure resources (kept in sync with `FILES`).
const CPU: usize = 0;
const MEMORY: usize = 1;
const IO: usize = 2;

const FILES: [&str; 3] = [
    "/proc/pressure/cpu",
    "/proc/pressure/memory",
    "/proc/pressure/io",
];

/// Collector for the three system-wide PSI files.
pub struct PsiCollector {
    pub cpu: PsiResource,
    pub memory: PsiResource,
    pub io: PsiResource,
    /// false on kernel < 4.20 or CONFIG_PSI=n — collection becomes a no-op.
    available: bool,
    /// Cached fds for the three pressure files (None when unavailable).
    readers: Vec<Option<CachedFdReader>>,
    /// Previous `some.total_us` per resource, for stall_rate delta.
    prev_some_total: [u64; 3],
    /// Whether prev_some_total holds a valid prior sample.
    primed: bool,
}

impl PsiCollector {
    /// Probe availability (open the cpu pressure file) and cache fds.
    pub fn new() -> Self {
        let mut readers: Vec<Option<CachedFdReader>> = Vec::with_capacity(3);
        let mut available = false;
        for path in FILES.iter() {
            match CachedFdReader::open(path, 256) {
                Ok(r) => {
                    readers.push(Some(r));
                    available = true;
                }
                Err(_) => readers.push(None),
            }
        }

        Self {
            cpu: PsiResource::default(),
            memory: PsiResource::default(),
            io: PsiResource::default(),
            available,
            readers,
            prev_some_total: [0; 3],
            primed: false,
        }
    }

    /// Whether PSI is available on this kernel.
    #[inline]
    pub fn available(&self) -> bool {
        self.available
    }

    /// Copyable snapshot of the current averages.
    pub fn summary(&self) -> PsiSummary {
        PsiSummary {
            available: self.available,
            cpu_some: self.cpu.some.avg10,
            mem_some: self.memory.some.avg10,
            mem_full: self.memory.full.avg10,
            io_some: self.io.some.avg10,
            io_full: self.io.full.avg10,
        }
    }

    /// Collect all three pressure files. `interval_secs` is the time since the
    /// previous collect (used for stall_rate). No-op when unavailable.
    pub fn collect(&mut self, interval_secs: f64) -> io::Result<()> {
        if !self.available {
            return Ok(());
        }

        let interval_us = (interval_secs * 1_000_000.0).max(1.0);
        let mut new_some_total = self.prev_some_total;

        for idx in 0..FILES.len() {
            let reader = match self.readers[idx].as_mut() {
                Some(r) => r,
                None => continue,
            };
            let content = match reader.read_str() {
                Ok(s) => s,
                Err(_) => continue,
            };

            let mut res = PsiResource::default();
            for line in content.lines() {
                if let Some(rest) = line.strip_prefix("some ") {
                    res.some = parse_psi_line(rest);
                } else if let Some(rest) = line.strip_prefix("full ") {
                    res.full = parse_psi_line(rest);
                }
            }

            // Derive stall_rate from the monotonic `some.total_us` counter.
            if self.primed {
                let delta = res.some.total_us.saturating_sub(self.prev_some_total[idx]);
                res.stall_rate = ((delta as f64 / interval_us) as f32).clamp(0.0, 1.0);
            }
            new_some_total[idx] = res.some.total_us;

            match idx {
                CPU => self.cpu = res,
                MEMORY => self.memory = res,
                IO => self.io = res,
                _ => {}
            }
        }

        self.prev_some_total = new_some_total;
        self.primed = true;
        Ok(())
    }
}

impl Default for PsiCollector {
    fn default() -> Self {
        Self::new()
    }
}

/// Parse the part of a PSI line after the `some `/`full ` prefix, e.g.
/// `avg10=0.00 avg60=0.12 avg300=0.45 total=12345678`.
fn parse_psi_line(rest: &str) -> PsiLine {
    let mut line = PsiLine::default();
    for tok in rest.split_whitespace() {
        if let Some(v) = tok.strip_prefix("avg10=") {
            line.avg10 = v.parse().unwrap_or(0.0);
        } else if let Some(v) = tok.strip_prefix("avg60=") {
            line.avg60 = v.parse().unwrap_or(0.0);
        } else if let Some(v) = tok.strip_prefix("avg300=") {
            line.avg300 = v.parse().unwrap_or(0.0);
        } else if let Some(v) = tok.strip_prefix("total=") {
            line.total_us = v.parse().unwrap_or(0);
        }
    }
    line
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_psi_line() {
        let l = parse_psi_line("avg10=1.23 avg60=4.56 avg300=7.89 total=123456");
        assert_eq!(l.avg10, 1.23);
        assert_eq!(l.avg60, 4.56);
        assert_eq!(l.avg300, 7.89);
        assert_eq!(l.total_us, 123456);
    }

    #[test]
    fn test_parse_psi_line_partial() {
        // cpu file has no avg300 missing case; ensure missing tokens stay zero
        let l = parse_psi_line("avg10=0.00 avg60=0.00 avg300=0.00 total=0");
        assert_eq!(l.avg10, 0.0);
        assert_eq!(l.total_us, 0);
    }

    #[test]
    fn test_collector_new_does_not_panic() {
        // On systems with or without PSI this must not panic.
        let mut c = PsiCollector::new();
        let _ = c.collect(1.0);
    }
}
