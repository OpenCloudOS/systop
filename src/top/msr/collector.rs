// CPU performance-counter (MSR/PMC) collector — platform-independent core.
//
// All architecture-specific decisions (which perf events to open, what to
// call them, how FE/BE stalls are derived) live in `./platform/`. This file
// only opens the described event groups, diffs raw counters over the real
// wall-clock interval, and publishes metrics/availability/labels.

use std::collections::VecDeque;

use crate::collector::msr::{
    CpuModelInfo, PerfEventGroup, detect_cpu_model, is_perf_event_available,
};
use crate::collector::sysfs::parse_cpu_list;

use super::platform::{PlatformInfo, PlatformSpec, RawDeltas, detect, slot};

/// Maximum history points for sparklines
const MAX_HISTORY: usize = 60;

/// Reserve this many fds for the rest of the process when budgeting PMU
/// groups. A 384-CPU host opens several thousand group fds.
const FD_RESERVE: usize = 256;

/// Raise RLIMIT_NOFILE to the hard limit and return the resulting soft limit.
/// perf_event_open needs one fd per event per CPU; 384 CPUs x 12 events is
/// ~4600 fds, far above the usual 1024 soft limit.
fn raise_nofile() -> usize {
    unsafe {
        let mut rl: libc::rlimit = std::mem::zeroed();
        if libc::getrlimit(libc::RLIMIT_NOFILE, &mut rl) == 0 {
            rl.rlim_cur = rl.rlim_max;
            let _ = libc::setrlimit(libc::RLIMIT_NOFILE, &rl);
            let mut after: libc::rlimit = std::mem::zeroed();
            if libc::getrlimit(libc::RLIMIT_NOFILE, &mut after) == 0 {
                return after.rlim_cur as usize;
            }
        }
    }
    1024
}

/// Per-CPU raw counters, addressed by `platform::slot` indices.
///
/// The naming of each slot is a platform concern: on arm64 slot 4/5 hold
/// native last-level-cache events, while on x86 they hold generic LLC events.
#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
pub struct CpuPmcRaw {
    pub values: [u64; slot::COUNT],
}

impl CpuPmcRaw {
    #[inline]
    pub fn get(&self, s: usize) -> u64 {
        self.values.get(s).copied().unwrap_or(0)
    }

    #[inline]
    pub fn set(&mut self, s: usize, v: u64) {
        if s < slot::COUNT {
            self.values[s] = v;
        }
    }

    pub fn delta_array(curr: &Self, prev: &Self) -> [u64; slot::COUNT] {
        let mut out = [0u64; slot::COUNT];
        for (i, v) in out.iter_mut().enumerate() {
            *v = curr.get(i).saturating_sub(prev.get(i));
        }
        out
    }
}

/// Per-CPU derived performance metrics (rates per second)
#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
pub struct CpuPmcMetrics {
    pub cpu_id: usize,
    /// Instructions Per Cycle
    pub ipc: f64,
    /// Cycles per second (Hz equivalent of active cycles)
    pub cycles_per_sec: f64,
    /// Instructions per second
    pub instructions_per_sec: f64,
    /// LLC (last-level cache) miss rate as percentage of references
    pub llc_miss_rate: f64,
    /// LLC misses per second
    pub llc_miss_per_sec: f64,
    /// LLC references per second
    pub llc_ref_per_sec: f64,
    /// L1 data cache misses per second
    pub l1d_miss_per_sec: f64,
    /// Branch miss rate as percentage of total branches
    pub branch_miss_rate: f64,
    /// Branch misses per second
    pub branch_miss_per_sec: f64,
    /// Branch instructions per second
    pub branch_per_sec: f64,
    /// DTLB misses per second
    pub dtlb_miss_per_sec: f64,
    /// ITLB misses per second
    pub itlb_miss_per_sec: f64,
    /// L1 instruction cache misses per second
    pub l1i_miss_per_sec: f64,
    /// Frontend stalled cycles percentage
    pub stalled_frontend_pct: f64,
    /// Backend stalled cycles percentage
    pub stalled_backend_pct: f64,
    /// Whether FE/BE stall metrics are supported on this CPU.
    /// Intel: TopDown L1 (slots model). AMD: Zen TopDown L1
    /// (No_Dispatch_per_Slot reasons). Otherwise: generic stalled-cycles.
    pub stalled_supported: bool,
    /// Whether data is valid (perf_event read succeeded)
    pub valid: bool,
}

