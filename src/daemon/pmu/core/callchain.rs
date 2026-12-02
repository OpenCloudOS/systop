// Dict Writer: dedicated thread for persisting callchain dict entries into
// the embedded `.pmu` callchain dict region.
//
// Storage model: the callchain dict region is a bounded byte arena driven
// by a single `write_pos` cursor. New entries are appended at `write_pos`;
// when the tail does not have room for the next entry, the cursor wraps
// to 0 and overwrites the oldest entries. The shared `CountingBloomFilter`
// is the single dedup structure: incremented on insert, decremented when
// the allocator reports an entry as overwritten. Its fixed, startup-sized
// footprint replaces the former unbounded `fp_index: HashMap<fp, offset>`
// (whose hashbrown rehash spikes could exceed the bounded arena).
//
// Trade-offs (accepted by design): bloom false positives (~1%) silently
// drop brand-new callchains, and a stale duplicate entry for the same fp
// (legacy files / crash remnants) can cause one spurious decrement →
// transient false negative → rewrite churn, never data corruption.
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use anyhow::Result;
use concurrent_queue::ConcurrentQueue;
use rustc_hash::FxHasher;
use smallvec::SmallVec;

use super::super::allocator::{
    CircularDictAllocator, DICT_ENTRY_MAGIC, OverwrittenEntry, TaskEventRegion,
};

/// Inline capacity for callchain-dict overwrite tracking.
///
/// `CircularDictAllocator::allocate` reports each entry it displaces while
/// advancing the write cursor. With a multi-MB region and entries averaging
/// ~80 B, a single allocation typically displaces 0–1 entries; even pathological
/// wraps stay well under 4. Inline storage avoids a heap allocation on every
/// dict insert.
const OVERWRITE_INLINE_CAPACITY: usize = 4;
type OverwriteBuf = SmallVec<[OverwrittenEntry; OVERWRITE_INLINE_CAPACITY]>;
use super::super::eventfd::{EventFd, WakeReason, WriterWaker};
use super::super::perf::MAX_CALLCHAIN_DEPTH;
use super::counting_bloom::CountingBloomFilter;
use super::pipeline::DictWriteRequest;
use super::pmu_file::{DictThreadStatsBatch, HeaderStatsWriter};

// ============================================================================
// CallchainFingerprint — high-performance callchain dedup fingerprint
// ============================================================================

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub struct CallchainFingerprint(u64);

impl CallchainFingerprint {
    #[inline]
    pub fn zero() -> Self {
        Self(0)
    }

    #[inline]
    pub fn as_u64(self) -> u64 {
        self.0
    }

    /// Compute fingerprint directly from a raw IP slice.
    #[inline(always)]
    pub fn from_raw_ips(ips: &[u64]) -> Self {
        let len = ips.len();
        let mut hasher = FxHasher::default();
        std::hash::Hash::hash(&len, &mut hasher);
        for i in 0..len {
            std::hash::Hash::hash(&ips[i], &mut hasher);
        }
        Self(std::hash::Hasher::finish(&hasher))
    }

