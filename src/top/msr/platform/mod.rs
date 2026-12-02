// Platform-specific PMU definitions for the MSR/PMC module.
//
// The collector in `../collector.rs` is platform-agnostic: it opens the event
// groups described here, diffs the raw counters and renders whatever labels
// the platform supplies. Everything that differs between architectures lives
// under this directory:
//
//   * `generic.rs` — architecture-neutral fallback (generic perf events only)
//   * `x86.rs`     — Intel / AMD TopDown L1 raw events and slots models
//   * `arm64.rs`   — armv8 PMUv3 native events (true last-level cache, etc.)
//
// A platform produces a `PlatformSpec`, a plain serialisable value. Keeping
// it a value (rather than a `dyn` trait object) lets the worker publish it in
// the snapshot so replay shows the same labels and availability semantics.

pub mod arm64;
pub mod generic;
pub mod x86;

use serde::{Deserialize, Serialize};

use crate::collector::msr::CpuVendor;

/// Raw counter slot indices. These are semantic positions, not event
/// encodings: each platform decides which perf event fills each slot.
/// Keeping the numbering stable lets `CpuPmcRaw` stay a fixed struct.
pub mod slot {
    pub const CYCLES: usize = 0;
    pub const INSTRUCTIONS: usize = 1;
    pub const BRANCH: usize = 2;
    pub const BRANCH_MISS: usize = 3;
    /// Last-level cache references (LL on arm64, generic cache-references on x86).
    pub const LL_REF: usize = 4;
    /// Last-level cache misses (LL on arm64, generic cache-misses on x86).
    pub const LL_MISS: usize = 5;
    pub const STALL_FE: usize = 6;
    pub const STALL_BE: usize = 7;
    pub const L1D_MISS: usize = 8;
    pub const DTLB_MISS: usize = 9;
    pub const ITLB_MISS: usize = 10;
    pub const L1I_MISS: usize = 11;
    /// Intel TopDown L1 raw counters.
    pub const TOPDOWN_FETCH: usize = 12;
    pub const TOPDOWN_ISSUED: usize = 13;
    /// AMD Zen TopDown L1 raw counters.
    pub const AMD_FE: usize = 15;
    pub const AMD_BE: usize = 16;
    pub const COUNT: usize = 17;
}

/// One perf event to open, and the raw slot its value lands in.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EventSpec {
    pub slot: usize,
    /// `perf_event_attr.type` (`PERF_TYPE_HARDWARE`, `PERF_TYPE_RAW`, ...).
    /// For arm64 native events this is the runtime PMU type from sysfs.
    pub type_: u32,
    pub config: u64,
    /// Human-readable name, used for warnings and diagnostics.
    pub name: String,
}

/// How frontend / backend stall percentages are derived.
///
/// Platform-private because the denominators are microarchitecture-specific;
/// the collector just calls `stall_pcts` with the raw deltas.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum StallModel {
    /// `stall_fe / cycles`, `stall_be / cycles` (generic stalled-cycles events).
    Direct,
    /// Intel TMA L1: `fetch / slots`, `(slots - issued - fetch) / slots`,
    /// where `slots = 2 * cycles` (per-physical-core view used by `perf stat`).
    IntelTopdown,
    /// AMD Zen: `fe / slots`, `be / slots`, `slots = 8 * cycles`.
    AmdTopdown,
    /// No meaningful FE/BE decomposition on this platform.
    Unsupported,
}

impl StallModel {
    /// Returns (frontend %, backend %) for one CPU's raw deltas, or `None`
    /// when the required counters were not collected.
    pub fn stall_pcts(&self, d: &RawDeltas) -> Option<(f64, f64)> {
        let cycles = d.cycles as f64;
        if cycles <= 0.0 {
            return None;
        }
        match self {
            StallModel::Direct => Some((
                d.stall_fe as f64 / cycles * 100.0,
                d.stall_be as f64 / cycles * 100.0,
            )),
            StallModel::IntelTopdown => {
                let slots = 2.0 * cycles;
                let fetch = d.topdown_fetch as f64;
                let issued = d.topdown_issued as f64;
                let backend = (slots - issued - fetch).max(0.0);
                Some((fetch / slots * 100.0, backend / slots * 100.0))
            }
            StallModel::AmdTopdown => {
                let slots = 8.0 * cycles;
                Some((
                    d.amd_fe as f64 / slots * 100.0,
                    d.amd_be as f64 / slots * 100.0,
                ))
            }
            StallModel::Unsupported => None,
        }
    }

