use anyhow::{Context, Result};

use crate::daemon::config::DaemonConfig;
use crate::daemon::pmu::core::pmu_file;
use crate::daemon::pmu::core::profiler::{self as pmu_profiler, PmuProfiler};
use crate::daemon::pmu::perf;
use crate::daemon::pmu::reuse::{
    PmuDictPair, ReuseExpected, ReuseHandles, check_reuse_compat, find_latest_pmu_pair,
    open_reuse_pair,
};
use crate::daemon::pmu::task_event_index::{self, TaskEventIndex};
use crate::daemon::pmu::thread::NumaTopology;
use crate::daemon::util::{format_bytes, read_pid_max};

/// Derive per-NUMA ring buffer size in MB from the user-configured total.
///
/// Floors `total_mb / num_numa_nodes`; clamps the result to at least 1 MB so
/// downstream layout validation passes even when the user under-sizes the
/// total. Callers that need to surface a hard error for under-sizing should
/// check `total_mb < num_numa_nodes` themselves before calling.
fn derive_per_numa_mb(total_mb: u64, num_numa_nodes: u32) -> u64 {
    let n = num_numa_nodes.max(1) as u64;
    (total_mb / n).max(1)
}

/// Detect the effective NUMA node count, honoring `target_cpus` filtering.
/// Falls back to 1 when topology detection fails.
fn detect_num_numa_nodes(pmu_cfg: &crate::daemon::pmu::config::PmuConfig) -> u32 {
    match NumaTopology::detect() {
        Ok(topo) => {
            if !pmu_cfg.target_cpus.is_empty() {
                topo.filter_cpus(&pmu_cfg.target_cpus).num_nodes() as u32
            } else {
                topo.num_nodes() as u32
            }
        }
        Err(_) => 1,
    }
}

/// Result of PMU layout-based size estimation.
/// `file_size` is the total of all files (pre-allocated portions + dict estimate).
pub(crate) struct PmuLayoutEstimate {
    pub(crate) file_size: u64,
    /// Header region size.
    pub header_size: u64,
    /// Per-NUMA ring buffer size.
    pub ring_buffer_stride: u64,
    /// Number of NUMA nodes.
    pub num_numa_nodes: u32,
    /// TaskEventIndex mmap slot pool region size. Sized from
    /// `[pmu].mmap_pool_mb`, not from `pid_max`.
    pub(crate) mmap_pool_size: u64,
    /// TaskEventIndex PID record array size (`pid_max` x 64B x generations).
    pub(crate) task_records_size: u64,
}

