// Intel / AMD platform definitions.
//
// Both use vendor-specific `PERF_TYPE_RAW` TopDown L1 events for the FE/BE
// decomposition, because the generic `STALLED_CYCLES_*` events are not mapped
// on modern Intel. Generic cache events on x86 are LLC references/misses, so
// the "LLC" label is accurate here (unlike arm64).

use super::{CpuIdFormat, EventSpec, MetricLabels, PlatformSpec, StallModel, slot};
use crate::collector::msr::PERF_TYPE_RAW;

/// Intel TopDown L1 raw events: `topdown-fetch-bubbles`, `topdown-slots-issued`.
/// Generic STALLED_CYCLES_* are not mapped on modern Intel. Modern TMA L1
/// derives backend-bound from slots-issued, not legacy recovery-bubbles.
const INTEL_TOPDOWN_EVENTS: [(u32, u64); 2] = [
    (PERF_TYPE_RAW, 0x19c), // event 0x9c, umask 0x1
    (PERF_TYPE_RAW, 0x10e), // event 0x0e, umask 0x1
];

/// AMD Zen L1: `de_no_dispatch_per_slot.no_ops_from_frontend` / `backend_stalls`
/// from the official Zen pipeline.json (total_dispatch_slots = 8 * cycles).
const AMD_TOPDOWN_EVENTS: [(u32, u64); 2] = [(PERF_TYPE_RAW, 0x012e), (PERF_TYPE_RAW, 0x022e)];

use crate::collector::msr::{
    PERF_COUNT_HW_BRANCH_INSTRUCTIONS, PERF_COUNT_HW_BRANCH_MISSES, PERF_COUNT_HW_CACHE_DTLB,
    PERF_COUNT_HW_CACHE_ITLB, PERF_COUNT_HW_CACHE_L1D, PERF_COUNT_HW_CACHE_L1I,
    PERF_COUNT_HW_CACHE_MISSES, PERF_COUNT_HW_CACHE_OP_READ, PERF_COUNT_HW_CACHE_REFERENCES,
    PERF_COUNT_HW_CACHE_RESULT_MISS, PERF_COUNT_HW_CPU_CYCLES, PERF_COUNT_HW_INSTRUCTIONS,
    PERF_TYPE_HARDWARE, PERF_TYPE_HW_CACHE, hw_cache_config,
};

fn hw(config: u64, slot_idx: usize, name: &'static str) -> EventSpec {
    EventSpec {
        slot: slot_idx,
        type_: PERF_TYPE_HARDWARE,
        config,
        name: name.to_string(),
    }
}

fn cache_miss(cache_id: u64, slot_idx: usize, name: &'static str) -> EventSpec {
    EventSpec {
        slot: slot_idx,
        type_: PERF_TYPE_HW_CACHE,
        config: hw_cache_config(
            cache_id,
            PERF_COUNT_HW_CACHE_OP_READ,
            PERF_COUNT_HW_CACHE_RESULT_MISS,
        ),
        name: name.to_string(),
    }
}

fn common_labels() -> MetricLabels {
    MetricLabels {
        ll_rate: "LLC Miss Rate".to_string(),
        ll_misses: "LLC Misses/s".to_string(),
        branch_rate: "Branch Miss Rate".to_string(),
        l1d: "L1D Miss/s/cpu".to_string(),
        dtlb: "DTLB Miss/s/cpu".to_string(),
        itlb: "ITLB Miss/s/cpu".to_string(),
        stall_fe: "Stalled FE".to_string(),
        stall_be: "Stalled BE".to_string(),
        home_ll: "llcmiss".to_string(),
        ll_ratio_valid: true,
        stall_total_valid: true,
    }
}

fn common_slot_names() -> Vec<String> {
    vec![
        "cycles".to_string(),
        "instructions".to_string(),
        "branch instructions".to_string(),
        "branch misses".to_string(),
        "LLC references".to_string(),
        "LLC misses".to_string(),
        "stalled frontend".to_string(),
        "stalled backend".to_string(),
        "L1D misses".to_string(),
        "DTLB misses".to_string(),
        "ITLB misses".to_string(),
        "L1I misses".to_string(),
    ]
}

