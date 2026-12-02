use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

use super::super::config::{DaemonTomlConfig, parse_cpu_set};

/// Ring Reader thread layout mode.
///
/// - `PerCore` (default): one Reader thread per target CPU, pinned 1:1 to its
///   sample perf fd and per-CPU task ring. Highest sampling parallelism.
/// - `PerNuma`: one Reader thread per target NUMA node, multiplexing every
///   target CPU's sample perf fd and task ring on a single epoll. Far fewer
///   threads on high-core machines, with the trade-off that all draining for
///   the node funnels through one thread.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum RingReaderMode {
    #[default]
    PerCore,
    PerNuma,
}

impl RingReaderMode {
    /// Parse from the raw TOML literal. Only `"percore"` / `"pernuma"` are
    /// accepted; any other value falls back to `PerCore` and emits a warning
    /// via the caller.
    pub fn from_str_strict(s: &str) -> Option<Self> {
        match s {
            "percore" => Some(Self::PerCore),
            "pernuma" => Some(Self::PerNuma),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::PerCore => "percore",
            Self::PerNuma => "pernuma",
        }
    }
}

/// PMU profiling configuration
#[derive(Debug, Clone, Serialize)]
pub struct PmuConfig {
    /// Sampling mode: "freq" (frequency-based) or "period" (fixed event count)
    pub mode: String,
    /// Sampling frequency in Hz (99~9999), used in freq mode
    pub freq: u64,
    /// Sampling period (fixed event count interval), used in period mode
    pub period: u64,
    /// Sampling event name (e.g. "cycles", "instructions")
    pub event: String,
    /// Output path for .pmu data file
    pub output_path: PathBuf,
    /// Whether `output_path` was explicitly set by the user
    pub output_explicit: bool,

    /// Total ring buffer size across all NUMA nodes in MB (default: 512).
    /// The per-NUMA size is derived as `ring_buffer_total_mb / num_numa_nodes`
    /// (floored, with a minimum of 1 MB per node).
    pub ring_buffer_total_mb: u64,
    /// Bounded callchain dict data region size in MB
    pub callchain_dict_region_mb: u64,
    /// Bounded mmap metadata filename ring size in MB
    pub metadata_filename_ring_mb: u64,
    /// Enable runtime PERF_RECORD_MMAP side-band events
    pub mmap_events: bool,
    /// Per-CPU perf ring buffer size in KB (default: 64)
    pub perf_ringbuf_kb: u32,

    /// Enable live DWARF unwind in reader threads
    pub live_dwarf_unwind: bool,
    /// Stack snapshot size in bytes for DWARF unwind
    pub dwarf_stack_size: u32,
    /// Exclude idle samples
    pub exclude_idle: bool,
    /// Exclude guest (VM) samples
    pub exclude_guest: bool,
    /// Exclude user-space samples
    pub exclude_user: bool,
    /// Exclude kernel-space samples
    pub exclude_kernel: bool,
    /// Exclude hypervisor samples
    pub exclude_hv: bool,
    /// Exclude host samples
    pub exclude_host: bool,
    /// Target CPUs
    pub target_cpus: Vec<u32>,
    /// Target PIDs
    pub target_pids: Vec<i32>,

    pub ring_yield_budget: u32,
    pub task_yield_budget: u32,
    pub dict_yield_budget: u32,

    /// Chunk size in KB for PMU ring buffer allocation
    pub chunk_size_kb: u64,
    /// MMAP2 pool size in bytes
    pub max_mmap_pool_size_bytes: u64,
    /// Retained task lifecycle generations per PID/TID
    pub task_pid_generation_depth: u32,

    /// Ring Reader thread layout: per-CPU (default) or per-NUMA multiplexed.
    pub ring_reader_threads: RingReaderMode,

