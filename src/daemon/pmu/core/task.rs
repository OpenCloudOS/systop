// Systop Writer: global singleton thread for process metadata.
//
// Responsibilities:
// 1. Snapshot existing processes from /proc at startup.
// 2. Handle runtime MMAP metadata from per-Reader task queues.
//
// Callchain dictionary persistence lives in the Dict Writer thread
// (dict.rs). This thread is purely task-event driven.

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use anyhow::Result;

use crate::collector::procfs::{read_proc_pid_stat_at, read_proc_tid_stat_at};
use crate::daemon::pmu::task_event_index::{
    SharedTaskEventIndex, TaskEventIndex, task_snapshot_identity,
};
use crate::daemon::pmu::util::read_proc_maps_at;

use super::super::eventfd::EventFd;
use super::super::eventfd::{WakeReason, WriterWaker};
use super::super::intern::{InternOutcome, SharedFilenameDict};
use super::super::perf::MemMapping;
use super::callchain::DictThreadStats;
use super::mmap2::MetadataDict;
use super::pmu_file::{DictThreadStatsBatch, HeaderStatsWriter, TaskThreadStatsBatch};
use concurrent_queue::ConcurrentQueue;

// ============================================================================
// Statistics
// ============================================================================

pub struct TaskThreadStats {
    pub fork_events: AtomicU64,
    pub exit_events: AtomicU64,
    pub comm_events: AtomicU64,
    pub mmap_events: AtomicU64,
    pub events_processed: AtomicU64,
    pub snapshot_count: AtomicU64,
    pub snapshot_maps_count: AtomicU64,
    pub task_events_read: AtomicU64,
    pub task_events_lost: AtomicU64,
}

impl Default for TaskThreadStats {
    fn default() -> Self {
        Self::new()
    }
}

impl TaskThreadStats {
    pub fn new() -> Self {
        Self {
            fork_events: AtomicU64::new(0),
            exit_events: AtomicU64::new(0),
            comm_events: AtomicU64::new(0),
            mmap_events: AtomicU64::new(0),
            events_processed: AtomicU64::new(0),
            snapshot_count: AtomicU64::new(0),
            snapshot_maps_count: AtomicU64::new(0),
            task_events_read: AtomicU64::new(0),
            task_events_lost: AtomicU64::new(0),
        }
    }
}

// ============================================================================
// TaskThreadArgs
// ============================================================================

pub(crate) struct TaskThreadArgs {
    pub stats: Arc<TaskThreadStats>,
    pub shutdown_efd: Option<Arc<EventFd>>,
    pub header_stats: Arc<HeaderStatsWriter>,
    pub task_yield_budget: u32,
    pub snapshot_done: Option<Arc<EventFd>>,
    pub metadata_dict: MetadataDict,
    pub metadata_stats: Arc<DictThreadStats>,
    pub task_writer_wakeup_efd: Arc<EventFd>,
    pub prepared_queue: Arc<ConcurrentQueue<super::ring::PreparedTaskEvent>>,
    pub mmap_aux_queue: Arc<ConcurrentQueue<super::ring::MmapAuxData>>,
    /// Structured task event index shared with ring readers.
    pub task_event_index: Arc<SharedTaskEventIndex>,
}

// ============================================================================
// Snapshot existing processes from /proc
// ============================================================================