fn ratio_and_detail_groups() -> Vec<Vec<EventSpec>> {
    vec![
        vec![
            hw(
                PERF_COUNT_HW_BRANCH_INSTRUCTIONS,
                slot::BRANCH,
                "branch instructions",
            ),
            hw(
                PERF_COUNT_HW_BRANCH_MISSES,
                slot::BRANCH_MISS,
                "branch misses",
            ),
            hw(
                PERF_COUNT_HW_CACHE_REFERENCES,
                slot::LL_REF,
                "LLC references",
            ),
            hw(PERF_COUNT_HW_CACHE_MISSES, slot::LL_MISS, "LLC misses"),
        ],
        vec![
            cache_miss(PERF_COUNT_HW_CACHE_L1D, slot::L1D_MISS, "L1D misses"),
            cache_miss(PERF_COUNT_HW_CACHE_DTLB, slot::DTLB_MISS, "DTLB misses"),
            cache_miss(PERF_COUNT_HW_CACHE_ITLB, slot::ITLB_MISS, "ITLB misses"),
            cache_miss(PERF_COUNT_HW_CACHE_L1I, slot::L1I_MISS, "L1I misses"),
        ],
    ]
}

pub fn intel() -> PlatformSpec {
    // Modern TMA L1 uses fetch-bubbles + slots-issued (NOT legacy
    // recovery-bubbles, which is an L2 metric). Three events fit one Ice Lake
    // GP set without multiplexing, so the FE/BE ratio stays exact.
    // Cross-checked against `perf stat --topdown` on Xeon 8361HC.
    let mut groups = vec![vec![
        hw(PERF_COUNT_HW_CPU_CYCLES, slot::CYCLES, "cycles"),
        EventSpec {
            slot: slot::TOPDOWN_FETCH,
            type_: INTEL_TOPDOWN_EVENTS[0].0,
            config: INTEL_TOPDOWN_EVENTS[0].1,
            name: "topdown fetch bubbles".to_string(),
        },
        EventSpec {
            slot: slot::TOPDOWN_ISSUED,
            type_: INTEL_TOPDOWN_EVENTS[1].0,
            config: INTEL_TOPDOWN_EVENTS[1].1,
            name: "topdown slots issued".to_string(),
        },
        // instructions gets its own group so IPC is never multiplexed.
    ]];
    groups.push(vec![hw(
        PERF_COUNT_HW_INSTRUCTIONS,
        slot::INSTRUCTIONS,
        "instructions",
    )]);
    groups.extend(ratio_and_detail_groups());

    PlatformSpec {
        name: "x86-intel".to_string(),
        groups,
        labels: common_labels(),
        stall_model: StallModel::IntelTopdown,
        cpu_id_format: CpuIdFormat::X86,
        slot_names: common_slot_names(),
        note: "TopDown L1 (slots = 2 x cycles)".to_string(),
    }
}

pub fn amd() -> PlatformSpec {
    // Zen: cycles == CPU_CLK_UNHALTED == ls_not_halted_cyc, the denominator
    // of the L1 metrics (total_dispatch_slots = 8 * cycles).
    let mut groups = vec![vec![
        hw(PERF_COUNT_HW_CPU_CYCLES, slot::CYCLES, "cycles"),
        hw(
            PERF_COUNT_HW_INSTRUCTIONS,
            slot::INSTRUCTIONS,
            "instructions",
        ),
        EventSpec {
            slot: slot::AMD_FE,
            type_: AMD_TOPDOWN_EVENTS[0].0,
            config: AMD_TOPDOWN_EVENTS[0].1,
            name: "de_no_dispatch_per_slot.no_ops_from_frontend".to_string(),
        },
        EventSpec {
            slot: slot::AMD_BE,
            type_: AMD_TOPDOWN_EVENTS[1].0,
            config: AMD_TOPDOWN_EVENTS[1].1,
            name: "de_no_dispatch_per_slot.backend_stalls".to_string(),
        },
    ]];
    groups.extend(ratio_and_detail_groups());

    PlatformSpec {
        name: "x86-amd".to_string(),
        groups,
        labels: common_labels(),
        stall_model: StallModel::AmdTopdown,
        cpu_id_format: CpuIdFormat::X86,
        slot_names: common_slot_names(),
        note: "Zen TopDown L1 (slots = 8 x cycles)".to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn x86_platforms_keep_topdown_slots() {
        for (p, model) in [
            (intel(), StallModel::IntelTopdown),
            (amd(), StallModel::AmdTopdown),
        ] {
            assert_eq!(p.stall_model, model);
            assert_eq!(p.labels.ll_rate, "LLC Miss Rate");
            assert!(
                p.requested_slots().contains(&slot::TOPDOWN_FETCH)
                    || p.requested_slots().contains(&slot::AMD_FE)
            );
        }
    }
}
