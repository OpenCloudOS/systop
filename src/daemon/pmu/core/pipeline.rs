// Per-NUMA PMU pipeline: lock-free MPSC multi-threaded architecture
//
// Each NUMA node runs N reader threads + 1 writer thread, connected
// by a lock-free MPSC channel (concurrent-queue). All threads exit
// via shutdown eventfd signaling through EpollWaker/WriterWaker.
//
// Design constraints:
// - Zero-copy: Vec ownership transfer through channel (no memcpy)
// - 10us SLA: every thread checks elapsed time per loop iteration
// - Cache-line aligned: all cross-thread atomics use CachePadded
// - NUMA-local: all memory allocated on the thread's bound node

use std::sync::Arc;
use std::sync::atomic::AtomicU64;

use smallvec::SmallVec;

/// Inline-capacity backing store for `DictWriteRequest::Callchain.ips`.
///
/// Sized to cover the vast majority of FP-path callchains without
/// touching the allocator on the Reader hot path. Chains deeper than
/// the inline capacity silently spill to heap (SmallVec's fallback).
/// `MAX_CALLCHAIN_DEPTH` is 128 so the worst-case spill is bounded.
pub type CallchainIps = SmallVec<[u64; 32]>;

use anyhow::{Context, Result};
use concurrent_queue::ConcurrentQueue;

use super::super::eventfd::EventFd;
use super::super::thread::{DEFAULT_STACK_SIZE, ThreadHandle, spawn_on_cpus};
use super::counting_bloom::CountingBloomFilter;
use super::pmu_file::{HeaderStatsWriter, PmuFile, SharedNumaRingWriter};
use super::profiler::{MmapRingBuffer, PmuProfileConfig};
use super::ring::{RingThreadArgs, ring_thread_main};
use crate::daemon::pmu::config::RingReaderMode;
use crate::daemon::pmu::task_event_index::SharedTaskEventIndex;

use rustc_hash::FxHasher;
use std::collections::HashMap as StdHashMap;
use std::hash::BuildHasherDefault;

/// Fast single-threaded hash map keyed by 64-bit fingerprints.
///
/// FxHasher is a near-identity multiplier-style hash well suited to
/// already-random 64-bit keys (our fingerprints are themselves FxHash
/// outputs), and avoids the ~15 ns/lookup overhead of the default
/// SipHash-1-3 hasher used by `std::collections::HashMap`.
pub type DictFxHashMap<V> = StdHashMap<u64, V, BuildHasherDefault<FxHasher>>;

// ============================================================================
// Constants
// ============================================================================

// ============================================================================
// Cache-line padding (64 bytes on x86)
// ============================================================================

/// Cache-line aligned wrapper to prevent false sharing between
/// atomic variables accessed by different threads.
///
/// Each wrapped value occupies exactly one 64-byte cache line,
/// ensuring that writes to one field never invalidate another
/// thread's cached copy of a different field.
#[repr(align(64))]
pub struct CachePadded<T> {
    value: T,
}

impl<T> CachePadded<T> {
    pub const fn new(value: T) -> Self {
        Self { value }
    }
}

impl<T> std::ops::Deref for CachePadded<T> {
    type Target = T;

    #[inline(always)]
    fn deref(&self) -> &T {
        &self.value
    }
}

impl<T> std::ops::DerefMut for CachePadded<T> {
    #[inline(always)]
    fn deref_mut(&mut self) -> &mut T {
        &mut self.value
    }
}

// ============================================================================
// Split lock debug assertion
// ============================================================================