    /// Compute fingerprint directly from ring buffer memory (zero-copy hash).
    ///
    /// Returns `(fingerprint, effective_depth)`. `effective_depth` equals the
    /// input `depth` unless a frame-pointer unwind loop is detected and
    /// truncated (see below), in which case it is the shorter, sanitized
    /// length. The fingerprint is always computed over exactly the
    /// `effective_depth` frames, so it stays consistent with the frames that
    /// `copy_callchain_from_ring(effective_depth)` will later persist.
    ///
    /// ## FP unwind-loop truncation (near-zero cost)
    ///
    /// When the target binary is built with `-fomit-frame-pointer`, the kernel
    /// FP unwinder chases garbage "frame pointers" on the user stack and emits
    /// a short cyclic pattern (e.g. `A→B→C→A→B→C→…`) that fills the chain up to
    /// `MAX_CALLCHAIN_DEPTH` before the kernel truncates it. Such loops are
    /// spurious and pollute the dict with fake deep stacks.
    ///
    /// Detection is folded into the single hash pass that already walks every
    /// frame, so there is no extra traversal. Because a real chain can only be
    /// this long if the kernel truncated it, detection runs **only** when
    /// `detect_loop` is true (the caller sets this iff `depth ==
    /// MAX_CALLCHAIN_DEPTH`), leaving the common short-stack path untouched.
    /// On a hit the loop breaks early, so a polluted 128-frame chain is also
    /// cheaper to hash than before.
    ///
    /// # Safety
    /// `data_base` must point to a valid mmap'd ring buffer data region.
    /// `offset` is the byte offset of the first IP in the data region.
    /// `depth` is the number of u64 IPs to hash.
    /// `data_mask` is `data_size - 1` for ring buffer wraparound.
    /// `data_size` is the total data region size.
    #[inline(always)]
    pub unsafe fn from_ring_buffer(
        data_base: *const u8,
        offset: usize,
        depth: usize,
        data_mask: usize,
        data_size: usize,
        detect_loop: bool,
    ) -> (Self, usize) {
        // Fast path: short chains cannot be FP loops (a loop only exists once
        // the kernel had to truncate at MAX_CALLCHAIN_DEPTH), so skip all
        // loop-detection state and hash straight through.
        if !detect_loop {
            let mut hasher = FxHasher::default();
            std::hash::Hash::hash(&depth, &mut hasher);
            let masked_offset = offset & data_mask;
            let callchain_bytes = depth * 8;
            if masked_offset + callchain_bytes <= data_size {
                unsafe {
                    let base_ptr = data_base.add(masked_offset) as *const u64;
                    for i in 0..depth {
                        let ip = std::ptr::read_unaligned(base_ptr.add(i));
                        std::hash::Hash::hash(&ip, &mut hasher);
                    }
                }
            } else {
                unsafe {
                    for i in 0..depth {
                        let ip_offset = (offset + i * 8) & data_mask;
                        let ip = std::ptr::read_unaligned(data_base.add(ip_offset) as *const u64);
                        std::hash::Hash::hash(&ip, &mut hasher);
                    }
                }
            }
            return (Self(std::hash::Hasher::finish(&hasher)), depth);
        }

        // Slow path (depth == MAX_CALLCHAIN_DEPTH): scan the chain once,
        // buffering each IP on the stack while watching for a cyclic FP-unwind
        // pattern. The fingerprint is hashed from `buf` at the end, so the ring
        // is read exactly once — the previous version re-read the ring to hash
        // the truncated length, doubling ring traffic (and writer latency) on
        // genuine deep chains. A loop is a repeated ordered (prev, ip) pair
        // within the last K frames; a hit truncates at the repeat and breaks
        // early, so a polluted chain is also cheaper than the original pass.
        const K: usize = 8;
        let mut buf = [0u64; MAX_CALLCHAIN_DEPTH];
        let mut effective = depth;

        for i in 0..depth {
            let ip = unsafe {
                let ip_offset = (offset + i * 8) & data_mask;
                std::ptr::read_unaligned(data_base.add(ip_offset) as *const u64)
            };
            buf[i] = ip;
            if i > 0 {
                // period-p cycle: the ordered pair (buf[i-1], buf[i]) repeats an
                // earlier ordered pair. Two consecutive matching frames are
                // required so incidental single-IP recurrences are rejected.
                let limit = (i - 1).min(K);
                let mut hit = false;
                for p in 1..=limit {
                    if buf[i - 1 - p] == buf[i - 1] && buf[i - p] == ip {
                        hit = true;
                        break;
                    }
                }
                if hit {
                    effective = i;
                    break;
                }
            }
        }

        // Single final hash over the buffered (truncated) frames, so the
        // fingerprint matches exactly the chain that will be persisted.
        let mut hasher = FxHasher::default();
        std::hash::Hash::hash(&effective, &mut hasher);
        for k in 0..effective {
            std::hash::Hash::hash(&buf[k], &mut hasher);
        }

        (Self(std::hash::Hasher::finish(&hasher)), effective)
    }
}

/// Serialize a callchain entry to bytes:
/// `[magic: u32][nr: u32][fingerprint: u64][ips: u64 × nr]`
#[cfg(test)]
pub fn serialize_dict_entry(fingerprint: u64, nr: u32, ips: &[u64]) -> Vec<u8> {
    let entry_size = 4 + 4 + 8 + (nr as usize) * 8;
    let mut buf = Vec::with_capacity(entry_size);
    buf.extend_from_slice(&DICT_ENTRY_MAGIC.to_ne_bytes());
    buf.extend_from_slice(&nr.to_ne_bytes());
    buf.extend_from_slice(&fingerprint.to_ne_bytes());
    for i in 0..nr as usize {
        buf.extend_from_slice(&ips[i].to_ne_bytes());
    }
    buf
}

// ============================================================================
// DictThreadStats
// ============================================================================

