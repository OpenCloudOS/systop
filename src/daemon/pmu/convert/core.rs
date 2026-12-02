// Top-level `.pmu → perf.data` conversion pipeline.
//
// Orchestrates the pieces split across sibling modules:
//   * `comm_synth`    — COMM fallback synthesis + kernel text range.

use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::time::Instant;

use anyhow::{Context, Result};

use super::super::core::pmu_file::{
    EmbeddedDictReader, PMU_FLAG_PERIOD_MODE, PMU_FORMAT_VERSION, PMU_MAGIC,
    PMU_MIN_SUPPORTED_FORMAT_VERSION, PmuFileReader,
};
use super::super::perf::{
    MAX_CALLCHAIN_DEPTH, MemMapping, PERF_RECORD_FORK, PERF_SAMPLE_REGS_USER,
    PERF_SAMPLE_STACK_USER, PERF_TYPE_SOFTWARE, PerfDataWriter, detect_perf_attr_file_size,
    new_hw_freq_attr, new_hw_period_attr, new_sw_freq_attr, new_sw_period_attr,
    synthesize_fork_exit_compact,
};

use crate::daemon::pmu::metadata::{RawTaskRecords, read_mmap_slots_fifo, task_metadata_available};
use crate::daemon::pmu::task_event_index::{MmapSlot, PidRecord};

const PERF_CONTEXT_MAX: u64 = (-4095_i64) as u64;

#[inline]
pub(super) fn is_perf_context_marker(ip: u64) -> bool {
    ip >= PERF_CONTEXT_MAX
}

use super::comm_synth::{build_raw_comm_event_for_synth, read_kernel_text_range};

const SHORT_LIVED_THRESHOLD_NS: u64 = 100_000_000;

/// Returns true when a `PidRecord`'s lifetime intersects the time window
/// `[from_ns, to_ns]` (both inclusive). `fork_time_ns == 0` indicates a
/// /proc snapshot record (treated as "infinitely old"); `exit_time_ns == 0`
/// indicates the task is still alive.
#[inline]
fn record_intersects_window(record: &PidRecord, from_ns: u64, to_ns: u64) -> bool {
    let born_ok = record.fork_time_ns == 0 || record.fork_time_ns <= to_ns;
    let alive_ok = record.exit_time_ns == 0 || record.exit_time_ns >= from_ns;
    born_ok && alive_ok
}

fn canonicalize_pid_records(records: Vec<PidRecord>) -> Vec<PidRecord> {
    let live_runtime = records
        .iter()
        .filter(|record| record.fork_time_ns != 0 && record.exit_time_ns == 0)
        .max_by_key(|record| record.creation_order)
        .copied();
    let canonical = live_runtime.or_else(|| {
        records
            .iter()
            .max_by_key(|record| record.creation_order)
            .copied()
    });
    match canonical {
        Some(record) => vec![record],
        None => Vec::new(),
    }
}

/// Returns true when an mmap2 slot's timestamp is at or before the window
/// end. `time_ns == 0` indicates a /proc snapshot slot (always kept).
#[inline]
fn slot_within_window_end(time_ns: u64, to_ns: u64) -> bool {
    time_ns == 0 || time_ns <= to_ns
}