/// Debug assertion: verify atomic variable is naturally aligned
/// and does not cross a cache line boundary.
#[cfg(debug_assertions)]
#[cfg(test)]
fn assert_no_split_lock<T>(ptr: *const T) {
    let addr = ptr as usize;
    let align = std::mem::align_of::<T>();
    assert!(
        addr.is_multiple_of(align),
        "Potential split lock detected! addr={:#x} align={} type={}",
        addr,
        align,
        std::any::type_name::<T>()
    );
    if std::mem::size_of::<T>() > 1 {
        let cache_line_start = addr & !63;
        let cache_line_end = cache_line_start + 64;
        assert!(
            addr + std::mem::size_of::<T>() <= cache_line_end,
            "Atomic crosses cache line boundary! addr={:#x} size={} type={}",
            addr,
            std::mem::size_of::<T>(),
            std::any::type_name::<T>()
        );
    }
}

#[cfg(not(debug_assertions))]
fn assert_no_split_lock<T>(_ptr: *const T) {}

// ============================================================================
// Channel message types for the Reader→Systop Writer dict-miss pipeline
// ============================================================================

/// Dict-writer MPSC message envelope for callchain dict persistence.
///
/// `Callchain` is emitted by Reader threads on a callchain dict miss.
/// Dict Writer writes a `[magic:4][nr:4][fingerprint:8][ips:n·8]`
/// entry and publishes the slot in the mmap-backed callchain hash table.
pub enum DictWriteRequest {
    /// Callchain fingerprint → dict entry persistence.
    Callchain {
        /// 64-bit callchain fingerprint (hash of the callchain IPs).
        fingerprint: u64,
        /// Number of valid IPs in the callchain.
        nr: u32,
        /// Owned callchain IP addresses. Stored inline (up to 32 u64s
        /// = 256 B) to skip the allocator entirely on the Reader hot
        /// path; deeper chains spill to heap via SmallVec's fallback.
        ips: CallchainIps,
    },
}

/// Information about a dict entry's disk location in an embedded `.pmu`
/// dict region.
///
/// Stored as the value in the Dict Writer's hash table, managed exclusively by the
/// Dict Writer thread (no concurrent readers).
#[derive(Clone, Copy, Debug)]
pub struct DiskSlotInfo {
    /// Byte offset relative to the start of the embedded dict data region.
    /// Consumers combine this with the region's absolute file offset to
    /// locate the entry on disk.
    pub offset: u64,
    /// Size of the dict entry in bytes: 4 + nr * 8 (nr: u32 + ips: u64 × nr).
    pub size: u32,
}

// ============================================================================
// Per-NUMA pipeline statistics (all cache-line padded)
// ============================================================================

/// Per-NUMA pipeline statistics. Each field on its own cache line
/// to prevent false sharing between reader and writer threads.
///
/// Note: samples_read, samples_written, dropped, total_read_ns,
/// total_write_ns, dict_hits, dict_misses have been moved to the mmap'd PmuFileHeader
/// and are updated via HeaderStatsWriter. Only internal debug counters remain here.
pub struct NumaPipelineStats {
    /// Number of dropped callchain-dict writes. `task_channel` is bounded,
    /// so a full queue (Dict Writer lagging) or a closed channel drops the
    /// request via `push`'s `Err(PushError::{Full,Closed})` rather than
    /// blocking or growing unbounded. The dropped fingerprint stays absent
    /// in the Bloom filter, so it is retried on the next sample — never
    /// permanently lost.
    pub channel_full_count: CachePadded<AtomicU64>,
    pub max_continuous_ns: CachePadded<AtomicU64>,
    /// Number of samples successfully unwound via DWARF (only when live_dwarf_unwind=true)
    pub dwarf_unwind_count: CachePadded<AtomicU64>,
    /// Number of samples that fell back to FP callchain due to DWARF unwind failure
    pub dwarf_fallback_count: CachePadded<AtomicU64>,
}

impl Default for NumaPipelineStats {
    fn default() -> Self {
        Self::new()
    }
}

impl NumaPipelineStats {
    pub fn new() -> Self {
        Self {
            channel_full_count: CachePadded::new(AtomicU64::new(0)),
            max_continuous_ns: CachePadded::new(AtomicU64::new(0)),
            dwarf_unwind_count: CachePadded::new(AtomicU64::new(0)),
            dwarf_fallback_count: CachePadded::new(AtomicU64::new(0)),
        }
    }
}