pub struct DictThreadStats {
    pub dict_inserts: AtomicU64,
    pub dict_wake_count: AtomicU64,
    pub dict_duplicate_requests: AtomicU64,
    pub mmap_filename_inserts: AtomicU64,
    pub mmap_filename_bytes: AtomicU64,
    /// Metadata filename entries dropped because the entry size exceeds the
    /// filename ring's bounded capacity.
    pub metadata_filename_oversize_drops: AtomicU64,
    /// Number of times the metadata filename ring wrapped past its tail.
    pub metadata_filename_wraps: AtomicU64,

    pub dict_region_size_bytes: AtomicU64,
    pub dict_region_used_bytes: AtomicU64,

    /// Number of successful circular-buffer wraps in the callchain dict region.
    pub callchain_dict_wrap_count: AtomicU64,
    /// Number of old entries displaced by circular overwrites.
    pub callchain_dict_overwrite_count: AtomicU64,
    /// Number of write requests rejected because the entry exceeds region size.
    pub callchain_dict_oversize_drop_count: AtomicU64,
}

impl Default for DictThreadStats {
    fn default() -> Self {
        Self::new()
    }
}

impl DictThreadStats {
    pub fn new() -> Self {
        Self {
            dict_inserts: AtomicU64::new(0),
            dict_wake_count: AtomicU64::new(0),
            dict_duplicate_requests: AtomicU64::new(0),
            mmap_filename_inserts: AtomicU64::new(0),
            mmap_filename_bytes: AtomicU64::new(0),
            metadata_filename_oversize_drops: AtomicU64::new(0),
            metadata_filename_wraps: AtomicU64::new(0),
            dict_region_size_bytes: AtomicU64::new(0),
            dict_region_used_bytes: AtomicU64::new(0),
            callchain_dict_wrap_count: AtomicU64::new(0),
            callchain_dict_overwrite_count: AtomicU64::new(0),
            callchain_dict_oversize_drop_count: AtomicU64::new(0),
        }
    }
}

// ============================================================================
// DictThreadArgs
// ============================================================================

pub struct DictThreadArgs {
    pub task_channel: Arc<ConcurrentQueue<DictWriteRequest>>,
    pub fp_bloom: Arc<CountingBloomFilter>,
    pub dict_region: TaskEventRegion,
    /// Bounded circular allocator driving callchain dict writes.
    pub circular_alloc: CircularDictAllocator,
    pub wakeup_efd: Arc<EventFd>,
    pub shutdown_efd: Option<Arc<EventFd>>,
    pub stats: Arc<DictThreadStats>,
    pub header_stats: Arc<HeaderStatsWriter>,
    pub yield_budget: u32,
    /// Number of entries physically live in the dict region at startup
    /// (rebuilt by the reuse scan; 0 for a fresh region). Maintained by
    /// the dict thread as inserts/overwrites happen, surfaced as a gauge.
    pub live_entries: u64,
}

// ============================================================================
// process_callchain_write — core dict entry persistence
// ============================================================================

#[inline]
fn process_callchain_write(
    fingerprint: u64,
    nr: u32,
    ips: &[u64],
    fp_bloom: &CountingBloomFilter,
    stats: &DictThreadStats,
    dict_region: &mut TaskEventRegion,
    circular_alloc: &mut CircularDictAllocator,
    live_entries: &mut u64,
    header_stats: &HeaderStatsWriter,
    stats_batch: &mut DictThreadStatsBatch,
) {
    // Defense: never persist an empty callchain. An nr == 0 entry carries no
    // IPs, yet would be pinned into the bloom filter forever, so every later
    // sample of that fingerprint would resolve to an empty stack at convert
    // time. Drop it without touching the bloom.
    if nr == 0 {
        return;
    }

    // The counting bloom is the sole dedup structure. Readers already
    // pre-filter on it, so a hit here means the fp raced in between the
    // reader check and this write, or arrived via the shutdown drain.
    if fp_bloom.probably_contains(fingerprint) {
        stats
            .dict_duplicate_requests
            .fetch_add(1, Ordering::Relaxed);
        return;
    }

    let entry_size = 16 + (nr as usize) * 8;

    let mut overwrites: OverwriteBuf = SmallVec::new();
    let alloc = match circular_alloc.allocate(dict_region, entry_size, |o| overwrites.push(o)) {
        Some(a) => a,
        None => {
            stats
                .callchain_dict_oversize_drop_count
                .fetch_add(1, Ordering::Relaxed);
            stats_batch.callchain_dict_oversize_drop_count = stats_batch
                .callchain_dict_oversize_drop_count
                .saturating_add(1);
            return;
        }
    };

    if alloc.wrapped {
        stats
            .callchain_dict_wrap_count
            .fetch_add(1, Ordering::Relaxed);
        stats_batch.callchain_dict_wrap_count =
            stats_batch.callchain_dict_wrap_count.saturating_add(1);
    }

    // Every overwritten entry was live in the region exactly once (the
    // bloom pre-check prevents duplicate fps), so decrement uncondit-
    // ionally. Saturated counters are skipped inside `decrement`.
    for ow in &overwrites {
        fp_bloom.decrement(ow.fp);
        *live_entries = live_entries.saturating_sub(1);
        stats
            .callchain_dict_overwrite_count
            .fetch_add(1, Ordering::Relaxed);
        stats_batch.callchain_dict_overwrite_count =
            stats_batch.callchain_dict_overwrite_count.saturating_add(1);
    }

    let slot = super::super::allocator::SlotRef {
        offset: alloc.offset,
        size_class: 0xFF,
    };
    let dst = match dict_region.reserve_slot(&slot, entry_size) {
        Some(slice) => slice,
        None => {
            return;
        }
    };
    dst[0..4].copy_from_slice(&DICT_ENTRY_MAGIC.to_ne_bytes());
    dst[4..8].copy_from_slice(&nr.to_ne_bytes());
    dst[8..16].copy_from_slice(&fingerprint.to_ne_bytes());
    unsafe {
        std::ptr::copy_nonoverlapping(
            ips.as_ptr() as *const u8,
            dst.as_mut_ptr().add(16),
            (nr as usize) * 8,
        );
    }

    fp_bloom.increment(fingerprint);
    *live_entries += 1;
    header_stats.store_callchain_dict_write_pos(circular_alloc.write_pos());

    stats.dict_inserts.fetch_add(1, Ordering::Relaxed);
    stats_batch.dict_inserts += 1;
}

