// arm64 (ARM PMUv3) platform definition.
//
// Generic perf events are misleading on arm64: the kernel maps
// `PERF_COUNT_HW_CACHE_REFERENCES` / `_MISSES` to L1D_CACHE / L1D_CACHE_REFILL
// (verified with same-group reads and the kernel's armv8_pmuv3_perf_map), and
// `PERF_TYPE_HW_CACHE` L1D/READ/MISS maps to that same L1D_CACHE_REFILL. So
// the old code measured an L1D refill rate, labelled it "LLC Miss Rate", and
// showed the identical counter twice under two names.
//
// This platform instead opens native PMUv3 events from sysfs:
//   * ll_cache / ll_cache_miss  -> real last-level cache rate
//   * l1d_cache_refill, *_tlb_refill, l1i_cache_refill -> distinct detail rows
//
// PMU `type` is a runtime value (8 on a Kunpeng-920 dev box, 10 on the
// 384-core HiSilicon host), so it is read from sysfs, never hardcoded.
// Any event the kernel does not expose falls back to the architecture-neutral
// encoding, and the labels stay honest about what was measured.

use std::path::Path;

use super::{CpuIdFormat, EventSpec, MetricLabels, PlatformSpec, StallModel, slot};
use crate::collector::msr::{
    PERF_COUNT_HW_BRANCH_INSTRUCTIONS, PERF_COUNT_HW_BRANCH_MISSES, PERF_COUNT_HW_CACHE_DTLB,
    PERF_COUNT_HW_CACHE_ITLB, PERF_COUNT_HW_CACHE_L1D, PERF_COUNT_HW_CACHE_L1I,
    PERF_COUNT_HW_CACHE_MISSES, PERF_COUNT_HW_CACHE_OP_READ, PERF_COUNT_HW_CACHE_REFERENCES,
    PERF_COUNT_HW_CACHE_RESULT_MISS, PERF_COUNT_HW_CPU_CYCLES, PERF_COUNT_HW_INSTRUCTIONS,
    PERF_COUNT_HW_STALLED_CYCLES_BACKEND, PERF_COUNT_HW_STALLED_CYCLES_FRONTEND,
    PERF_TYPE_HARDWARE, PERF_TYPE_HW_CACHE, hw_cache_config,
};

const PMU_ROOT: &str = "/sys/bus/event_source/devices";

/// Find the core PMUv3 device and its runtime `type`.
pub(crate) fn discover_core_pmu() -> Option<(u32, std::path::PathBuf)> {
    let mut candidates: Vec<_> = std::fs::read_dir(PMU_ROOT)
        .ok()?
        .filter_map(Result::ok)
        .map(|e| e.path())
        .filter(|p| {
            p.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.starts_with("armv8_pmuv3") || n.starts_with("armv8_pmu"))
        })
        .collect();
    candidates.sort();
    for path in candidates {
        let ty = std::fs::read_to_string(path.join("type"))
            .ok()
            .and_then(|s| s.trim().parse::<u32>().ok());
        if let Some(t) = ty {
            return Some((t, path));
        }
    }
    None
}

/// Parse `event=0x0032` (possibly with extra `key=val` terms) from a sysfs
/// events file. Only the `event=` term is needed for a core PMU raw event.
pub(super) fn parse_event_config(path: &Path) -> Option<u64> {
    let text = std::fs::read_to_string(path).ok()?;
    for term in text.trim().split(',') {
        let Some((key, value)) = term.split_once('=') else {
            continue;
        };
        if key.trim() == "event" {
            let v = value.trim();
            let digits = v.strip_prefix("0x").or_else(|| v.strip_prefix("0X"))?;
            return u64::from_str_radix(digits, 16).ok();
        }
    }
    None
}

/// A native event if sysfs exposes it, otherwise an architecture-neutral
/// fallback. `native` records whether we got the real thing so labels can
/// reflect it.
fn native_or_fallback(
    pmu: Option<(u32, &Path)>,
    event_name: &str,
    slot_idx: usize,
    display: &'static str,
    fallback: (u32, u64),
) -> (EventSpec, bool) {
    if let Some((ty, dir)) = pmu
        && let Some(config) = parse_event_config(&dir.join("events").join(event_name))
    {
        return (
            EventSpec {
                slot: slot_idx,
                type_: ty,
                config,
                name: display.to_string(),
            },
            true,
        );
    }
    (
        EventSpec {
            slot: slot_idx,
            type_: fallback.0,
            config: fallback.1,
            name: display.to_string(),
        },
        false,
    )
}

fn hw(config: u64, slot_idx: usize, name: &'static str) -> EventSpec {
    EventSpec {
        slot: slot_idx,
        type_: PERF_TYPE_HARDWARE,
        config,
        name: name.to_string(),
    }
}