// ============================================================================
// NumaPipeline: one reader/writer pair per NUMA node
// ============================================================================

/// One reader pipeline for a single NUMA node.
///
/// Post-refactor: no separate Data Writer thread. All Readers on this
/// NUMA node share one `SharedNumaRingWriter` and publish callchain
/// fingerprint refcount deltas to the Dict Writer.
pub struct NumaPipeline {
    pub numa_node: usize,
    /// Reader thread handle(s) — NUMA-bound custom stack
    pub ring_handles: Vec<ThreadHandle<()>>,
    /// Per-NUMA statistics
    pub stats: Arc<NumaPipelineStats>,
    /// Shutdown eventfd — signaled to wake up reader threads blocked on epoll.
    pub shutdown_efd: Option<Arc<EventFd>>,
    /// Per-NUMA shared mmap ring writer used by all Readers of this
    /// NUMA node to commit samples directly.
    pub shared_writer: Arc<SharedNumaRingWriter>,
}

impl NumaPipeline {
    /// Create and start a new Per-NUMA pipeline.
    ///
    /// Post-refactor topology:
    /// - Readers directly commit each batch of N samples into the
    ///   per-NUMA mmap ring (`SharedNumaRingWriter`).
    /// - Each Reader publishes callchain fingerprint refcount deltas
    ///   into the shared `PerRingFpRefcountStore`.
    pub(crate) fn start(
        numa_node: usize,
        numa_cpus: Vec<u32>,
        ring_buffers: Vec<MmapRingBuffer>,
        perf_fds: Vec<i32>,
        config: &PmuProfileConfig,
        pmu_file: &PmuFile,
        // Global channel (shared across all NUMA nodes)
        task_tx: Arc<ConcurrentQueue<DictWriteRequest>>,
        // Global Bloom filter of persisted fingerprints — Reader's
        // replacement for the former `SharedDictMap` lookup.
        fp_bloom: Arc<CountingBloomFilter>,
        task_writer_wakeup: Option<Arc<EventFd>>,
        dict_writer_wakeup: Option<Arc<EventFd>>,
        header_stats: Arc<HeaderStatsWriter>,
        task_event_index: Arc<SharedTaskEventIndex>,
        // Shared `PreparedTaskEvent` queue (one global instance shared
        // by all Readers across all NUMA nodes).
        prepared_queue: Arc<ConcurrentQueue<super::ring::PreparedTaskEvent>>,
        // Shared MMAP filename-intern aux queue (one global instance).
        mmap_aux_queue: Arc<ConcurrentQueue<super::ring::MmapAuxData>>,
        // Global `task_prepared_pushed` / `task_prepared_dropped`
        // atomics shared by all Readers and the profiler observability
        // layer for `daemon status` rendering.
        task_prepared_pushed: Arc<std::sync::atomic::AtomicU64>,
        task_prepared_dropped: Arc<std::sync::atomic::AtomicU64>,
        // Per-CPU `TaskRingCpu` ownership handoff. Length must equal
        // `ring_buffers.len()`.
        task_ring_slice: Vec<super::profiler::TaskRingCpu>,
        sched_inputs: Vec<Option<crate::daemon::pmu::sched::SchedInput>>,
        timeline_stats: Arc<crate::daemon::pmu::sched::TimelineStats>,
        // Reader thread layout for this NUMA node.
        reader_mode: RingReaderMode,
    ) -> Result<Self> {
        let stats = Arc::new(NumaPipelineStats::new());
        let timeline_start = pmu_file.header().timeline_start_ns;

        // Create per-NUMA shutdown eventfd (for reader epoll wakeup on shutdown)
        let shutdown_efd = Some(Arc::new(
            EventFd::new().context("failed to create reader shutdown eventfd")?,
        ));

        let n_cpus = ring_buffers.len();
        debug_assert_eq!(perf_fds.len(), n_cpus);
        debug_assert_eq!(task_ring_slice.len(), n_cpus);

        let chunk_size_kb = config
            .pmu_config
            .as_ref()
            .map(|pmu_config| pmu_config.chunk_size_kb)
            .unwrap_or(16);

        let num_readers = match reader_mode {
            RingReaderMode::PerCore => n_cpus,
            RingReaderMode::PerNuma => 1,
        };

        let shared_writer = Arc::new(
            SharedNumaRingWriter::new(pmu_file, numa_node as u32, num_readers, chunk_size_kb)
                .context("failed to create SharedNumaRingWriter")?,
        );

        let mut epoll_wakers = Vec::with_capacity(num_readers);
        for reader in 0..num_readers {
            let range = match reader_mode {
                RingReaderMode::PerCore => reader..reader + 1,
                RingReaderMode::PerNuma => 0..n_cpus,
            };
            let mut poll_fds: Vec<i32> = task_ring_slice[range.clone()]
                .iter()
                .map(|t| t.fd())
                .collect();
            poll_fds.extend(
                sched_inputs[range.clone()]
                    .iter()
                    .flatten()
                    .flat_map(|s| s.fds()),
            );
            epoll_wakers.push(super::ring::build_ring_epoll_waker(
                "reader startup",
                &perf_fds[range],
                &poll_fds,
                shutdown_efd.as_ref().expect("reader shutdown eventfd"),
                shared_writer.chunk_slots() as u32,
            )?);
        }

        // Per-CPU resources are still indexed 0..n_cpus regardless of
        // mode — sample fds and task rings are always per-CPU. The
        // mode only changes how those n_cpus' worth of fds are
        // distributed across reader threads.
        let mut ring_buffers = ring_buffers;
        let mut perf_fds = perf_fds;
        let mut task_ring_slice = task_ring_slice;
        let mut sched_inputs = sched_inputs;

        let mut ring_handles = Vec::with_capacity(num_readers);

        match reader_mode {
            RingReaderMode::PerCore => {
                for ring_id in 0..n_cpus {
                    let cpu = numa_cpus[ring_id.min(numa_cpus.len() - 1)];
                    let ring_name = format!("pmu-r-{}-{}", numa_node, ring_id);
                    let spawn_cpus: Vec<u32> = vec![cpu];

                    let ring_args = RingThreadArgs {
                        ring_id,
                        numa_node,
                        cpus: vec![cpu],
                        ring_buffers: vec![ring_buffers.remove(0)],
                        perf_fds: vec![perf_fds.remove(0)],
                        task_tx: Arc::clone(&task_tx),
                        fp_bloom: Arc::clone(&fp_bloom),
                        config: config.clone(),
                        stats: Arc::clone(&stats),
                        task_writer_wakeup: task_writer_wakeup.clone(),
                        dict_writer_wakeup: dict_writer_wakeup.clone(),
                        shutdown_efd: shutdown_efd.clone(),
                        epoll_waker: epoll_wakers.remove(0),
                        header_stats: Arc::clone(&header_stats),
                        shared_writer: Arc::clone(&shared_writer),
                        task_event_index: Arc::clone(&task_event_index),
                        prepared_queue: Arc::clone(&prepared_queue),
                        mmap_aux_queue: Arc::clone(&mmap_aux_queue),
                        task_ring_cpus: vec![task_ring_slice.remove(0)],
                        sched_inputs: vec![sched_inputs.remove(0)],
                        timeline_stats: Arc::clone(&timeline_stats),
                        timeline_start,
                        task_prepared_pushed: Arc::clone(&task_prepared_pushed),
                        task_prepared_dropped: Arc::clone(&task_prepared_dropped),
                    };

                    let handle = spawn_on_cpus(
                        &ring_name,
                        &spawn_cpus,
                        numa_node,
                        DEFAULT_STACK_SIZE,
                        move || ring_thread_main(ring_args),
                    )
                    .with_context(|| {
                        format!(
                            "failed to spawn ring thread #{} for NUMA node {}",
                            ring_id, numa_node
                        )
                    })
                    .inspect_err(|_e| {
                        if let Some(efd) = &shutdown_efd {
                            efd.notify();
                        }
                    })?;

                    ring_handles.push(handle);
                }
            }
            RingReaderMode::PerNuma => {
                let ring_name = format!("pmu-r-n{}", numa_node);
                let spawn_cpus: Vec<u32> = numa_cpus.clone();

                let ring_args = RingThreadArgs {
                    ring_id: 0,
                    numa_node,
                    cpus: numa_cpus.clone(),
                    ring_buffers: std::mem::take(&mut ring_buffers),
                    perf_fds: std::mem::take(&mut perf_fds),
                    task_tx: Arc::clone(&task_tx),
                    fp_bloom: Arc::clone(&fp_bloom),
                    config: config.clone(),
                    stats: Arc::clone(&stats),
                    task_writer_wakeup: task_writer_wakeup.clone(),
                    dict_writer_wakeup: dict_writer_wakeup.clone(),
                    shutdown_efd: shutdown_efd.clone(),
                    epoll_waker: epoll_wakers.remove(0),
                    header_stats: Arc::clone(&header_stats),
                    shared_writer: Arc::clone(&shared_writer),
                    task_event_index: Arc::clone(&task_event_index),
                    prepared_queue: Arc::clone(&prepared_queue),
                    mmap_aux_queue: Arc::clone(&mmap_aux_queue),
                    task_ring_cpus: std::mem::take(&mut task_ring_slice),
                    sched_inputs: std::mem::take(&mut sched_inputs),
                    timeline_stats: Arc::clone(&timeline_stats),
                    timeline_start,
                    task_prepared_pushed: Arc::clone(&task_prepared_pushed),
                    task_prepared_dropped: Arc::clone(&task_prepared_dropped),
                };

                let handle = spawn_on_cpus(
                    &ring_name,
                    &spawn_cpus,
                    numa_node,
                    DEFAULT_STACK_SIZE,
                    move || ring_thread_main(ring_args),
                )
                .with_context(|| {
                    format!(
                        "failed to spawn pernuma ring thread for NUMA node {}",
                        numa_node
                    )
                })
                .inspect_err(|_e| {
                    if let Some(efd) = &shutdown_efd {
                        efd.notify();
                    }
                })?;

                ring_handles.push(handle);
            }
        }

        log::info!(
            "NUMA node {}: started {} reader(s) in {:?} mode",
            numa_node,
            ring_handles.len(),
            reader_mode,
        );

        Ok(Self {
            numa_node,
            ring_handles,
            stats,
            shutdown_efd,
            shared_writer,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::Ordering;

    #[test]
    fn test_cache_padded_alignment() {
        // CachePadded<T> must be 64-byte aligned
        let padded = CachePadded::new(AtomicU64::new(0));
        let addr = &*padded as *const AtomicU64 as usize;
        assert_eq!(
            addr % 64,
            0,
            "CachePadded must be 64-byte aligned, got addr={:#x}",
            addr
        );
        assert!(std::mem::size_of::<CachePadded<AtomicU64>>() >= 64);
    }

    #[test]
    fn test_cache_padded_deref() {
        let padded = CachePadded::new(42u64);
        assert_eq!(*padded, 42);
    }

    #[test]
    fn test_numa_pipeline_stats_independence() {
        // Verify each stat field is independently addressable (no false sharing)
        let stats = NumaPipelineStats::new();

        // Store different values in remaining fields
        stats.channel_full_count.store(100, Ordering::Relaxed);
        stats.max_continuous_ns.store(200, Ordering::Relaxed);
        stats.dwarf_unwind_count.store(5, Ordering::Relaxed);
        stats.dwarf_fallback_count.store(2, Ordering::Relaxed);

        // Verify independence
        assert_eq!(stats.channel_full_count.load(Ordering::Relaxed), 100);
        assert_eq!(stats.max_continuous_ns.load(Ordering::Relaxed), 200);
        assert_eq!(stats.dwarf_unwind_count.load(Ordering::Relaxed), 5);
        assert_eq!(stats.dwarf_fallback_count.load(Ordering::Relaxed), 2);

        // Verify each field is on a separate cache line (64+ bytes apart)
        let addr_a = &*stats.channel_full_count as *const _ as usize;
        let addr_b = &*stats.max_continuous_ns as *const _ as usize;
        let distance = addr_a.abs_diff(addr_b);
        assert!(
            distance >= 64,
            "Stats fields must be on separate cache lines, but distance={}",
            distance
        );
    }

    #[test]
    fn test_split_lock_assertion() {
        // This should not panic for properly aligned atomics
        let val = AtomicU64::new(0);
        assert_no_split_lock(&val as *const AtomicU64);

        let padded = CachePadded::new(AtomicU64::new(0));
        assert_no_split_lock(&*padded as *const AtomicU64);
    }

    #[test]
    fn test_concurrent_queue_basic() {
        // Verify concurrent-queue works as expected for our use case
        let queue: ConcurrentQueue<u32> = ConcurrentQueue::bounded(4);

        assert!(queue.push(42).is_ok());

        // Pop it back
        assert_eq!(queue.pop().unwrap(), 42);

        // Empty queue returns error
        assert!(queue.pop().is_err());
    }

    #[test]
    fn test_concurrent_queue_backpressure() {
        let queue: ConcurrentQueue<u32> = ConcurrentQueue::bounded(2);

        assert!(queue.push(1).is_ok());
        assert!(queue.push(2).is_ok());
        // Queue is full, push should fail
        assert!(queue.push(3).is_err());

        // Pop one, then push succeeds
        assert_eq!(queue.pop().unwrap(), 1);
        assert!(queue.push(3).is_ok());
    }

    // --------------------------------------------------------------
    // Task 6: per-Reader PreparedTaskEvent queue semantics
    // --------------------------------------------------------------

    #[test]
    fn prepared_queue_bounded_drops_on_overflow() {
        use super::super::ring::PreparedTaskEvent;

        let q: ConcurrentQueue<PreparedTaskEvent> = ConcurrentQueue::bounded(2);
        let ev = |lost: u64| PreparedTaskEvent::new_lost(0, lost);

        assert!(q.push(ev(1)).is_ok());
        assert!(q.push(ev(2)).is_ok());

        let rejected = q.push(ev(3));
        assert!(rejected.is_err(), "third push must fail on a cap-2 queue");
        let returned = rejected.unwrap_err().into_inner();
        if let PreparedTaskEvent::Lost(b) = returned {
            assert_eq!(b.lost, 3);
        } else {
            panic!("unexpected variant");
        }

        assert!(matches!(q.pop().unwrap(), PreparedTaskEvent::Lost(_)));
        assert!(q.push(ev(4)).is_ok());
    }

    #[test]
    fn prepared_queue_is_unbounded() {
        // Verifies unbounded queues have no capacity limit.
        let q: ConcurrentQueue<super::super::ring::PreparedTaskEvent> =
            ConcurrentQueue::unbounded();
        assert_eq!(q.capacity(), None);
    }

    #[test]
    fn mmap_aux_queue_carries_inline_filename_without_heap_panic() {
        use super::super::ring::{MmapAuxData, MmapFilenameBytes};
        let q: ConcurrentQueue<MmapAuxData> = ConcurrentQueue::bounded(1);
        let mut filename_bytes = MmapFilenameBytes::new();
        filename_bytes.extend_from_slice(b"/bin/ls\0");
        let aux = MmapAuxData {
            filename_fp: 0x1234,
            filename_bytes,
        };
        assert!(q.push(aux).is_ok());
        let back = q.pop().unwrap();
        assert_eq!(back.filename_fp, 0x1234);
        assert_eq!(&back.filename_bytes[..], b"/bin/ls\0");
        assert!(!back.filename_bytes.spilled());
    }
}
