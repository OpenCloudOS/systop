// Ring thread: reads perf ring buffers, builds RingSampleSlots,
// consults the global `CountingBloomFilter`, and writes directly into the
// per-NUMA mmap ring buffer.

use std::sync::Arc;
use std::sync::atomic::Ordering;

use concurrent_queue::ConcurrentQueue;
use rustc_hash::FxHasher;
use smallvec::SmallVec;

use super::super::eventfd::{EpollWaker, EventFd};
use super::super::perf::{
    DWARF_REGS_COUNT, DwarfSampleData, PERF_RECORD_COMM, PERF_RECORD_EXIT, PERF_RECORD_FORK,
    PERF_RECORD_LOST, PERF_RECORD_MMAP, PERF_RECORD_SAMPLE, PERF_SAMPLE_CALLCHAIN, PerfEvent,
    StackSample, parse_kernel_mmap_body, synthesize_fork_exit_compact,
};
use super::super::task_event_index::SharedTaskEventIndex;
use super::super::thread::set_numa_mempolicy;
use super::super::unwinder::DwarfUnwinder;
use super::super::util::{read_u32_le, read_u64_le};
use super::callchain::CallchainFingerprint;
use super::counting_bloom::CountingBloomFilter;
use super::pipeline::{DictWriteRequest, NumaPipelineStats};
use super::pmu_file::{HeaderStatsWriter, RingSampleSlot, RingStatsBatch, SharedNumaRingWriter};
use super::profiler::{MmapRingBuffer, PmuProfileConfig};
use crate::daemon::pmu::sched::{self, SchedInput, TimelineStats};
use std::mem::size_of;

/// Maximum allowed size of any `PreparedTaskEvent` variant, in bytes.
///
/// Chosen as one cache line. Event count per burst (~hundreds of fork/exec
/// per ms) × queue depth (~4096) × 64 B still fits comfortably in cache.
pub const PREPARED_TASK_EVENT_MAX_SIZE: usize = 64;

/// Maximum comm name length carried by `ReaderLifecycleEvent::Comm`, not
/// counting the trailing NUL. Matches the `TASK_COMM_LEN = 16` kernel
/// convention used by `synthesize_comm_raw_event_full`.
pub const COMM_MAX_LEN: usize = 15;

/// Tag byte values used by the task-writer event discriminant.
pub mod tag {
    pub const MMAP: u8 = 0;
    pub const LOST: u8 = 1;
}

/// FORK/EXIT variant body: inlines the 32 B compact payload produced by
/// `synthesize_fork_exit_compact`. The Writer will memcpy these 32 bytes
/// straight into the raw_event_region and update pid_tracker using
/// `pid/tid` decoded from the payload itself (offsets 8..12 and 16..20).
#[derive(Clone, Copy, Debug)]
#[repr(C)]
pub struct ForkExitBody {
    /// Pre-synthesized 32 B compact PERF_RECORD_FORK / PERF_RECORD_EXIT.
    /// Byte layout mirrors `synthesize_fork_exit_compact`:
    ///   [0..4]  record_type (PERF_RECORD_FORK or PERF_RECORD_EXIT)
    ///   [4..6]  misc = 0
    ///   [6..8]  size = 32
    ///   [8..12] pid
    ///   [12..16] ppid
    ///   [16..20] tid
    ///   [20..24] ptid
    ///   [24..32] time
    pub compact: [u8; 32],
}

/// COMM variant body. The Writer will call `synthesize_comm_raw_event_full`
/// with `(pid, tid, &comm[..comm_len])` to produce the final raw event.
#[derive(Clone, Copy, Debug)]
#[repr(C)]
pub struct CommBody {
    pub pid: u32,
    pub tid: u32,
    /// Actual length of the comm bytes (≤ `COMM_MAX_LEN`).
    pub comm_len: u8,
    /// Non-zero when the source `PERF_RECORD_COMM` carried
    /// `PERF_RECORD_MISC_COMM_EXEC` — i.e. the rename was triggered
    /// by `execve()`. Propagated to `TaskEventIndex::on_comm` so
    /// convert-time fork inheritance can skip records whose address
    /// space has already been replaced.
    pub is_exec: u8,
    pub _pad0: [u8; 2],
    /// Up to 15 chars; extra bytes are zero-padded and ignored by the
    /// Writer. We do NOT store the trailing NUL here — the compact-bytes
    /// helper adds it when emitting the final raw event.
    pub comm: [u8; COMM_MAX_LEN + 1],
    /// CLOCK_MONOTONIC ns from the kernel's sample_id tail on the
    /// original `PERF_RECORD_COMM`. Propagated end-to-end so convert
    /// can place the COMM AFTER the tid's FORK on the perf report
    /// timeline — otherwise `thread__fork()` would overwrite this
    /// comm with the parent's comm at FORK time.
    pub time: u64,
}

/// MMAP variant body carrying just enough to (a) hit-path compose the
/// 64 B compact MMAP record and (b) look up the filename in the intern
/// dict. If the lookup misses, the Writer retrieves the filename bytes
/// from a per-Reader side-channel (see `reader.rs`).
#[derive(Clone, Copy, Debug)]
#[repr(C)]
pub struct MmapBody {
    pub pid: u32,
    pub tid: u32,
    pub addr: u64,
    /// Mapping length and page offset. Carried in the primary body so
    /// the Systop Writer can compose a complete `MmapSlot` without the
    /// paired aux entry. The aux queue now carries only filename intern
    /// material and is associated purely by `filename_fp`.
    pub len: u64,
    pub pgoff: u64,
    /// Fingerprint of the filename bytes (with trailing NUL) computed by
    /// the Reader via FxHash. Sole association key to the filename in
    /// the intern dict.
    pub filename_fp: u64,
    /// True when the mapping is executable (PROT_EXEC). Drives the
    /// PERF_RECORD_MMAP `header.misc` classification at convert time.
    pub is_exec: bool,
    pub _pad0: [u8; 7],
    /// CLOCK_MONOTONIC ns from the kernel's sample_id tail on the
    /// original `PERF_RECORD_MMAP`. Propagated end-to-end so perf
    /// report can place the mapping AFTER the tid's FORK on its
    /// timeline.
    pub time: u64,
}

/// LOST variant: a coalesced lost-event count originating from a single
/// `PERF_RECORD_LOST` drain. The Writer adds it straight into header
/// stats `stats_task_events_lost`.
#[derive(Clone, Copy, Debug)]
#[repr(C)]
pub struct LostBody {
    pub lost: u64,
    pub cpu: u32,
    pub _pad0: [u8; 4],
}

#[derive(Clone, Copy, Debug)]
pub enum ReaderLifecycleEvent {
    ForkExit(ForkExitBody),
    Comm(CommBody),
}

/// POD event handed off from per-CPU Readers to the Systop Writer.
///
/// Invariants:
/// * Total size is `≤ PREPARED_TASK_EVENT_MAX_SIZE` (currently 64 B).
/// * All fields are `Copy`/`POD`; no heap pointers, no lifetimes.
/// * rustc layout: `#[repr(C, u8)]` places a single-byte tag followed
///   by the widest variant body padded to alignment.
#[derive(Clone, Copy, Debug)]
#[repr(C, u8)]
pub enum PreparedTaskEvent {
    Mmap(MmapBody) = tag::MMAP,
    Lost(LostBody) = tag::LOST,
}

/// Default per-CPU capacity for the shared task handoff queues. The
/// single shared prepared / aux queues are sized `per_cpu * nproc`,
/// where `nproc` is the number of online CPUs (task events must be
/// captured on ALL CPUs regardless of `target_cpus`). Overridable via
/// `task_queue_capacity_per_cpu` in `[pmu]`.
pub(crate) const TASK_QUEUE_CAPACITY_PER_CPU: usize = 128;
/// Per-CPU bound for the callchain dict-write queue (`task_channel`),
/// multiplied by `nproc` at startup. A `DictWriteRequest::Callchain`
/// is heavier than `PreparedTaskEvent`: a deep callchain spills the
/// `CallchainIps` SmallVec to the heap (up to ~1 KiB at
/// `MAX_CALLCHAIN_DEPTH`). Bounding — not leaving `unbounded()` — is
/// what stops this queue's backlog from exhausting the per-NUMA
/// `disallow_os_alloc` arena and aborting the daemon on OOM. Worst-case
/// backlog heap ≈ `DICT_QUEUE_CAPACITY_PER_CPU * nproc * 1 KiB`.
pub(crate) const DICT_QUEUE_CAPACITY_PER_CPU: usize = 128;
pub(crate) const MMAP_FILENAME_INLINE_CAPACITY: usize = 96;
pub(crate) type MmapFilenameBytes = SmallVec<[u8; MMAP_FILENAME_INLINE_CAPACITY]>;

#[derive(Debug, Clone)]
pub struct MmapAuxData {
    /// Filename fingerprint. Matches the primary `MmapBody`'s
    /// `filename_fp` — the sole association key between the two queues.
    pub filename_fp: u64,
    /// Filename bytes (including the trailing NUL) as seen by the
    /// Reader. The Writer interns these into the metadata dict on miss.
    pub filename_bytes: MmapFilenameBytes,
}

// Compile-time size ceiling. If this ever fires the handoff contract has
// been broken — either shrink a variant body or bump
// `PREPARED_TASK_EVENT_MAX_SIZE` (and the associated ArrayQueue sizing).
const _: () = assert!(
    size_of::<PreparedTaskEvent>() <= PREPARED_TASK_EVENT_MAX_SIZE,
    "PreparedTaskEvent must fit in 64 B to preserve the lock-free SPSC handoff contract",
);

// Each variant body must also fit independently — this guards against
// accidentally adding a field that pushes us past the cache line even if
// the enum as a whole still happens to fit due to tag padding tricks.
const _: () = assert!(size_of::<ForkExitBody>() <= PREPARED_TASK_EVENT_MAX_SIZE);
const _: () = assert!(size_of::<CommBody>() <= PREPARED_TASK_EVENT_MAX_SIZE);
const _: () = assert!(size_of::<MmapBody>() <= PREPARED_TASK_EVENT_MAX_SIZE);
const _: () = assert!(size_of::<LostBody>() <= PREPARED_TASK_EVENT_MAX_SIZE);