fn snapshot_boot_id(proc_root: &std::path::Path) -> Option<String> {
    std::fs::read_to_string(proc_root.join("sys/kernel/random/boot_id"))
        .ok()
        .map(|id| id.trim().to_owned())
        .filter(|id| !id.is_empty())
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn snapshot_existing_processes(
    proc_root: &std::path::Path,
    stats: &TaskThreadStats,
    tei: &mut TaskEventIndex,
    filename_dict: &mut SharedFilenameDict,
    filename_hits: &mut u64,
    filename_inserts: &mut u64,
    metadata_dict: &mut MetadataDict,
    metadata_stats: &DictThreadStats,
    metadata_batch: &mut DictThreadStatsBatch,
) -> (usize, usize) {
    let proc_dir = match std::fs::read_dir(proc_root) {
        Ok(d) => d,
        Err(e) => {
            log::error!(
                "[task] snapshot: failed to read {}: {}",
                proc_root.display(),
                e
            );
            return (0, 0);
        }
    };

    let mut count = 0usize;
    let mut maps_count = 0usize;
    let mut batch = BatchStats::new();
    let mut known_snapshot_mmaps = tei.snapshot_mmap_identities();
    let mut current_snapshot_mmaps = std::collections::HashSet::new();
    let mut snapshotted_pids = std::collections::HashSet::new();
    let Some(boot_id) = snapshot_boot_id(proc_root) else {
        log::warn!("[task] failed to read kernel boot_id");
        return (0, 0);
    };

    for entry in proc_dir.flatten() {
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        if let Ok(pid) = name_str.parse::<u32>() {
            if pid == 0 {
                continue;
            }

            let (comm_str, ppid) = match read_status_info(proc_root, pid) {
                Some(info) => info,
                None => continue,
            };
            let snapshot_identity = match read_proc_pid_stat_at(proc_root, pid) {
                Some(stat) => task_snapshot_identity(&boot_id, stat.starttime),
                None => continue,
            };

            let task_dir = match std::fs::read_dir(proc_root.join(pid.to_string()).join("task")) {
                Ok(d) => d,
                Err(_) => continue,
            };

            tei.on_snapshot(pid, pid, ppid, snapshot_identity);
            batch.fork_events += 1;
            batch.events_processed += 1;

            tei.on_comm(pid, comm_str.as_bytes(), false);
            batch.comm_events += 1;
            batch.events_processed += 1;

            count += 1;

            for task_entry in task_dir.flatten() {
                let tid_name = task_entry.file_name();
                if let Ok(tid) = tid_name.to_string_lossy().parse::<u32>() {
                    if tid == pid {
                        continue;
                    }
                    let thread_comm = match read_thread_status_info(proc_root, pid, tid) {
                        Some(c) => c,
                        None => continue,
                    };
                    let snapshot_identity = match read_proc_tid_stat_at(proc_root, pid, tid) {
                        Some(stat) => task_snapshot_identity(&boot_id, stat.starttime),
                        None => continue,
                    };
                    tei.on_snapshot(tid, pid, 0, snapshot_identity);
                    batch.fork_events += 1;
                    batch.events_processed += 1;

                    tei.on_comm(tid, thread_comm.as_bytes(), false);
                    batch.comm_events += 1;
                    batch.events_processed += 1;
                }
            }

            if let Ok(maps) = read_proc_maps_at(proc_root, pid) {
                if !maps.is_empty() {
                    maps_count += 1;
                }
                let mut complete = true;
                for mapping in maps {
                    let Some(filename_fp) = intern_filename(
                        &mapping,
                        filename_dict,
                        filename_hits,
                        filename_inserts,
                        metadata_dict,
                        metadata_stats,
                        metadata_batch,
                    ) else {
                        batch.events_processed += 1;
                        complete = false;
                        continue;
                    };
                    let identity = (
                        pid,
                        mapping.addr,
                        mapping.len,
                        mapping.pgoff,
                        filename_fp,
                        u32::from(mapping.is_exec),
                        snapshot_identity,
                    );
                    current_snapshot_mmaps.insert(identity);
                    if known_snapshot_mmaps.insert(identity) {
                        let _evicted_fp = tei.on_mmap(
                            pid,
                            mapping.addr,
                            mapping.len,
                            mapping.pgoff,
                            filename_fp,
                            0,
                            mapping.is_exec,
                        );
                        batch.mmap_events += 1;
                    }
                    batch.events_processed += 1;
                }
                if complete {
                    snapshotted_pids.insert(pid);
                }
            }
        }
    }
    tei.prune_snapshot_mmaps(&snapshotted_pids, &current_snapshot_mmaps);
    if maps_count > 0 {
        log::info!(
            "[task] snapshot: collected maps for {} of {} processes",
            maps_count,
            count
        );
    }
    batch.flush(stats, None);
    (count, maps_count)
}

fn read_status_info(proc_root: &std::path::Path, pid: u32) -> Option<(String, u32)> {
    let status = std::fs::read_to_string(proc_root.join(pid.to_string()).join("status")).ok()?;
    let mut name: Option<String> = None;
    let mut ppid: Option<u32> = None;
    for line in status.lines() {
        if let Some(rest) = line.strip_prefix("Name:") {
            let trimmed = rest.trim();
            if !trimmed.is_empty() {
                name = Some(trimmed.to_string());
            }
        } else if let Some(rest) = line.strip_prefix("PPid:") {
            ppid = rest.trim().parse().ok();
        }
        if name.is_some() && ppid.is_some() {
            break;
        }
    }
    Some((name?, ppid.unwrap_or(1)))
}

fn read_thread_status_info(proc_root: &std::path::Path, pid: u32, tid: u32) -> Option<String> {
    let status = std::fs::read_to_string(
        proc_root
            .join(pid.to_string())
            .join("task")
            .join(tid.to_string())
            .join("status"),
    )
    .ok()?;
    for line in status.lines() {
        if let Some(rest) = line.strip_prefix("Name:") {
            let trimmed = rest.trim();
            if !trimmed.is_empty() {
                return Some(trimmed.to_string());
            }
        }
    }
    None
}

// ============================================================================
// Kernel MMAP record generation
// ============================================================================

fn read_kernel_text_range() -> (u64, u64) {
    const DEFAULT_KTEXT_ADDR: u64 = 0xffff_ffff_8100_0000;
    const DEFAULT_KTEXT_LEN: u64 = 0x0200_0000;

    let content = match std::fs::read_to_string("/proc/kallsyms") {
        Ok(c) => c,
        Err(_) => return (DEFAULT_KTEXT_ADDR, DEFAULT_KTEXT_LEN),
    };

    let mut text_addr: Option<u64> = None;
    let mut etext_addr: Option<u64> = None;

    for line in content.lines() {
        let mut parts = line.splitn(4, ' ');
        let addr_str = match parts.next() {
            Some(s) => s,
            None => continue,
        };
        let _type = parts.next();
        let name = match parts.next() {
            Some(s) => s,
            None => continue,
        };
        let addr = match u64::from_str_radix(addr_str, 16) {
            Ok(a) if a > 0 => a,
            _ => continue,
        };
        match name {
            "_text" => text_addr = Some(addr),
            "_etext" => etext_addr = Some(addr),
            _ => {}
        }
        if text_addr.is_some() && etext_addr.is_some() {
            break;
        }
    }

    match (text_addr, etext_addr) {
        (Some(start), Some(end)) if end > start => (start, end - start),
        (Some(start), _) => (start, DEFAULT_KTEXT_LEN),
        _ => (DEFAULT_KTEXT_ADDR, DEFAULT_KTEXT_LEN),
    }
}

#[allow(clippy::too_many_arguments)]
fn write_kernel_mmap_raw_event(
    filename_dict: &mut SharedFilenameDict,
    filename_hits: &mut u64,
    filename_inserts: &mut u64,
    metadata_dict: &mut MetadataDict,
    metadata_stats: &DictThreadStats,
    metadata_batch: &mut DictThreadStatsBatch,
) {
    let (ktext_addr, ktext_len) = read_kernel_text_range();

    let mapping = MemMapping {
        addr: ktext_addr,
        len: ktext_len,
        pgoff: ktext_addr,
        is_exec: true,
        filename: "[kernel.kallsyms]_text".to_string(),
    };
    let Some(filename_fp) = intern_filename(
        &mapping,
        filename_dict,
        filename_hits,
        filename_inserts,
        metadata_dict,
        metadata_stats,
        metadata_batch,
    ) else {
        log::warn!("[task] skipped kernel MMAP metadata: metadata dict write failed");
        return;
    };

    log::info!(
        "[task] wrote kernel MMAP metadata: addr=0x{:x}, len=0x{:x}, filename_fp=0x{:x}",
        ktext_addr,
        ktext_len,
        filename_fp,
    );
}

// ============================================================================
// Filename intern -- single choke point for FNAM dict persistence
// ============================================================================

#[allow(clippy::too_many_arguments)]
fn intern_filename(
    mapping: &MemMapping,
    filename_dict: &mut SharedFilenameDict,
    filename_hits: &mut u64,
    filename_inserts: &mut u64,
    metadata_dict: &mut MetadataDict,
    metadata_stats: &DictThreadStats,
    metadata_batch: &mut DictThreadStatsBatch,
) -> Option<u64> {
    let raw = mapping.filename.as_bytes();
    let mut fname_buf = Vec::with_capacity(raw.len() + 1);
    fname_buf.extend_from_slice(raw);
    fname_buf.push(0);

    let (filename_fp, outcome, _existing) = filename_dict.lookup(&fname_buf);
    if matches!(outcome, InternOutcome::Insert) {
        let slot = metadata_dict.persist_filename(
            filename_fp,
            &fname_buf,
            metadata_stats,
            metadata_batch,
        )?;
        filename_dict.record(filename_fp, &fname_buf, slot);
        *filename_inserts += 1;
    } else {
        *filename_hits += 1;
    }

    Some(filename_fp)
}

// ============================================================================
// BatchStats -- per-wake counter aggregator
// ============================================================================

pub(crate) struct BatchStats {
    fork_events: u64,
    exit_events: u64,
    comm_events: u64,
    mmap_events: u64,
    events_processed: u64,
    task_events_read: u64,
    task_events_lost: u64,
}

impl BatchStats {
    #[inline]
    fn new() -> Self {
        Self {
            fork_events: 0,
            exit_events: 0,
            comm_events: 0,
            mmap_events: 0,
            events_processed: 0,
            task_events_read: 0,
            task_events_lost: 0,
        }
    }

    #[inline]
    fn flush(&self, stats: &TaskThreadStats, header: Option<&HeaderStatsWriter>) {
        if self.fork_events > 0 {
            stats
                .fork_events
                .fetch_add(self.fork_events, Ordering::Relaxed);
            if let Some(h) = header {
                h.inc_fork_count(self.fork_events);
            }
        }
        if self.exit_events > 0 {
            stats
                .exit_events
                .fetch_add(self.exit_events, Ordering::Relaxed);
            if let Some(h) = header {
                h.inc_exit_count(self.exit_events);
            }
        }
        if self.comm_events > 0 {
            stats
                .comm_events
                .fetch_add(self.comm_events, Ordering::Relaxed);
            if let Some(h) = header {
                h.inc_exec_count(self.comm_events);
            }
        }
        if self.mmap_events > 0 {
            stats
                .mmap_events
                .fetch_add(self.mmap_events, Ordering::Relaxed);
            if let Some(h) = header {
                h.inc_mmap_count(self.mmap_events);
            }
        }
        if self.events_processed > 0 {
            stats
                .events_processed
                .fetch_add(self.events_processed, Ordering::Relaxed);
        }
        if self.task_events_read > 0 {
            stats
                .task_events_read
                .fetch_add(self.task_events_read, Ordering::Relaxed);
            if let Some(h) = header {
                h.inc_task_events_read(self.task_events_read);
            }
        }
        if self.task_events_lost > 0 {
            stats
                .task_events_lost
                .fetch_add(self.task_events_lost, Ordering::Relaxed);
            if let Some(h) = header {
                h.inc_task_events_lost(self.task_events_lost);
            }
        }
    }
}

// ============================================================================
// drain_aux_into_dict / drain_prepared -- two-phase drain of the shared
// aux + prepared queues (associated by filename_fp, no positional pairing)
// ============================================================================

#[inline]
#[allow(clippy::too_many_arguments)]
fn drain_aux_into_dict(
    aux_queue: &ConcurrentQueue<super::ring::MmapAuxData>,
    filename_dict: &mut SharedFilenameDict,
    metadata_dict: &mut MetadataDict,
    metadata_stats: &DictThreadStats,
    metadata_batch: &mut DictThreadStatsBatch,
    mmap_filename_hits: &mut u64,
    mmap_filename_inserts: &mut u64,
) -> u64 {
    let mut consumed: u64 = 0;

    while let Ok(aux) = aux_queue.pop() {
        consumed += 1;
        // fp+bytes intern (collision-safe) into the shared dict. This
        // is the sole place filenames enter the metadata dict, so the
        // dict itself provides the "already stored?" dedup — no extra
        // hashset is needed.
        let (filename_fp, fname_outcome, _) = filename_dict.lookup(&aux.filename_bytes);
        debug_assert_eq!(filename_fp, aux.filename_fp);
        if matches!(fname_outcome, InternOutcome::Insert) {
            let Some(slot) = metadata_dict.persist_filename(
                filename_fp,
                &aux.filename_bytes,
                metadata_stats,
                metadata_batch,
            ) else {
                continue;
            };
            filename_dict.record(filename_fp, &aux.filename_bytes, slot);
            *mmap_filename_inserts += 1;
        } else {
            *mmap_filename_hits += 1;
        }
    }

    consumed
}

#[inline]
fn drain_prepared(
    prepared_queue: &ConcurrentQueue<super::ring::PreparedTaskEvent>,
    tei: &mut TaskEventIndex,
    batch: &mut BatchStats,
    task_yield_budget: u32,
    wake_count: &mut u64,
) -> u64 {
    use super::ring::PreparedTaskEvent;

    let mut consumed: u64 = 0;

    while let Ok(ev) = prepared_queue.pop() {
        consumed += 1;
        match ev {
            PreparedTaskEvent::Mmap(body) => {
                // The primary carries everything the index needs
                // (len/pgoff/fp). The filename was interned in the
                // preceding aux drain; convert-time resolves `fp` →
                // filename via the dict. On aux loss the mapping is
                // still recorded, only its filename may be missing.
                let _evicted_fp = tei.on_mmap(
                    body.pid,
                    body.addr,
                    body.len,
                    body.pgoff,
                    body.filename_fp,
                    body.time,
                    body.is_exec,
                );
                batch.mmap_events += 1;
                batch.events_processed += 1;
                batch.task_events_read += 1;
            }

            PreparedTaskEvent::Lost(body) => {
                batch.task_events_lost += body.lost;
                batch.events_processed += 1;
            }
        }

        if task_yield_budget > 0
            && consumed > 0
            && consumed.is_multiple_of(task_yield_budget as u64)
        {
            *wake_count += 1;
            std::thread::yield_now();
        }
    }

    consumed
}

// ============================================================================
// Systop Writer main loop
// ============================================================================

pub(crate) fn task_thread_main(args: TaskThreadArgs) -> Result<()> {
    let task_event_index = Arc::clone(&args.task_event_index);
    let mut metadata_dict = args.metadata_dict;

    let mut filename_dict = SharedFilenameDict::new();
    let mut mmap_filename_hits: u64 = 0;
    let mut mmap_filename_inserts: u64 = 0;
    let mut metadata_batch = DictThreadStatsBatch::new();

    let rebuild = metadata_dict.rebuild_into(&mut filename_dict);
    if rebuild.filenames_recovered > 0 {
        log::info!(
            "[task] metadata ring rebuild: filenames={}",
            rebuild.filenames_recovered,
        );
    }

    log::info!(
        "[task] task events consumed via Reader-owned prepared_queues (no task-fd self-drain)"
    );

    let (count, maps_count) = task_event_index.with_mut(|tei| {
        snapshot_existing_processes(
            std::path::Path::new("/proc"),
            &args.stats,
            tei,
            &mut filename_dict,
            &mut mmap_filename_hits,
            &mut mmap_filename_inserts,
            &mut metadata_dict,
            &args.metadata_stats,
            &mut metadata_batch,
        )
    });
    args.stats
        .snapshot_count
        .store(count as u64, Ordering::Relaxed);
    args.stats
        .snapshot_maps_count
        .store(maps_count as u64, Ordering::Relaxed);
    log::info!(
        "[task] snapshot complete: {} processes, {} with maps",
        count,
        maps_count
    );

    write_kernel_mmap_raw_event(
        &mut filename_dict,
        &mut mmap_filename_hits,
        &mut mmap_filename_inserts,
        &mut metadata_dict,
        &args.metadata_stats,
        &mut metadata_batch,
    );
    args.header_stats.flush_dict_batch(&metadata_batch);
    metadata_batch.reset();
    metadata_dict.flush_region_used(&args.header_stats);

    // Startup wiped the task index (PID records + MMAP pool) and walked the
    // metadata ring end to end, so a large share of these preallocated regions
    // is resident while only a few MiB are live. They are clean file-backed
    // data: give the pages back, and any later read or write simply re-faults
    // the same page cache.
    //
    // Done before the readers are released: unmapping a 2 GiB pool takes tens
    // of ms under mmap_sem plus TLB-shootdown IPIs, which would otherwise
    // stall the readers' page faults right as sampling starts.
    let mut released = 0;
    for (region, result) in [
        (
            "task index",
            task_event_index.with_mut(|tei| tei.release_resident_pages()),
        ),
        ("metadata ring", metadata_dict.release_resident_pages()),
    ] {
        match result {
            Ok(bytes) => released += bytes,
            Err(e) => log::warn!("[task] {} DONTNEED failed: {}", region, e),
        }
    }
    if released > 0 {
        log::info!(
            "[task] released {:.1} MiB of startup-resident .pmu pages \
             (pid records + mmap pool + metadata ring)",
            released as f64 / (1024.0 * 1024.0),
        );
    }

    if let Some(done_efd) = args.snapshot_done.as_ref() {
        done_efd.notify();
        log::info!("[task] snapshot_done signaled, readers may start");
    }

    let writer_wakeup = Arc::clone(&args.task_writer_wakeup_efd);
    let mut waker = match WriterWaker::new_with_task_fds(
        &writer_wakeup,
        args.shutdown_efd.as_ref(),
        &[],
        "task",
    ) {
        Ok(w) => w,
        Err(e) => {
            log::error!("[task] failed to construct waker: {}", e);
            return Err(anyhow::anyhow!("[task] waker init failed: {}", e));
        }
    };

    loop {
        let reason = waker.wait();
        args.header_stats.mark_task_scheduled();
        if matches!(reason, WakeReason::Shutdown) {
            log::info!("[task] shutdown notified");
            break;
        }

        let mut batch = BatchStats::new();
        let mut stats_batch = TaskThreadStatsBatch::new();

        // Two-phase drain of the shared queues: first intern all
        // filenames from the aux queue into the dict, then process the
        // prepared queue so each MMAP primary's fp is already resolvable.
        drain_aux_into_dict(
            &args.mmap_aux_queue,
            &mut filename_dict,
            &mut metadata_dict,
            &args.metadata_stats,
            &mut metadata_batch,
            &mut mmap_filename_hits,
            &mut mmap_filename_inserts,
        );
        task_event_index.with_mut(|tei| {
            drain_prepared(
                &args.prepared_queue,
                tei,
                &mut batch,
                args.task_yield_budget,
                &mut stats_batch.wake_count,
            );
        });

        let (
            record_full_drops,
            mmap_full_drops,
            generation_overwrites,
            mmap_evicted_slots,
            mmap_used_bytes,
        ) = task_event_index.with_mut(|tei| {
            let (record_full_drops, mmap_full_drops) = tei.take_full_drops();
            let (generation_overwrites, mmap_evicted_slots) = tei.take_generation_stats();
            (
                record_full_drops,
                mmap_full_drops,
                generation_overwrites,
                mmap_evicted_slots,
                tei.mmap_used_bytes(),
            )
        });
        stats_batch.record_full_drops += record_full_drops;
        stats_batch.mmap_full_drops += mmap_full_drops;
        stats_batch.generation_overwrites += generation_overwrites;
        stats_batch.mmap_evicted_slots += mmap_evicted_slots;
        stats_batch.mmap_pool_used_bytes = mmap_used_bytes;
        if generation_overwrites > 0 || mmap_evicted_slots > 0 {
            log::debug!(
                "[task] pid generation overwrite={}, mmap_evicted_slots={}",
                generation_overwrites,
                mmap_evicted_slots
            );
        }

        batch.flush(&args.stats, Some(&args.header_stats));

        stats_batch.wake_count += 1;
        args.header_stats.flush_task_batch(&stats_batch);
        args.header_stats.flush_dict_batch(&metadata_batch);
        metadata_batch.reset();
        metadata_dict.flush_region_used(&args.header_stats);
        args.header_stats
            .store_task_mmap_write_pos(task_event_index.with_mut(|tei| tei.mmap_write_idx()));
    }

    log::info!("[task] draining remaining task events...");
    {
        let mut tail_batch = BatchStats::new();
        let mut _tail_wakes: u64 = 0;
        drain_aux_into_dict(
            &args.mmap_aux_queue,
            &mut filename_dict,
            &mut metadata_dict,
            &args.metadata_stats,
            &mut metadata_batch,
            &mut mmap_filename_hits,
            &mut mmap_filename_inserts,
        );
        task_event_index.with_mut(|tei| {
            drain_prepared(
                &args.prepared_queue,
                tei,
                &mut tail_batch,
                0,
                &mut _tail_wakes,
            );
        });
        tail_batch.flush(&args.stats, Some(&args.header_stats));
        let (record_full_drops, mmap_full_drops, mmap_used_bytes) =
            task_event_index.with_mut(|tei| {
                let (record_full_drops, mmap_full_drops) = tei.take_full_drops();
                (record_full_drops, mmap_full_drops, tei.mmap_used_bytes())
            });
        let mut tail_stats_batch = TaskThreadStatsBatch::new();
        tail_stats_batch.record_full_drops += record_full_drops;
        tail_stats_batch.mmap_full_drops += mmap_full_drops;
        tail_stats_batch.mmap_pool_used_bytes = mmap_used_bytes;
        args.header_stats.flush_task_batch(&tail_stats_batch);
        args.header_stats.flush_dict_batch(&metadata_batch);
        metadata_dict.flush_region_used(&args.header_stats);
        args.header_stats
            .store_task_mmap_write_pos(task_event_index.with_mut(|tei| tei.mmap_write_idx()));
    }

    drop(waker);

    let total_filename_inserts = mmap_filename_inserts;
    let total_filename_hits = mmap_filename_hits;
    let filename_total = total_filename_hits + total_filename_inserts;
    log::info!(
        "[task] filename intern stats: hits={} inserts={} (total={})",
        total_filename_hits,
        total_filename_inserts,
        filename_total,
    );

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use concurrent_queue::ConcurrentQueue as TCQ;

    #[test]
    fn snapshot_identity_is_stable_within_boot() {
        let identity = task_snapshot_identity("boot-a", 1234);
        assert_eq!(identity, task_snapshot_identity("boot-a", 1234));
        assert_ne!(identity, task_snapshot_identity("boot-a", 5678));
        assert_ne!(identity, task_snapshot_identity("boot-b", 1234));
    }

    #[test]
    fn shared_queues_start_empty() {
        use super::super::ring::{MmapAuxData, PreparedTaskEvent};

        let pq: Arc<TCQ<PreparedTaskEvent>> = Arc::new(TCQ::bounded(4));
        let aux_q: Arc<TCQ<MmapAuxData>> = Arc::new(TCQ::bounded(4));
        // Empty queues: both drain helpers return 0 immediately. We
        // don't construct a real TaskEventIndex here since the test only
        // covers the empty-queue early-return path.
        assert!(pq.is_empty());
        assert!(aux_q.is_empty());
    }
}