    /// Per-CPU capacity for the Reader → Systop Writer task-event
    /// handoff. There is a SINGLE shared prepared queue and a SINGLE
    /// shared aux queue, each sized `per_cpu * nproc`, where `nproc` is
    /// the number of online CPUs (task events are captured on ALL CPUs
    /// regardless of `target_cpus`).
    /// Total memory ≈ `nproc × task_queue_capacity_per_cpu × (~64B + ~120B)`.
    /// Lowering the per-CPU value trades burst headroom (dropped task
    /// events under fork/mmap storms) for memory.
    pub task_queue_capacity_per_cpu: usize,

    /// Per-CPU capacity for the callchain dict-write queue (`task_channel`).
    /// That single shared queue is sized `per_cpu * nproc`, where `nproc` is
    /// the number of online CPUs. Unlike the task-event queues, a
    /// `DictWriteRequest::Callchain` spills its `CallchainIps` to the heap on
    /// deep callchains, so the worst-case backlog heap is roughly
    /// `per_cpu * nproc * ~1 KiB`. Bounding it is what prevents the backlog
    /// from exhausting the `disallow_os_alloc` arena (and aborting the daemon)
    /// when the Dict Writer lags under load. Unset falls back to the built-in
    /// default `DICT_QUEUE_CAPACITY_PER_CPU`. Lower the per-CPU value to trade
    /// burst headroom (dropped callchains) for memory; raise it for more.
    pub dict_queue_capacity_per_cpu: usize,
}

impl PmuConfig {
    /// Effective MMAP pool size in bytes: the configured `mmap_pool_mb`, or
    /// the built-in default when unset/0. Never derived from `pid_max`.
    pub fn mmap_pool_bytes(&self) -> u64 {
        if self.max_mmap_pool_size_bytes > 0 {
            self.max_mmap_pool_size_bytes
        } else {
            super::task_event_index::DEFAULT_MMAP_POOL_MB * 1024 * 1024
        }
    }
}

/// `[pmu]` section in TOML config — PMU profiling settings.
#[derive(Debug, Deserialize, Default)]
#[serde(default, deny_unknown_fields)]
pub struct PmuTomlConfig {
    pub enabled: Option<bool>,
    pub mode: Option<String>,
    pub freq: Option<u64>,
    pub period: Option<u64>,
    pub event: Option<String>,
    pub output: Option<String>,

    pub ring_buffer_total_mb: Option<u64>,
    pub callchain_dict_region_mb: Option<u64>,
    pub metadata_filename_ring_mb: Option<u64>,
    pub mmap_events: Option<bool>,
    pub perf_ringbuf_kb: Option<u32>,

    pub live_dwarf_unwind: Option<bool>,
    pub dwarf_stack_size: Option<u32>,
    pub exclude_idle: Option<bool>,
    pub exclude_guest: Option<bool>,
    pub exclude_user: Option<bool>,
    pub exclude_kernel: Option<bool>,
    pub exclude_hv: Option<bool>,
    pub exclude_host: Option<bool>,
    pub target_cpus: Option<String>,
    pub target_pids: Option<Vec<i32>>,

    pub ring_yield_budget: Option<u32>,
    pub task_yield_budget: Option<u32>,
    pub dict_yield_budget: Option<u32>,

    pub chunk_size_kb: Option<u64>,
    pub mmap_pool_mb: Option<u64>,
    pub task_pid_generation_depth: Option<u32>,

    /// Ring Reader thread layout. Accepts only the lowercase literals
    /// `"percore"` / `"pernuma"`. Anything else triggers a warning at
    /// startup and falls back to `"percore"`.
    pub ring_reader_threads: Option<String>,

    /// Per-CPU capacity for the shared task-event handoff queues (each
    /// sized `per_cpu * nproc`). See
    /// [`PmuConfig::task_queue_capacity_per_cpu`]. Unset falls back to
    /// the built-in default.
    pub task_queue_capacity_per_cpu: Option<usize>,

    /// Per-CPU capacity for the callchain dict-write queue (`task_channel`),
    /// sized `per_cpu * nproc`. See [`PmuConfig::dict_queue_capacity_per_cpu`].
    /// Unset falls back to the built-in default `DICT_QUEUE_CAPACITY_PER_CPU`.
    pub dict_queue_capacity_per_cpu: Option<usize>,
}