    /// Which raw slots must have been opened for this model to be usable.
    pub fn required_slots(&self) -> &'static [usize] {
        match self {
            StallModel::Direct => &[slot::STALL_FE, slot::STALL_BE],
            StallModel::IntelTopdown => &[slot::TOPDOWN_FETCH, slot::TOPDOWN_ISSUED],
            StallModel::AmdTopdown => &[slot::AMD_FE, slot::AMD_BE],
            StallModel::Unsupported => &[],
        }
    }
}

/// One CPU's counter deltas, in slot order. Passed to `StallModel`.
#[derive(Debug, Clone, Copy, Default)]
pub struct RawDeltas {
    pub cycles: u64,
    pub stall_fe: u64,
    pub stall_be: u64,
    pub topdown_fetch: u64,
    pub topdown_issued: u64,
    pub amd_fe: u64,
    pub amd_be: u64,
}

impl RawDeltas {
    pub fn from_slots(d: &[u64; slot::COUNT]) -> Self {
        Self {
            cycles: d[slot::CYCLES],
            stall_fe: d[slot::STALL_FE],
            stall_be: d[slot::STALL_BE],
            topdown_fetch: d[slot::TOPDOWN_FETCH],
            topdown_issued: d[slot::TOPDOWN_ISSUED],
            amd_fe: d[slot::AMD_FE],
            amd_be: d[slot::AMD_BE],
        }
    }
}

/// Labels shown by the view. Kept on the platform so aarch64 never claims
/// "LLC" for an L1D event, and so replay renders what the recording measured.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MetricLabels {
    pub ll_rate: String,
    pub ll_misses: String,
    pub branch_rate: String,
    pub l1d: String,
    pub dtlb: String,
    pub itlb: String,
    pub stall_fe: String,
    pub stall_be: String,
    /// Short label for the homepage `[P]MC` row.
    pub home_ll: String,
    /// Whether `miss / ref` is a meaningful miss rate for these events.
    /// On HiSilicon PMUv3 the LL ref/miss counters have different scopes
    /// (idle CPUs can count more misses than references), so the ratio must
    /// not be presented as a percentage. Absolute event rates remain valid.
    pub ll_ratio_valid: bool,
    /// Whether `stalled FE + stalled BE` is a bounded decomposition (true for
    /// Intel/AMD TopDown) or two independent counters that can sum above 100%
    /// (generic/ARM stalled-cycles events). The view hides the combined
    /// "Stalled%" column when this is false.
    pub stall_total_valid: bool,
}

/// How the CPU identity line is formatted.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum CpuIdFormat {
    /// `Intel Family 6 Model 106 Stepping 6`
    X86,
    /// `ARM Variant 0x1 Part 0xd01 Rev 0`
    Arm,
}

/// Everything the platform-independent collector needs from a platform.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PlatformSpec {
    /// Short identifier, e.g. `x86-intel`, `arm64-pmuv3`, `generic`.
    pub name: String,
    /// Co-schedulable event groups. Ratio-critical counters share a group.
    pub groups: Vec<Vec<EventSpec>>,
    pub labels: MetricLabels,
    pub stall_model: StallModel,
    pub cpu_id_format: CpuIdFormat,
    /// Names of the 12 displayed raw slots (used in "PMU lacks: ...").
    pub slot_names: Vec<String>,
    /// Optional note shown in the info bar (e.g. the PMU type discovered).
    pub note: String,
}

impl PlatformSpec {
    /// Slots a platform actually asks for (deduplicated), for availability.
    pub fn requested_slots(&self) -> Vec<usize> {
        let mut v: Vec<usize> = self
            .groups
            .iter()
            .flat_map(|g| g.iter().map(|e| e.slot))
            .collect();
        v.sort_unstable();
        v.dedup();
        v
    }

    pub fn slot_name(&self, slot_idx: usize) -> &str {
        self.slot_names
            .get(slot_idx)
            .map(String::as_str)
            .unwrap_or("unknown counter")
    }
}

/// The part of `PlatformSpec` that travels with a recorded snapshot.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PlatformInfo {
    pub name: String,
    pub labels: MetricLabels,
    pub cpu_id_format: CpuIdFormat,
    pub note: String,
}

impl From<&PlatformSpec> for PlatformInfo {
    fn from(p: &PlatformSpec) -> Self {
        Self {
            name: p.name.clone(),
            labels: p.labels.clone(),
            cpu_id_format: p.cpu_id_format,
            note: p.note.clone(),
        }
    }
}

