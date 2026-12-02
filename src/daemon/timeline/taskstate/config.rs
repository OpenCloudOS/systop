use std::path::{Path, PathBuf};

use anyhow::{Result, bail};
use serde::{Deserialize, Serialize};

pub const MAX_TARGET_PIDS: usize = 1024;
pub const MAX_CAPACITY_MB: u64 = 4096;

#[derive(Debug, Clone, Serialize)]
pub struct TaskstateConfig {
    pub target_pids: Vec<u32>,
    pub sleep_threshold_us: u64,
    pub dstate_threshold_us: u64,
    pub runnable_threshold_us: u64,
    pub capacity_mb: u64,
    pub output: PathBuf,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct TaskstateTomlConfig {
    pub enabled: Option<bool>,
    pub target_pids: Option<Vec<u32>>,
    pub sleep_threshold_us: Option<u64>,
    pub dstate_threshold_us: Option<u64>,
    pub runnable_threshold_us: Option<u64>,
    pub capacity_mb: Option<u64>,
}

pub fn resolve(
    toml: Option<&TaskstateTomlConfig>,
    output_dir: &Path,
) -> Result<Option<TaskstateConfig>> {
    let Some(toml) = toml.filter(|config| config.enabled.unwrap_or(false)) else {
        return Ok(None);
    };
    let mut target_pids = toml.target_pids.clone().unwrap_or_default();
    if target_pids.is_empty()
        || target_pids
            .iter()
            .any(|&pid| pid == 0 || pid > i32::MAX as u32)
    {
        bail!("timeline.target_pids must contain positive TGIDs fitting pid_t");
    }
    target_pids.sort_unstable();
    target_pids.dedup();
    if target_pids.len() > MAX_TARGET_PIDS {
        bail!("timeline.target_pids supports at most {MAX_TARGET_PIDS} unique TGIDs");
    }
    let sleep_threshold_us = toml.sleep_threshold_us.unwrap_or(10_000);
    let dstate_threshold_us = toml.dstate_threshold_us.unwrap_or(10_000);
    let runnable_threshold_us = toml.runnable_threshold_us.unwrap_or(10_000);
    for threshold in [
        sleep_threshold_us,
        dstate_threshold_us,
        runnable_threshold_us,
    ] {
        if threshold == 0 || threshold.checked_mul(1_000).is_none() {
            bail!("timeline thresholds must be positive microseconds fitting nanoseconds");
        }
    }
    let capacity_mb = toml.capacity_mb.unwrap_or(64);
    if !(1..=MAX_CAPACITY_MB).contains(&capacity_mb) {
        bail!("timeline.capacity_mb must be between 1 and {MAX_CAPACITY_MB}");
    }
    let ts = chrono::Local::now().format("%Y%m%d-%H%M%S");
    let output = output_dir.join(format!("timeline-{ts}.taskstate"));
    Ok(Some(TaskstateConfig {
        target_pids,
        sleep_threshold_us,
        dstate_threshold_us,
        runnable_threshold_us,
        capacity_mb,
        output,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn disabled_by_default() {
        assert!(resolve(None, Path::new("/tmp")).unwrap().is_none());
        assert!(
            resolve(Some(&TaskstateTomlConfig::default()), Path::new("/tmp"))
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn defaults_and_target_deduplication() {
        let raw: TaskstateTomlConfig =
            toml::from_str("enabled = true\ntarget_pids = [12, 10, 12]").unwrap();
        let config = resolve(Some(&raw), Path::new("/tmp")).unwrap().unwrap();
        assert_eq!(config.target_pids, vec![10, 12]);
        assert_eq!(config.capacity_mb, 64);
        assert_eq!(config.sleep_threshold_us, 10_000);
        assert_eq!(config.dstate_threshold_us, 10_000);
        assert_eq!(config.runnable_threshold_us, 10_000);
        let name = config.output.file_name().unwrap().to_str().unwrap();
        assert!(
            name.starts_with("timeline-") && name.ends_with(".taskstate"),
            "{name}"
        );
        assert_eq!(config.output.parent(), Some(Path::new("/tmp")));
    }

    #[test]
    fn output_key_is_rejected() {
        assert!(
            toml::from_str::<TaskstateTomlConfig>(
                "enabled=true\ntarget_pids=[1]\noutput=\"/tmp/x.taskstate\""
            )
            .is_err()
        );
    }

    #[test]
    fn invalid_targets_and_sizes() {
        for pids in [vec![], vec![0], vec![u32::MAX]] {
            let raw = TaskstateTomlConfig {
                enabled: Some(true),
                target_pids: Some(pids),
                ..Default::default()
            };
            assert!(resolve(Some(&raw), Path::new("/tmp")).is_err());
        }
        let mut raw = TaskstateTomlConfig {
            enabled: Some(true),
            target_pids: Some(vec![1]),
            capacity_mb: Some(0),
            ..Default::default()
        };
        assert!(resolve(Some(&raw), Path::new("/tmp")).is_err());
        raw.capacity_mb = Some(MAX_CAPACITY_MB + 1);
        assert!(resolve(Some(&raw), Path::new("/tmp")).is_err());
        raw.capacity_mb = Some(MAX_CAPACITY_MB);
        assert!(resolve(Some(&raw), Path::new("/tmp")).is_ok());
        raw.sleep_threshold_us = Some(u64::MAX);
        assert!(resolve(Some(&raw), Path::new("/tmp")).is_err());
        raw.sleep_threshold_us = None;
        raw.target_pids = Some((1..=MAX_TARGET_PIDS as u32).collect());
        assert!(resolve(Some(&raw), Path::new("/tmp")).is_ok());
        raw.target_pids
            .as_mut()
            .unwrap()
            .push(MAX_TARGET_PIDS as u32 + 1);
        assert!(resolve(Some(&raw), Path::new("/tmp")).is_err());
    }
}