impl ReaderLifecycleEvent {
    #[inline]
    pub fn new_comm(pid: u32, tid: u32, comm: &[u8], time: u64, is_exec: bool) -> Self {
        let mut body = CommBody {
            pid,
            tid,
            comm_len: 0,
            is_exec: is_exec as u8,
            _pad0: [0; 2],
            comm: [0; COMM_MAX_LEN + 1],
            time,
        };
        let n = comm.len().min(COMM_MAX_LEN);
        body.comm[..n].copy_from_slice(&comm[..n]);
        body.comm_len = n as u8;
        ReaderLifecycleEvent::Comm(body)
    }
}

impl PreparedTaskEvent {
    /// Convenience constructor for a LOST event.
    #[inline]
    pub fn new_lost(cpu: u32, lost: u64) -> Self {
        PreparedTaskEvent::Lost(LostBody {
            lost,
            cpu,
            _pad0: [0; 4],
        })
    }
}

// ============================================================================
// Ring thread (CountingBloomFilter + direct mmap ring commit)
// ============================================================================

// NOTE: In the V2 architecture the Reader no longer dispatches FORK/EXIT/
// COMM/MMAP events — they arrive on a dedicated `PERF_COUNT_SW_DUMMY`
// fd owned by the Systop Writer. The sample fd's `perf_event_attr` has
// `task/comm/mmap = 0`, so the only record types the Reader should
// ever observe are SAMPLE and (defensively) LOST.

/// An in-flight slot range reserved via `fetch_add_slots(N)` but not
/// yet fully written. Carried across epoll wakes so we can resume
/// filling it without issuing another `fetch_add`, guaranteeing every
/// reserved range is eventually published as a fully-written N-slot
/// run (no new `fp == 0` holes in steady state).
#[derive(Clone, Copy)]
struct PendingSlotRange {
    seq0: u64,
    next_i: u32,
    pmu_count: u32,
    /// Physical chunk index (only used in chunk-bitmap mode).
    chunk_idx: u32,
}

fn publish_pending(writer: &SharedNumaRingWriter, pending: &mut Option<PendingSlotRange>) -> u64 {
    let Some(p) = pending.take() else {
        return 0;
    };
    if p.next_i > 0 {
        writer.publish_chunk_index_from_slots(p.chunk_idx, p.seq0, p.next_i);
    }
    if let Err(e) = writer.release_chunk(p.chunk_idx) {
        log::error!("PMU chunk release failed: {e}");
    }
    p.pmu_count as u64
}

fn reserve_pending(writer: &SharedNumaRingWriter, pending: &mut Option<PendingSlotRange>) -> bool {
    if pending.is_none() {
        let Some(chunk) = writer.acquire_chunk() else {
            return false;
        };
        writer.publish_ring_head_wrapped(chunk.slot_start + writer.chunk_slots());
        writer.mark_chunk_inflight(chunk.chunk_idx);
        *pending = Some(PendingSlotRange {
            seq0: chunk.slot_start,
            next_i: 0,
            pmu_count: 0,
            chunk_idx: chunk.chunk_idx,
        });
    }
    true
}

/// Build the sample + task-ring + shutdown `EpollWaker` for the Ring
/// thread. Returns the waker on success or a descriptive error on
/// failure (so the caller can fail PMU startup rather than degrade).
pub(crate) fn build_ring_epoll_waker(
    thread_name: &str,
    perf_fds: &[i32],
    task_ring_fds: &[i32],
    shutdown_efd: &Arc<EventFd>,
    target_n: u32,
) -> anyhow::Result<EpollWaker> {
    // Register every sample perf fd and every paired task fd on epoll
    // so the kernel's `wakeup_watermark` on any ring directly wakes
    // this Reader. Without this, a workload with lots of fork/exec
    // but few samples (e.g. `exclude_guest=true` in a VM) would leave
    // task events sitting in the kernel ring until the next sample
    // wake — observed as `fork_events = only_drained_so_far` in
    // daemon status.
    let mut poll_fds: Vec<i32> = Vec::with_capacity(perf_fds.len() + task_ring_fds.len());
    poll_fds.extend_from_slice(perf_fds);
    poll_fds.extend_from_slice(task_ring_fds);
    match EpollWaker::new(&poll_fds, shutdown_efd.as_raw_fd()) {
        Ok(waker) => {
            log::debug!(
                "{}: epoll registered ({} perf_fds + {} task_fds, slot_reserve_batch={})",
                thread_name,
                perf_fds.len(),
                task_ring_fds.len(),
                target_n,
            );
            Ok(waker)
        }
        Err(e) => Err(anyhow::anyhow!(
            "{}: failed to register epoll for {} sample fds + {} task fds: {}",
            thread_name,
            perf_fds.len(),
            task_ring_fds.len(),
            e
        )),
    }
}

/// Drain one pass of the per-CPU task ring into the paired
/// `(prepared_queue, mmap_aux_queue)` handoff, bookkeeping the
/// push counter and waking the Systop Writer when at least one
/// event was pushed.
///
/// Also drives the task-side voluntary-yield bookkeeping: when
/// `ring_yield_budget > 0`, every event that actually exited the
/// task ring feeds the independent `task_yield_counter`; crossing
/// the budget rescheds via `std::thread::yield_now()` and bumps
/// `wake_count` so yield slices remain visible in `daemon status`.
#[inline]
pub(crate) fn drain_task_ring_pass(
    cpu: u32,
    wallclock_offset_ns: u64,
    task_ring_cpu: &mut super::profiler::TaskRingCpu,
    prepared_queue: &ConcurrentQueue<PreparedTaskEvent>,
    mmap_aux_queue: &ConcurrentQueue<MmapAuxData>,
    task_event_index: &SharedTaskEventIndex,
    task_prepared_pushed: &std::sync::atomic::AtomicU64,
    task_prepared_dropped: &std::sync::atomic::AtomicU64,
    header_stats: &HeaderStatsWriter,
    task_writer_wakeup: &Option<Arc<EventFd>>,
    ring_yield_budget: u32,
    task_yield_counter: &mut u32,
    wake_count: &mut u64,
) {
    let mut task_reader = TaskRingReader::new(task_ring_cpu.ring_mut());
    let drain_stats = task_reader.drain_to_prepared(
        cpu,
        wallclock_offset_ns,
        |ev| {
            prepared_queue
                .push(ev)
                .map_err(|push_err| push_err.into_inner())
        },
        |aux_box| mmap_aux_queue.push(aux_box).is_ok(),
        |ev| {
            task_event_index.with_mut(|tei| match ev {
                ReaderLifecycleEvent::ForkExit(body) => {
                    let compact = &body.compact;
                    let rtype = read_u32_le(compact, 0);
                    let pid = read_u32_le(compact, 8);
                    let tid = read_u32_le(compact, 16);
                    let time = read_u64_le(compact, 24);
                    match rtype {
                        PERF_RECORD_FORK => {
                            let ppid = read_u32_le(compact, 12);
                            let snapshot_identity =
                                crate::daemon::pmu::task_event_index::runtime_task_snapshot_identity(
                                    time,
                                    wallclock_offset_ns,
                                );
                            tei.on_fork_with_identity(tid, pid, ppid, time, snapshot_identity);
                        }
                        PERF_RECORD_EXIT => tei.on_exit(tid, time),
                        _ => {}
                    }
                }
                ReaderLifecycleEvent::Comm(body) => {
                    tei.on_comm(
                        body.tid,
                        &body.comm[..body.comm_len as usize],
                        body.is_exec != 0,
                    );
                }
            });
        },
    );
    if drain_stats.pushed > 0 {
        task_prepared_pushed.fetch_add(drain_stats.pushed, Ordering::Relaxed);
        if let Some(efd) = task_writer_wakeup {
            efd.notify();
        }
    }
    if drain_stats.lifecycle_fork > 0 {
        header_stats.inc_fork_count(drain_stats.lifecycle_fork);
    }
    if drain_stats.lifecycle_exit > 0 {
        header_stats.inc_exit_count(drain_stats.lifecycle_exit);
    }
    if drain_stats.lifecycle_comm > 0 {
        header_stats.inc_exec_count(drain_stats.lifecycle_comm);
    }
    if drain_stats.dropped_full > 0 {
        task_prepared_dropped.fetch_add(drain_stats.dropped_full, Ordering::Relaxed);
        header_stats.add_task_prepared_dropped(drain_stats.dropped_full);
    }
    let _ = drain_stats.dropped_aux_full;

    if ring_yield_budget > 0 {
        let work = drain_stats
            .pushed
            .saturating_add(drain_stats.lifecycle_fork)
            .saturating_add(drain_stats.lifecycle_exit)
            .saturating_add(drain_stats.lifecycle_comm);
        if work > 0 {
            // Saturating add so a pathological single-drain burst
            // (millions of events) can't panic on u32 overflow.
            *task_yield_counter =
                task_yield_counter.saturating_add(work.min(u32::MAX as u64) as u32);
            if *task_yield_counter >= ring_yield_budget {
                *wake_count += 1;
                std::thread::yield_now();
                *task_yield_counter = 0;
            }
        }
    }
}

fn task_tgid_at(index: &SharedTaskEventIndex, tid: u32, time: u64) -> u32 {
    index.with(|tei| {
        tei.iter_generations(tid)
            .filter(|r| {
                (r.fork_time_ns == 0 || r.fork_time_ns <= time)
                    && (r.exit_time_ns == 0 || time <= r.exit_time_ns)
            })
            .max_by_key(|r| (r.fork_time_ns, r.creation_order))
            .map_or(0, |r| r.tgid)
    })
}

fn write_sched_slots(
    writer: &SharedNumaRingWriter,
    pending: &mut Option<PendingSlotRange>,
    slots: &[RingSampleSlot],
) -> Option<u64> {
    let mut published = 0;
    if pending
        .as_ref()
        .is_some_and(|p| writer.chunk_slots() - (p.next_i as u64) < slots.len() as u64)
    {
        published += publish_pending(writer, pending);
    }
    if !reserve_pending(writer, pending) {
        return None;
    }
    let p = pending.as_mut().expect("reserved chunk");
    for slot in slots {
        writer.write_slot_at_ring_idx(p.seq0 + p.next_i as u64, slot);
        p.next_i += 1;
    }
    if p.next_i as u64 == writer.chunk_slots() {
        published += publish_pending(writer, pending);
    }
    Some(published)
}