/// System-wide PMC summary (aggregated from all CPUs)
#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
pub struct PmcSummary {
    pub total_cpus: usize,
    pub active_cpus: usize, // CPUs with valid data
    pub avg_ipc: f64,
    pub total_instructions_per_sec: f64,
    pub total_cycles_per_sec: f64,
    pub avg_llc_miss_rate: f64,
    pub total_llc_miss_per_sec: f64,
    pub avg_branch_miss_rate: f64,
    pub total_branch_miss_per_sec: f64,
    pub avg_l1d_miss_per_sec: f64,
    pub avg_dtlb_miss_per_sec: f64,
    pub avg_itlb_miss_per_sec: f64,
    pub avg_stalled_frontend_pct: f64,
    pub avg_stalled_backend_pct: f64,
    /// Whether stalled-cycles events are supported on any CPU
    pub stalled_supported: bool,
}

/// Data source availability status
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum PmcSource {
    /// Using perf_event_open (preferred)
    PerfEvent,
    /// Using /dev/cpu/N/msr (fallback)
    MsrDirect,
    /// No PMC access available
    Unavailable,
}

impl PmcSource {
    pub fn label(&self) -> &str {
        match self {
            PmcSource::PerfEvent => "perf_event",
            PmcSource::MsrDirect => "/dev/msr",
            PmcSource::Unavailable => "unavailable",
        }
    }

    pub fn is_available(&self) -> bool {
        !matches!(self, PmcSource::Unavailable)
    }
}

/// Bitmask of raw slots actually opened on at least one CPU. A perf event
/// group can lose individual members (or fail entirely) when the PMU does not
/// implement an event, so the view must not render those metrics as a
/// measured zero.
///
/// Slot indices are the semantic `platform::slot` values; their names and
/// meaning come from the active `PlatformSpec`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct PmcAvailability(u32);

impl PmcAvailability {
    /// Legacy recordings carry no availability word: keep their old behaviour.
    pub fn legacy() -> Self {
        Self((1u32 << slot::COUNT) - 1)
    }

    pub fn mark(&mut self, slot_idx: usize) {
        if slot_idx < slot::COUNT {
            self.0 |= 1 << slot_idx;
        }
    }

    pub fn has(self, slot_idx: usize) -> bool {
        slot_idx < slot::COUNT && self.0 & (1 << slot_idx) != 0
    }

    pub fn any(self) -> bool {
        self.0 != 0
    }

    pub fn pipeline(self) -> bool {
        self.has(slot::CYCLES) && self.has(slot::INSTRUCTIONS)
    }

    /// Last-level / cache rate denominators (whatever the platform calls them).
    pub fn ll(self) -> bool {
        self.has(slot::LL_REF) && self.has(slot::LL_MISS)
    }

    pub fn branch(self) -> bool {
        self.has(slot::BRANCH) && self.has(slot::BRANCH_MISS)
    }

    pub fn stalled(self) -> bool {
        self.has(slot::STALL_FE) && self.has(slot::STALL_BE)
    }

    pub fn l1d(self) -> bool {
        self.has(slot::L1D_MISS)
    }

    pub fn dtlb(self) -> bool {
        self.has(slot::DTLB_MISS)
    }

    pub fn itlb(self) -> bool {
        self.has(slot::ITLB_MISS)
    }

    /// Slots a platform asked for but the kernel refused, as platform names.
    pub fn missing_names(self, platform: &PlatformSpec) -> Vec<String> {
        platform
            .requested_slots()
            .into_iter()
            .filter(|&i| !self.has(i))
            .map(|i| platform.slot_name(i).to_string())
            .collect()
    }
}