/// Estimate PMU file size from layout configuration (no probe needed).
///
pub(crate) fn estimate_layout(config: &DaemonConfig) -> Result<PmuLayoutEstimate> {
    // Detect NUMA topology to get actual node count.
    // When target_cpus is configured, filter topology to only include
    // NUMA nodes that contain target CPUs — this matches the actual
    // file creation logic which only allocates ring buffers for active nodes.
    let num_numa_nodes = match NumaTopology::detect() {
        Ok(topo) => {
            let filtered = if let Some(pmu_cfg) = config.pmu_config() {
                if !pmu_cfg.target_cpus.is_empty() {
                    topo.filter_cpus(&pmu_cfg.target_cpus)
                } else {
                    topo
                }
            } else {
                topo
            };
            filtered.num_nodes() as u32
        }
        Err(_) => 1, // fallback to single node
    };

    // Use configured ring buffer size if PMU is enabled, otherwise default
    let ring_buffer_total_mb = config
        .pmu_config()
        .map(|p| p.ring_buffer_total_mb)
        .unwrap_or(pmu_file::DEFAULT_RING_BUFFER_SIZE_MB * num_numa_nodes as u64);
    let ring_buffer_size_mb = derive_per_numa_mb(ring_buffer_total_mb, num_numa_nodes);
    let callchain_dict_region_mb = config
        .pmu_config()
        .map(|p| p.callchain_dict_region_mb)
        .unwrap_or(pmu_file::DEFAULT_PMU_CALLCHAIN_DICT_REGION_MB);
    let metadata_filename_ring_mb = config
        .pmu_config()
        .map(|p| p.metadata_filename_ring_mb)
        .unwrap_or(pmu_file::DEFAULT_PMU_METADATA_FILENAME_RING_MB);
    let pmu_cfg = config.pmu_config();
    let chunk_size_kb = pmu_cfg.map(|p| p.chunk_size_kb).unwrap_or(16);

    // The task-event index is sized from the *live* `pid_max` and from
    // `[pmu].mmap_pool_mb` — exactly as `PmuProfiler` does when it creates
    // the file. Leaving these on `FileLayoutConfig::default()` (131072
    // records, 1 Mi slots) under-reported the file badly: on a host with
    // `pid_max` 4194304 and a 2 GiB mmap pool the estimate said 7.20 GB
    // while the file that appeared on disk was 10.13 GB.
    let task_pid_generation_depth = pmu_cfg
        .map(|p| p.task_pid_generation_depth)
        .unwrap_or(task_event_index::DEFAULT_PID_GENERATION_DEPTH)
        .max(1);
    let tei_max_records =
        TaskEventIndex::records_capacity_from_pid_max(read_pid_max(), task_pid_generation_depth);
    let mmap_pool_bytes = pmu_cfg
        .map(|p| p.mmap_pool_bytes())
        .unwrap_or(task_event_index::DEFAULT_MMAP_POOL_MB * 1024 * 1024);
    let tei_max_mmap = (mmap_pool_bytes / 64) as u32;

    let layout_config = pmu_file::FileLayoutConfig {
        ring_buffer_size_mb,
        num_numa_nodes,
        chunk_size_kb,
        task_index_pid_ht_capacity: 0,
        task_index_max_records: tei_max_records,
        task_index_max_mmap: tei_max_mmap,
        task_index_generation_depth: task_pid_generation_depth,
        callchain_dict_region_mb,
        metadata_filename_ring_mb,
        ..Default::default()
    };

    let layout = pmu_file::calculate_file_layout(&layout_config);

    // Main .pmu file = header + ring buffers (raw events grow dynamically at file tail)
    let main_file_size = layout.total_size;

    // Total across all files
    let total_size = main_file_size;

    log::info!(
        "PMU layout estimate: .pmu={} (header={} + ring={}×{}), total={}",
        format_bytes(main_file_size),
        format_bytes(layout.header_size),
        format_bytes(layout.ring_buffer_stride),
        num_numa_nodes,
        format_bytes(total_size)
    );

    Ok(PmuLayoutEstimate {
        file_size: total_size,
        header_size: layout.header_size,
        ring_buffer_stride: layout.ring_buffer_stride,
        num_numa_nodes,
        mmap_pool_size: layout.task_index_mmap_size,
        task_records_size: layout.task_index_records_size,
    })
}

/// Outcome of `decide_pmu_startup_mode`: either create a fresh `.pmu` or
/// reuse this opened `.pmu`. Reused handles carry an already-validated
/// `PmuFile` whose mmap-backed fd survives `daemonize()`'s double-fork
/// (only stdio is reset to /dev/null).
pub(crate) enum PmuStartupMode {
    New,
    Reused(ReuseHandles),
}

impl PmuStartupMode {
    /// Move the reuse handles out, leaving `New` behind. Called once when
    /// the PMU profiler is initialized.
    fn take_reuse_handles(&mut self) -> Option<ReuseHandles> {
        match std::mem::replace(self, PmuStartupMode::New) {
            PmuStartupMode::New => None,
            PmuStartupMode::Reused(h) => Some(h),
        }
    }

    pub(crate) fn is_reused(&self) -> bool {
        matches!(self, PmuStartupMode::Reused(_))
    }