/// Per-Reader-thread dedup cache for callchain dict-write requests.
///
/// When the Dict Writer lags, the shared `fp_bloom` stays absent for an fp
/// long after this Reader first sent it, so the same fp gets re-pushed on
/// every matching sample — wasting queue slots and Writer CPU (the Writer
/// already dedups via `fp_index`, but only after paying the lookup). This
/// cache remembers fps this Reader already pushed (but the Writer has not
/// yet confirmed via Bloom `increment`) and suppresses re-sends within a
/// short, bounded window.
///
/// Correctness guarantees (why it can't lose data):
/// * Only fps whose `push` SUCCEEDED are recorded. A dropped request (queue
///   full) is never entered, so we never mistake a discard for a delivery.
/// * Each entry carries an `epoch`; a `contains` hit only suppresses while
///   `cur_epoch - entry.epoch <= LOCAL_FP_CACHE_STALE_EPOCHS`. The Reader
///   rolls `epoch` every `LOCAL_DEDUP_EPOCH_SAMPLES` samples, so even a
///   permanently stuck fp is re-checked against the real Bloom periodically
///   and re-sent — it can never be silently dropped.
/// * Open-addressing fixed array, no heap allocation on the hot path.
struct LocalFpCache {
    slots: Vec<LocalFpSlot>,
    mask: u64,
}

#[derive(Clone, Copy)]
struct LocalFpSlot {
    fp: u64,
    epoch: u32,
}

/// Slots per Reader cache (power of two). One cache per Reader thread
/// (per NUMA node), so the total footprint is tiny.
const LOCAL_FP_CACHE_CAPACITY: usize = 256; // 256 slots ≈ 4 KiB/Reader
/// Max epochs an entry suppresses a re-send before it expires and the shared
/// Bloom is re-checked. Bounds suppression to (STALE+1)·EPOCH_SAMPLES samples.
const LOCAL_FP_CACHE_STALE_EPOCHS: u32 = 1;
/// Roll the local-dedup epoch every this many processed samples.
const LOCAL_DEDUP_EPOCH_SAMPLES: u64 = 1 << 16;

impl LocalFpCache {
    fn new(capacity: usize) -> Self {
        let cap = capacity.next_power_of_two().max(1);
        Self {
            slots: vec![LocalFpSlot { fp: 0, epoch: 0 }; cap],
            mask: (cap as u64) - 1,
        }
    }

    /// Returns `true` iff `fp` is present and still within its suppression
    /// window. `fp == 0` is the empty-slot marker and is never stored.
    #[inline]
    fn contains(&self, fp: u64, cur_epoch: u32) -> bool {
        if fp == 0 {
            return false;
        }
        let mut idx = (fp.wrapping_mul(0x9E37_79B9_7F4A_7C15) >> 32) & self.mask;
        let mut probes = 0usize;
        loop {
            let s = &self.slots[idx as usize];
            if s.fp == fp {
                return cur_epoch.wrapping_sub(s.epoch) <= LOCAL_FP_CACHE_STALE_EPOCHS;
            }
            if s.fp == 0 {
                return false; // empty slot reached → not present
            }
            idx = (idx + 1) & self.mask;
            probes += 1;
            if probes >= self.slots.len() {
                return false; // table explored, no match
            }
        }
    }

    /// Records `fp` as pushed at `cur_epoch`. Reuses an empty slot, else a
    /// stale slot; if the table is full of live entries the insert is dropped
    /// (only loses a little dedup headroom — correctness is unaffected).
    #[inline]
    fn insert(&mut self, fp: u64, cur_epoch: u32) {
        if fp == 0 {
            return;
        }
        let mut idx = (fp.wrapping_mul(0x9E37_79B9_7F4A_7C15) >> 32) & self.mask;
        let mut stale: Option<usize> = None;
        let mut probes = 0usize;
        loop {
            let i = idx as usize;
            let s = self.slots[i];
            if s.fp == fp {
                self.slots[i].epoch = cur_epoch; // refresh
                return;
            }
            if s.fp == 0 {
                self.slots[i] = LocalFpSlot {
                    fp,
                    epoch: cur_epoch,
                };
                return;
            }
            if cur_epoch.wrapping_sub(s.epoch) > LOCAL_FP_CACHE_STALE_EPOCHS && stale.is_none() {
                stale = Some(i);
            }
            idx = (idx + 1) & self.mask;
            probes += 1;
            if probes >= self.slots.len() {
                if let Some(i) = stale {
                    self.slots[i] = LocalFpSlot {
                        fp,
                        epoch: cur_epoch,
                    };
                }
                return;
            }
        }
    }
}

/// Handle fingerprint dedup via the shared Bloom filter and emit a
/// `DictWriteRequest` on Bloom miss.
///
/// Dedup is two-layered:
/// 1. `local_dedup` — this Reader's own bounded cache of fps it already
///    pushed but the Writer hasn't confirmed yet (shared Bloom still
///    absent). Suppresses re-sends within a short epoch window only.
/// 2. The shared `fp_bloom` — cross-Reader dedup (its `increment` happens
///    only after the Writer persists the chain).
///
/// On either hit: return `false` — no dict request is pushed.
/// On Bloom miss: copy callchain, build a `DictWriteRequest`, push it.
/// Returns `true` iff successfully enqueued (caller wakes the Writer).
#[inline]
fn handle_dict_lookup(
    fp_val: u64,
    nr: u32,
    dwarf_ips: Option<Vec<u64>>,
    rb: &MmapRingBuffer,
    sample: &mut StackSample,
    callchain_ring_info: (usize, usize),
    fp_bloom: &CountingBloomFilter,
    stats_batch: &mut RingStatsBatch,
    task_tx: &ConcurrentQueue<DictWriteRequest>,
    stats: &NumaPipelineStats,
    local_dedup: &mut LocalFpCache,
    cur_epoch: u32,
) -> bool {
    if fp_val == 0 {
        return false;
    }
    // Bloom probe — single cache-line load, no futex, no guard.
    // False positive rate at 16 MiB / k=8 / 1M entries is ~1.5e-6
    // (far below the 0.01% budget). A false positive silently drops
    // one DictWriteRequest and renders that callchain as empty in
    // post-mortem analysis — explicitly accepted by design.
    //
    // Per-sample counter writes go to a stack-local `RingStatsBatch`
    // instead of the mmap'd header: this is *the* hot path, and a
    // `LOCK XADD` on a shared cache line per sample was measurable on
    // large-core machines. The batch is flushed once per drain pass.
    // Local per-Reader dedup: suppress re-sends of fps this Reader already
    // pushed but the Writer hasn't confirmed yet (shared Bloom still absent).
    // Only suppresses within a bounded epoch window, so a stuck/forgotten fp
    // is periodically re-checked against the real Bloom and can never be lost.
    if local_dedup.contains(fp_val, cur_epoch) {
        return false;
    }

    if fp_bloom.probably_contains(fp_val) {
        stats_batch.dict_hits += 1;
        return false;
    }

    // Bloom miss: copy callchain and send DictWrite event.
    stats_batch.dict_misses += 1;
    let is_dwarf = dwarf_ips.is_some();
    let ips_vec: super::pipeline::CallchainIps = if let Some(chain) = dwarf_ips {
        // DWARF unwinder currently owns a Vec<u64>; adopt it without
        // re-copying. `from_vec` reuses the allocation when the chain
        // doesn't fit inline (typical for deep DWARF stacks).
        super::pipeline::CallchainIps::from_vec(chain)
    } else {
        let (cc_offset, cc_depth) = callchain_ring_info;
        // Fast path: build directly on the SmallVec's inline storage
        // when cc_depth <= inline capacity — no heap allocation at all.
        let mut v: super::pipeline::CallchainIps =
            super::pipeline::CallchainIps::with_capacity(cc_depth);
        // SAFETY: set_len exposes uninitialized memory, immediately
        // overwritten by copy_callchain_from_ring below. This is a
        // deliberate fast-path to avoid the cost of zero-initializing
        // the buffer (up to 256 u64s) when every byte is about to
        // be overwritten within a handful of cycles.
        unsafe {
            v.set_len(cc_depth);
        }
        rb.copy_callchain_from_ring(cc_offset, cc_depth, &mut v[..]);
        sample.callchain_len = cc_depth as u32;
        v
    };
    let nr_final = if is_dwarf { nr } else { sample.callchain_len };
    let dict_event = DictWriteRequest::Callchain {
        fingerprint: fp_val,
        nr: nr_final,
        ips: ips_vec,
    };
    if let Err(_e) = task_tx.push(dict_event) {
        // Queue full: request dropped. Do NOT record in `local_dedup` — a
        // discard must never be mistaken for a delivery, or the fp would be
        // permanently suppressed and lost. It stays absent in the Bloom filter
        // and is retried on the next sample.
        stats.channel_full_count.fetch_add(1, Ordering::Relaxed);
        false
    } else {
        // Record only on successful enqueue (see `LocalFpCache` docs).
        local_dedup.insert(fp_val, cur_epoch);
        true
    }
}