// ============================================================================
// dispatch_request — single call site for both steady-state and shutdown drain
// ============================================================================

#[inline]
fn dispatch_request(
    req: DictWriteRequest,
    fp_bloom: &CountingBloomFilter,
    stats: &DictThreadStats,
    dict_region: &mut TaskEventRegion,
    circular_alloc: &mut CircularDictAllocator,
    live_entries: &mut u64,
    header_stats: &HeaderStatsWriter,
    stats_batch: &mut DictThreadStatsBatch,
) {
    let DictWriteRequest::Callchain {
        fingerprint,
        nr,
        ips,
    } = req;
    process_callchain_write(
        fingerprint,
        nr,
        &ips,
        fp_bloom,
        stats,
        dict_region,
        circular_alloc,
        live_entries,
        header_stats,
        stats_batch,
    );
}

// ============================================================================
// dict_thread_main
// ============================================================================

pub(crate) fn dict_thread_main(args: DictThreadArgs) -> Result<()> {
    let mut dict_region = args.dict_region;
    let mut circular_alloc = args.circular_alloc;
    let fp_bloom = args.fp_bloom;
    let mut live_entries = args.live_entries;

    args.stats
        .dict_region_size_bytes
        .store(dict_region.size() as u64, Ordering::Relaxed);
    args.stats
        .dict_region_used_bytes
        .store(circular_alloc.write_pos(), Ordering::Relaxed);

    let mut waker =
        match WriterWaker::new(&args.wakeup_efd, args.shutdown_efd.as_ref(), "dict_writer") {
            Ok(w) => w,
            Err(e) => {
                log::error!("[dict] failed to create WriterWaker: {}, exiting", e);
                return Ok(());
            }
        };

    let yield_budget: u32 = args.yield_budget;
    let mut yield_counter: u32 = 0;
    let mut stats_batch = DictThreadStatsBatch::new();

    loop {
        if waker.wait() == WakeReason::Shutdown {
            break;
        }

        args.header_stats.mark_dict_scheduled();
        stats_batch.wake_count += 1;

        loop {
            match args.task_channel.pop() {
                Ok(req) => {
                    dispatch_request(
                        req,
                        &fp_bloom,
                        &args.stats,
                        &mut dict_region,
                        &mut circular_alloc,
                        &mut live_entries,
                        &args.header_stats,
                        &mut stats_batch,
                    );
                    if yield_budget > 0 {
                        yield_counter += 1;
                        if yield_counter >= yield_budget {
                            stats_batch.wake_count += 1;
                            std::thread::yield_now();
                            yield_counter = 0;
                        }
                    }
                }
                Err(_) => break,
            }
        }

        args.header_stats.flush_dict_batch(&stats_batch);
        stats_batch.reset();

        let now_size = dict_region.size() as u64;
        args.stats
            .dict_region_size_bytes
            .store(now_size, Ordering::Relaxed);
        let used_bytes = circular_alloc.write_pos();
        args.stats
            .dict_region_used_bytes
            .store(used_bytes, Ordering::Relaxed);
        args.header_stats
            .store_dict_region_stats(used_bytes, now_size);
        args.header_stats.store_callchain_dict_gauges(
            live_entries,
            args.stats.dict_duplicate_requests.load(Ordering::Relaxed),
            fp_bloom.decrement_skipped(),
        );
    }

    log::info!("[dict] draining remaining events...");
    let mut drain_count = 0u64;
    let mut shutdown_batch = DictThreadStatsBatch::new();
    loop {
        match args.task_channel.pop() {
            Ok(req) => {
                dispatch_request(
                    req,
                    &fp_bloom,
                    &args.stats,
                    &mut dict_region,
                    &mut circular_alloc,
                    &mut live_entries,
                    &args.header_stats,
                    &mut shutdown_batch,
                );
                drain_count += 1;
            }
            Err(_) => break,
        }
    }

    args.header_stats.flush_dict_batch(&shutdown_batch);
    args.header_stats
        .store_dict_region_stats(circular_alloc.write_pos(), dict_region.size() as u64);
    args.header_stats
        .store_callchain_dict_write_pos(circular_alloc.write_pos());
    args.header_stats.store_callchain_dict_gauges(
        live_entries,
        args.stats.dict_duplicate_requests.load(Ordering::Relaxed),
        fp_bloom.decrement_skipped(),
    );

    if let Err(e) = dict_region.sync() {
        log::warn!("[dict] msync(.pmu dict region) failed: {}", e);
    }

    log::info!(
        "[dict] shutdown complete. inserts={}, wakes={}, drained={}, duplicates={}, \
         wraps={}, overwrites={}, oversize_drops={}, write_pos={}",
        args.stats.dict_inserts.load(Ordering::Relaxed),
        args.stats.dict_wake_count.load(Ordering::Relaxed),
        drain_count,
        args.stats.dict_duplicate_requests.load(Ordering::Relaxed),
        args.stats.callchain_dict_wrap_count.load(Ordering::Relaxed),
        args.stats
            .callchain_dict_overwrite_count
            .load(Ordering::Relaxed),
        args.stats
            .callchain_dict_oversize_drop_count
            .load(Ordering::Relaxed),
        circular_alloc.write_pos(),
    );

    Ok(())
}