    /// Path of the `.pmu` actually in play.
    ///
    /// On reuse this is the existing file the startup logic found on disk,
    /// which is **not** the path this run would have generated. Callers
    /// reporting the file to the operator must use this: printing the
    /// generated name makes it look like a second file was created (and on
    /// a multi-GiB ring, like the disk just filled up).
    ///
    /// `None` means a fresh file will be created at `[pmu].output_path`.
    pub(crate) fn reused_path(&self) -> Option<&std::path::Path> {
        match self {
            PmuStartupMode::New => None,
            PmuStartupMode::Reused(h) => Some(h.pmu_file.path()),
        }
    }
}

fn build_reuse_expected(
    pmu_cfg: &crate::daemon::pmu::config::PmuConfig,
    header_event_type: u32,
) -> ReuseExpected {
    let num_numa_nodes = detect_num_numa_nodes(pmu_cfg);
    let ring_mb = derive_per_numa_mb(pmu_cfg.ring_buffer_total_mb, num_numa_nodes);

    let use_freq = pmu_cfg.mode != "period";
    let sample_freq = if use_freq {
        pmu_cfg.freq
    } else {
        pmu_cfg.period
    };
    let sample_type = perf::PERF_SAMPLE_IP
        | perf::PERF_SAMPLE_TID
        | perf::PERF_SAMPLE_TIME
        | perf::PERF_SAMPLE_CPU
        | perf::PERF_SAMPLE_CALLCHAIN
        | if pmu_cfg.live_dwarf_unwind {
            perf::PERF_SAMPLE_REGS_USER | perf::PERF_SAMPLE_STACK_USER
        } else {
            0
        };

    // event_type/event_config can't be predicted from config alone: when the
    // hardware PMU is unavailable the daemon transparently falls back to
    // PERF_COUNT_SW_CPU_CLOCK. Mirror whatever the prior daemon committed in
    // the file header so the same machine restarting under the same kernel
    // policy produces a matching `ReuseExpected`. A genuine config change
    // (different `event` on a HW-capable host) still trips the check because
    // header.event_config will disagree with the freshly-mapped value.
    let (event_type, event_config) = if header_event_type == perf::PERF_TYPE_SOFTWARE {
        (perf::PERF_TYPE_SOFTWARE, perf::PERF_COUNT_SW_CPU_CLOCK)
    } else {
        (
            perf::PERF_TYPE_HARDWARE,
            pmu_profiler::event_name_to_config(&pmu_cfg.event),
        )
    };

    // Region sizes are derived through the same layout calculation used at
    // file creation (`calculate_file_layout`) so a matching config produces
    // byte-identical expected sizes (page alignment + DONTNEED-chunk rounding
    // would otherwise drift if re-implemented here). The mmap pool capacity
    // is likewise chunk-aligned by the layout, so feed the configured slot
    // count in and read the aligned value back. The task record array capacity
    // (pid_max × generation_depth) lets a `pid_max` change invalidate reuse.
    let generation_depth = pmu_cfg.task_pid_generation_depth.max(1);
    let pid_max = crate::daemon::util::read_pid_max();
    let record_capacity =
        crate::daemon::pmu::task_event_index::TaskEventIndex::records_capacity_from_pid_max(
            pid_max,
            generation_depth,
        );
    let mmap_pool_slots = (pmu_cfg.mmap_pool_bytes() / 64).min(u32::MAX as u64) as u32;
    let layout = pmu_file::calculate_file_layout(&pmu_file::FileLayoutConfig {
        ring_buffer_size_mb: ring_mb,
        num_numa_nodes,
        chunk_size_kb: pmu_cfg.chunk_size_kb,
        callchain_dict_region_mb: pmu_cfg.callchain_dict_region_mb,
        metadata_filename_ring_mb: pmu_cfg.metadata_filename_ring_mb,
        task_index_max_mmap: mmap_pool_slots,
        task_index_max_records: record_capacity,
        task_index_generation_depth: generation_depth,
        ..Default::default()
    });

    ReuseExpected {
        sample_type,
        event_type,
        event_config,
        sample_freq,
        period_mode: !use_freq,
        ring_buffer_stride: ring_mb * 1024 * 1024,
        num_numa_nodes,
        chunk_size_kb: pmu_cfg.chunk_size_kb.min(u32::MAX as u64) as u32,
        callchain_dict_region_size: layout.callchain_dict_region_size,
        metadata_filename_region_size: layout.metadata_filename_region_size,
        mmap_pool_max: layout.task_index_max_mmap,
        task_pid_record_max: layout.task_index_max_records,
    }
}