#[allow(clippy::too_many_arguments)]
fn drain_sched_pass(
    input: &mut SchedInput,
    cpu: u32,
    config: &PmuProfileConfig,
    writer: &SharedNumaRingWriter,
    pending: &mut Option<PendingSlotRange>,
    index: &SharedTaskEventIndex,
    timeline_stats: &TimelineStats,
    header_stats: &HeaderStatsWriter,
    session_start: u64,
    bytes: &mut [u8],
    unwinder: &mut Option<DwarfUnwinder>,
    dwarf: &mut DwarfSampleData,
    task_tx: &ConcurrentQueue<DictWriteRequest>,
    fp_bloom: &CountingBloomFilter,
    stats: &NumaPipelineStats,
    batch: &mut RingStatsBatch,
    cache: &mut LocalFpCache,
    epoch: u32,
) -> (bool, bool, u64) {
    let mut consumed = false;
    let mut notify = false;
    let mut published = 0;
    let mut slots_written = 0;
    let mut lost_events = 0;
    if session_start == 0 {
        return (false, false, 0);
    }
    input.refresh_filters(cpu);
    if !input.started {
        if let Some(count) = write_sched_slots(
            writer,
            pending,
            &sched::gap_slots(session_start, session_start, cpu, 4),
        ) {
            published += count;
            slots_written += 2;
            input.started = true;
        } else {
            std::thread::yield_now();
            return (false, false, 0);
        }
    }
    let n_streams = input.streams.len();
    let first_stream = input.next_stream;
    input.next_stream = (first_stream + 1) % n_streams;
    for i in 0..n_streams {
        let stream = &mut input.streams[(first_stream + i) % n_streams];
        let started = std::time::Instant::now();
        for _ in 0..128 {
            if started.elapsed() >= std::time::Duration::from_micros(250) {
                break;
            }
            let Some(header) = stream.ring.peek_raw_event_header() else {
                if stream.ring.data_head() > stream.ring.tail() {
                    let point = std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .map_or(0, |t| t.as_nanos() as u64);
                    let gap = sched::gap_slots(stream.last_time.max(session_start), point, cpu, 3);
                    if let Some(count) = write_sched_slots(writer, pending, &gap) {
                        published += count;
                        stream.ring.discard_unread_records();
                        timeline_stats.decode_errors.fetch_add(1, Ordering::Relaxed);
                        slots_written += 2;
                        consumed = true;
                    }
                }
                break;
            };
            let size = header.size as usize;
            if stream.ring.data_head().saturating_sub(stream.ring.tail()) < size as u64 {
                break;
            }
            if pending
                .as_ref()
                .is_some_and(|p| writer.chunk_slots() - (p.next_i as u64) < 2)
            {
                published += publish_pending(writer, pending);
            }
            if !reserve_pending(writer, pending) {
                std::thread::yield_now();
                break;
            }
            let gap_time = stream.last_time.max(session_start);
            let mut gap_reason = 0;
            let mut slots =
                [sched::encode_sched_slot(sched::kind::GAP, 0, 0, gap_time, cpu, Some(3)); 2];
            let mut slot_count = 2;
            if size < 8 || size > bytes.len() {
                stream.ring.skip_raw_event();
                gap_reason = 3;
            } else {
                let read = stream.ring.consume_raw_event_into(&mut bytes[..size]);
                if read != size {
                    break;
                }
                let body = &bytes[8..size];
                match header.type_ {
                    PERF_RECORD_LOST => {
                        let lost = body
                            .get(8..16)
                            .and_then(|b| b.try_into().ok())
                            .map(u64::from_ne_bytes)
                            .unwrap_or(1);
                        lost_events += lost;
                        gap_reason = 1;
                    }
                    5 | 6 => {
                        timeline_stats.throttle.fetch_add(1, Ordering::Relaxed);
                        gap_reason = 2;
                    }
                    PERF_RECORD_SAMPLE => {
                        let decoded = sched::decode_sample(body, stream.sample_type);
                        match decoded.and_then(|decoded| {
                            anyhow::ensure!(decoded.sample.cpu == cpu, "sched CPU mismatch");
                            let time = decoded.sample.time.wrapping_add(config.wallclock_offset_ns);
                            if stream.kind == sched::kind::SWITCH_OUT {
                                let records =
                                    sched::switch_records(&decoded.sample, &stream.format)?;
                                let sched::SchedRecord::SwitchOut { tid, state, .. } = records[0]
                                else {
                                    unreachable!()
                                };
                                let sched::SchedRecord::SwitchIn { tid: next, .. } = records[1]
                                else {
                                    unreachable!()
                                };
                                let pid = if decoded.sample.tid == tid
                                    && decoded.sample.pid != u32::MAX
                                {
                                    decoded.sample.pid
                                } else {
                                    task_tgid_at(index, tid, time)
                                };
                                slots[0] = sched::encode_sched_slot(
                                    sched::kind::SWITCH_OUT,
                                    pid,
                                    tid,
                                    time,
                                    cpu,
                                    Some(state),
                                );
                                slots[1] = sched::encode_sched_slot(
                                    sched::kind::SWITCH_IN,
                                    task_tgid_at(index, next, time),
                                    next,
                                    time,
                                    cpu,
                                    None,
                                );
                                if state > sched::STATE_MAX {
                                    timeline_stats.unknown_state.fetch_add(1, Ordering::Relaxed);
                                }
                                if stream.with_stack
                                    && decoded.depth > 0
                                    && decoded.sample.tid == tid
                                    && decoded.sample.pid != u32::MAX
                                {
                                    let mut chain = super::pipeline::CallchainIps::from_slice(
                                        &decoded.chain[..decoded.depth],
                                    );
                                    if let Some(unwinder) = unwinder.as_mut() {
                                        dwarf.regs_abi = decoded.abi;
                                        dwarf.regs = decoded.regs;
                                        dwarf.stack_data.clear();
                                        dwarf.stack_data.extend_from_slice(decoded.stack);
                                        dwarf.stack_dyn_size = decoded.stack.len() as u64;
                                        match unwinder.unwind(
                                            decoded.sample.pid,
                                            dwarf,
                                            &decoded.chain[..decoded.depth],
                                            decoded.depth as u32,
                                        ) {
                                            Ok(ips) => {
                                                chain =
                                                    super::pipeline::CallchainIps::from_vec(ips);
                                                stats
                                                    .dwarf_unwind_count
                                                    .fetch_add(1, Ordering::Relaxed);
                                            }
                                            Err(_) => {
                                                stats
                                                    .dwarf_fallback_count
                                                    .fetch_add(1, Ordering::Relaxed);
                                            }
                                        }
                                        dwarf.reset();
                                    }
                                    let fp = CallchainFingerprint::from_raw_ips(&chain).as_u64();
                                    slots[0].fingerprint = fp;
                                    slots[0].callchain_len =
                                        chain.len().min(u16::MAX as usize) as u16;
                                    let mut sample = StackSample::default();
                                    sample.callchain_len = chain.len() as u32;
                                    notify |= handle_dict_lookup(
                                        fp,
                                        chain.len() as u32,
                                        Some(chain.into_vec()),
                                        &stream.ring,
                                        &mut sample,
                                        (0, 0),
                                        fp_bloom,
                                        batch,
                                        task_tx,
                                        stats,
                                        cache,
                                        epoch,
                                    );
                                }
                                timeline_stats.switch_events.fetch_add(1, Ordering::Relaxed);
                            } else {
                                let sched::SchedRecord::Wakeup { tid, .. } =
                                    sched::wakeup_record(&decoded.sample, &stream.format)?
                                else {
                                    unreachable!()
                                };
                                slots[0] = sched::encode_sched_slot(
                                    stream.kind,
                                    task_tgid_at(index, tid, time),
                                    tid,
                                    time,
                                    cpu,
                                    None,
                                );
                                slot_count = 1;
                                if stream.kind == sched::kind::WAKEUP {
                                    timeline_stats.wakeup_events.fetch_add(1, Ordering::Relaxed);
                                } else {
                                    timeline_stats
                                        .wakeup_new_events
                                        .fetch_add(1, Ordering::Relaxed);
                                }
                            }
                            stream.last_time = time;
                            Ok(())
                        }) {
                            Ok(()) => {}
                            Err(e) => {
                                log::debug!("timeline decode CPU {cpu}: {e}");
                                gap_reason = 3;
                            }
                        }
                    }
                    _ => {
                        consumed = true;
                        continue;
                    }
                }
            }
            if gap_reason != 0 {
                if gap_reason == 3 {
                    timeline_stats.decode_errors.fetch_add(1, Ordering::Relaxed);
                }
                let point = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map_or(gap_time, |t| t.as_nanos() as u64);
                slots = sched::gap_slots(gap_time, point, cpu, gap_reason);
                slot_count = 2;
            }
            published += write_sched_slots(writer, pending, &slots[..slot_count])
                .expect("reserved sched pair");
            slots_written += slot_count as u64;
            consumed = true;
        }
        stream.ring.set_data_tail();
    }
    if slots_written > 0 {
        timeline_stats
            .slots
            .fetch_add(slots_written, Ordering::Relaxed);
        header_stats.inc_timeline_slots(slots_written);
    }
    if lost_events > 0 {
        timeline_stats
            .lost
            .fetch_add(lost_events, Ordering::Relaxed);
        header_stats.inc_timeline_lost(lost_events);
    }
    (consumed, notify, published)
}

/// Compute fingerprint via DWARF unwind path.
#[inline]
fn compute_fingerprint_dwarf(
    dwarf_unwinder: &mut Option<DwarfUnwinder>,
    sample: &StackSample,
    dwarf_data: &DwarfSampleData,
    stats: &NumaPipelineStats,
) -> (CallchainFingerprint, u32, Option<Vec<u64>>) {
    let depth = sample.callchain_len as usize;
    let ips = &sample.callchain[..depth];

    if let Some(unwinder) = dwarf_unwinder {
        if !unwinder.is_blacklisted(sample.pid) {
            match unwinder.unwind(sample.pid, dwarf_data, ips, sample.callchain_len) {
                Ok(merged_chain) => {
                    stats.dwarf_unwind_count.fetch_add(1, Ordering::Relaxed);
                    let fp = CallchainFingerprint::from_raw_ips(&merged_chain);
                    let nr = merged_chain.len() as u32;
                    return (fp, nr, Some(merged_chain));
                }
                Err(_e) => {
                    stats.dwarf_fallback_count.fetch_add(1, Ordering::Relaxed);
                }
            }
        } else {
            stats.dwarf_fallback_count.fetch_add(1, Ordering::Relaxed);
        }
    }

    let fp = CallchainFingerprint::from_raw_ips(ips);
    // Fallback (DWARF unwind failed / blacklisted): the FP callchain already in
    // `sample.callchain[..sample.callchain_len]` is the real data. Hand it back
    // as `Some` so the dict writer persists the actual IPs. Returning `None`
    // here would make `handle_dict_lookup` fall through to the non-DWARF copy
    // path, which reads `callchain_ring_info` — but `read_event_with_dwarf`
    // never populates it (stays (0,0)), producing an nr == 0 (empty) entry that
    // the bloom then pins forever.
    (fp, sample.callchain_len, Some(ips.to_vec()))
}