/// Render-ready snapshot: metrics + platform labels + availability.
pub struct MsrSnapshot {
    pub cpu_info: CpuModelInfo,
    pub source: PmcSource,
    pub cpu_count: usize,
    pub metrics: Vec<CpuPmcMetrics>,
    pub summary: PmcSummary,
    pub availability: PmcAvailability,
    /// Platform identity and labels, so the view never guesses an
    /// architecture-specific name (and replay keeps what was recorded).
    pub platform: PlatformInfo,
    pub ipc_history: VecDeque<f64>,
    pub llc_miss_history: VecDeque<f64>,
    pub branch_miss_history: VecDeque<f64>,
    pub stalled_history: VecDeque<f64>,
    pub init_warning: Option<String>,
    pub sorted_indices: Vec<usize>,
}

pub struct MsrCollector {
    pub cpu_info: CpuModelInfo,
    pub source: PmcSource,
    /// Number of CPUs in `cpu_ids`.
    pub cpu_count: usize,
    /// Actual online CPU ids (not `max+1`), so sparse/offline layouts work.
    cpu_ids: Vec<u32>,
    /// Platform-specific event groups, labels and stall model.
    pub platform: PlatformSpec,
    groups: Vec<Vec<PerfEventGroup>>,
    /// Whether the platform's stall model has all its inputs on this CPU.
    stalled_supported: Vec<bool>,
    prev_raw: Vec<CpuPmcRaw>,
    curr_raw: Vec<CpuPmcRaw>,
    pub metrics: Vec<CpuPmcMetrics>,
    pub summary: PmcSummary,
    pub availability: PmcAvailability,
    last_collect: Option<std::time::Instant>,
    pub ipc_history: VecDeque<f64>,
    pub llc_miss_history: VecDeque<f64>,
    pub branch_miss_history: VecDeque<f64>,
    pub stalled_history: VecDeque<f64>,
    pub init_warning: Option<String>,
    collect_count: u64,
}

impl Default for MsrCollector {
    fn default() -> Self {
        Self::new()
    }
}