/// Decide whether the daemon should reuse an existing `.pmu` file.
///
/// Returns `Ok(PmuStartupMode::New)` when:
///   * PMU is disabled, OR
///   * `--clean` (or `[common].clean = true`) was set, OR
///   * no `.pmu` file was found in `output_dir`.
///
/// Returns `Ok(PmuStartupMode::Reused)` when a compatible `.pmu` was opened
/// successfully. Returns `Err` when a `.pmu` was found but failed to open
/// or pass the compat check (caller surfaces this with a hard exit).
pub(crate) fn decide_startup_mode(config: &DaemonConfig) -> Result<PmuStartupMode> {
    let Some(pmu_cfg) = config.pmu_config() else {
        return Ok(PmuStartupMode::New);
    };
    if config.clean {
        return Ok(PmuStartupMode::New);
    }

    // Only pass an explicit path when the user actually configured
    // `[pmu].output`; otherwise the auto-generated `pmu-<ts>.pmu` stub
    // would never exist on disk and reuse would be silently skipped.
    let explicit_output = if pmu_cfg.output_explicit {
        Some(pmu_cfg.output_path.as_path())
    } else {
        None
    };
    let pair = find_latest_pmu_pair(&config.output_dir, explicit_output);
    let Some(pair) = pair else {
        return Ok(PmuStartupMode::New);
    };
    open_and_validate_pair(pair, pmu_cfg)
}

fn open_and_validate_pair(
    pair: PmuDictPair,
    pmu_cfg: &crate::daemon::pmu::config::PmuConfig,
) -> Result<PmuStartupMode> {
    let mut handles = open_reuse_pair(&pair)?;

    // Reuse is boot-agnostic: sample and side-band timestamps are stored as
    // wall-clock (CLOCK_REALTIME) ns, so a file written on a previous boot is
    // still comparable with the current session. Only config compatibility
    // gates reuse.
    let file_timeline = handles.pmu_file.header().flags & pmu_file::PMU_FLAG_TIMELINE != 0;
    if file_timeline {
        anyhow::bail!(
            "this .pmu was recorded by the removed [pmu].timeline path; use a new output file"
        );
    }
    let expected = build_reuse_expected(pmu_cfg, handles.pmu_file.header().event_type);
    let report = check_reuse_compat(handles.pmu_file.header(), &expected);
    if !report.is_compatible() {
        let summary = report.summary().unwrap_or_default();
        anyhow::bail!(
            "incompatible config: {} (file: {})",
            summary,
            pair.pmu.display(),
        );
    }

    handles.pmu_file.header_mut().reset_session_stats();
    handles
        .pmu_file
        .flush_header()
        .with_context(|| format!("failed to flush reset header: {}", pair.pmu.display()))?;

    Ok(PmuStartupMode::Reused(handles))
}