/// Arguments for the Ring thread (Ring-writes-ring architecture).
///
/// The Ring thread multiplexes one or more per-CPU sample / task-ring fds
/// behind a single epoll. In `PerCore` mode every Reader owns exactly one
/// CPU's worth of fds (each `Vec` below has length 1). In `PerNuma` mode a
/// single Reader owns every target CPU on its NUMA node, so the `Vec`s
/// have length = node CPU count and entries are zipped by index.
pub(crate) struct RingThreadArgs {
    pub ring_id: usize,
    pub numa_node: usize,
    /// CPUs this Reader is responsible for. `cpus[i]` corresponds to
    /// `ring_buffers[i]`, `perf_fds[i]` and `task_ring_cpus[i]`.
    pub cpus: Vec<u32>,
    /// Per-CPU sample mmap ring (one per CPU served by this Reader).
    pub ring_buffers: Vec<MmapRingBuffer>,
    /// Per-CPU sample perf fd; aligned with `ring_buffers`.
    pub perf_fds: Vec<i32>,
    /// task_channel: Ring → Task Writer (global MPSC)
    pub task_tx: Arc<ConcurrentQueue<DictWriteRequest>>,
    /// Global fingerprint Bloom filter — Ring thread’s lock-free probe
    /// structure for deciding whether a fingerprint has already been
    /// persisted.
    pub fp_bloom: Arc<CountingBloomFilter>,
    pub config: PmuProfileConfig,
    pub stats: Arc<NumaPipelineStats>,
    /// EventFd to wake up the Systop (Task) Writer. Notified after
    /// pushing a `PreparedTaskEvent` into `prepared_queue`. `None`
    /// disables the notification (the Systop Writer simply isn't running).
    pub task_writer_wakeup: Option<Arc<EventFd>>,
    /// EventFd to wake up the Dict Writer. Notified after pushing a
    /// callchain `DictWriteRequest` into `task_tx` (the systop
    /// channel) on a Bloom-probed dict miss. Independent from
    /// `task_writer_wakeup` so the two consumer threads have clean,
    /// non-interfering wake accounting in `daemon status`.
    pub dict_writer_wakeup: Option<Arc<EventFd>>,
    /// EventFd for shutdown signaling (used by EpollWaker)
    pub shutdown_efd: Option<Arc<EventFd>>,
    pub epoll_waker: EpollWaker,
    /// Shared header stats writer (atomic updates to mmap'd header)
    pub header_stats: Arc<HeaderStatsWriter>,
    /// Per-NUMA shared ring writer (multi-Ring concurrent mmap
    /// memcpy into the per-NUMA ring buffer region).
    pub shared_writer: Arc<SharedNumaRingWriter>,
    /// Structured task event index shared with the task writer.
    pub task_event_index: Arc<SharedTaskEventIndex>,
    /// Shared `PreparedTaskEvent` queue (single instance shared by all
    /// Readers). Association to aux is purely by `filename_fp`, so no
    /// per-CPU or FIFO pairing is required.
    pub prepared_queue: Arc<ConcurrentQueue<PreparedTaskEvent>>,
    /// Shared MMAP filename-intern aux queue (single instance shared by
    /// all Readers).
    pub mmap_aux_queue: Arc<ConcurrentQueue<MmapAuxData>>,
    /// Per-CPU task-tracking ring (FORK/EXIT/COMM/MMAP). Aligned
    /// with `cpus`. The Reader drains every entry on each wake.
    pub task_ring_cpus: Vec<super::profiler::TaskRingCpu>,
    pub sched_inputs: Vec<Option<SchedInput>>,
    pub timeline_stats: Arc<TimelineStats>,
    pub timeline_start: u64,
    /// Global `task_prepared_pushed` counter (shared across all Readers).
    pub task_prepared_pushed: Arc<std::sync::atomic::AtomicU64>,
    /// Global `task_prepared_dropped` counter (shared across all Readers).
    pub task_prepared_dropped: Arc<std::sync::atomic::AtomicU64>,
}