/// Resolve PMU configuration from DaemonTomlConfig.
pub fn resolve_pmu_config(toml: &DaemonTomlConfig, output_dir: &Path) -> Result<Option<PmuConfig>> {
    let pmu_toml = toml.pmu();
    if !pmu_toml.and_then(|p| p.enabled).unwrap_or(true) {
        return Ok(None);
    }

    let mode = pmu_toml
        .and_then(|p| p.mode.clone())
        .unwrap_or_else(|| "freq".to_string());
    let mode = if mode == "freq" || mode == "period" {
        mode
    } else {
        eprintln!(
            "WARNING: unrecognized pmu mode '{}', falling back to 'freq'",
            mode
        );
        "freq".to_string()
    };
    let output_explicit = pmu_toml.and_then(|p| p.output.as_ref()).is_some();
    let output_path = pmu_toml
        .and_then(|p| p.output.as_ref())
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            let ts = chrono::Local::now().format("%Y%m%d-%H%M%S");
            output_dir.join(format!("pmu-{}.pmu", ts))
        });

    let dwarf_stack_size = {
        let raw = pmu_toml.and_then(|p| p.dwarf_stack_size).unwrap_or(8192);
        let clamped = raw.clamp(512, 65536);
        if clamped != raw {
            eprintln!("WARNING: dwarf_stack_size {} clamped to {}", raw, clamped);
        }
        clamped
    };
    let target_cpus = if let Some(cpu_str) = pmu_toml.and_then(|p| p.target_cpus.as_deref()) {
        let cpus = parse_cpu_set(cpu_str)?;
        log::info!(
            "PMU target_cpus: tracing only {} CPUs: {:?}",
            cpus.len(),
            cpus
        );
        cpus.into_iter().map(|c| c as u32).collect()
    } else {
        Vec::new()
    };
    let target_pids = pmu_toml
        .and_then(|p| p.target_pids.clone())
        .unwrap_or_default();
    if !target_pids.is_empty() {
        log::info!(
            "PMU target_pids: tracing only {} PIDs: {:?}",
            target_pids.len(),
            target_pids
        );
    }

    let task_pid_generation_depth = {
        let default = 4;
        let value = pmu_toml
            .and_then(|p| p.task_pid_generation_depth)
            .unwrap_or(default);
        if value == 0 {
            log::warn!(
                "pmu.task_pid_generation_depth=0 invalid, falling back to {}",
                default
            );
            default
        } else {
            value
        }
    };

    let ring_reader_threads = match pmu_toml.and_then(|p| p.ring_reader_threads.as_deref()) {
        None => RingReaderMode::default(),
        Some(raw) => match RingReaderMode::from_str_strict(raw) {
            Some(m) => m,
            None => {
                log::warn!(
                    "pmu.ring_reader_threads='{}' invalid (expected \"percore\" or \"pernuma\"), \
                     falling back to \"percore\"",
                    raw
                );
                RingReaderMode::PerCore
            }
        },
    };

    Ok(Some(PmuConfig {
        mode,
        freq: pmu_toml.and_then(|p| p.freq).unwrap_or(99).clamp(99, 9999),
        period: pmu_toml
            .and_then(|p| p.period)
            .unwrap_or(10_000_000)
            .clamp(1_000, 1_000_000_000),
        event: pmu_toml
            .and_then(|p| p.event.clone())
            .unwrap_or_else(|| "cycles".to_string()),
        output_path,
        output_explicit,
        ring_buffer_total_mb: pmu_toml
            .and_then(|p| p.ring_buffer_total_mb)
            .unwrap_or(512)
            .max(1),
        callchain_dict_region_mb: pmu_toml
            .and_then(|p| p.callchain_dict_region_mb)
            .unwrap_or(512)
            .max(1),
        metadata_filename_ring_mb: pmu_toml
            .and_then(|p| p.metadata_filename_ring_mb)
            .unwrap_or(4)
            .max(1),
        mmap_events: pmu_toml.and_then(|p| p.mmap_events).unwrap_or(true),
        perf_ringbuf_kb: pmu_toml
            .and_then(|p| p.perf_ringbuf_kb)
            .unwrap_or(64)
            .max(1),
        live_dwarf_unwind: pmu_toml.and_then(|p| p.live_dwarf_unwind).unwrap_or(false),
        dwarf_stack_size,
        exclude_idle: pmu_toml.and_then(|p| p.exclude_idle).unwrap_or(true),
        exclude_guest: pmu_toml.and_then(|p| p.exclude_guest).unwrap_or(false),
        exclude_user: pmu_toml.and_then(|p| p.exclude_user).unwrap_or(false),
        exclude_kernel: pmu_toml.and_then(|p| p.exclude_kernel).unwrap_or(false),
        exclude_hv: pmu_toml.and_then(|p| p.exclude_hv).unwrap_or(false),
        exclude_host: pmu_toml.and_then(|p| p.exclude_host).unwrap_or(false),
        target_cpus,
        target_pids,
        ring_yield_budget: pmu_toml.and_then(|p| p.ring_yield_budget).unwrap_or(0),
        task_yield_budget: pmu_toml.and_then(|p| p.task_yield_budget).unwrap_or(0),
        dict_yield_budget: pmu_toml.and_then(|p| p.dict_yield_budget).unwrap_or(0),
        chunk_size_kb: pmu_toml.and_then(|p| p.chunk_size_kb).unwrap_or(16).max(1),
        max_mmap_pool_size_bytes: pmu_toml.and_then(|p| p.mmap_pool_mb).unwrap_or(0) * 1024 * 1024,
        task_pid_generation_depth,
        ring_reader_threads,
        task_queue_capacity_per_cpu: pmu_toml
            .and_then(|p| p.task_queue_capacity_per_cpu)
            .unwrap_or(super::core::ring::TASK_QUEUE_CAPACITY_PER_CPU)
            .max(1),
        dict_queue_capacity_per_cpu: pmu_toml
            .and_then(|p| p.dict_queue_capacity_per_cpu)
            .unwrap_or(super::core::ring::DICT_QUEUE_CAPACITY_PER_CPU)
            .max(1),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn toml_with_ring_reader(value: Option<&str>) -> DaemonTomlConfig {
        let body = match value {
            Some(v) => format!("[pmu]\nring_reader_threads = \"{}\"\n", v),
            None => "[pmu]\n".to_string(),
        };
        toml::from_str(&body).expect("valid TOML fixture")
    }

    #[test]
    fn ring_reader_threads_defaults_to_percore() {
        let toml = toml_with_ring_reader(None);
        let cfg = resolve_pmu_config(&toml, Path::new("/tmp"))
            .unwrap()
            .unwrap();
        assert_eq!(cfg.ring_reader_threads, RingReaderMode::PerCore);
    }

    #[test]
    fn ring_reader_threads_accepts_pernuma() {
        let toml = toml_with_ring_reader(Some("pernuma"));
        let cfg = resolve_pmu_config(&toml, Path::new("/tmp"))
            .unwrap()
            .unwrap();
        assert_eq!(cfg.ring_reader_threads, RingReaderMode::PerNuma);
    }

    #[test]
    fn ring_reader_threads_rejects_invalid_and_falls_back() {
        let toml = toml_with_ring_reader(Some("per_numa"));
        let cfg = resolve_pmu_config(&toml, Path::new("/tmp"))
            .unwrap()
            .unwrap();
        assert_eq!(cfg.ring_reader_threads, RingReaderMode::PerCore);
    }

    #[test]
    fn legacy_pmu_timeline_keys_are_rejected() {
        for body in ["[pmu]\ntimeline = true\n", "[pmu]\ntimeline_pids = [12]\n"] {
            assert!(toml::from_str::<crate::daemon::config::DaemonTomlConfig>(body).is_err());
        }
    }
}
