use std::collections::HashMap;

use serde::{Deserialize, Serialize};

use super::super::config::DaemonTomlConfig;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ModuleConfig {
    pub tick: u64,
    pub modules: Vec<String>,
    pub module_intervals: HashMap<String, u64>,
    pub max_collect_time_us: u64,
    pub data_rotate_interval_sec: u64,
    pub max_age_sec: u64,
    /// Total byte budget for recorded data (0 = unlimited).
    pub max_total_bytes: u64,
    /// Write recorded data as lz4-compressed blocks (file format version 2).
    /// When false, records are written back to back as before (version 1).
    pub compress: bool,
    /// Uncompressed KiB accumulated before a block is emitted.
    pub block_size_kb: u64,
    /// Recording queue capacity; the oldest snapshot is dropped past this.
    pub queue_capacity: usize,
}

#[derive(Debug, Deserialize, Default)]
#[serde(default)]
pub struct ModuleTomlConfig {
    pub enabled: Option<Vec<String>>,
    /// Base collection interval in milliseconds (module scheduler tick)
    pub tick: Option<u64>,
    pub max_collect_time_us: Option<u64>,
    pub intervals: Option<HashMap<String, u64>>,
    pub data_rotate_min: Option<u64>,
    pub max_age_hours: Option<u64>,
    /// Combined size budget for the recorded data files, in MiB
    /// (default 0 = unlimited). The oldest files are deleted once the total
    /// exceeds this, so it is the space-domain twin of `max_age_hours`.
    pub max_total_mb: Option<u64>,
    /// Compress recordings into lz4 blocks (default true).
    pub compress: Option<bool>,
    /// Uncompressed KiB per block (default 1024).
    pub block_size_kb: Option<u64>,
    /// Queue capacity before the oldest snapshot is dropped (default 256).
    pub queue_capacity: Option<u64>,
}

pub fn resolve_module_config(toml: &DaemonTomlConfig) -> Option<ModuleConfig> {
    let modules = toml
        .module()
        .and_then(|m| m.enabled.as_ref())
        .map(|enabled| {
            if enabled.iter().any(|m| m.eq_ignore_ascii_case("all")) {
                vec!["cpu", "mem", "irq", "net", "io", "vmm", "msr", "process"]
                    .into_iter()
                    .map(str::to_string)
                    .collect()
            } else {
                enabled.clone()
            }
        })
        .unwrap_or_default();

    let tick = toml.module().and_then(|m| m.tick).unwrap_or(1000);
    let max_collect_time_us = toml
        .common()
        .and_then(|c| c.max_collect_time_us)
        .or_else(|| toml.module().and_then(|m| m.max_collect_time_us))
        .unwrap_or(500)
        .clamp(10, 1000);
    let data_rotate_interval_sec = toml
        .module()
        .and_then(|m| m.data_rotate_min)
        .unwrap_or(30)
        .max(1)
        * 60;
    let max_age_sec = toml
        .module()
        .and_then(|m| m.max_age_hours)
        .unwrap_or(24)
        .max(1)
        * 3600;
    // Unlimited by default: a size cap that appeared out of nowhere would
    // silently start deleting data on existing deployments. `saturating_mul`
    // keeps an absurd value (e.g. 2^63 MiB) from wrapping to a tiny budget.
    let max_total_bytes = toml
        .module()
        .and_then(|m| m.max_total_mb)
        .unwrap_or(0)
        .saturating_mul(1024 * 1024);

    // Blocks below ~16 KiB are dominated by the 32-byte block header and
    // compress poorly; anything above 64 MiB just inflates the crash window.
    let compress = toml.module().and_then(|m| m.compress).unwrap_or(true);
    let block_size_kb = toml
        .module()
        .and_then(|m| m.block_size_kb)
        .unwrap_or(1024)
        .clamp(16, 65536);
    let queue_capacity = toml
        .module()
        .and_then(|m| m.queue_capacity)
        .unwrap_or(256)
        .clamp(8, 65536) as usize;

    Some(ModuleConfig {
        tick,
        modules,
        module_intervals: toml
            .module()
            .and_then(|m| m.intervals.clone())
            .unwrap_or_default(),
        max_collect_time_us,
        data_rotate_interval_sec,
        max_age_sec,
        max_total_bytes,
        compress,
        block_size_kb,
        queue_capacity,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn resolve(toml: &str) -> ModuleConfig {
        let parsed: DaemonTomlConfig = ::toml::from_str(toml).expect("parse toml");
        resolve_module_config(&parsed).expect("resolve")
    }

    const MIB: u64 = 1024 * 1024;

    #[test]
    fn retention_defaults_keep_the_size_budget_off() {
        // A cap that materialised out of thin air would start deleting data
        // on upgrade, so the default must stay unlimited.
        let c = resolve("[module]\nenabled = [\"cpu\"]\n");
        assert_eq!(
            c.max_total_bytes, 0,
            "size budget must default to unlimited"
        );
        assert_eq!(c.max_age_sec, 24 * 3600, "age default unchanged");
        assert_eq!(c.data_rotate_interval_sec, 30 * 60);
    }

    #[test]
    fn max_total_mb_is_converted_to_bytes() {
        let c = resolve("[module]\nmax_total_mb = 2048\n");
        assert_eq!(c.max_total_bytes, 2048 * MIB);
    }

    #[test]
    fn max_total_mb_zero_means_unlimited() {
        // Explicit 0 must be honoured as "off", not replaced by a default.
        let c = resolve("[module]\nmax_total_mb = 0\n");
        assert_eq!(c.max_total_bytes, 0);
    }

    #[test]
    fn max_total_mb_one_is_not_rounded_away() {
        // No `.max(1)`-style flooring here: 1 MiB is a legitimate (if tiny)
        // budget and must survive as exactly 1 MiB.
        let c = resolve("[module]\nmax_total_mb = 1\n");
        assert_eq!(c.max_total_bytes, MIB);
    }

    #[test]
    fn absurd_max_total_mb_saturates_instead_of_wrapping() {
        // TOML integers are i64, so i64::MAX is the largest value an operator
        // can even write — and i64::MAX MiB is ~9.7e24 bytes, well past
        // u64::MAX. A plain `*` would wrap that to a *small* budget and
        // silently delete nearly everything.
        let c = resolve(&format!("[module]\nmax_total_mb = {}\n", i64::MAX));
        assert_eq!(c.max_total_bytes, u64::MAX, "must clamp, not wrap");

        // Just past the point where the conversion overflows.
        let c = resolve(&format!(
            "[module]\nmax_total_mb = {}\n",
            u64::MAX / MIB + 1
        ));
        assert!(
            c.max_total_bytes > 1024 * MIB,
            "overflow wrapped to {} bytes",
            c.max_total_bytes
        );
    }

    #[test]
    fn size_and_age_budgets_are_independent() {
        let c = resolve("[module]\nmax_age_hours = 6\nmax_total_mb = 512\n");
        assert_eq!(c.max_age_sec, 6 * 3600);
        assert_eq!(c.max_total_bytes, 512 * MIB);

        // Setting only one leaves the other at its default.
        let c = resolve("[module]\nmax_total_mb = 512\n");
        assert_eq!(c.max_age_sec, 24 * 3600);
        let c = resolve("[module]\nmax_age_hours = 6\n");
        assert_eq!(c.max_total_bytes, 0);
    }
}