/// Ring thread main loop (Ring-writes-ring architecture).
///
/// Each epoll wakeup drains the kernel perf ring, commits valid SAMPLEs
/// into the shared mmap ring, publishes completed chunks, flushes stats,
/// and returns to `epoll_waker.wait()`.
pub(crate) fn ring_thread_main(args: RingThreadArgs) {
    let RingThreadArgs {
        ring_id,
        numa_node,
        cpus,
        ring_buffers,
        perf_fds,
        task_tx,
        fp_bloom,
        config,
        stats,
        task_writer_wakeup,
        dict_writer_wakeup,
        shutdown_efd: _shutdown_efd,
        mut epoll_waker,
        header_stats,
        shared_writer,
        task_event_index,
        prepared_queue,
        mmap_aux_queue,
        task_ring_cpus,
        sched_inputs,
        timeline_stats,
        timeline_start,
        task_prepared_pushed,
        task_prepared_dropped,
    } = args;

    let n_cpus = cpus.len();
    debug_assert!(n_cpus > 0);
    debug_assert_eq!(ring_buffers.len(), n_cpus);
    debug_assert_eq!(perf_fds.len(), n_cpus);
    debug_assert_eq!(task_ring_cpus.len(), n_cpus);

    // Set NUMA memory policy (CPU affinity is already set by spawn_on_cpus trampoline)
    if let Err(e) = set_numa_mempolicy(numa_node) {
        log::error!(
            "Ring #{} node {}: set_numa_mempolicy failed: {}",
            ring_id,
            numa_node,
            e
        );
    }

    let sample_type = config.runtime_sample_type;
    let exclude_pid = config.exclude_pid;
    let exclude_idle = config.exclude_idle;
    // Internal thread label used in logs. Keep aligned with the pthread
    // name set in pipeline.rs (`pmu-r-{numa}-{ring}` / `pmu-r-n{numa}`)
    // so `/proc/<pid>/task/<tid>/comm` matches what shows up in logs.
    let thread_name = if n_cpus == 1 {
        format!("pmu-r-{}-{}", numa_node, ring_id)
    } else {
        format!("pmu-r-n{}", numa_node)
    };
    let live_dwarf_unwind = config.live_dwarf_unwind;
    // Session-constant CLOCK_REALTIME - CLOCK_MONOTONIC. Added to every
    // sample and side-band ktime so on-disk timestamps are wall-clock and
    // comparable across reboots.
    let wallclock_offset_ns = config.wallclock_offset_ns;

    let mut ring_buffers = ring_buffers;
    let mut task_ring_cpus = task_ring_cpus;
    let mut sched_inputs = sched_inputs;
    let mut task_ring_fds: Vec<i32> = task_ring_cpus.iter().map(|t| t.fd()).collect();
    task_ring_fds.extend(sched_inputs.iter().flatten().flat_map(|s| s.fds()));

    log::debug!(
        "{}: multiplexing {} CPU(s) {:?}, perf_fds={}, task_fds={}",
        thread_name,
        n_cpus,
        cpus,
        perf_fds.len(),
        task_ring_fds.len(),
    );

    // Internal slot-reserve batch (NOT the kernel `wakeup_events`):
    // how many NUMA-ring slots each `acquire_chunk()` reserves before
    // the reader publishes them via `ring_head += N`. With the
    // byte-watermark wakeups from profiler.rs the kernel never asks
    // for per-N notification any more. `target_n = chunk_slots`.
    let target_n: u32 = shared_writer.chunk_slots() as u32;
    let slots_count = shared_writer.slots_count();

    // Slow-owner detection: count consecutive wakes where the same
    // pending chunk was not fully filled.
    const CHUNK_FORCE_PUBLISH_WAKES: u32 = 4;
    // Reader-side voluntary-yield budget: after committing this many
    // samples into the mmap ring, `yield_now()` gives the scheduler a
    // window for co-located threads. The inner drain loop preserves
    // `i` across yields so partial ranges still get filled. 0 = off.
    let ring_yield_budget: u32 = config.ring_yield_budget;
    let mut yield_counter: u32 = 0;

    // NUMA-local working buffers.
    let mut sample = StackSample::default();

    // DWARF unwind state
    let mut dwarf_unwinder: Option<DwarfUnwinder> = if live_dwarf_unwind {
        log::info!("{}: DWARF unwind enabled", thread_name);
        Some(DwarfUnwinder::new())
    } else {
        None
    };
    let mut dwarf_data = DwarfSampleData {
        regs_abi: 0,
        regs: [0u64; DWARF_REGS_COUNT],
        stack_data: if live_dwarf_unwind {
            Vec::with_capacity(config.dwarf_stack_size as usize)
        } else {
            Vec::new()
        },
        stack_dyn_size: 0,
    };

    // Zero-copy hash: ring buffer position info for deferred callchain copy
    let mut callchain_ring_info: (usize, usize) = (0, 0);

    log::debug!(
        "{}: started (cpus={:?}, N={}, slots_count={})",
        thread_name,
        cpus,
        target_n,
        slots_count,
    );

    // Counts only *real* epoll_wait wakeups — not drain-iteration
    // continuations. This is what tells us whether the fast path
    // (drain-first) is actually absorbing work without hitting the
    // kernel.
    let mut total_wakes = 0u64;
    let mut total_samples_local = 0u64;

    // Stack-resident per-pass counter batch. Hot-path counters
    // (samples_processed / dropped / dict_hits / dict_misses /
    // wake_count) flush to the mmap'd header once per pass via
    // `flush_ring_batch`, eliminating per-sample `LOCK XADD`.
    let mut stats_batch = RingStatsBatch::new();

    // Per-Reader dict-dedup cache + epoch bookkeeping (see `LocalFpCache`).
    // One cache per Reader thread (per NUMA node); suppresses re-sends of
    // fps already pushed but not yet confirmed by the Writer, within a
    // bounded window, to break the Writer-lag feedback loop.
    let mut local_fp_cache = LocalFpCache::new(LOCAL_FP_CACHE_CAPACITY);
    let mut dedup_epoch: u32 = 0;
    let mut dedup_epoch_counter: u64 = 0;

    // Cross-wake reserved-but-not-fully-written range PER CPU. When a
    // pass drained one of the kernel rings before filling its N-slot
    // reservation, we resume it on the next pass without a fresh
    // `fetch_add`. Indexed parallel to `cpus` / `ring_buffers`.
    let mut pending: Vec<Option<PendingSlotRange>> = (0..n_cpus).map(|_| None).collect();

    // Task-ring voluntary-yield counter, independent from the
    // sample-side `yield_counter` so heavy fork/exec storms can't
    // starve sample-side yields and vice versa. Shared across every
    // CPU served by this Reader (per requirement 3.5: yield budget
    // accumulates across fds, not reset per-fd).
    let mut task_yield_counter: u32 = 0;

    // When `true`, the `epoll_waker.wait(-1)` below returned `false`
    // (shutdown eventfd signaled). We still run ONE more full pass of
    // the main loop so any kernel samples that accumulated below the
    // kernel's `wakeup_watermark` are drained before the Reader exits.
    // The final `break` happens at the bottom of that extra pass.
    let mut shutdown_pending: bool = false;
    let mut sched_bytes = if sched_inputs.iter().any(Option::is_some) {
        vec![0u8; u16::MAX as usize]
    } else {
        Vec::new()
    };

    loop {
        if sched_inputs.iter().any(Option::is_some) && !shutdown_pending && !epoll_waker.wait(0) {
            shutdown_pending = true;
            for input in sched_inputs.iter().flatten() {
                input.disable();
            }
            for &fd in &perf_fds {
                unsafe {
                    perf_event_open_sys::ioctls::DISABLE(fd, 0);
                }
            }
        }
        let mut had_systop_event = false;
        let mut drained_any: bool = false;
        let mut pass_samples_published: u64 = 0;

        // ── Iterate every CPU served by this Reader ─────────────────
        for cpu_idx in 0..n_cpus {
            let cpu = cpus[cpu_idx];
            let ring_buffer = &mut ring_buffers[cpu_idx];

            // ── Drain this CPU's task ring first ────────────────────
            //
            // Pushed events go on this CPU's `prepared_queue`, MMAP
            // aux on `mmap_aux_queue`. Wakes the Systop Writer when
            // at least one event was pushed; also drives the
            // task-side voluntary-yield bookkeeping.
            drain_task_ring_pass(
                cpu,
                wallclock_offset_ns,
                &mut task_ring_cpus[cpu_idx],
                &prepared_queue,
                &mmap_aux_queue,
                &task_event_index,
                &task_prepared_pushed,
                &task_prepared_dropped,
                &header_stats,
                &task_writer_wakeup,
                ring_yield_budget,
                &mut task_yield_counter,
                &mut stats_batch.wake_count,
            );

            if let Some(input) = &mut sched_inputs[cpu_idx] {
                let (consumed, notify, pmu_published) = drain_sched_pass(
                    input,
                    cpu,
                    &config,
                    &shared_writer,
                    &mut pending[cpu_idx],
                    &task_event_index,
                    &timeline_stats,
                    &header_stats,
                    timeline_start,
                    &mut sched_bytes,
                    &mut dwarf_unwinder,
                    &mut dwarf_data,
                    &task_tx,
                    &fp_bloom,
                    &stats,
                    &mut stats_batch,
                    &mut local_fp_cache,
                    dedup_epoch,
                );
                drained_any |= consumed;
                had_systop_event |= notify;
                pass_samples_published += pmu_published;
            }

            // ── Inner multi-round drain loop for this CPU's sample ring
            'drain: loop {
                // Pick up the pending reserved range for this CPU, or
                // acquire a fresh chunk with a single
                // `fetch_add_slots(target_n)`. A pending resume skips
                // the atomic and keeps writing into the already-reserved
                // slots.
                let (seq0, mut i, current_chunk_idx, mut pmu_count) =
                    if let Some(p) = pending[cpu_idx].take() {
                        (p.seq0, p.next_i, p.chunk_idx, p.pmu_count)
                    } else {
                        match shared_writer.acquire_chunk() {
                            Some(acquired) => {
                                // Publish the ring-local next slot immediately (acquire-time).
                                let seq_end = acquired.slot_start + target_n as u64;
                                shared_writer.publish_ring_head_wrapped(seq_end);
                                // Mark the chunk index entry as in-flight so
                                // convert-side readers skip this chunk until
                                // its (first, last) times are published below.
                                shared_writer.mark_chunk_inflight(acquired.chunk_idx);
                                (acquired.slot_start, 0u32, acquired.chunk_idx, 0u32)
                            }
                            None => {
                                ring_buffer.set_data_tail();
                                break 'drain;
                            }
                        }
                    };

                // Read kernel records until the current range is filled
                // (i == target_n) or this CPU's kernel ring is drained.
                let mut ring_drained = false;
                while i < target_n {
                    let perf_event = if live_dwarf_unwind {
                        ring_buffer.read_event_with_dwarf(sample_type, &mut sample, &mut dwarf_data)
                    } else {
                        ring_buffer.read_event(&mut sample, &mut callchain_ring_info)
                    };

                    match perf_event {
                        PerfEvent::None => {
                            ring_drained = true;
                            break;
                        }
                        PerfEvent::Sample => {
                            drained_any = true;
                        }
                        PerfEvent::Lost { id: _, lost } => {
                            stats_batch.dropped += lost;
                            drained_any = true;
                            continue;
                        }
                        _ => continue,
                    }

                    sample.cpu = cpu;

                    if exclude_pid != 0 && sample.pid == exclude_pid {
                        continue;
                    }
                    if exclude_idle && sample.pid == 0 {
                        continue;
                    }
                    if sample.callchain_len == 0 {
                        continue;
                    }

                    let (fp, nr, dwarf_ips) = if live_dwarf_unwind {
                        compute_fingerprint_dwarf(&mut dwarf_unwinder, &sample, &dwarf_data, &stats)
                    } else if sample_type & PERF_SAMPLE_CALLCHAIN != 0 && sample.callchain_len > 0 {
                        let (cc_offset, cc_depth) = callchain_ring_info;
                        let (fp, effective_depth) =
                            ring_buffer.hash_callchain_in_ring(cc_offset, cc_depth);
                        // On FP unwind-loop truncation, effective_depth <
                        // cc_depth. Propagate it to both the slot length and
                        // the copy source so the persisted chain, the ring
                        // slot's callchain_len, and the fingerprint all agree.
                        if effective_depth != cc_depth {
                            sample.callchain_len = effective_depth as u32;
                            callchain_ring_info.1 = effective_depth;
                        }
                        (fp, sample.callchain_len, None)
                    } else {
                        (CallchainFingerprint::zero(), 0, None)
                    };

                    if live_dwarf_unwind && dwarf_ips.is_some() {
                        sample.callchain_len = nr;
                    }

                    let fp_val = fp.as_u64();

                    // Advance the local-dedup epoch: every N processed samples
                    // roll it so entries expire and re-check the shared Bloom —
                    // the safety net that guarantees a stuck fp can never be
                    // permanently suppressed.
                    dedup_epoch_counter = dedup_epoch_counter.wrapping_add(1);
                    if dedup_epoch_counter >= LOCAL_DEDUP_EPOCH_SAMPLES {
                        dedup_epoch_counter = 0;
                        dedup_epoch = dedup_epoch.wrapping_add(1);
                    }

                    let seq = seq0 + i as u64;
                    let ring_slot_idx = seq;

                    // Convert the kernel CLOCK_MONOTONIC timestamp to wall-clock
                    // once, at the single point where a sample becomes a slot.
                    sample.time = sample.time.wrapping_add(wallclock_offset_ns);
                    let slot = RingSampleSlot::from_sample(&sample, fp_val);
                    shared_writer.write_slot_at_ring_idx(ring_slot_idx, &slot);

                    had_systop_event |= handle_dict_lookup(
                        fp_val,
                        nr,
                        dwarf_ips,
                        ring_buffer,
                        &mut sample,
                        callchain_ring_info,
                        &fp_bloom,
                        &mut stats_batch,
                        &task_tx,
                        &stats,
                        &mut local_fp_cache,
                        dedup_epoch,
                    );

                    i += 1;
                    pmu_count += 1;

                    if ring_yield_budget > 0 {
                        yield_counter += 1;
                        if yield_counter >= ring_yield_budget {
                            stats_batch.wake_count += 1;
                            std::thread::yield_now();
                            yield_counter = 0;
                        }
                    }
                }

                if i == target_n {
                    ring_buffer.set_data_tail();
                    shared_writer.publish_chunk_index_from_slots(current_chunk_idx, seq0, target_n);
                    let _ = shared_writer.release_chunk(current_chunk_idx);
                    pass_samples_published += pmu_count as u64;
                    if sched_inputs[cpu_idx].is_some() {
                        break 'drain;
                    }
                } else {
                    debug_assert!(ring_drained);
                    ring_buffer.set_data_tail();
                    pending[cpu_idx] = Some(PendingSlotRange {
                        seq0,
                        next_i: i,
                        pmu_count,
                        chunk_idx: current_chunk_idx,
                    });
                    break 'drain;
                }
            }
        }

        // ── End-of-pass bookkeeping ─────────────────────────────────
        if timeline_start != 0 {
            for p in &mut pending {
                pass_samples_published += publish_pending(&shared_writer, p);
            }
        }
        stats_batch.samples_processed += pass_samples_published;
        total_samples_local += pass_samples_published;

        stats_batch.wake_count += 1;
        header_stats.flush_ring_batch(&stats_batch, numa_node);
        stats_batch.reset();

        if had_systop_event && let Some(wk) = &dict_writer_wakeup {
            wk.notify();
        }

        // ── Drain-first epoll gate ──────────────────────────────────
        //
        // Only `epoll_wait` when this pass consumed zero kernel records
        // AND every served ring is empty right now.
        let any_ring_has_data = ring_buffers.iter().any(|rb| rb.data_head() > rb.tail())
            || sched_inputs.iter().flatten().any(SchedInput::has_data);
        if !drained_any && !any_ring_has_data {
            if shutdown_pending {
                // Force-publish every CPU's partial chunk still held in `pending`.
                for cpu_idx in 0..n_cpus {
                    ring_buffers[cpu_idx].set_data_tail();
                    let pmu_count = publish_pending(&shared_writer, &mut pending[cpu_idx]);
                    total_samples_local += pmu_count;
                    stats_batch.samples_processed += pmu_count;
                    header_stats.flush_ring_batch(&stats_batch, numa_node);
                    stats_batch.reset();
                }
                let max_data_head = ring_buffers
                    .iter()
                    .map(|rb| rb.data_head())
                    .max()
                    .unwrap_or(0);
                log::info!(
                    "{}: shutdown received. cpus={:?}, numa={}, total_wakes={}, total_samples={}, max_data_head={}",
                    thread_name,
                    cpus,
                    numa_node,
                    total_wakes,
                    total_samples_local,
                    max_data_head,
                );
                break;
            }
            if !epoll_waker.wait(-1) {
                shutdown_pending = true;
                for input in sched_inputs.iter().flatten() {
                    input.disable();
                }
                for &fd in &perf_fds {
                    unsafe {
                        perf_event_open_sys::ioctls::DISABLE(fd, 0);
                    }
                }
                continue;
            }
            header_stats.mark_ring_scheduled();
            total_wakes += 1;
        }
    }

    // Suppress unused warning for the slow-owner constant; kept for
    // future SLA work.
    let _ = CHUNK_FORCE_PUBLISH_WAKES;

    log::info!("{}: stopped", thread_name);
}

// ============================================================================
// TaskRingReader — Reader-side preprocessing of the per-CPU task ring
// ============================================================================
//
// Runs on each Reader thread: pulls FORK/EXIT/COMM/MMAP records
// out of the per-CPU `PERF_COUNT_SW_DUMMY` ring. Lifecycle events update
// `TaskEventIndex` locally; MMAP/LOST events are handed to the task writer.
//
// All heavy parsing (`parse_kernel_mmap_body`, byte shuffling, fingerprint
// hashing) happens here so the Writer hot path only does dict lookups +
// slot writes.

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TaskEventKind {
    Fork,
    Exit,
    Comm,
    Mmap,
    /// Defensive — should never appear on a DUMMY fd.
    Sample,
    /// Any other record type not subscribed to.
    Other,
}