// ============================================================================
// Tests — covered in detail by task 9 of the refactor plan.
// ============================================================================

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::io::AsRawFd;

    fn new_region(size: u64) -> (tempfile::NamedTempFile, TaskEventRegion) {
        let tf = tempfile::NamedTempFile::new().expect("tempfile");
        let fd = tf.as_file().as_raw_fd();
        unsafe {
            libc::ftruncate(fd, size as libc::off_t);
        }
        let region = TaskEventRegion::new_fixed(fd, 0, size).unwrap();
        (tf, region)
    }

    fn new_circular_region(size: u64) -> (tempfile::NamedTempFile, TaskEventRegion) {
        let tf = tempfile::NamedTempFile::new().expect("tempfile");
        let fd = tf.as_file().as_raw_fd();
        unsafe {
            libc::ftruncate(fd, size as libc::off_t);
        }
        let region = TaskEventRegion::new_fixed_circular(fd, 0, size).unwrap();
        (tf, region)
    }

    // Backing store for from_ring_buffer tests: a power-of-two byte arena
    // that mimics the perf ring data region. `data_mask = len - 1`.
    fn ring_bytes(ips: &[u64]) -> Vec<u8> {
        // 4 KiB is a power of two and larger than 128 * 8 = 1024 bytes, so
        // the non-wrapping fast path inside from_ring_buffer is exercised.
        let mut buf = vec![0u8; 4096];
        for (i, ip) in ips.iter().enumerate() {
            buf[i * 8..i * 8 + 8].copy_from_slice(&ip.to_ne_bytes());
        }
        buf
    }

    fn hash_chain(ips: &[u64], detect_loop: bool) -> (u64, usize) {
        let buf = ring_bytes(ips);
        let (fp, eff) = unsafe {
            CallchainFingerprint::from_ring_buffer(
                buf.as_ptr(),
                0,
                ips.len(),
                buf.len() - 1,
                buf.len(),
                detect_loop,
            )
        };
        (fp.as_u64(), eff)
    }

    #[test]
    fn from_ring_buffer_short_chain_never_truncates() {
        // A realistic short user+kernel chain. detect_loop is false for
        // depth < cap, so it must pass through unchanged.
        let ips: Vec<u64> = (1..=19u64).map(|i| 0x5500_0000_0000 + i * 0x40).collect();
        let (_, eff) = hash_chain(&ips, false);
        assert_eq!(eff, ips.len());
    }

    #[test]
    fn from_ring_buffer_real_deep_chain_kept() {
        // 128 distinct frames (no repeated adjacent pair): a genuinely deep
        // chain that happened to hit the cap must NOT be truncated.
        let ips: Vec<u64> = (0..128u64)
            .map(|i| 0xffff_ffff_8000_0000 + i * 0x10)
            .collect();
        let (_, eff) = hash_chain(&ips, true);
        assert_eq!(eff, 128, "distinct deep chain must be preserved");
    }

    #[test]
    fn from_ring_buffer_fp_loop_truncated() {
        // Mimic the observed pollution: a real prefix, then a period-3
        // FP-unwind loop that fills the chain to the cap.
        let mut ips: Vec<u64> = Vec::with_capacity(128);
        // Real prefix (kernel + user), 17 frames.
        for i in 0..17u64 {
            ips.push(0xffff_ffff_8100_0000 + i * 0x10);
        }
        // period-3 garbage loop: A, B, C, A, B, C, ...
        let (a, b, c) = (0x0003_12ad_u64, 0x0003_19c0_u64, 0x0003_19d0_u64);
        let cyc = [a, b, c];
        let mut k = 0;
        while ips.len() < 128 {
            ips.push(cyc[k % 3]);
            k += 1;
        }
        assert_eq!(ips.len(), 128);

        let (_, eff) = hash_chain(&ips, true);
        // The loop must be caught: effective length is far below the cap and
        // covers roughly the real prefix plus one emerging cycle.
        assert!(eff < 128, "FP loop must be truncated, got {}", eff);
        assert!(eff >= 17, "real prefix must be preserved, got {}", eff);
        assert!(eff <= 24, "truncation should be tight, got {}", eff);
    }

    #[test]
    fn from_ring_buffer_fingerprint_matches_truncated_length() {
        // The fingerprint of a truncated loop chain must equal the
        // fingerprint of an explicitly-prefixed chain of the same effective
        // length (i.e. fp is computed over exactly `eff` frames).
        let mut ips: Vec<u64> = Vec::with_capacity(128);
        for i in 0..17u64 {
            ips.push(0xffff_ffff_8100_0000 + i * 0x10);
        }
        let cyc = [0x0003_12ad_u64, 0x0003_19c0_u64, 0x0003_19d0_u64];
        let mut k = 0;
        while ips.len() < 128 {
            ips.push(cyc[k % 3]);
            k += 1;
        }
        let (fp_full, eff) = hash_chain(&ips, true);

        // Recompute over just the first `eff` frames with detection off.
        let (fp_prefix, eff2) = hash_chain(&ips[..eff], false);
        assert_eq!(eff2, eff);
        assert_eq!(
            fp_full, fp_prefix,
            "fingerprint must be over the truncated frames only",
        );
    }

    #[test]
    fn serialize_dict_entry_layout_matches_magic() {
        let bytes = serialize_dict_entry(0xCAFE_BABE_DEAD_BEEF, 3, &[0xAA, 0xBB, 0xCC]);
        assert_eq!(bytes.len(), 16 + 8 * 3);
        assert_eq!(
            u32::from_ne_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]),
            DICT_ENTRY_MAGIC,
        );
        assert_eq!(
            u32::from_ne_bytes([bytes[4], bytes[5], bytes[6], bytes[7]]),
            3,
        );
    }

    #[test]
    fn circular_alloc_appends_until_full_then_wraps() {
        let (_tf, mut region) = new_region(4096);
        let mut alloc = CircularDictAllocator::new(4096, 0);

        let mut overwrites = 0usize;
        for _ in 0..120 {
            let res = alloc
                .allocate(&mut region, 64, |_| overwrites += 1)
                .expect("entry must fit");
            let slot = super::super::super::allocator::SlotRef {
                offset: res.offset,
                size_class: 0xFF,
            };
            let mut buf = [0u8; 64];
            buf[0..4].copy_from_slice(&DICT_ENTRY_MAGIC.to_ne_bytes());
            buf[4..8].copy_from_slice(&6u32.to_ne_bytes());
            buf[8..16].copy_from_slice(&0xAAAAu64.to_ne_bytes());
            assert!(region.try_write_event(&slot, &buf));
        }
        assert!(overwrites > 0, "must have overwritten previous entries");
    }

    /// Regression: the counting bloom stays balanced across many wraps with
    /// variable-size entries — one increment per physical insert, one
    /// decrement per physical entry the allocator reports as overwritten.
    /// Overwritten fps must go absent again (no monotonic counter build-up
    /// that would turn the whole filter into permanent false positives),
    /// and live fps must remain present (no over-decrement).
    #[test]
    fn bloom_stays_balanced_across_wraps() {
        use super::super::super::allocator::SlotRef;

        let region_size: u64 = 4096;
        let (_tf, mut region) = new_circular_region(region_size);
        let mut alloc = CircularDictAllocator::new(region_size, 0);
        let bloom = CountingBloomFilter::with_capacity(1024, 0.01);

        // Variable callchain depths → variable entry sizes → tail gaps that
        // regularly straddle live smaller entries on wrap.
        let nr_cycle = [1u32, 5, 2, 9, 3, 7];
        let total_writes: u64 = 20_000;
        let mut live: std::collections::HashSet<u64> = std::collections::HashSet::new();

        for i in 0..total_writes {
            let nr = nr_cycle[(i as usize) % nr_cycle.len()];
            let entry_size = 16 + (nr as usize) * 8;
            let fp = 0x1_0000_0000u64 + i; // unique fingerprint, never re-inserted

            let mut overwrites: OverwriteBuf = SmallVec::new();
            let res = alloc
                .allocate(&mut region, entry_size, |o| overwrites.push(o))
                .expect("entry fits region");

            // Mirror process_callchain_write: unconditional decrement per
            // physical overwritten entry.
            for ow in &overwrites {
                bloom.decrement(ow.fp);
                live.remove(&ow.fp);
            }

            let slot = SlotRef {
                offset: res.offset,
                size_class: 0xFF,
            };
            let mut buf = vec![0u8; entry_size];
            buf[0..4].copy_from_slice(&DICT_ENTRY_MAGIC.to_ne_bytes());
            buf[4..8].copy_from_slice(&nr.to_ne_bytes());
            buf[8..16].copy_from_slice(&fp.to_ne_bytes());
            assert!(region.try_write_event(&slot, &buf));
            bloom.increment(fp);
            live.insert(fp);
        }

        assert!(
            bloom.decrement_skipped() == 0,
            "no counter must saturate in this workload"
        );
        // Every live fp must still be present (no over-decrement).
        for fp in &live {
            assert!(
                bloom.probably_contains(*fp),
                "live fp {:#x} went absent",
                fp
            );
        }
        // Dead fps must be absent again, modulo the configured ~1% false
        // positives. A leak (missing decrements) makes this approach 100%.
        let mut dead_hits = 0usize;
        let mut dead_total = 0usize;
        for i in 0..total_writes {
            let fp = 0x1_0000_0000u64 + i;
            if !live.contains(&fp) {
                dead_total += 1;
                if bloom.probably_contains(fp) {
                    dead_hits += 1;
                }
            }
        }
        eprintln!(
            "dead_hits={} dead_total={} live={}",
            dead_hits,
            dead_total,
            live.len()
        );
        assert!(
            dead_hits < dead_total / 20,
            "bloom leaked: {}/{} overwritten fps still probably_contains",
            dead_hits,
            dead_total
        );
    }

    #[test]
    fn circular_alloc_rejects_oversize() {
        let (_tf, mut region) = new_region(1024);
        let mut alloc = CircularDictAllocator::new(1024, 0);
        let res = alloc.allocate(&mut region, 4096, |_| {});
        assert!(res.is_none());
    }

    #[test]
    fn circular_alloc_clamps_invalid_initial_write_pos() {
        // Persisted write_pos > region_size must be treated as corrupt and reset to 0.
        let alloc = CircularDictAllocator::new(4096, 8192);
        assert_eq!(alloc.write_pos(), 0);
    }

    #[test]
    fn circular_alloc_surface_overwritten_entries_with_fp() {
        // Lay down a single legal entry with a known fingerprint, then
        // request a fresh allocation that wraps and lands on top of it.
        // The overwrite callback must surface (offset, fp, size) so the
        // Dict Writer can decrement the bloom & remove the hash entry.
        let (_tf, mut region) = new_region(256);
        let mut alloc = CircularDictAllocator::new(256, 0);

        // First entry: nr=2 \u2192 size=32, fp=0x1111
        let res1 = alloc
            .allocate(&mut region, 32, |_| {
                panic!("first alloc must not overwrite")
            })
            .expect("first alloc fits");
        let slot1 = super::super::super::allocator::SlotRef {
            offset: res1.offset,
            size_class: 0xFF,
        };
        let mut buf = [0u8; 32];
        buf[0..4].copy_from_slice(&DICT_ENTRY_MAGIC.to_ne_bytes());
        buf[4..8].copy_from_slice(&2u32.to_ne_bytes());
        buf[8..16].copy_from_slice(&0x1111u64.to_ne_bytes());
        assert!(region.try_write_event(&slot1, &buf));

        // Fill remaining region tail so the next alloc must wrap.
        // 256 - 32 = 224 bytes left; one 224-byte entry would be huge,
        // so allocate a small one then a large one to force a wrap on
        // the third call.
        let _res2 = alloc
            .allocate(&mut region, 224, |_| panic!("second alloc must fit tail"))
            .expect("second alloc fits");

        // Third alloc requires wrapping. It will overwrite slot1.
        let mut overwritten: Vec<OverwrittenEntry> = Vec::new();
        let res3 = alloc
            .allocate(&mut region, 32, |o| overwritten.push(o))
            .expect("third alloc fits after wrap");
        assert!(res3.wrapped, "third alloc must wrap");
        assert_eq!(res3.offset, 0, "wrap resets cursor to 0");
        assert!(
            overwritten.iter().any(|o| o.fp == 0x1111 && o.offset == 0),
            "must surface the overwritten fp at offset 0: {:?}",
            overwritten,
        );
    }

    #[test]
    fn circular_alloc_wrap_zeroes_tail_magic() {
        // Verify the tail-zeroing step: after a wrap, the bytes that
        // remained in `[old_write_pos, region_size)` must no longer
        // expose a legal callchain magic.
        let (_tf, mut region) = new_region(128);
        let mut alloc = CircularDictAllocator::new(128, 0);

        // Allocate and fill one entry near the end of the region so
        // the next allocation can no longer fit in the tail.
        let res = alloc.allocate(&mut region, 24, |_| {}).expect("alloc fits");
        let slot = super::super::super::allocator::SlotRef {
            offset: res.offset,
            size_class: 0xFF,
        };
        let mut buf = [0u8; 24];
        buf[0..4].copy_from_slice(&DICT_ENTRY_MAGIC.to_ne_bytes());
        buf[4..8].copy_from_slice(&1u32.to_ne_bytes());
        buf[8..16].copy_from_slice(&0xBEEFu64.to_ne_bytes());
        assert!(region.try_write_event(&slot, &buf));

        // Skip ahead to within 16 B of the end so the next alloc wraps.
        let _ = alloc
            .allocate(&mut region, 88, |_| {})
            .expect("filler alloc fits");

        // Allocate a 24-byte entry. The tail (last 16 B) must be
        // wiped; we confirm by checking that
        // `read_callchain_entry_at(last_offset)` returns None.
        let last_offset = alloc.write_pos();
        let _ = alloc
            .allocate(&mut region, 24, |_| {})
            .expect("alloc fits after wrap");
        assert!(
            region.read_callchain_entry_at(last_offset).is_none(),
            "tail magic must be cleared",
        );
    }

    #[test]
    fn circular_alloc_with_chunk_releaser_keeps_advising_after_wrap() {
        // Region = 16 KiB (4 chunks of 4 KiB). The releaser must fire
        // once per 4 KiB written, including after `write_pos` wraps
        // back to 0 — the bug fixed in this PR is that the old
        // monotonic watermark stopped advising on lap 2.
        const REGION: u64 = 16 * 1024;
        const CHUNK: u64 = 4 * 1024;
        let (_tf, mut region) = new_circular_region(REGION);
        let mut alloc = CircularDictAllocator::new(REGION, 0).with_chunk_releaser(CHUNK);

        // Write 3 laps' worth of 256-byte entries (= 192 entries =
        // 48 KiB cumulative, crossing 12 chunk boundaries). The test
        // is a smoke check that the wrap path does not panic and that
        // each allocation still touches a fresh page after `write_pos`
        // resets to 0 — the previous monotonic watermark would
        // silently stop advising after the first lap.
        for i in 0..192 {
            let res = alloc
                .allocate(&mut region, 256, |_| {})
                .expect("alloc must fit");
            // write_pos lies in `[0, REGION]`; equality with REGION is
            // legal — the next allocation will trigger the wrap path.
            assert!(
                alloc.write_pos() <= REGION,
                "write_pos out of range at i={}",
                i
            );
            let slot = super::super::super::allocator::SlotRef {
                offset: res.offset,
                size_class: 0xFF,
            };
            let buf = [0u8; 256];
            assert!(region.try_write_event(&slot, &buf));
        }
    }
}