fn hw_cache_fallback(cache_id: u64) -> (u32, u64) {
    (
        PERF_TYPE_HW_CACHE,
        hw_cache_config(
            cache_id,
            PERF_COUNT_HW_CACHE_OP_READ,
            PERF_COUNT_HW_CACHE_RESULT_MISS,
        ),
    )
}

pub fn detect() -> PlatformSpec {
    let pmu = discover_core_pmu();
    let pmu_ref = pmu.as_ref().map(|(t, p)| (*t, p.as_path()));

    // G0: pipeline + stalls. Use native stall events when available; they are
    // architecturally defined STALL_FRONTEND / STALL_BACKEND on PMUv3.
    let (fe, fe_native) = native_or_fallback(
        pmu_ref,
        "stall_frontend",
        slot::STALL_FE,
        "stall frontend",
        (PERF_TYPE_HARDWARE, PERF_COUNT_HW_STALLED_CYCLES_FRONTEND),
    );
    let (be, be_native) = native_or_fallback(
        pmu_ref,
        "stall_backend",
        slot::STALL_BE,
        "stall backend",
        (PERF_TYPE_HARDWARE, PERF_COUNT_HW_STALLED_CYCLES_BACKEND),
    );
    let g0 = vec![
        hw(PERF_COUNT_HW_CPU_CYCLES, slot::CYCLES, "cycles"),
        hw(
            PERF_COUNT_HW_INSTRUCTIONS,
            slot::INSTRUCTIONS,
            "instructions",
        ),
        fe,
        be,
    ];

    // G1: branches + last-level cache. Native ll_cache / ll_cache_miss are
    // the real LL events; without them we fall back to generic events but
    // keep the honest "Cache Refill" label.
    let (ll_ref, ll_ref_native) = native_or_fallback(
        pmu_ref,
        "ll_cache",
        slot::LL_REF,
        "LL cache references",
        (PERF_TYPE_HARDWARE, PERF_COUNT_HW_CACHE_REFERENCES),
    );
    let (ll_miss, ll_miss_native) = native_or_fallback(
        pmu_ref,
        "ll_cache_miss",
        slot::LL_MISS,
        "LL cache misses",
        (PERF_TYPE_HARDWARE, PERF_COUNT_HW_CACHE_MISSES),
    );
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
        ll_ref,
        ll_miss,
    ];

    // G2: distinct detail counters. These are NOT the LL-miss counter, so
    // no row duplicates G1's value.
    let (l1d, _) = native_or_fallback(
        pmu_ref,
        "l1d_cache_refill",
        slot::L1D_MISS,
        "L1D refills",
        hw_cache_fallback(PERF_COUNT_HW_CACHE_L1D),
    );
    let (dtlb, _) = native_or_fallback(
        pmu_ref,
        "l1d_tlb_refill",
        slot::DTLB_MISS,
        "DTLB refills",
        hw_cache_fallback(PERF_COUNT_HW_CACHE_DTLB),
    );
    let (itlb, _) = native_or_fallback(
        pmu_ref,
        "l1i_tlb_refill",
        slot::ITLB_MISS,
        "ITLB refills",
        hw_cache_fallback(PERF_COUNT_HW_CACHE_ITLB),
    );
    let (l1i, _) = native_or_fallback(
        pmu_ref,
        "l1i_cache_refill",
        slot::L1I_MISS,
        "L1I refills",
        hw_cache_fallback(PERF_COUNT_HW_CACHE_L1I),
    );
    let g2 = vec![l1d, dtlb, itlb, l1i];

    let true_ll = ll_ref_native && ll_miss_native;
    let labels = if true_ll {
        MetricLabels {
            ll_rate: "LL Refill Rate".to_string(),
            ll_misses: "LL Refills/s".to_string(),
            branch_rate: "Branch Miss Rate".to_string(),
            l1d: "L1D Refill/s/cpu".to_string(),
            dtlb: "DTLB Refill/s/cpu".to_string(),
            itlb: "ITLB Refill/s/cpu".to_string(),
            stall_fe: "Stall Frontend".to_string(),
            stall_be: "Stall Backend".to_string(),
            home_ll: "llmiss".to_string(),
            ll_ratio_valid: false,
            stall_total_valid: false,
        }
    } else {
        // Generic cache events on arm64 are L1D — never claim LL/LLC.
        MetricLabels {
            ll_rate: "Cache Refill Rate".to_string(),
            ll_misses: "Cache Refills/s".to_string(),
            branch_rate: "Branch Miss Rate".to_string(),
            l1d: "L1D Refill/s/cpu".to_string(),
            dtlb: "DTLB Refill/s/cpu".to_string(),
            itlb: "ITLB Refill/s/cpu".to_string(),
            stall_fe: "Stall Frontend".to_string(),
            stall_be: "Stall Backend".to_string(),
            home_ll: "cachemiss".to_string(),
            ll_ratio_valid: false,
            stall_total_valid: false,
        }
    };

    let pmu_type = pmu_ref.map(|(t, _)| t);
    let mut note = match pmu_type {
        Some(t) => format!("PMUv3 type {t}"),
        None => "PMUv3 sysfs not found; generic events".to_string(),
    };
    if true_ll {
        // Same-group checks on a 384-core HiSilicon host showed these are
        // genuine LL/L3-level events (l3d_cache* == ll_cache*), but the
        // miss/ref ratio did not track a random-access workload the way a
        // strict miss rate would. Present it as an event ratio, not a
        // semantically exact cache miss rate.
        note.push_str(" · LL/L3 event ratio (SoC-defined)");
    }
    if !(fe_native && be_native) {
        note.push_str(" · generic stalls");
    }

    PlatformSpec {
        name: if true_ll {
            "arm64-pmuv3".to_string()
        } else {
            "arm64-generic".to_string()
        },
        groups: vec![g0, g1, g2],
        labels,
        stall_model: StallModel::Direct,
        cpu_id_format: CpuIdFormat::Arm,
        slot_names: vec![
            "cycles".to_string(),
            "instructions".to_string(),
            "branch instructions".to_string(),
            "branch misses".to_string(),
            if true_ll {
                "LL cache references".to_string()
            } else {
                "cache references".to_string()
            },
            if true_ll {
                "LL cache misses".to_string()
            } else {
                "cache misses".to_string()
            },
            "stall frontend".to_string(),
            "stall backend".to_string(),
            "L1D refills".to_string(),
            "DTLB refills".to_string(),
            "ITLB refills".to_string(),
            "L1I refills".to_string(),
        ],
        note,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_sysfs_event_config() {
        let dir = std::env::temp_dir().join("systop_msr_event_test");
        std::fs::create_dir_all(&dir).unwrap();
        let f = dir.join("ll_cache");
        std::fs::write(&f, "event=0x0032\n").unwrap();
        assert_eq!(parse_event_config(&f), Some(0x32));
        std::fs::write(&f, "event=0x33,umask=0x1\n").unwrap();
        assert_eq!(parse_event_config(&f), Some(0x33));
        std::fs::write(&f, "config=0xdead\n").unwrap();
        assert_eq!(parse_event_config(&f), None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn native_events_use_runtime_type_or_fall_back() {
        let dir = tempfile::tempdir().unwrap();
        let events = dir.path().join("events");
        std::fs::create_dir_all(&events).unwrap();
        std::fs::write(events.join("l1d_cache_refill"), "event=0x0003\n").unwrap();
        let pmu = Some((10u32, dir.path()));

        let (l1d, is_native) = native_or_fallback(
            pmu,
            "l1d_cache_refill",
            slot::L1D_MISS,
            "L1D refills",
            hw_cache_fallback(PERF_COUNT_HW_CACHE_L1D),
        );
        assert!(is_native);
        assert_eq!((l1d.type_, l1d.config), (10, 0x3));

        let ll_fallback = (PERF_TYPE_HARDWARE, PERF_COUNT_HW_CACHE_MISSES);
        let (ll_miss, is_native) = native_or_fallback(
            pmu,
            "ll_cache_miss",
            slot::LL_MISS,
            "LL cache misses",
            ll_fallback,
        );
        assert!(!is_native);
        assert_eq!((ll_miss.type_, ll_miss.config), ll_fallback);

        std::fs::write(events.join("ll_cache_miss"), "event=0x0032\n").unwrap();
        let (ll_miss, is_native) = native_or_fallback(
            pmu,
            "ll_cache_miss",
            slot::LL_MISS,
            "LL cache misses",
            ll_fallback,
        );
        assert!(is_native);
        assert_eq!((ll_miss.type_, ll_miss.config), (10, 0x32));
    }

    #[test]
    fn arm64_labels_never_claim_llc_for_generic_events() {
        let p = detect();
        assert!(p.name.starts_with("arm64"));
        assert_eq!(p.cpu_id_format, CpuIdFormat::Arm);
        assert!(!p.labels.ll_rate.contains("LLC"));
        // LL-miss and L1D-refill must be different encodings, i.e. no
        // duplicate counter presented under two names.
        let ll = p.groups[1]
            .iter()
            .find(|e| e.slot == slot::LL_MISS)
            .unwrap();
        let l1d = p.groups[2]
            .iter()
            .find(|e| e.slot == slot::L1D_MISS)
            .unwrap();
        assert_ne!((ll.type_, ll.config), (l1d.type_, l1d.config));
    }
}