#[inline]
fn classify(type_: u32) -> TaskEventKind {
    match type_ {
        t if t == PERF_RECORD_FORK => TaskEventKind::Fork,
        t if t == PERF_RECORD_EXIT => TaskEventKind::Exit,
        t if t == PERF_RECORD_COMM => TaskEventKind::Comm,
        t if t == PERF_RECORD_MMAP => TaskEventKind::Mmap,
        PERF_RECORD_SAMPLE => TaskEventKind::Sample,
        _ => TaskEventKind::Other,
    }
}

/// Return bundle from [`TaskRingReader::drain_to_prepared`].
///
/// `pushed` counts events actually enqueued for the Task Writer. Reader-owned
/// lifecycle events are counted separately so queue observability remains exact.
#[derive(Debug, Default, Clone, Copy)]
pub(crate) struct PreparedDrainStats {
    pub pushed: u64,
    pub lifecycle_fork: u64,
    pub lifecycle_exit: u64,
    pub lifecycle_comm: u64,
    pub dropped_full: u64,
    pub dropped_aux_full: u64,
    pub lost_count: u64,
}

/// Drain-style reader over the task-tracking mmap ring buffer.
pub(crate) struct TaskRingReader<'a> {
    ring: &'a mut MmapRingBuffer,
}

impl<'a> TaskRingReader<'a> {
    #[inline]
    pub(crate) fn new(ring: &'a mut MmapRingBuffer) -> Self {
        Self { ring }
    }

