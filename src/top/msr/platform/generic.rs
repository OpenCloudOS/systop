// Architecture-neutral fallback: generic perf hardware events only.
//
// Used when /proc/cpuinfo names no known vendor, and as the label baseline
// for legacy recordings. Generic `CACHE_REFERENCES` / `CACHE_MISSES` are
// deliberately labelled "Cache Refill" rather than "LLC": the kernel maps
// them differently per architecture (L1D on arm64, LLC on most x86).

use super::{CpuIdFormat, EventSpec, MetricLabels, PlatformSpec, StallModel, slot};
use crate::collector::msr::{
    PERF_COUNT_HW_BRANCH_INSTRUCTIONS, PERF_COUNT_HW_BRANCH_MISSES, PERF_COUNT_HW_CACHE_DTLB,
    PERF_COUNT_HW_CACHE_ITLB, PERF_COUNT_HW_CACHE_L1D, PERF_COUNT_HW_CACHE_L1I,
    PERF_COUNT_HW_CACHE_MISSES, PERF_COUNT_HW_CACHE_OP_READ, PERF_COUNT_HW_CACHE_REFERENCES,
    PERF_COUNT_HW_CACHE_RESULT_MISS, PERF_COUNT_HW_CPU_CYCLES, PERF_COUNT_HW_INSTRUCTIONS,
    PERF_COUNT_HW_STALLED_CYCLES_BACKEND, PERF_COUNT_HW_STALLED_CYCLES_FRONTEND,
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

pub fn spec() -> PlatformSpec {
    let g0 = vec![
        hw(PERF_COUNT_HW_CPU_CYCLES, slot::CYCLES, "cycles"),
        hw(
            PERF_COUNT_HW_INSTRUCTIONS,
            slot::INSTRUCTIONS,
            "instructions",
        ),
        hw(
            PERF_COUNT_HW_STALLED_CYCLES_FRONTEND,
            slot::STALL_FE,
            "stalled frontend",
        ),
        hw(
            PERF_COUNT_HW_STALLED_CYCLES_BACKEND,
            slot::STALL_BE,
            "stalled backend",
        ),
    ];
    let g1 = vec![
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
            "cache references",
        ),
        hw(PERF_COUNT_HW_CACHE_MISSES, slot::LL_MISS, "cache misses"),
    ];
    let g2 = vec![
        cache_miss(PERF_COUNT_HW_CACHE_L1D, slot::L1D_MISS, "L1D misses"),
        cache_miss(PERF_COUNT_HW_CACHE_DTLB, slot::DTLB_MISS, "DTLB misses"),
        cache_miss(PERF_COUNT_HW_CACHE_ITLB, slot::ITLB_MISS, "ITLB misses"),
        cache_miss(PERF_COUNT_HW_CACHE_L1I, slot::L1I_MISS, "L1I misses"),
    ];

    PlatformSpec {
        name: "generic".to_string(),
        groups: vec![g0, g1, g2],
        labels: MetricLabels {
            ll_rate: "Cache Refill Rate".to_string(),
            ll_misses: "Cache Refills/s".to_string(),
            branch_rate: "Branch Miss Rate".to_string(),
            l1d: "L1D Miss/s/cpu".to_string(),
            dtlb: "DTLB Miss/s/cpu".to_string(),
            itlb: "ITLB Miss/s/cpu".to_string(),
            stall_fe: "Stalled FE".to_string(),
            stall_be: "Stalled BE".to_string(),
            home_ll: "cachemiss".to_string(),
            ll_ratio_valid: false,
            stall_total_valid: false,
        },
        stall_model: StallModel::Direct,
        cpu_id_format: CpuIdFormat::X86,
        slot_names: vec![
            "cycles".to_string(),
            "instructions".to_string(),
            "branch instructions".to_string(),
            "branch misses".to_string(),
            "cache references".to_string(),
            "cache misses".to_string(),
            "stalled frontend".to_string(),
            "stalled backend".to_string(),
            "L1D misses".to_string(),
            "DTLB misses".to_string(),
            "ITLB misses".to_string(),
            "L1I misses".to_string(),
        ],
        note: String::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn generic_labels_never_claim_llc() {
        let p = spec();
        assert_eq!(p.labels.ll_rate, "Cache Refill Rate");
        assert!(!p.labels.ll_rate.contains("LLC"));
        assert_eq!(p.stall_model, StallModel::Direct);
    }
}