impl MsrCollector {
    pub fn new() -> Self {
        let cpu_info = detect_cpu_model();
        let platform = detect(cpu_info.vendor);

        // Parse the real online CPU list. `detect_online_cpu_count()` returns
        // max+1 and would open fds for offline CPUs on sparse topologies.
        let mut cpu_ids: Vec<u32> = std::fs::read_to_string("/sys/devices/system/cpu/online")
            .ok()
            .and_then(|s| parse_cpu_list(&s).ok())
            .unwrap_or_default();
        if cpu_ids.is_empty() {
            cpu_ids.push(0);
        }

        // One fd per event per group per CPU. Raise RLIMIT_NOFILE first (we
        // are root for perf), then trim the CPU list to what fits so a
        // 384-core host does not fail halfway through setup.
        let rlim = raise_nofile();
        let events_per_cpu: usize = platform
            .groups
            .iter()
            .map(|g| g.len())
            .sum::<usize>()
            .max(1);
        let usable_cpus = ((rlim.saturating_sub(FD_RESERVE)) / events_per_cpu).max(1);
        let mut trimmed = 0usize;
        if cpu_ids.len() > usable_cpus {
            trimmed = cpu_ids.len() - usable_cpus;
            cpu_ids.truncate(usable_cpus);
        }
        let cpu_count = cpu_ids.len();

        let mut source = PmcSource::Unavailable;
        let mut groups: Vec<Vec<PerfEventGroup>> = Vec::with_capacity(cpu_count);
        let mut stalled_supported = vec![false; cpu_count];
        let mut init_warning = None;
        let mut failed_groups = 0usize;
        let mut availability = PmcAvailability::default();

        if is_perf_event_available() {
            source = PmcSource::PerfEvent;
            let specs: Vec<Vec<(usize, (u32, u64))>> = platform
                .groups
                .iter()
                .map(|g| g.iter().map(|e| (e.slot, (e.type_, e.config))).collect())
                .collect();

            for (i, &cpu) in cpu_ids.iter().enumerate() {
                let mut cpu_groups = Vec::with_capacity(specs.len());
                let mut opened = PmcAvailability::default();
                for spec in &specs {
                    match PerfEventGroup::new(cpu as i32, spec) {
                        Ok(g) => {
                            for &idx in &g.event_indices {
                                availability.mark(idx);
                                opened.mark(idx);
                            }
                            cpu_groups.push(g);
                        }
                        Err(_) => failed_groups += 1,
                    }
                }
                stalled_supported[i] = platform
                    .stall_model
                    .required_slots()
                    .iter()
                    .all(|&s| opened.has(s));
                groups.push(cpu_groups);
            }

            if !availability.any() {
                source = PmcSource::Unavailable;
                init_warning = Some(format!(
                    "No PMU counters available. Check perf_event_paranoid ({}) or run as root.",
                    crate::collector::msr::perf_event_paranoid()
                ));
            } else {
                let mut missing = availability.missing_names(&platform);
                if !missing.is_empty() {
                    let extra = missing.len().saturating_sub(3);
                    missing.truncate(3);
                    let suffix = if extra > 0 {
                        format!(" +{extra} more")
                    } else {
                        String::new()
                    };
                    init_warning = Some(format!(
                        "PMU lacks: {}{suffix} — those metrics show N/A",
                        missing.join(", ")
                    ));
                }
                if failed_groups > 0 {
                    let total = cpu_count * specs.len();
                    let detail = format!("{failed_groups}/{total} event groups failed");
                    init_warning = Some(match init_warning {
                        Some(w) => format!("{w}; {detail}"),
                        None => detail,
                    });
                }
                if trimmed > 0 {
                    let detail = format!("{trimmed} CPUs skipped (fd budget {rlim})");
                    init_warning = Some(match init_warning {
                        Some(w) => format!("{w}; {detail}"),
                        None => detail,
                    });
                }
            }
        } else {
            groups = (0..cpu_count).map(|_| Vec::new()).collect();
            init_warning = Some(format!(
                "perf_event unavailable (paranoid={}, need <=1 or root)",
                crate::collector::msr::perf_event_paranoid()
            ));
        }

        Self {
            cpu_info,
            source,
            cpu_count,
            cpu_ids,
            platform,
            groups,
            stalled_supported,
            prev_raw: vec![CpuPmcRaw::default(); cpu_count],
            curr_raw: vec![CpuPmcRaw::default(); cpu_count],
            metrics: (0..cpu_count)
                .map(|i| CpuPmcMetrics {
                    cpu_id: i,
                    ..Default::default()
                })
                .collect(),
            summary: PmcSummary {
                total_cpus: cpu_count,
                ..Default::default()
            },
            availability,
            last_collect: None,
            ipc_history: VecDeque::with_capacity(MAX_HISTORY),
            llc_miss_history: VecDeque::with_capacity(MAX_HISTORY),
            branch_miss_history: VecDeque::with_capacity(MAX_HISTORY),
            stalled_history: VecDeque::with_capacity(MAX_HISTORY),
            init_warning,
            collect_count: 0,
        }
    }

    pub fn platform_info(&self) -> PlatformInfo {
        PlatformInfo::from(&self.platform)
    }