    /// Consume every visible event from the kernel task-tracking ring.
    ///
    /// * FORK/EXIT and COMM are handled immediately by `handle_lifecycle`.
    /// * MMAP produces a primary `MmapBody` plus parallel `MmapAuxData`.
    /// * LOST is coalesced into a task-writer event.
    ///
    /// `push_prepared` returns `Err(ev)` if the primary queue is
    /// full; `push_aux` returns `false` if the MMAP aux queue is full.
    /// We drop the event, advance the ring tail anyway, and surface the
    /// drop in `stats.dropped_full`.
    #[inline]
    pub(crate) fn drain_to_prepared<F, G, H>(
        &mut self,
        cpu: u32,
        wallclock_offset_ns: u64,
        mut push_prepared: F,
        mut push_aux: G,
        mut handle_lifecycle: H,
    ) -> PreparedDrainStats
    where
        F: FnMut(PreparedTaskEvent) -> Result<(), PreparedTaskEvent>,
        G: FnMut(MmapAuxData) -> bool,
        H: FnMut(ReaderLifecycleEvent),
    {
        const HDR: usize = 8;
        let mut stats = PreparedDrainStats::default();
        let mut kernel_buf: Vec<u8> = Vec::with_capacity(512);

        while let Some(header) = self.ring.peek_raw_event_header() {
            let kind = classify(header.type_);
            match kind {
                TaskEventKind::Sample => {
                    self.ring.skip_raw_event();
                    continue;
                }
                TaskEventKind::Other => {
                    if header.type_ == PERF_RECORD_LOST {
                        if let Some(lost) = self.ring.consume_lost_count() {
                            stats.lost_count += lost;
                            let ev = PreparedTaskEvent::new_lost(cpu, lost);
                            if push_prepared(ev).is_err() {
                                stats.dropped_full += 1;
                            } else {
                                stats.pushed += 1;
                            }
                        }
                    } else {
                        self.ring.skip_raw_event();
                    }
                    continue;
                }
                _ => {}
            }

            let event_size = header.size as usize;

            match kind {
                TaskEventKind::Fork | TaskEventKind::Exit => {
                    if kernel_buf.len() < event_size {
                        kernel_buf.resize(event_size, 0);
                    }
                    let written = self
                        .ring
                        .consume_raw_event_into(&mut kernel_buf[..event_size]);
                    if written == 0 {
                        continue;
                    }
                    debug_assert_eq!(written, event_size);
                    if event_size < HDR + 24 {
                        continue;
                    }

                    let body_type = if matches!(kind, TaskEventKind::Fork) {
                        PERF_RECORD_FORK
                    } else {
                        PERF_RECORD_EXIT
                    };
                    let pid = read_u32_le(&kernel_buf, HDR);
                    let ppid = read_u32_le(&kernel_buf, HDR + 4);
                    let tid = read_u32_le(&kernel_buf, HDR + 8);
                    let ptid = read_u32_le(&kernel_buf, HDR + 12);
                    let time = read_u64_le(&kernel_buf, HDR + 16).wrapping_add(wallclock_offset_ns);

                    let compact =
                        synthesize_fork_exit_compact(body_type, pid, ppid, tid, ptid, time);
                    handle_lifecycle(ReaderLifecycleEvent::ForkExit(ForkExitBody { compact }));
                    if matches!(kind, TaskEventKind::Fork) {
                        stats.lifecycle_fork += 1;
                    } else {
                        stats.lifecycle_exit += 1;
                    }
                }

                TaskEventKind::Comm => {
                    // bit 13 of `misc` on PERF_RECORD_COMM is
                    // PERF_RECORD_MISC_COMM_EXEC: the rename was caused by
                    // execve(), so the address space has been replaced.
                    let is_exec = header.misc & (1 << 13) != 0;
                    if kernel_buf.len() < event_size {
                        kernel_buf.resize(event_size, 0);
                    }
                    let written = self
                        .ring
                        .consume_raw_event_into(&mut kernel_buf[..event_size]);
                    if written == 0 {
                        continue;
                    }
                    debug_assert_eq!(written, event_size);
                    if event_size < HDR + 8 {
                        continue;
                    }

                    let pid = read_u32_le(&kernel_buf, HDR);
                    let tid = read_u32_le(&kernel_buf, HDR + 4);
                    let comm_start = HDR + 8;
                    let comm_bytes_end = event_size.min(comm_start + 16);
                    let raw_comm = &kernel_buf[comm_start..comm_bytes_end];
                    let nul = raw_comm
                        .iter()
                        .position(|&b| b == 0)
                        .unwrap_or(raw_comm.len());
                    // Extract the CLOCK_MONOTONIC time from the
                    // `sample_id_all` tail. The tail layout for
                    // sample_type = TID|TIME|CPU is:
                    //   pid(4) + tid(4) + time(8) + cpu(4) + res(4) = 24 B
                    // `time` sits 16 bytes before the end of the record.
                    // 0 stays 0 (unknown); a real ktime becomes wall-clock.
                    let time = if event_size >= 16 {
                        read_u64_le(&kernel_buf, event_size - 16).wrapping_add(wallclock_offset_ns)
                    } else {
                        0
                    };
                    handle_lifecycle(ReaderLifecycleEvent::new_comm(
                        pid,
                        tid,
                        &raw_comm[..nul],
                        time,
                        is_exec,
                    ));
                    stats.lifecycle_comm += 1;
                }

                TaskEventKind::Mmap => {
                    if kernel_buf.len() < event_size {
                        kernel_buf.resize(event_size, 0);
                    }
                    let written = self
                        .ring
                        .consume_raw_event_into(&mut kernel_buf[..event_size]);
                    if written == 0 {
                        continue;
                    }
                    debug_assert_eq!(written, event_size);

                    let mapping =
                        match parse_kernel_mmap_body(&kernel_buf[..event_size], header.misc) {
                            Some(m) => m,
                            None => continue,
                        };
                    let pid = read_u32_le(&kernel_buf, HDR);
                    let tid = read_u32_le(&kernel_buf, HDR + 4);
                    let addr = mapping.addr;

                    let filename_fp = if mapping.filename.is_empty() {
                        0
                    } else {
                        let mut fname_buf = MmapFilenameBytes::new();
                        fname_buf.extend_from_slice(mapping.filename.as_bytes());
                        fname_buf.push(0);
                        let filename_fp = {
                            let mut h = FxHasher::default();
                            std::hash::Hasher::write(&mut h, &fname_buf);
                            std::hash::Hasher::finish(&h)
                        };

                        let aux = MmapAuxData {
                            filename_fp,
                            filename_bytes: fname_buf,
                        };
                        // aux is best-effort filename intern material; if its
                        // queue is full we still emit the primary so the
                        // mapping itself is recorded (its filename resolves to
                        // a prior intern of the same fp, or stays anonymous).
                        if !push_aux(aux) {
                            stats.dropped_aux_full += 1;
                        }
                        filename_fp
                    };

                    let body = MmapBody {
                        pid,
                        tid,
                        addr,
                        len: mapping.len,
                        pgoff: mapping.pgoff,
                        filename_fp,
                        is_exec: mapping.is_exec,
                        _pad0: [0; 7],
                        // Kernel MMAP layout ends with the sample_id
                        // tail (pid,tid,time,cpu,res) = 24 B. `time`
                        // sits 16 bytes before the end. Preserve it
                        // end-to-end so perf report can correctly
                        // order the mapping relative to FORK/COMM.
                        // 0 stays 0 (unknown); a real ktime becomes wall-clock.
                        time: if event_size >= 16 {
                            read_u64_le(&kernel_buf, event_size - 16)
                                .wrapping_add(wallclock_offset_ns)
                        } else {
                            0
                        },
                    };
                    let ev = PreparedTaskEvent::Mmap(body);
                    if push_prepared(ev).is_err() {
                        stats.dropped_full += 1;
                    } else {
                        stats.pushed += 1;
                    }
                }

                _ => unreachable!("filtered above"),
            }
        }

        // Synchronize the user-side `self.tail` we have advanced via
        // `consume_raw_event_into` / `skip_raw_event` / `consume_lost_count`
        // back to the kernel-shared `data_tail`. Skipping this in any path
        // that advanced the user tail keeps the kernel ring "stuck full",
        // which is observable as the task event stream silently freezing
        // a few minutes after startup once the dominant traffic is plain
        // fork/exit/comm without mmap.
        self.ring.set_data_tail();
        stats
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sched_pair_stays_in_one_chunk_and_clears_tail() {
        use super::super::pmu_file::{FileLayoutConfig, PmuFile, PmuFileHeader};
        let dir = tempfile::tempdir().unwrap();
        let config = FileLayoutConfig {
            ring_buffer_size_mb: 1,
            num_numa_nodes: 1,
            chunk_size_kb: 4,
            callchain_dict_region_mb: 1,
            metadata_filename_ring_mb: 1,
            ..Default::default()
        };
        let file = PmuFile::create(
            &dir.path().join("pair.pmu"),
            &config,
            &PmuFileHeader::default(),
        )
        .unwrap();
        let writer = SharedNumaRingWriter::new(&file, 0, 1, 4).unwrap();
        let mut pending = None;
        assert!(reserve_pending(&writer, &mut pending));
        let first = pending.as_ref().unwrap().chunk_idx;
        let slot = RingSampleSlot::new(1, 1, 10, 0, 0, 0);
        for _ in 0..writer.chunk_slots() - 1 {
            write_sched_slots(&writer, &mut pending, &[slot]).unwrap();
        }
        let pair = [
            sched::encode_sched_slot(sched::kind::SWITCH_OUT, 1, 1, 12, 0, Some(2)),
            sched::encode_sched_slot(sched::kind::SWITCH_IN, 2, 2, 12, 0, None),
        ];
        write_sched_slots(&writer, &mut pending, &pair).unwrap();
        let p = pending.as_ref().unwrap();
        assert_ne!(p.chunk_idx, first);
        assert_eq!(p.next_i, 2);
        assert_eq!(p.pmu_count, 0);
        publish_pending(&writer, &mut pending);
        assert_eq!(writer.chunk_bitmap().owned_count(), 0);
    }

    #[test]
    fn prepared_task_event_fits_cache_line() {
        assert!(
            size_of::<PreparedTaskEvent>() <= PREPARED_TASK_EVENT_MAX_SIZE,
            "PreparedTaskEvent size = {}",
            size_of::<PreparedTaskEvent>()
        );
    }

    #[test]
    fn each_variant_body_fits_cache_line() {
        assert!(size_of::<ForkExitBody>() <= PREPARED_TASK_EVENT_MAX_SIZE);
        assert!(size_of::<CommBody>() <= PREPARED_TASK_EVENT_MAX_SIZE);
        assert!(size_of::<MmapBody>() <= PREPARED_TASK_EVENT_MAX_SIZE);
        assert!(size_of::<LostBody>() <= PREPARED_TASK_EVENT_MAX_SIZE);
    }

    #[test]
    fn fork_exit_body_is_32_bytes() {
        // The compact FORK/EXIT payload is exactly 32 B; we must not
        // accidentally add padding that shifts the byte layout.
        assert_eq!(size_of::<ForkExitBody>(), 32);
    }

    #[test]
    fn comm_truncation_to_15_bytes() {
        let long = b"verylongcommandname_overflow";
        let ev = ReaderLifecycleEvent::new_comm(7, 7, long, 0, false);
        if let ReaderLifecycleEvent::Comm(b) = ev {
            assert_eq!(b.comm_len as usize, COMM_MAX_LEN);
            assert_eq!(&b.comm[..COMM_MAX_LEN], &long[..COMM_MAX_LEN]);
            assert_eq!(b.comm[COMM_MAX_LEN], 0);
        } else {
            panic!("expected Comm variant");
        }
    }

    // ------------------------------------------------------------------
    // TaskRingReader — fingerprint / compact-bytes parity with Writer
    // ------------------------------------------------------------------

    use super::super::super::intern::filename_fingerprint;
    use super::super::super::perf::synthesize_fork_raw_event;

    #[test]
    fn reader_side_filename_fp_matches_writer_fp() {
        let cases: &[&[u8]] = &[
            b"/usr/lib/libc.so.6",
            b"/bin/ls",
            b"",
            b"/a/very/long/path/to/some/shared/object.so.1.2.3",
        ];
        for raw in cases {
            let mut with_nul = raw.to_vec();
            with_nul.push(0);
            let writer_fp = filename_fingerprint(&with_nul);
            let reader_fp = {
                let mut h = FxHasher::default();
                std::hash::Hasher::write(&mut h, &with_nul);
                std::hash::Hasher::finish(&h)
            };
            assert_eq!(writer_fp, reader_fp);
        }
    }

    #[test]
    fn prepared_fork_exit_compact_bytes_parity() {
        let compact = synthesize_fork_exit_compact(PERF_RECORD_FORK, 1234, 1, 1234, 1, 0);
        let legacy = synthesize_fork_raw_event(1234, 1);
        assert_eq!(compact.len(), 32);
        assert_eq!(legacy.0.len(), 32);
        assert_eq!(&compact[..], legacy.0.as_slice());
    }

    #[test]
    fn prepared_drain_stats_defaults_are_zero() {
        let s = PreparedDrainStats::default();
        assert_eq!(s.pushed, 0);
        assert_eq!(s.lifecycle_fork, 0);
        assert_eq!(s.lifecycle_exit, 0);
        assert_eq!(s.lifecycle_comm, 0);
        assert_eq!(s.dropped_full, 0);
        assert_eq!(s.dropped_aux_full, 0);
        assert_eq!(s.lost_count, 0);
    }

    // =========================================================================
    // LocalFpCache verification: does the per-Reader dict-dedup actually
    // suppress repeated dict sends under a lagging Writer, and can it never
    // permanently lose an fp? These run with `cargo test` (no root/bpf/
    // perf needed) and quantify the effect.
    // =========================================================================

    /// Minimal model of the shared Bloom: `contains` = "Writer already
    /// persisted this fp". Kept empty to simulate a permanently lagging
    /// Writer (Bloom never gets `increment`ed).
    struct FakeBloom {
        set: std::collections::HashSet<u64>,
    }
    impl FakeBloom {
        fn contains(&self, fp: u64) -> bool {
            self.set.contains(&fp)
        }
    }

    #[derive(Debug, PartialEq)]
    enum Decision {
        LocalSuppressed,
        BloomSuppressed,
        Sent,
    }

    /// Replicates the two-layer dedup decision in `handle_dict_lookup`,
    /// with a successful `push` (the only path that calls `insert`).
    fn decide(fp: u64, cache: &mut LocalFpCache, cur_epoch: u32, bloom: &FakeBloom) -> Decision {
        if cache.contains(fp, cur_epoch) {
            return Decision::LocalSuppressed;
        }
        if bloom.contains(fp) {
            return Decision::BloomSuppressed;
        }
        // Bloom miss -> send; push succeeded -> record. (The real code only
        // calls `insert` on the `Ok` branch of `task_tx.push`.)
        cache.insert(fp, cur_epoch);
        Decision::Sent
    }

    #[test]
    fn local_dedup_suppresses_repeated_sends_within_epoch() {
        let mut cache = LocalFpCache::new(LOCAL_FP_CACHE_CAPACITY);
        let bloom = FakeBloom {
            set: std::collections::HashSet::new(),
        };
        let fp = 0xDEAD_BEEF;
        let mut sent = 0u64;
        let mut suppressed = 0u64;
        let cur_epoch = 0; // single epoch window
        for _ in 0..1000 {
            match decide(fp, &mut cache, cur_epoch, &bloom) {
                Decision::Sent => sent += 1,
                Decision::LocalSuppressed => suppressed += 1,
                Decision::BloomSuppressed => unreachable!(),
            }
        }
        // 1000 repeated samples of one fp while the Writer is stuck: the
        // queue should receive it exactly once; the other 999 are locally
        // suppressed. This is the desired effect — 99.9% dedup.
        assert_eq!(sent, 1, "only the first sample should reach the queue");
        assert_eq!(suppressed, 999, "the other 999 must be locally suppressed");
    }

    #[test]
    fn local_dedup_expires_and_resends_after_epoch_rollover() {
        let mut cache = LocalFpCache::new(LOCAL_FP_CACHE_CAPACITY);
        let bloom = FakeBloom {
            set: std::collections::HashSet::new(),
        }; // Writer still stuck
        let fp = 0xCAFE_BABE;

        assert_eq!(decide(fp, &mut cache, 0, &bloom), Decision::Sent);
        // STALE=1, so epochs 0..1 suppress; epoch 2 expires -> resend.
        assert_eq!(decide(fp, &mut cache, 0, &bloom), Decision::LocalSuppressed);
        assert_eq!(decide(fp, &mut cache, 1, &bloom), Decision::LocalSuppressed);
        assert_eq!(decide(fp, &mut cache, 2, &bloom), Decision::Sent);
        assert_eq!(decide(fp, &mut cache, 2, &bloom), Decision::LocalSuppressed);
        assert_eq!(decide(fp, &mut cache, 3, &bloom), Decision::LocalSuppressed);
        assert_eq!(decide(fp, &mut cache, 4, &bloom), Decision::Sent);
    }

    #[test]
    fn local_dedup_records_only_on_explicit_insert() {
        // The real code calls `insert` only on a *successful* push. A dropped
        // request (queue full) is never recorded, so it can't be mistaken
        // for delivered. Verify the cache doesn't "remember" an fp without
        // an explicit insert.
        let mut cache = LocalFpCache::new(LOCAL_FP_CACHE_CAPACITY);
        let bloom = FakeBloom {
            set: std::collections::HashSet::new(),
        };
        let fp = 0x1234_5678;
        assert!(!cache.contains(fp, 0), "fp unknown before any insert");
        // miss but we do NOT insert (models a failed push) -> next call still sends
        assert!(!bloom.contains(fp));
        assert_eq!(decide(fp, &mut cache, 0, &bloom), Decision::Sent);
    }

    #[test]
    fn local_dedup_capacity_256_keeps_distinct_fps() {
        let mut cache = LocalFpCache::new(LOCAL_FP_CACHE_CAPACITY);
        assert_eq!(cache.slots.len(), 256);
        let bloom = FakeBloom {
            set: std::collections::HashSet::new(),
        };
        // fp 0 is the reserved empty-slot marker (caller early-returns on it),
        // so start from 1.
        for fp in 1..=256u64 {
            assert_eq!(decide(fp, &mut cache, 0, &bloom), Decision::Sent);
        }
        for fp in 1..=256u64 {
            assert_eq!(
                decide(fp, &mut cache, 0, &bloom),
                Decision::LocalSuppressed,
                "distinct fp {} must stay suppressed",
                fp
            );
        }
        // Overflow beyond capacity: must not panic, and stored fps stay findable.
        for fp in 257..321u64 {
            decide(fp, &mut cache, 0, &bloom);
        }
        for fp in 1..=256u64 {
            assert!(cache.contains(fp, 0), "fp {} must remain findable", fp);
        }
    }
}