/// Select the platform at runtime. A single aarch64 binary must work on both
/// an old Kunpeng-920 (PMU type 8) and a newer HiSilicon part (PMU type 10),
/// so PMU types are discovered from sysfs rather than baked in.
pub fn detect(vendor: CpuVendor) -> PlatformSpec {
    match vendor {
        CpuVendor::Intel => x86::intel(),
        CpuVendor::Amd => x86::amd(),
        CpuVendor::Arm => arm64::detect(),
        CpuVendor::Unknown => generic::spec(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_platform_has_consistent_groups() {
        for p in [generic::spec(), x86::intel(), x86::amd(), arm64::detect()] {
            assert!(!p.groups.is_empty(), "{} has no groups", p.name);
            for g in &p.groups {
                assert!(!g.is_empty(), "{} has an empty group", p.name);
                for e in g {
                    assert!(e.slot < slot::COUNT, "{} bad slot {}", p.name, e.slot);
                }
            }
            for s in p.stall_model.required_slots() {
                assert!(
                    p.requested_slots().contains(s),
                    "{} stall model needs unrequested slot {s}",
                    p.name
                );
            }
        }
    }

    #[test]
    fn stall_models_are_interval_independent() {
        let d = RawDeltas {
            cycles: 1000,
            stall_fe: 250,
            stall_be: 500,
            ..Default::default()
        };
        assert_eq!(StallModel::Direct.stall_pcts(&d), Some((25.0, 50.0)));
        assert_eq!(StallModel::Unsupported.stall_pcts(&d), None);
        assert_eq!(StallModel::Direct.stall_pcts(&RawDeltas::default()), None);
    }
    #[test]
    fn arm64_never_duplicates_ll_and_l1d_encodings() {
        let p = arm64::detect();
        let enc = |slot_idx: usize| {
            p.groups
                .iter()
                .flat_map(|g| g.iter())
                .find(|e| e.slot == slot_idx)
                .map(|e| (e.type_, e.config))
                .unwrap()
        };
        assert_ne!(enc(slot::LL_MISS), enc(slot::L1D_MISS));
        assert_ne!(enc(slot::LL_REF), enc(slot::LL_MISS));
    }

    #[test]
    fn arm64_uses_runtime_pmu_type_for_exposed_native_events() {
        let Some((pmu_type, pmu_dir)) = arm64::discover_core_pmu() else {
            return;
        };
        let p = arm64::detect();
        for (slot_idx, event) in [
            (slot::LL_MISS, "ll_cache_miss"),
            (slot::L1D_MISS, "l1d_cache_refill"),
        ] {
            if arm64::parse_event_config(&pmu_dir.join("events").join(event)).is_none() {
                continue;
            }
            let ty = p
                .groups
                .iter()
                .flatten()
                .find(|e| e.slot == slot_idx)
                .unwrap()
                .type_;
            assert_eq!(
                ty, pmu_type,
                "{event} (slot {slot_idx}) should use runtime PMU type {pmu_type}"
            );
        }
    }

    #[test]
    fn platform_labels_are_architecture_honest() {
        let arm = arm64::detect();
        assert!(!arm.labels.ll_rate.contains("LLC"));
        assert!(!arm.labels.ll_misses.contains("LLC"));
        let generic = generic::spec();
        assert!(!generic.labels.ll_rate.contains("LLC"));
        // x86 generic cache events really are LLC references/misses.
        assert_eq!(x86::intel().labels.ll_rate, "LLC Miss Rate");
        assert_eq!(x86::amd().labels.ll_rate, "LLC Miss Rate");
    }

    #[test]
    fn intel_and_amd_topdown_models_need_their_raw_slots() {
        for (p, fe, be) in [
            (x86::intel(), slot::TOPDOWN_FETCH, slot::TOPDOWN_ISSUED),
            (x86::amd(), slot::AMD_FE, slot::AMD_BE),
        ] {
            let slots = p.requested_slots();
            assert!(slots.contains(&fe) && slots.contains(&be), "{}", p.name);
            assert!(p.stall_model.required_slots().contains(&fe));
        }
    }
    #[test]
    fn arm64_ratio_is_marked_unreliable_but_rates_remain() {
        let p = arm64::detect();
        // Same-group reads on the 384-core host showed idle CPUs counting
        // more LL misses than LL references, so miss/ref is not a miss rate.
        assert!(!p.labels.ll_ratio_valid);
        assert!(p.requested_slots().contains(&slot::LL_MISS));
        assert!(!p.labels.ll_misses.contains("Rate"));
        assert!(x86::intel().labels.ll_ratio_valid);
    }
}