    /// Collect PMC data from all CPUs
    pub fn collect(&mut self) -> anyhow::Result<()> {
        if self.source == PmcSource::Unavailable {
            return Ok(());
        }

        std::mem::swap(&mut self.prev_raw, &mut self.curr_raw);
        for cpu in 0..self.cpu_count {
            if self.groups[cpu].is_empty() {
                continue;
            }
            for g in self.groups[cpu].iter_mut() {
                if let Ok(vals) = g.read_scaled() {
                    for (&idx, &v) in g.event_indices.iter().zip(vals.iter()) {
                        self.curr_raw[cpu].set(idx, v);
                    }
                }
            }
        }

        // Wall-clock interval between the two reads that produced this delta.
        // CLI ticks are 1s but daemon recordings use 10s for this module.
        let now = std::time::Instant::now();
        let elapsed = self
            .last_collect
            .map(|prev| prev.elapsed().as_secs_f64())
            .unwrap_or(1.0);
        self.last_collect = Some(now);
        let elapsed = if elapsed.is_finite() && elapsed > 0.0 {
            elapsed
        } else {
            1.0
        };

        self.collect_count += 1;
        if self.collect_count < 2 {
            return Ok(());
        }
        self.compute_metrics(elapsed);
        self.update_history();
        Ok(())
    }

    /// Compute per-CPU metrics from raw counter deltas. Everything here is
    /// platform-neutral: slot indices and the stall model come from
    /// `self.platform`, and `elapsed` is the real wall-clock seconds.
    fn compute_metrics(&mut self, elapsed: f64) {
        let mut total = [0u64; slot::COUNT];
        let mut active_count = 0usize;
        let mut stall_summary_fe = 0u64;
        let mut stall_summary_be = 0u64;
        let mut intel_fetch = 0u64;
        let mut intel_issued = 0u64;
        let mut amd_fe = 0u64;
        let mut amd_be = 0u64;

        for cpu in 0..self.cpu_count {
            if self.groups[cpu].is_empty() {
                self.metrics[cpu].valid = false;
                continue;
            }
            let curr = &self.curr_raw[cpu];
            let prev = &self.prev_raw[cpu];
            let d = CpuPmcRaw::delta_array(curr, prev);
            let d_cycles = d[slot::CYCLES];
            if d_cycles == 0 {
                self.metrics[cpu].valid = false;
                continue;
            }

            let stalled_ok = self.stalled_supported[cpu];
            let m = &mut self.metrics[cpu];
            m.valid = true;
            m.cpu_id = self.cpu_ids[cpu] as usize;
            m.stalled_supported = stalled_ok;
            let rate = |v: u64| v as f64 / elapsed;

            m.ipc = d[slot::INSTRUCTIONS] as f64 / d_cycles as f64;
            m.cycles_per_sec = rate(d_cycles);
            m.instructions_per_sec = rate(d[slot::INSTRUCTIONS]);

            m.llc_ref_per_sec = rate(d[slot::LL_REF]);
            m.llc_miss_per_sec = rate(d[slot::LL_MISS]);
            m.llc_miss_rate = if d[slot::LL_REF] > 0 {
                d[slot::LL_MISS] as f64 / d[slot::LL_REF] as f64 * 100.0
            } else {
                0.0
            };

            m.branch_per_sec = rate(d[slot::BRANCH]);
            m.branch_miss_per_sec = rate(d[slot::BRANCH_MISS]);
            m.branch_miss_rate = if d[slot::BRANCH] > 0 {
                d[slot::BRANCH_MISS] as f64 / d[slot::BRANCH] as f64 * 100.0
            } else {
                0.0
            };

            m.l1d_miss_per_sec = rate(d[slot::L1D_MISS]);
            m.l1i_miss_per_sec = rate(d[slot::L1I_MISS]);
            m.dtlb_miss_per_sec = rate(d[slot::DTLB_MISS]);
            m.itlb_miss_per_sec = rate(d[slot::ITLB_MISS]);

            if stalled_ok {
                let rd = RawDeltas::from_slots(&d);
                if let Some((fe, be)) = self.platform.stall_model.stall_pcts(&rd) {
                    m.stalled_frontend_pct = fe;
                    m.stalled_backend_pct = be;
                }
                stall_summary_fe += rd.stall_fe;
                stall_summary_be += rd.stall_be;
                intel_fetch += rd.topdown_fetch;
                intel_issued += rd.topdown_issued;
                amd_fe += rd.amd_fe;
                amd_be += rd.amd_be;
            }

            for (i, v) in d.iter().enumerate() {
                total[i] += *v;
            }
            active_count += 1;
        }

        self.summary.total_cpus = self.cpu_count;
        self.summary.active_cpus = active_count;
        self.summary.stalled_supported = (0..self.cpu_count).any(|c| self.stalled_supported[c]);

        let d_cycles = total[slot::CYCLES];
        if d_cycles > 0 {
            self.summary.avg_ipc = total[slot::INSTRUCTIONS] as f64 / d_cycles as f64;
            if self.summary.stalled_supported {
                let rd = RawDeltas {
                    cycles: d_cycles,
                    stall_fe: stall_summary_fe,
                    stall_be: stall_summary_be,
                    topdown_fetch: intel_fetch,
                    topdown_issued: intel_issued,
                    amd_fe,
                    amd_be,
                };
                if let Some((fe, be)) = self.platform.stall_model.stall_pcts(&rd) {
                    self.summary.avg_stalled_frontend_pct = fe;
                    self.summary.avg_stalled_backend_pct = be;
                }
            }
        }

        self.summary.total_instructions_per_sec = total[slot::INSTRUCTIONS] as f64 / elapsed;
        self.summary.total_cycles_per_sec = d_cycles as f64 / elapsed;
        self.summary.avg_llc_miss_rate = if total[slot::LL_REF] > 0 {
            total[slot::LL_MISS] as f64 / total[slot::LL_REF] as f64 * 100.0
        } else {
            0.0
        };
        self.summary.total_llc_miss_per_sec = total[slot::LL_MISS] as f64 / elapsed;
        self.summary.avg_branch_miss_rate = if total[slot::BRANCH] > 0 {
            total[slot::BRANCH_MISS] as f64 / total[slot::BRANCH] as f64 * 100.0
        } else {
            0.0
        };
        self.summary.total_branch_miss_per_sec = total[slot::BRANCH_MISS] as f64 / elapsed;

        let n = active_count as f64;
        self.summary.avg_l1d_miss_per_sec = if n > 0.0 {
            total[slot::L1D_MISS] as f64 / n / elapsed
        } else {
            0.0
        };
        self.summary.avg_dtlb_miss_per_sec = if n > 0.0 {
            total[slot::DTLB_MISS] as f64 / n / elapsed
        } else {
            0.0
        };
        self.summary.avg_itlb_miss_per_sec = if n > 0.0 {
            total[slot::ITLB_MISS] as f64 / n / elapsed
        } else {
            0.0
        };
    }