pub(crate) fn start_profiler(
    config: &DaemonConfig,
    mut pmu_startup_mode: PmuStartupMode,
) -> Result<Option<PmuProfiler>> {
    let Some(pmu_config) = config.pmu_config() else {
        return Ok(None);
    };

    let page_size_kb = u32::try_from(crate::daemon::mapping::page_size()? / 1024)
        .context("system page size exceeds supported range")?;
    anyhow::ensure!(page_size_kb > 0, "system page size is smaller than 1 KiB");
    let raw_pages = (pmu_config.perf_ringbuf_kb / page_size_kb).max(1);
    let mmap_pages = raw_pages
        .checked_next_power_of_two()
        .context("perf ring page count overflow")?;
    if mmap_pages != raw_pages {
        log::info!(
            "perf_ringbuf_kb={} → {} pages (rounded up to power of 2 from {}), page_size={}KB",
            pmu_config.perf_ringbuf_kb,
            mmap_pages,
            raw_pages,
            page_size_kb
        );
    } else {
        log::info!(
            "perf_ringbuf_kb={} → {} pages, page_size={}KB",
            pmu_config.perf_ringbuf_kb,
            mmap_pages,
            page_size_kb
        );
    }

    let profiler = PmuProfiler::init(
        pmu_profiler::PmuProfileConfig {
            event_type: pmu_profiler::event_name_to_config(&pmu_config.event),
            sample_freq: pmu_config.freq,
            sample_period: pmu_config.period,
            use_freq: pmu_config.mode != "period",
            sample_type: perf::PERF_SAMPLE_IP
                | perf::PERF_SAMPLE_TID
                | perf::PERF_SAMPLE_TIME
                | perf::PERF_SAMPLE_CPU
                | perf::PERF_SAMPLE_CALLCHAIN
                | if pmu_config.live_dwarf_unwind {
                    perf::PERF_SAMPLE_REGS_USER | perf::PERF_SAMPLE_STACK_USER
                } else {
                    0
                },
            runtime_sample_type: 0,
            mmap_pages,
            output_path: pmu_config.output_path.to_string_lossy().to_string(),
            ring_buffer_size_mb: derive_per_numa_mb(
                pmu_config.ring_buffer_total_mb,
                detect_num_numa_nodes(pmu_config),
            ),
            callchain_dict_region_mb: pmu_config.callchain_dict_region_mb,
            metadata_filename_ring_mb: pmu_config.metadata_filename_ring_mb,
            mmap_events: pmu_config.mmap_events,
            live_dwarf_unwind: pmu_config.live_dwarf_unwind,
            dwarf_stack_size: pmu_config.dwarf_stack_size,
            timeline_pids: Vec::new(),
            exclude_idle: pmu_config.exclude_idle,
            exclude_guest: pmu_config.exclude_guest,
            exclude_user: pmu_config.exclude_user,
            exclude_kernel: pmu_config.exclude_kernel,
            exclude_hv: pmu_config.exclude_hv,
            exclude_host: pmu_config.exclude_host,
            target_cpus: pmu_config.target_cpus.clone(),
            target_pids: pmu_config.target_pids.clone(),
            ring_yield_budget: pmu_config.ring_yield_budget,
            task_yield_budget: pmu_config.task_yield_budget,
            dict_yield_budget: pmu_config.dict_yield_budget,
            exclude_pid: std::process::id(),
            pmu_config: Some(pmu_config.clone()),
            // Captured fresh inside PmuProfiler::init (both New and Reused).
            wallclock_offset_ns: 0,
        },
        pmu_startup_mode.take_reuse_handles(),
    )
    .map_err(|e| {
        log::error!("Failed to initialize PMU profiler: {:#}", e);
        e
    })?;

    if pmu_config.mode == "period" {
        log::info!(
            "PMU profiler initialized: mode=period, period={}, event={}",
            pmu_config.period,
            pmu_config.event
        );
    } else {
        log::info!(
            "PMU profiler initialized: mode=freq, freq={}Hz, event={}",
            pmu_config.freq,
            pmu_config.event
        );
    }

    Ok(Some(profiler))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::daemon::config::{DaemonConfig, DaemonStartOptions, DaemonTomlConfig};
    use std::path::PathBuf;

    const MIB: u64 = 1024 * 1024;

    /// Build a `DaemonConfig` with PMU on and the given extra `[pmu]` keys.
    fn cfg_with(extra: &str) -> DaemonConfig {
        let toml = format!(
            "[common]\n\
             output_dir = \"/tmp/systop-dryrun-test\"\n\
             [pmu]\n\
             enabled = true\n\
             ring_buffer_total_mb = 64\n\
             callchain_dict_region_mb = 64\n\
             metadata_filename_ring_mb = 16\n\
             {extra}\n"
        );
        let parsed: DaemonTomlConfig = ::toml::from_str(&toml).expect("test config must parse");
        DaemonConfig::from_toml(
            &parsed,
            DaemonStartOptions {
                config_path: PathBuf::from("/tmp/systop-dryrun-test.toml"),
                pid_file: PathBuf::from("/tmp/systop-dryrun-test.pid"),
                foreground: false,
                clean: false,
                default_output_dir: PathBuf::from("/tmp/systop-dryrun-test"),
            },
        )
        .expect("config must resolve")
    }

    fn estimate(extra: &str) -> u64 {
        estimate_layout(&cfg_with(extra))
            .expect("estimate must succeed")
            .file_size
    }

    /// The bug this guards: `estimate_layout` left the task-event index on
    /// `FileLayoutConfig::default()`, so `mmap_pool_mb` had no effect on the
    /// reported size and a 2 GiB pool was invisible to the disk check —
    /// dryrun said 7.20 GB and the host got a 10.13 GB file.
    #[test]
    fn mmap_pool_is_budgeted() {
        let small = estimate("mmap_pool_mb = 64");
        let big = estimate("mmap_pool_mb = 1024");

        assert!(
            big > small,
            "mmap_pool_mb must change the estimate: 64MiB -> {small}, 1024MiB -> {big}"
        );
        assert!(
            big - small >= 900 * MIB,
            "expected ~960 MiB delta, got {} bytes",
            big - small
        );
    }

    /// Same class of bug for the PID record array, which is sized from the
    /// live `pid_max` and can easily be a GiB on its own.
    #[test]
    fn pid_record_array_is_budgeted() {
        let one = estimate("task_pid_generation_depth = 1");
        let eight = estimate("task_pid_generation_depth = 8");

        assert!(
            eight > one,
            "generations must change the estimate: 1 -> {one}, 8 -> {eight}"
        );
    }

    /// The estimate must at least cover the regions an operator explicitly
    /// asked for, not just the ones dryrun happens to print.
    #[test]
    fn estimate_covers_every_configured_region() {
        let configured = (64 + 64 + 16 + 512) * MIB; // ring + dict + meta + mmap
        let est = estimate("mmap_pool_mb = 512");

        assert!(
            est >= configured,
            "estimate {est} must be >= the {configured} bytes explicitly configured"
        );
    }

    /// A reused run must report the file it actually opened on disk, not the
    /// path this run would have generated — otherwise the startup line reads
    /// as though a second (multi-GiB) `.pmu` was just created.
    #[test]
    fn reused_mode_reports_the_file_actually_in_play() {
        use crate::daemon::pmu::core::pmu_file::{FileLayoutConfig, PmuFile, PmuFileHeader};
        use crate::daemon::pmu::reuse::ReuseHandles;

        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("pmu-20200101-000000.pmu");
        let file = PmuFile::create(
            &path,
            &FileLayoutConfig {
                ring_buffer_size_mb: 1,
                num_numa_nodes: 1,
                ..Default::default()
            },
            &PmuFileHeader::default(),
        )
        .expect("create .pmu");

        let reused = PmuStartupMode::Reused(ReuseHandles { pmu_file: file });
        assert!(reused.is_reused());
        assert_eq!(reused.reused_path(), Some(path.as_path()));

        assert!(!PmuStartupMode::New.is_reused());
        assert_eq!(PmuStartupMode::New.reused_path(), None);
    }

    /// Unset `mmap_pool_mb` must fall back to the documented built-in
    /// default (512 MB), not to zero.
    #[test]
    fn mmap_pool_default_is_budgeted() {
        let est = estimate("");
        assert!(
            est >= (64 + 64 + 16 + 512) * MIB,
            "unset mmap_pool_mb should still budget the 512 MB default, got {est}"
        );
    }
}