fn synthesize_fork_exit_native(
    record_type: u32,
    pid: u32,
    ppid: u32,
    tid: u32,
    ptid: u32,
    time: u64,
) -> Vec<u8> {
    let compact = synthesize_fork_exit_compact(record_type, pid, ppid, tid, ptid, time);
    let mut out = vec![0u8; 56];
    out[0..32].copy_from_slice(&compact);
    out[6..8].copy_from_slice(&56u16.to_ne_bytes());
    out[32..36].copy_from_slice(&pid.to_ne_bytes());
    out[36..40].copy_from_slice(&tid.to_ne_bytes());
    out[40..48].copy_from_slice(&time.to_ne_bytes());
    out
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum SampleCommFallback {
    PidReused,
    AfterExit,
    NoTaskMeta,
}

impl SampleCommFallback {
    fn comm(self) -> &'static str {
        match self {
            Self::PidReused => "[pid-reused]",
            Self::AfterExit => "[after-exit]",
            Self::NoTaskMeta => "[no-task-meta]",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct SampleIdentity {
    pid: u32,
    tid: u32,
    fallback: Option<SampleCommFallback>,
}

fn comm_from_record(record: &PidRecord) -> Option<String> {
    if !record.has_comm() {
        return None;
    }
    let comm_len = record.comm.iter().position(|&b| b == 0).unwrap_or(16);
    if comm_len == 0 {
        return None;
    }
    Some(String::from_utf8_lossy(&record.comm[..comm_len]).into_owned())
}

/// Derive a fallback comm from the task's executable mmap basename.
///
/// The COMM event can be lost on a rapid `fork → execve → execve` chain
/// (`timeout → taskset → dd`): the exec-COMM never reaches the task's
/// active generation, so the record carries no name. The executable
/// mapping rides a separate ring and usually survives, so its basename
/// is a far better label than a `[missing-comm]` placeholder.
///
/// Main-executable mappings carry `pgoff == 0` (the ELF header sits at
/// file offset 0); a shared library's executable segment carries a
/// non-zero `pgoff`. Prefer `pgoff == 0` exec mappings, and among them
/// the most recent `execve` target.
fn comm_from_exec_mmap(
    mmap2s: &[MmapSlot],
    filename_map: &HashMap<u64, Vec<u8>>,
) -> Option<String> {
    let pick = mmap2s
        .iter()
        .filter(|s| s.is_exec != 0 && s.filename_fp != 0 && s.pgoff == 0)
        .max_by_key(|s| s.time_ns)
        .or_else(|| {
            mmap2s
                .iter()
                .filter(|s| s.is_exec != 0 && s.filename_fp != 0)
                .max_by_key(|s| s.time_ns)
        })?;
    let bytes = filename_map.get(&pick.filename_fp)?;
    let path = std::str::from_utf8(bytes).ok()?;
    let base = path.rsplit('/').next().unwrap_or(path);
    if base.is_empty() || base.starts_with('[') {
        return None;
    }
    Some(base.chars().take(15).collect())
}

fn resolve_record_comm(
    record: &PidRecord,
    explicit_comm: &HashMap<u32, String>,
    record_by_id: &HashMap<u32, Vec<PidRecord>>,
) -> String {
    if let Some(comm) = explicit_comm.get(&record.id) {
        return comm.clone();
    }

    if record.tgid != record.id
        && let Some(comm) = explicit_comm.get(&record.tgid)
    {
        return comm.clone();
    }

    let mut parent = record.ppid;
    for _ in 0..16 {
        if parent == 0 || parent == record.id {
            break;
        }
        if let Some(comm) = explicit_comm.get(&parent) {
            return comm.clone();
        }
        let Some(parent_records) = record_by_id.get(&parent) else {
            break;
        };
        parent = parent_records.first().expect("non-empty").ppid;
    }

    if record.exit_time_ns != 0 && record.exit_time_ns >= record.fork_time_ns {
        let lifetime = record.exit_time_ns - record.fork_time_ns;
        if lifetime <= SHORT_LIVED_THRESHOLD_NS {
            return "[short-lived]".to_string();
        }
        return "[exited-nocomm]".to_string();
    }

    "[missing-comm]".to_string()
}

fn sample_perf_ids(
    slot_pid: u32,
    slot_tid: u32,
    slot_time: u64,
    record_by_id: &HashMap<u32, Vec<PidRecord>>,
) -> SampleIdentity {
    let id = if slot_tid != 0 { slot_tid } else { slot_pid };
    let Some(records) = record_by_id.get(&id) else {
        return SampleIdentity {
            pid: slot_pid,
            tid: slot_tid,
            fallback: Some(SampleCommFallback::NoTaskMeta),
        };
    };

    // Generational slots may wrap around, so a lower slot index does NOT
    // imply an earlier fork_time. We must check every generation's time
    // window individually: fork_time_ns <= slot_time <= exit_time_ns
    // (exit_time_ns == 0 means the process is still alive).
    let mut has_future_fork = false;
    for record in records {
        if slot_time >= record.fork_time_ns {
            if record.exit_time_ns == 0 || slot_time <= record.exit_time_ns {
                return SampleIdentity {
                    pid: record.tgid,
                    tid: record.id,
                    fallback: None,
                };
            }
        } else {
            has_future_fork = true;
        }
    }

    // No generation covers slot_time.
    SampleIdentity {
        pid: slot_pid,
        tid: slot_tid,
        fallback: if has_future_fork {
            Some(SampleCommFallback::PidReused)
        } else {
            Some(SampleCommFallback::AfterExit)
        },
    }
}

/// Statistics from a .pmu → perf.data conversion
#[derive(Debug, Default)]
pub struct ConvertStats {
    /// Total samples in the input file (before filtering)
    pub total_samples: u64,
    /// Number of samples actually written to output (after filtering)
    pub samples_written: u64,
    pub procs_written: u32,
    pub maps_written: u32,
    pub output_size: u64,
    /// MMAP records emitted with `[unknown]` because the filename fp is no
    /// longer present in the metadata filename ring.
    pub metadata_filename_wrap_miss: u64,
}

/// Options for filtered .pmu → perf.data conversion (used by `pmu convert`).
///
/// All filter fields are optional. When all are `None`, the conversion
/// behaves identically to the unfiltered `convert_pmu_to_perf_data`.
#[derive(Debug, Default)]
pub struct SliceConvertOptions {
    /// Only include samples with ktime >= from_ns
    pub from_ns: Option<u64>,
    /// Only include samples with ktime <= to_ns
    pub to_ns: Option<u64>,
    /// Only include samples from these CPUs
    pub cpu_filter: Option<HashSet<u32>>,
    /// Drop samples belonging to these task ids (see [`is_excluded_task`]).
    pub exclude_pids: Option<HashSet<u32>>,
}

/// Whether a sample belongs to an excluded task.
///
/// Both the TGID (`pid`) and the thread id (`tid`) are tested, so excluding a
/// process id also drops every one of its threads, while excluding a thread id
/// drops just that thread.
///
/// `tid == 0` means "unset" in the slot encoding (the same convention the
/// `sample_pids_for_index` scan relies on), so a zero tid is never matched
/// against the set. Without that guard `--exclude 0` — a legitimate way to drop
/// the swapper — would instead discard every sample that happens to carry no
/// tid.
#[inline]
pub(super) fn is_excluded_task(exclude: &HashSet<u32>, pid: u32, tid: u32) -> bool {
    exclude.contains(&pid) || (tid != 0 && exclude.contains(&tid))
}

/// Convert .pmu file to perf.data format (no filtering).
#[cfg(test)]
pub fn convert_pmu_to_perf_data(input_path: &Path, output_path: &Path) -> Result<ConvertStats> {
    // Validate format
    if !is_valid_pmu_format(input_path) {
        anyhow::bail!("Unsupported .pmu file format: {:?}.", input_path,);
    }

    convert_pmu_with_filter(input_path, output_path, &SliceConvertOptions::default())
}

/// Convert .pmu file to perf.data format with optional time/CPU filtering.
///
/// When `options` has no filters set, this behaves identically to
/// `convert_pmu_to_perf_data`. When filters are present, only matching
/// samples are written, and the process table is trimmed to only include
/// PIDs that appear in the filtered samples.
pub fn convert_pmu_with_filter(
    input_path: &Path,
    output_path: &Path,
    options: &SliceConvertOptions,
) -> Result<ConvertStats> {
    // Validate format
    if !is_valid_pmu_format(input_path) {
        anyhow::bail!("Unsupported .pmu file format: {:?}.", input_path,);
    }

    convert_pmu_filtered_impl(input_path, output_path, options)
}

/// Check if a .pmu file has valid magic and version.
pub(super) fn is_valid_pmu_format(path: &Path) -> bool {
    use std::io::Read;
    let mut file = match std::fs::File::open(path) {
        Ok(f) => f,
        Err(_) => return false,
    };
    let mut buf = [0u8; 16];
    if file.read_exact(&mut buf).is_err() {
        return false;
    }
    // Check magic (first 8 bytes) and version (byte offset 8, as u32)
    &buf[0..8] == PMU_MAGIC && {
        let version = u32::from_ne_bytes([buf[8], buf[9], buf[10], buf[11]]);
        (PMU_MIN_SUPPORTED_FORMAT_VERSION..=PMU_FORMAT_VERSION).contains(&version)
    }
}

/// Load task event metadata via the structured task record array.
///
/// Uses the TaskEventIndex (record array + MMAP2 pool) embedded in the .pmu
/// file for O(1) lookups per PID.
/// Instead of scanning the entire task record region sequentially, it performs
/// O(sample_pids) direct array lookups + BFS ancestry traversal for MMAP2 inheritance.
///
/// # Arguments
/// - `reader`: The open PmuFileReader
/// - `sample_pids`: Set of PIDs that appear in the sampled time window
///
/// # Returns
/// A tuple of (pid_records, mmap2_data) for the relevant PIDs.
///
/// # Safety note
/// This function mmaps regions of the .pmu file read-only. The caller must ensure
/// the file is not being concurrently truncated.
pub(super) fn load_task_metadata_via_index(
    reader: &PmuFileReader,
    sample_pids: &std::collections::HashSet<u32>,
    from_ns: Option<u64>,
    to_ns: Option<u64>,
) -> Result<Vec<(PidRecord, Vec<MmapSlot>)>> {
    let window = from_ns.zip(to_ns);
    let header = reader.header();
    let record_max = header.task_pid_record_max;
    let generation_depth = header.task_pid_generation_depth.max(1);

    if record_max == 0 {
        log::info!("[convert/stage] task event index: no records present, returning empty");
        return Ok(Vec::new());
    }
    if !task_metadata_available(reader)? {
        log::info!("[convert/stage] task event index: file too small, returning empty");
        return Ok(Vec::new());
    }
    let raw_records = RawTaskRecords::open(reader)?;
    let mmap_slots = read_mmap_slots_fifo(reader)?;

    // Scan in FIFO order. For legacy slots without task identity, retain only
    // the latest contiguous startup snapshot per PID; runtime mappings keep
    // their timestamped remap history.
    let mut pid_to_mmap2: std::collections::HashMap<u32, Vec<MmapSlot>> =
        std::collections::HashMap::new();
    let mut latest_snapshot_mmap2: std::collections::HashMap<u32, Vec<MmapSlot>> =
        std::collections::HashMap::new();
    let mut seen_runtime_mmap2: std::collections::HashMap<
        u32,
        std::collections::HashSet<(u64, u64, u64, u64, u64, u32, u64)>,
    > = std::collections::HashMap::new();
    let mut last_snapshot_pid = None;
    for slot in mmap_slots {
        if slot.pid == 0 && slot.addr == 0 && slot.len == 0 {
            last_snapshot_pid = None;
            continue;
        }
        let identity = (
            slot.addr,
            slot.len,
            slot.pgoff,
            slot.filename_fp,
            slot.time_ns,
            slot.is_exec,
            slot.snapshot_identity().unwrap_or(0),
        );
        if slot.snapshot_identity().is_some() {
            if seen_runtime_mmap2
                .entry(slot.pid)
                .or_default()
                .insert(identity)
            {
                pid_to_mmap2.entry(slot.pid).or_default().push(slot);
            }
            last_snapshot_pid = None;
        } else if slot.time_ns == 0 {
            if last_snapshot_pid != Some(slot.pid) {
                latest_snapshot_mmap2.insert(slot.pid, Vec::new());
            }
            latest_snapshot_mmap2
                .entry(slot.pid)
                .or_default()
                .push(slot);
            last_snapshot_pid = Some(slot.pid);
        } else {
            if seen_runtime_mmap2
                .entry(slot.pid)
                .or_default()
                .insert(identity)
            {
                pid_to_mmap2.entry(slot.pid).or_default().push(slot);
            }
            last_snapshot_pid = None;
        }
    }
    for (pid, mut slots) in latest_snapshot_mmap2 {
        let mut seen = std::collections::HashSet::new();
        slots.retain(|slot| {
            seen.insert((
                slot.addr,
                slot.len,
                slot.pgoff,
                slot.filename_fp,
                slot.is_exec,
                slot.snapshot_identity().unwrap_or(0),
            ))
        });
        slots.append(pid_to_mmap2.entry(pid).or_default());
        slots.sort_by_key(|slot| slot.time_ns);
        pid_to_mmap2.insert(pid, slots);
    }

    let records_for_pid = |pid: u32| -> Vec<PidRecord> {
        if pid == 0 {
            return Vec::new();
        }
        canonicalize_pid_records(raw_records.records_for_id(pid))
    };

    let find_record = |pid: u32| -> Option<PidRecord> {
        records_for_pid(pid)
            .into_iter()
            .max_by_key(|record| record.creation_order)
    };

    // New MMAP slots carry their task identity. Filter them once at the PID
    // boundary; zero-valued legacy slots were already reduced to the latest
    // startup snapshot block above.
    for (pid, slots) in &mut pid_to_mmap2 {
        if let Some(task_identity) = find_record(*pid).and_then(|record| record.snapshot_identity())
            && slots
                .iter()
                .any(|slot| slot.snapshot_identity() == Some(task_identity))
        {
            slots.retain(|slot| slot.snapshot_identity() == Some(task_identity));
        }
    }

    // Helper: resolve effective mmap2 list for a PID by walking up the
    // fork ancestry until a non-empty mmap2 set is found. This is the
    // perf-record-style "MMAP_COPY_ON_FORK" inheritance: a child that did
    // not exec keeps its parent's address space, so its samples must be
    // symbolized using the parent's mappings — but written under the
    // child's PID so perf can match samples to mappings by PID.
    const MAX_INHERIT_HOPS: u32 = 32;
    let resolve_mmap2 = |start_pid: u32| -> Vec<MmapSlot> {
        if let Some(own) = pid_to_mmap2.get(&start_pid) {
            return own.clone();
        }
        let mut cur = start_pid;
        let mut seen: std::collections::HashSet<u32> = std::collections::HashSet::new();
        for _ in 0..MAX_INHERIT_HOPS {
            if !seen.insert(cur) {
                break;
            }
            let rec = match find_record(cur) {
                Some(r) => r,
                None => break,
            };
            // Threads (tgid != id) carry ppid==0; jump to the main thread first.
            let parent = if rec.tgid != rec.id && rec.tgid != 0 {
                rec.tgid
            } else {
                rec.ppid
            };
            if parent == 0 || parent == cur {
                break;
            }
            if let Some(slots) = pid_to_mmap2.get(&parent) {
                return slots.clone();
            }
            cur = parent;
        }
        Vec::new()
    };

    // BFS from sample PIDs, following FORK ancestry for MMAP2 inheritance.
    //
    // When a window is set, we model perf-record semantics: only emit
    // FORK/COMM/MMAP2 for processes that perf would actually have written
    // during a real `perf record --time A,B` session, namely
    //   (a) processes that produced samples in the window (sample_pids), and
    //   (b) processes that were forked inside the window.
    // Long-lived ancestors (systemd, bash, the daemon itself) are walked
    // only as mmap2 inheritance bridges and are NOT emitted as their own
    // task records. Without this, fork-heavy workloads bloat perf.data with
    // tens of thousands of irrelevant ancestor MMAP2 chains.
    let mut visited = std::collections::HashSet::new();
    let mut queue: std::collections::VecDeque<u32> = sample_pids.iter().copied().collect();
    let mut results: Vec<(PidRecord, Vec<MmapSlot>)> = Vec::new();
    let mut inherited_count: u64 = 0;
    let mut window_dropped: u64 = 0;

    while let Some(pid) = queue.pop_front() {
        let pid_base = (pid as u64).saturating_mul(generation_depth as u64);
        if pid == 0 || pid_base >= record_max as u64 || !visited.insert(pid) {
            continue;
        }

        let mut records = records_for_pid(pid);
        records.retain(|record| {
            if !record.has_comm() {
                queue.push_back(record.ppid);
                if record.tgid != record.id {
                    queue.push_back(record.tgid);
                }
            }
            if let Some((from, to)) = window {
                let is_sample_pid =
                    sample_pids.contains(&record.id) || sample_pids.contains(&record.tgid);
                let forked_in_window = record.fork_time_ns >= from && record.fork_time_ns <= to;
                if !(is_sample_pid || forked_in_window)
                    || !record_intersects_window(record, from, to)
                {
                    queue.push_back(record.ppid);
                    if record.tgid != record.id {
                        queue.push_back(record.tgid);
                    }
                    window_dropped += 1;
                    return false;
                }
            }
            true
        });
        let Some(mmap_owner) = records
            .iter()
            .max_by_key(|record| record.creation_order)
            .map(|record| record.creation_order)
        else {
            continue;
        };

        // MMAP slots are PID-scoped rather than generation-scoped. Resolve and
        // emit the canonical set once, even when genuine PID reuse requires
        // multiple lifecycle records.
        let (mut mmap2s, inherited) = match pid_to_mmap2.get(&pid) {
            Some(slots) => (slots.clone(), false),
            None => {
                for record in &records {
                    queue.push_back(record.ppid);
                    if record.tgid != record.id {
                        queue.push_back(record.tgid);
                    }
                }
                let inherited = resolve_mmap2(pid);
                let found = !inherited.is_empty();
                (inherited, found)
            }
        };
        if inherited {
            inherited_count += 1;
        }
        if let Some((_, to)) = window {
            mmap2s.retain(|slot| slot_within_window_end(slot.time_ns, to));
        }

        for record in records {
            let record_mmaps = if record.creation_order == mmap_owner {
                std::mem::take(&mut mmap2s)
            } else {
                Vec::new()
            };
            results.push((record, record_mmaps));
        }
    }

    // Sort by creation_order for causal ordering
    results.sort_by_key(|(record, _)| record.creation_order);

    let candidates = visited.len();
    if window.is_some() {
        log::info!(
            "[convert/stage] task event index: candidates={} kept={} dropped_by_window={} inherited_mmap2={} (sample_pids={})",
            candidates,
            results.len(),
            window_dropped,
            inherited_count,
            sample_pids.len(),
        );
    } else {
        log::info!(
            "[convert/stage] task event index: loaded {} PIDs from {} sample PIDs ({} inherited mmap2 from ancestors)",
            results.len(),
            sample_pids.len(),
            inherited_count,
        );
    }

    Ok(results)
}

/// Core implementation: convert .pmu → perf.data with optional filtering.
pub(super) fn convert_pmu_filtered_impl(
    input_path: &Path,
    output_path: &Path,
    options: &SliceConvertOptions,
) -> Result<ConvertStats> {
    let reader = PmuFileReader::open(input_path)?;
    let header = reader.header();

    let callchain_reader =
        EmbeddedDictReader::open_callchain(reader.pmu_file())?.with_context(|| {
            format!(
                "{} has no embedded callchain dict region",
                input_path.display()
            )
        })?;
    let metadata_filename_reader = EmbeddedDictReader::open_metadata_filename(reader.pmu_file())?
        .with_context(|| {
        format!(
            "{} has no embedded metadata filename region",
            input_path.display()
        )
    })?;

    let has_filter = options.from_ns.is_some()
        || options.to_ns.is_some()
        || options.cpu_filter.is_some()
        || options.exclude_pids.is_some();

    log::info!(
        "Converting .pmu file: ~{} samples across {} NUMA nodes, event_config={}, sample_freq={}{}",
        reader.total_samples(),
        header.num_numa_nodes,
        header.event_config,
        header.sample_freq,
        if has_filter { " (with filter)" } else { "" },
    );

    let attr_file_size = detect_perf_attr_file_size();

    // Build perf attr based on header info
    let is_period_mode = header.flags & PMU_FLAG_PERIOD_MODE != 0;
    let is_sw = header.event_type == PERF_TYPE_SOFTWARE;

    // Strip sample_type flags whose payload is consumed by the daemon before
    // convert writes perf.data. The output SAMPLE body only contains IP/TID/
    // TIME/CPU/CALLCHAIN; advertising these bits would make perf parse fields
    // that are not present in the record.
    let perf_sample_type = header.sample_type & !(PERF_SAMPLE_REGS_USER | PERF_SAMPLE_STACK_USER);

    let mut attr = match (is_period_mode, is_sw) {
        (true, true) => {
            new_sw_period_attr(header.event_config, header.sample_freq, perf_sample_type)
        }
        (true, false) => {
            new_hw_period_attr(header.event_config, header.sample_freq, perf_sample_type)
        }
        (false, true) => {
            new_sw_freq_attr(header.event_config, header.sample_freq, perf_sample_type)
        }
        (false, false) => {
            new_hw_freq_attr(header.event_config, header.sample_freq, perf_sample_type)
        }
    };

    // sample_id_all: match the daemon's task-tracking DUMMY fd which also
    // sets sample_id_all=1 (see `new_task_tracking_attr`). The kernel
    // appends a `sample_id` struct (TID:8 + TIME:8 + CPU:8 = 24 bytes) to
    // every FORK / EXIT / COMM / MMAP / MMAP2 record the daemon captures;
    // advertising the bit here lets `perf report` / `perf script` parse
    // those 24 trailing bytes and surface real timestamps on side-band
    // records instead of reading `0.000000`.
    //
    // Safe unconditionally: the sample-tracking attr already has
    // `perf_sample_type` containing `TID | TIME | CPU`, so the sample_id
    // layouts on the SAMPLE side and on the task-event side match
    // bit-for-bit. `SAMPLE` records themselves carry the same fields in
    // the record body, so turning the bit on does not change how perf
    // parses SAMPLE records.
    attr.set_sample_id_all(1);

    // Stored slot / side-band times are already CLOCK_REALTIME ns (the Reader
    // baked in the wall-clock offset at capture time), so just advertise the
    // clock domain — no per-record conversion is needed.
    attr.set_use_clockid(1);
    attr.clockid = libc::CLOCK_REALTIME;

    // total_samples: prefer the header counter (set by Reader at runtime,
    // O(1)). Fall back to summing ring_head values for test fixtures that
    // write slots directly without going through the Reader pipeline.
    let total_sample_count = {
        let n = reader.total_samples();
        if n > 0 {
            n
        } else {
            reader.total_samples_from_ring_head()
        }
    };

    // Stage 1: scan the ring buffer for slots in the requested window.
    // This pass uses pread-based chunk skipping (no mmap of the ring)
    // and returns both the slot rows and the set of unique fingerprints
    // they reference. The fingerprint set is the input to the dict
    // filtering pass below.
    let t = Instant::now();
    let (mut window_slots, _) = reader.scan_window_slots(options.from_ns, options.to_ns)?;
    window_slots.retain(|slot| slot.is_cpu_sample());
    let wanted_fps: HashSet<u64> = window_slots
        .iter()
        .filter(|slot| slot.fingerprint != 0)
        .map(|slot| slot.fingerprint)
        .collect();
    log::info!(
        "[convert/stage] ring scan returned {} slots, {} unique fingerprints in {:.2}s (window=[{:?},{:?}])",
        window_slots.len(),
        wanted_fps.len(),
        t.elapsed().as_secs_f64(),
        options.from_ns,
        options.to_ns,
    );

    // Stage 2: load dict entries. Current-format files store callchains and
    // metadata in separate bounded `.pmu` regions. Callchain dict storage
    // is now circular (PMU_FORMAT_VERSION>=17); the mmap hash table is
    // the preferred lookup path. The full-scan fallback remains for
    // legacy fixtures and corrupted files where the hash table magic
    // is absent \u2014 wraparound fragmentation can produce a few
    // mis-parsed entries, but those simply surface as fp_misses on
    // the convert side rather than crashing the pipeline.
    let t = Instant::now();
    log::info!("[convert/stage] embedded callchain dict full-scan");
    let fingerprint_dict = callchain_reader.read_callchain_dict_filtered(&wanted_fps)?;
    log::info!("[convert/stage] embedded metadata filename ring full-scan");
    let filename_map = metadata_filename_reader.read_filename_dict()?;
    log::info!(
        "[convert/stage] dict loaded: {} callchains, {} filenames in {:.2}s",
        fingerprint_dict.len(),
        filename_map.len(),
        t.elapsed().as_secs_f64(),
    );
    drop(wanted_fps);

    // Collect the set of unique PIDs from the sample window (after
    // cpu_filter / exclude_pids / time==0 skip). Used for TaskEventIndex
    // lookup. Excluding a task here is what also keeps its COMM/MMAP
    // records out of the output: the task-metadata pass below is driven
    // entirely by this set.
    let t = Instant::now();
    let mut sample_pids_for_index: HashSet<u32> = HashSet::new();
    for slot in &window_slots {
        if slot.time == 0 {
            continue;
        }
        if let Some(ref cpu_set) = options.cpu_filter
            && !cpu_set.contains(&slot.cpu)
        {
            continue;
        }
        if let Some(ref exclude) = options.exclude_pids
            && is_excluded_task(exclude, slot.pid, slot.tid)
        {
            continue;
        }
        sample_pids_for_index.insert(slot.pid);
        if slot.tid != 0 {
            sample_pids_for_index.insert(slot.tid);
        }
    }
    log::info!(
        "[convert/stage] slot scan for sample PIDs/TIDs: {} unique IDs from {} slots in {:.2}s",
        sample_pids_for_index.len(),
        window_slots.len(),
        t.elapsed().as_secs_f64(),
    );

    let mut writer = PerfDataWriter::create_with_attr_size(output_path, attr, attr_file_size)?;

    let mut stats = ConvertStats::default();
    stats.total_samples = total_sample_count;

    // ================================================================
    // Task metadata via TaskEventIndex (structured O(1) lookups)
    // ================================================================
    let t = Instant::now();
    let task_records = load_task_metadata_via_index(
        &reader,
        &sample_pids_for_index,
        options.from_ns,
        options.to_ns,
    )?;
    log::info!(
        "[convert/stage] task event index: {} PIDs loaded in {:.2}s",
        task_records.len(),
        t.elapsed().as_secs_f64(),
    );

    for (record, _) in &task_records {
        if record.tgid != 0 {
            sample_pids_for_index.insert(record.tgid);
        }
    }
    let task_records = load_task_metadata_via_index(
        &reader,
        &sample_pids_for_index,
        options.from_ns,
        options.to_ns,
    )?;
    log::info!(
        "[convert/stage] task event index: {} PIDs loaded after TGID expansion",
        task_records.len(),
    );

    // Write kernel MMAP record first
    {
        let (ktext_addr, ktext_len) = read_kernel_text_range();
        writer.write_kernel_mmap_record(
            ktext_addr,
            ktext_len,
            ktext_addr,
            "[kernel.kallsyms]_text",
        )?;
        stats.maps_written += 1;
    }

    // Synthesize perf records from TaskEventIndex data
    let t = Instant::now();
    let mut task_records_written = 0u32;
    let mut record_by_id: HashMap<u32, Vec<PidRecord>> = HashMap::with_capacity(task_records.len());
    let mut explicit_comm: HashMap<u32, String> = HashMap::new();
    for (record, _) in &task_records {
        record_by_id.entry(record.id).or_default().push(*record);
        if let Some(comm) = comm_from_record(record) {
            explicit_comm.insert(record.id, comm);
        }
    }
    let synth_window = options.from_ns.zip(options.to_ns);
    for (record, mmap2s) in &task_records {
        // Defensive secondary filter: skip records whose lifetime falls
        // entirely outside the window even if upstream BFS missed them.
        if let Some((from, to)) = synth_window
            && !record_intersects_window(record, from, to)
        {
            continue;
        }
        let fork_parent = if record.id == record.tgid {
            record.ppid
        } else {
            record.tgid
        };
        // Side-band times are already CLOCK_REALTIME ns (same domain as SAMPLE
        // times). A `0` stays `0` — the "before all real events" marker for
        // /proc-snapshot records.
        let fork_time = record.fork_time_ns;
        let fork_bytes = synthesize_fork_exit_native(
            PERF_RECORD_FORK,
            record.tgid,
            fork_parent,
            record.id,
            fork_parent,
            fork_time,
        );
        writer.write_raw_record(&fork_bytes)?;
        task_records_written += 1;

        let comm = {
            let resolved = resolve_record_comm(record, &explicit_comm, &record_by_id);
            // Synthetic placeholders (`[missing-comm]`, `[short-lived]`,
            // `[exited-nocomm]`) all start with `[`; a real COMM never does.
            // Recover a usable name from the executable mapping when possible.
            if resolved.starts_with('[') {
                comm_from_exec_mmap(mmap2s, &filename_map).unwrap_or(resolved)
            } else {
                resolved
            }
        };
        let comm_time = if fork_time == 0 {
            0
        } else {
            fork_time.saturating_add(1)
        };
        let comm_bytes = build_raw_comm_event_for_synth(record.tgid, record.id, &comm, comm_time);
        writer.write_raw_record(&comm_bytes)?;
        task_records_written += 1;

        // MMAP records
        for slot in mmap2s {
            // Defensive: drop slots that happened after the window end.
            if let Some((_, to)) = synth_window
                && !slot_within_window_end(slot.time_ns, to)
            {
                continue;
            }
            let filename = match filename_map.get(&slot.filename_fp) {
                Some(bytes) => std::str::from_utf8(bytes).unwrap_or("[unknown]"),
                None => {
                    stats.metadata_filename_wrap_miss += 1;
                    "[unknown]"
                }
            };
            {
                let mapping = MemMapping {
                    addr: slot.addr,
                    len: slot.len,
                    pgoff: slot.pgoff,
                    is_exec: slot.is_exec != 0,
                    filename: filename.to_string(),
                };
                writer.write_mmap_record(record.id, record.id, slot.time_ns, &mapping)?;
                task_records_written += 1;
                stats.maps_written += 1;
            }
        }
    }
    if stats.metadata_filename_wrap_miss > 0 {
        log::warn!(
            "[convert] metadata wrap_miss: filename={} (consider increasing ring size)",
            stats.metadata_filename_wrap_miss,
        );
    }
    // procs_written counts unique task IDs (not generation records);
    // maps_written counts only MMAP2 records, not FORK/COMM side-band.
    stats.procs_written = record_by_id.len() as u32;
    log::info!(
        "[convert/stage] task records synthesized in {:.2}s: {} side-band records from {} PIDs ({} MMAP2)",
        t.elapsed().as_secs_f64(),
        task_records_written,
        record_by_id.len(),
        stats.maps_written,
    );

    // Stream samples directly from the 32 B slot Vec (no Vec<StackSample>
    // materialisation). For each surviving slot we borrow the callchain
    // from `fingerprint_dict` and feed it straight into
    // `write_stack_sample_borrowed`, derive `ip` on the fly from the
    // borrowed slice (first non-context-marker IP), and apply
    // cpu_filter / time==0 skip in line.
    let t = Instant::now();
    let mut skipped_zero_time = 0u64;
    let mut cpu_filtered = 0u64;
    let mut pid_filtered = 0u64;
    let mut fp_miss = 0u64;
    let mut fallback_comms: HashSet<(u32, u32, SampleCommFallback)> = HashSet::new();
    for slot in &window_slots {
        if slot.time == 0 {
            skipped_zero_time += 1;
            continue;
        }
        if let Some(ref cpu_set) = options.cpu_filter
            && !cpu_set.contains(&slot.cpu)
        {
            cpu_filtered += 1;
            continue;
        }
        if let Some(ref exclude) = options.exclude_pids
            && is_excluded_task(exclude, slot.pid, slot.tid)
        {
            pid_filtered += 1;
            continue;
        }
        let (ip, callchain): (u64, &[u64]) = if slot.fingerprint != 0 {
            match fingerprint_dict.get(&slot.fingerprint) {
                Some((nr, ips)) => {
                    let dict_nr = (*nr as usize).min(MAX_CALLCHAIN_DEPTH);
                    let slot_len = (slot.callchain_len as usize).min(MAX_CALLCHAIN_DEPTH);
                    let len = slot_len.min(dict_nr).min(ips.len());
                    let chain = &ips[..len];
                    let mut leaf_ip = 0u64;
                    for &candidate in chain {
                        if !is_perf_context_marker(candidate) {
                            leaf_ip = candidate;
                            break;
                        }
                    }
                    (leaf_ip, chain)
                }
                None => {
                    fp_miss += 1;
                    continue;
                }
            }
        } else {
            (0, &[][..])
        };
        let time = slot.time;
        let identity = sample_perf_ids(slot.pid, slot.tid, slot.time, &record_by_id);
        if let Some(fallback) = identity.fallback {
            let key = (identity.pid, identity.tid, fallback);
            if fallback_comms.insert(key) {
                let comm_time = time.saturating_sub(1);
                let comm_bytes = build_raw_comm_event_for_synth(
                    identity.pid,
                    identity.tid,
                    fallback.comm(),
                    comm_time,
                );
                writer.write_raw_record(&comm_bytes)?;
                stats.maps_written += 1;
            }
        }
        writer.write_stack_sample_borrowed(
            identity.pid,
            identity.tid,
            time,
            slot.cpu,
            ip,
            callchain,
        )?;
        stats.samples_written += 1;
    }
    drop(window_slots);
    drop(fingerprint_dict);
    if skipped_zero_time > 0 {
        log::warn!(
            "Skipped {} sample(s) with time=0 (uninitialized slots or idle NMI)",
            skipped_zero_time,
        );
    }
    if fp_miss > 0 {
        log::warn!(
            "Skipped {} sample(s) whose fingerprint was missing from the filtered dict (defensive)",
            fp_miss,
        );
    }
    log::info!(
        "[convert/stage] sample stream emit in {:.2}s: {} samples written, {} cpu_filtered, {} pid_filtered, {} time0",
        t.elapsed().as_secs_f64(),
        stats.samples_written,
        cpu_filtered,
        pid_filtered,
        skipped_zero_time,
    );

    let t = Instant::now();
    writer.finalize()?;
    log::info!(
        "[convert/stage] perf.data finalize done in {:.2}s",
        t.elapsed().as_secs_f64(),
    );
    stats.output_size = std::fs::metadata(output_path).map(|m| m.len()).unwrap_or(0);

    if has_filter {
        if stats.samples_written == 0 {
            log::warn!("Slice produced 0 samples — the filter criteria may not match any data");
        }
        log::info!(
            "Slice conversion complete: {} → {} samples, {} processes, {} maps → {} bytes",
            stats.total_samples,
            stats.samples_written,
            stats.procs_written,
            stats.maps_written,
            stats.output_size,
        );
    } else {
        log::info!(
            "Conversion complete: {} samples, {} processes, {} maps → {} bytes",
            stats.samples_written,
            stats.procs_written,
            stats.maps_written,
            stats.output_size,
        );
    }

    Ok(stats)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::daemon::pmu::task_event_index::{PID_FLAG_HAS_COMM, PID_FLAG_IS_MAIN_THREAD};

    fn record(id: u32, tgid: u32, ppid: u32, comm: Option<&str>) -> PidRecord {
        let mut record = PidRecord {
            id,
            tgid,
            ppid,
            flags: if id == tgid {
                PID_FLAG_IS_MAIN_THREAD
            } else {
                0
            },
            ..PidRecord::ZERO
        };
        if let Some(comm) = comm {
            let bytes = comm.as_bytes();
            let len = bytes.len().min(record.comm.len());
            record.comm[..len].copy_from_slice(&bytes[..len]);
            record.flags |= PID_FLAG_HAS_COMM;
        }
        record
    }

    #[test]
    fn shared_metadata_preserves_snapshot_boundaries_and_empty_input_policy() {
        use crate::daemon::pmu::core::pmu_file::PmuFileHeader;
        use std::io::Write;
        use std::os::fd::AsRawFd;

        let mut file = tempfile::NamedTempFile::new().unwrap();
        file.as_file().set_len(12288).unwrap();
        let mut header = PmuFileHeader {
            task_pid_record_offset: 4096,
            task_pid_record_max: 2,
            task_pid_generation_depth: 1,
            task_mmap_pool_offset: 8192,
            task_mmap_pool_max: 3,
            ..PmuFileHeader::default()
        };
        file.write_all(header.to_bytes()).unwrap();
        let task = record(1, 1, 0, Some("task"));
        assert_eq!(
            unsafe {
                libc::pwrite(
                    file.as_raw_fd(),
                    (&task as *const PidRecord).cast(),
                    64,
                    4160,
                )
            },
            64
        );
        let maps = [
            MmapSlot {
                pid: 1,
                addr: 10,
                len: 1,
                ..MmapSlot::ZERO
            },
            MmapSlot::ZERO,
            MmapSlot {
                pid: 1,
                addr: 20,
                len: 1,
                ..MmapSlot::ZERO
            },
        ];
        assert_eq!(
            unsafe { libc::pwrite(file.as_raw_fd(), maps.as_ptr().cast(), 192, 8192) },
            192
        );
        let reader = PmuFileReader::open(file.path()).unwrap();
        assert!(
            load_task_metadata_via_index(&reader, &HashSet::from([0]), None, None)
                .unwrap()
                .is_empty()
        );
        let pids = HashSet::from([1]);
        let metadata = load_task_metadata_via_index(&reader, &pids, None, None).unwrap();
        assert_eq!(metadata.len(), 1);
        assert_eq!(metadata[0].1.len(), 1);
        assert_eq!(metadata[0].1[0].addr, 20);

        file.as_file().set_len(8192).unwrap();
        assert!(
            load_task_metadata_via_index(&reader, &pids, None, None)
                .unwrap()
                .is_empty()
        );
        header.task_pid_record_max = 0;
        header.task_mmap_pool_offset = u64::MAX;
        use std::os::unix::fs::FileExt;
        file.as_file().write_all_at(header.to_bytes(), 0).unwrap();
        let reader = PmuFileReader::open(file.path()).unwrap();
        assert!(
            load_task_metadata_via_index(&reader, &pids, None, None)
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn canonical_records_collapse_restart_snapshots_to_latest() {
        let mut old = record(42, 42, 1, Some("old"));
        old.creation_order = 3;
        let mut latest = record(42, 42, 7, Some("latest"));
        latest.creation_order = 9;

        let records = canonicalize_pid_records(vec![latest, old]);

        assert_eq!(records.len(), 1);
        assert_eq!(records[0].creation_order, 9);
        assert_eq!(records[0].ppid, 7);
    }

    #[test]
    fn canonical_records_collapse_pid_reuse_to_latest_lifecycle() {
        let mut first = record(42, 42, 1, Some("first"));
        first.fork_time_ns = 100;
        first.exit_time_ns = 200;
        first.creation_order = 1;
        let mut second = record(42, 42, 9, Some("second"));
        second.fork_time_ns = 300;
        second.creation_order = 2;

        let records = canonicalize_pid_records(vec![second, first]);

        assert_eq!(records.len(), 1);
        assert_eq!(records[0].fork_time_ns, 300);
    }

    #[test]
    fn canonical_records_drop_snapshot_duplicate_of_live_runtime_task() {
        let mut runtime = record(42, 42, 1, Some("runtime"));
        runtime.fork_time_ns = 100;
        runtime.creation_order = 1;
        let mut restart_snapshot = record(42, 42, 1, Some("runtime"));
        restart_snapshot.creation_order = 2;

        let records = canonicalize_pid_records(vec![runtime, restart_snapshot]);

        assert_eq!(records.len(), 1);
        assert_eq!(records[0].fork_time_ns, runtime.fork_time_ns);
        assert_eq!(records[0].creation_order, runtime.creation_order);
    }

    #[test]
    fn missing_comm_inherits_parent_comm() {
        let parent = record(10, 10, 1, Some("parent"));
        let child = record(20, 20, 10, None);
        let explicit_comm = HashMap::from([(parent.id, comm_from_record(&parent).unwrap())]);
        let record_by_id: HashMap<u32, Vec<PidRecord>> =
            HashMap::from([(parent.id, vec![parent]), (child.id, vec![child])]);

        assert_eq!(
            resolve_record_comm(&child, &explicit_comm, &record_by_id),
            "parent"
        );
    }

    #[test]
    fn missing_thread_comm_inherits_tgid_comm_first() {
        let main = record(100, 100, 1, Some("main"));
        let thread = record(101, 100, 0, None);
        let explicit_comm = HashMap::from([(main.id, comm_from_record(&main).unwrap())]);
        let record_by_id: HashMap<u32, Vec<PidRecord>> =
            HashMap::from([(main.id, vec![main]), (thread.id, vec![thread])]);

        assert_eq!(
            resolve_record_comm(&thread, &explicit_comm, &record_by_id),
            "main"
        );
    }

    fn exec_slot(pgoff: u64, filename_fp: u64, time_ns: u64, is_exec: u32) -> MmapSlot {
        MmapSlot {
            pgoff,
            filename_fp,
            time_ns,
            is_exec,
            ..MmapSlot::ZERO
        }
    }

    #[test]
    fn exec_mmap_fallback_uses_basename() {
        let mmap2s = vec![exec_slot(0, 0xABCD, 100, 1)];
        let filename_map = HashMap::from([(0xABCDu64, b"/usr/bin/dd".to_vec())]);
        assert_eq!(
            comm_from_exec_mmap(&mmap2s, &filename_map).as_deref(),
            Some("dd")
        );
    }

    #[test]
    fn exec_mmap_fallback_prefers_main_executable_over_library() {
        // Main binary maps at pgoff 0; libc's exec segment maps later at a
        // non-zero pgoff. The fallback must pick the main binary.
        let mmap2s = vec![exec_slot(0, 1, 100, 1), exec_slot(0x2000, 2, 200, 1)];
        let filename_map = HashMap::from([
            (1u64, b"/usr/bin/dd".to_vec()),
            (2u64, b"/usr/lib64/libc.so.6".to_vec()),
        ]);
        assert_eq!(
            comm_from_exec_mmap(&mmap2s, &filename_map).as_deref(),
            Some("dd")
        );
    }

    #[test]
    fn exec_mmap_fallback_picks_latest_execve_target() {
        // taskset → dd exec chain: both main-executable mappings survive in
        // the FIFO ring; the later execve target (dd) wins.
        let mmap2s = vec![exec_slot(0, 1, 100, 1), exec_slot(0, 2, 200, 1)];
        let filename_map = HashMap::from([
            (1u64, b"/usr/bin/taskset".to_vec()),
            (2u64, b"/usr/bin/dd".to_vec()),
        ]);
        assert_eq!(
            comm_from_exec_mmap(&mmap2s, &filename_map).as_deref(),
            Some("dd")
        );
    }

    #[test]
    fn exec_mmap_fallback_none_without_exec_mapping() {
        let mmap2s = vec![exec_slot(0, 1, 100, 0)];
        let filename_map = HashMap::from([(1u64, b"/usr/bin/dd".to_vec())]);
        assert_eq!(comm_from_exec_mmap(&mmap2s, &filename_map), None);
    }

    #[test]
    fn missing_comm_falls_back_to_reason() {
        let child = record(20, 20, 10, None);
        let explicit_comm = HashMap::new();
        let record_by_id: HashMap<u32, Vec<PidRecord>> = HashMap::from([(child.id, vec![child])]);

        assert_eq!(
            resolve_record_comm(&child, &explicit_comm, &record_by_id),
            "[missing-comm]"
        );
    }

    #[test]
    fn missing_comm_marks_short_lived_process() {
        let mut child = record(20, 20, 10, None);
        child.fork_time_ns = 1_000;
        child.exit_time_ns = child.fork_time_ns + SHORT_LIVED_THRESHOLD_NS;
        let explicit_comm = HashMap::new();
        let record_by_id: HashMap<u32, Vec<PidRecord>> = HashMap::from([(child.id, vec![child])]);

        assert_eq!(
            resolve_record_comm(&child, &explicit_comm, &record_by_id),
            "[short-lived]"
        );
    }

    #[test]
    fn missing_comm_marks_exited_process_after_threshold() {
        let mut child = record(20, 20, 10, None);
        child.fork_time_ns = 1_000;
        child.exit_time_ns = child.fork_time_ns + SHORT_LIVED_THRESHOLD_NS + 1;
        let explicit_comm = HashMap::new();
        let record_by_id: HashMap<u32, Vec<PidRecord>> = HashMap::from([(child.id, vec![child])]);

        assert_eq!(
            resolve_record_comm(&child, &explicit_comm, &record_by_id),
            "[exited-nocomm]"
        );
    }

    #[test]
    fn sample_ids_are_normalized_to_tgid_tid() {
        let mut thread = record(101, 100, 0, Some("worker"));
        thread.fork_time_ns = 1_000;
        let record_by_id: HashMap<u32, Vec<PidRecord>> = HashMap::from([(thread.id, vec![thread])]);

        assert_eq!(
            sample_perf_ids(101, 101, 1_001, &record_by_id),
            SampleIdentity {
                pid: 100,
                tid: 101,
                fallback: None,
            }
        );
    }

    #[test]
    fn sample_ids_mark_pid_reuse_when_sample_predates_record() {
        let mut thread = record(101, 100, 0, Some("worker"));
        thread.fork_time_ns = 1_000;
        let record_by_id: HashMap<u32, Vec<PidRecord>> = HashMap::from([(thread.id, vec![thread])]);

        assert_eq!(
            sample_perf_ids(101, 101, 999, &record_by_id),
            SampleIdentity {
                pid: 101,
                tid: 101,
                fallback: Some(SampleCommFallback::PidReused),
            }
        );
    }

    #[test]
    fn sample_ids_mark_after_exit_when_sample_is_late() {
        let mut thread = record(101, 100, 0, Some("worker"));
        thread.fork_time_ns = 1_000;
        thread.exit_time_ns = 2_000;
        let record_by_id: HashMap<u32, Vec<PidRecord>> = HashMap::from([(thread.id, vec![thread])]);

        assert_eq!(
            sample_perf_ids(101, 101, 2_001, &record_by_id),
            SampleIdentity {
                pid: 101,
                tid: 101,
                fallback: Some(SampleCommFallback::AfterExit),
            }
        );
    }

    #[test]
    fn sample_ids_fall_back_when_metadata_is_missing() {
        let record_by_id: HashMap<u32, Vec<PidRecord>> = HashMap::new();

        assert_eq!(
            sample_perf_ids(101, 101, 1_000, &record_by_id),
            SampleIdentity {
                pid: 101,
                tid: 101,
                fallback: Some(SampleCommFallback::NoTaskMeta),
            }
        );
    }

    #[test]
    fn sample_ids_searches_all_generations_before_pid_reuse() {
        // Generation 1: PID 101 forked at 500, exited at 1_000.
        let mut gen1 = record(101, 100, 0, Some("worker"));
        gen1.fork_time_ns = 500;
        gen1.exit_time_ns = 1_000;

        // Generation 2: same PID 101 reused, forked at 1_500, exited at 2_000.
        let mut gen2 = record(101, 100, 0, Some("worker"));
        gen2.fork_time_ns = 1_500;
        gen2.exit_time_ns = 2_000;

        // Emulate generational slot wrapping: gen2 sits at a lower slot index
        // than gen1, so the Vec order is NOT sorted by fork_time_ns.
        let record_by_id: HashMap<u32, Vec<PidRecord>> = HashMap::from([(101, vec![gen2, gen1])]);

        // slot_time 750: between gen1 fork and gen2 fork → matches gen1.
        assert_eq!(
            sample_perf_ids(101, 101, 750, &record_by_id),
            SampleIdentity {
                pid: 100,
                tid: 101,
                fallback: None,
            }
        );

        // slot_time 1_250: between gen1 exit and gen2 fork → gap → PidReused.
        assert_eq!(
            sample_perf_ids(101, 101, 1_250, &record_by_id),
            SampleIdentity {
                pid: 101,
                tid: 101,
                fallback: Some(SampleCommFallback::PidReused),
            }
        );

        // slot_time 1_750: between gen2 fork and gen2 exit → matches gen2.
        assert_eq!(
            sample_perf_ids(101, 101, 1_750, &record_by_id),
            SampleIdentity {
                pid: 100,
                tid: 101,
                fallback: None,
            }
        );

        // slot_time 400: before *all* generations → true pid reuse.
        assert_eq!(
            sample_perf_ids(101, 101, 400, &record_by_id),
            SampleIdentity {
                pid: 101,
                tid: 101,
                fallback: Some(SampleCommFallback::PidReused),
            }
        );

        // slot_time 2_001: after gen2 exit, no future generation → AfterExit.
        assert_eq!(
            sample_perf_ids(101, 101, 2_001, &record_by_id),
            SampleIdentity {
                pid: 101,
                tid: 101,
                fallback: Some(SampleCommFallback::AfterExit),
            }
        );
    }

    fn timed_record(fork: u64, exit: u64) -> PidRecord {
        let mut r = record(42, 42, 1, Some("t"));
        r.fork_time_ns = fork;
        r.exit_time_ns = exit;
        r
    }

    #[test]
    fn window_filter_drops_records_that_exited_before_window() {
        // case A: exit_time_ns < from_ns → fully before window → drop.
        let r = timed_record(100, 500);
        assert!(!record_intersects_window(&r, 1_000, 2_000));
    }

    #[test]
    fn window_filter_drops_records_born_after_window() {
        // case B: fork_time_ns > to_ns → fully after window → drop.
        let r = timed_record(3_000, 0);
        assert!(!record_intersects_window(&r, 1_000, 2_000));
    }

    #[test]
    fn window_filter_keeps_records_spanning_entire_window() {
        // case C: forked before window, still alive → keep.
        let r = timed_record(500, 0);
        assert!(record_intersects_window(&r, 1_000, 2_000));
    }

    #[test]
    fn window_filter_keeps_proc_snapshot_records() {
        // case D: fork_time_ns == 0 (proc snapshot), still alive → keep.
        let r = timed_record(0, 0);
        assert!(record_intersects_window(&r, 1_000, 2_000));
    }

    #[test]
    fn window_filter_keeps_records_forked_inside_window_and_alive() {
        // case E: forked inside window, still alive → keep.
        let r = timed_record(1_500, 0);
        assert!(record_intersects_window(&r, 1_000, 2_000));
    }

    #[test]
    fn window_filter_keeps_records_exited_at_window_start_boundary() {
        // exit_time_ns == from_ns → still intersects (inclusive).
        let r = timed_record(100, 1_000);
        assert!(record_intersects_window(&r, 1_000, 2_000));
    }

    #[test]
    fn window_filter_keeps_records_forked_at_window_end_boundary() {
        // fork_time_ns == to_ns → still intersects (inclusive).
        let r = timed_record(2_000, 0);
        assert!(record_intersects_window(&r, 1_000, 2_000));
    }

    #[test]
    fn slot_within_window_end_keeps_proc_snapshot() {
        assert!(slot_within_window_end(0, 1_000));
    }

    #[test]
    fn slot_within_window_end_keeps_at_or_before_to() {
        assert!(slot_within_window_end(500, 1_000));
        assert!(slot_within_window_end(1_000, 1_000));
    }

    #[test]
    fn slot_within_window_end_drops_after_to() {
        assert!(!slot_within_window_end(1_001, 1_000));
    }
}