    /// Update history buffers for sparklines
    fn update_history(&mut self) {
        fn push_history(h: &mut VecDeque<f64>, val: f64) {
            if h.len() >= MAX_HISTORY {
                h.pop_front();
            }
            h.push_back(val);
        }

        push_history(&mut self.ipc_history, self.summary.avg_ipc);
        push_history(&mut self.llc_miss_history, self.summary.avg_llc_miss_rate);
        push_history(
            &mut self.branch_miss_history,
            self.summary.avg_branch_miss_rate,
        );
        push_history(
            &mut self.stalled_history,
            self.summary.avg_stalled_frontend_pct + self.summary.avg_stalled_backend_pct,
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::collector::msr::PerfEventGroup;
    use crate::top::msr::platform::StallModel;

    fn synthetic() -> MsrCollector {
        let platform = detect(crate::collector::msr::CpuVendor::Unknown);
        let mut c = MsrCollector {
            cpu_info: detect_cpu_model(),
            source: PmcSource::PerfEvent,
            cpu_count: 1,
            cpu_ids: vec![0],
            platform,
            groups: vec![vec![PerfEventGroup::dummy()]],
            stalled_supported: vec![false],
            prev_raw: vec![CpuPmcRaw::default()],
            curr_raw: vec![CpuPmcRaw::default()],
            metrics: vec![CpuPmcMetrics {
                cpu_id: 0,
                ..Default::default()
            }],
            summary: PmcSummary {
                total_cpus: 1,
                ..Default::default()
            },
            availability: PmcAvailability::legacy(),
            last_collect: None,
            ipc_history: VecDeque::new(),
            llc_miss_history: VecDeque::new(),
            branch_miss_history: VecDeque::new(),
            stalled_history: VecDeque::new(),
            init_warning: None,
            collect_count: 2,
        };
        let mut raw = CpuPmcRaw::default();
        raw.set(slot::CYCLES, 1_000);
        raw.set(slot::INSTRUCTIONS, 2_000);
        raw.set(slot::LL_REF, 100);
        raw.set(slot::LL_MISS, 10);
        raw.set(slot::BRANCH, 500);
        raw.set(slot::BRANCH_MISS, 25);
        raw.set(slot::L1D_MISS, 40);
        raw.set(slot::DTLB_MISS, 20);
        raw.set(slot::ITLB_MISS, 5);
        raw.set(slot::L1I_MISS, 8);
        c.curr_raw[0] = raw;
        c
    }

    #[test]
    fn rates_are_divided_by_the_real_interval() {
        let mut one = synthetic();
        one.compute_metrics(1.0);
        let mut ten = synthetic();
        ten.compute_metrics(10.0);

        assert!((one.metrics[0].cycles_per_sec - 1000.0).abs() < 1e-9);
        assert!((ten.metrics[0].cycles_per_sec - 100.0).abs() < 1e-9);
        assert!((one.metrics[0].l1d_miss_per_sec - 40.0).abs() < 1e-9);
        assert!((ten.metrics[0].l1d_miss_per_sec - 4.0).abs() < 1e-9);
        assert!((one.summary.total_instructions_per_sec - 2000.0).abs() < 1e-9);
        assert!((ten.summary.total_instructions_per_sec - 200.0).abs() < 1e-9);
        assert!((one.summary.avg_l1d_miss_per_sec - 40.0).abs() < 1e-9);
        assert!((ten.summary.avg_l1d_miss_per_sec - 4.0).abs() < 1e-9);

        // Ratios are interval-independent.
        assert_eq!(one.metrics[0].ipc, ten.metrics[0].ipc);
        assert_eq!(one.metrics[0].llc_miss_rate, ten.metrics[0].llc_miss_rate);
        assert_eq!(
            one.metrics[0].branch_miss_rate,
            ten.metrics[0].branch_miss_rate
        );
    }

    #[test]
    fn ll_rate_uses_the_platform_ll_slots() {
        let mut c = synthetic();
        c.compute_metrics(1.0);
        assert!((c.metrics[0].llc_miss_rate - 10.0).abs() < 1e-9);
        assert!((c.summary.avg_llc_miss_rate - 10.0).abs() < 1e-9);
    }

    #[test]
    fn availability_reports_only_opened_slots() {
        let p = detect(crate::collector::msr::CpuVendor::Unknown);
        let mut a = PmcAvailability::default();
        assert!(!a.any());
        assert!(!a.pipeline());
        let missing = a.missing_names(&p);
        assert!(missing.len() >= 10, "missing={missing:?}");
        a.mark(slot::CYCLES);
        a.mark(slot::INSTRUCTIONS);
        assert!(a.pipeline());
        assert!(!a.ll());
        a.mark(slot::LL_REF);
        a.mark(slot::LL_MISS);
        assert!(a.ll());
        assert!(a.missing_names(&p).len() < missing.len());

        let legacy = PmcAvailability::legacy();
        assert!(legacy.pipeline() && legacy.ll() && legacy.branch());
    }

    #[test]
    fn stall_model_is_delegated_to_the_platform() {
        let mut c = synthetic();
        c.platform.stall_model = StallModel::Direct;
        c.stalled_supported = vec![true];
        c.curr_raw[0].set(slot::STALL_FE, 250);
        c.curr_raw[0].set(slot::STALL_BE, 500);
        c.compute_metrics(1.0);
        assert!((c.metrics[0].stalled_frontend_pct - 25.0).abs() < 1e-9);
        assert!((c.metrics[0].stalled_backend_pct - 50.0).abs() < 1e-9);
    }
}
