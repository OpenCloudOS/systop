// Counting Bloom filter sized at daemon startup from the callchain
// dict region size.
//
// ## Why a new module
//
// The legacy `fp_bloom::GlobalFpBloom` hard-codes the capacity at
// 128 MiB regardless of how big the dict region actually is. With the
// dict region now configurable (default 512 MiB) and the on-disk
// `MmapHashTable` removed, the bloom filter is the *only* dedup signal
// for the dict writer's overwrite path. We therefore want its sizing
// to track `callchain_dict_region_size` automatically:
//
//   expected_entries = region_size / AVG_CALLCHAIN_ENTRY_SIZE
//   m (slots)        = ceil_pow2(-n * ln(p) / (ln 2)^2)
//   k (hashes)       = round((m / n) * ln 2)
//
// ## Layout
//
// - One contiguous `Box<[AtomicU8]>` of `m` 8-bit counters.
// - `m` is rounded up to a power of two so position selection can use
//   a bitmask instead of `%`.
// - Counters saturate at 255: an `increment` past 255 is dropped, and
//   a `decrement` that would step from 0 is dropped (a "saturated fp"
//   becomes a permanent false positive — the documented trade-off).
//
// ## Concurrency
//
// - Dict Writer (single thread): sole caller of `increment` /
//   `decrement_with_skip_tracking`.
// - Reader threads: only `probably_contains` (read-only).
// - All atomic ops use `Ordering::Relaxed`.

use std::ops::Deref;
use std::ptr::NonNull;
use std::sync::atomic::{AtomicU8, AtomicU64, Ordering};

/// Counter storage mapped straight from the OS instead of taken from the heap.
///
/// At the production 1 GiB dict region this array is 67,108,864 slots, i.e.
/// 64 MiB in one piece, allocated by the startup thread. On the heap it lands
/// in one thread's mimalloc arena, where it either forces the per-NUMA arena
/// budget up or — with the budget capped — fails the allocation and aborts the
/// daemon. As its own anonymous mapping it is a known fixed cost: pages are
/// zeroed on first touch, so startup does not zero 64 MiB by hand and RSS only
/// covers the slots actually probed; and it can never fragment a heap arena.
struct CounterRegion {
    ptr: NonNull<AtomicU8>,
    len: usize,
}

impl CounterRegion {
    fn new(len: usize) -> std::io::Result<Self> {
        let bytes = len.saturating_mul(std::mem::size_of::<AtomicU8>());
        // SAFETY: private anonymous mapping, read/write; on success the
        // returned pointer is page-aligned and non-null.
        unsafe {
            let p = libc::mmap(
                std::ptr::null_mut(),
                bytes,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_PRIVATE | libc::MAP_ANONYMOUS,
                -1,
                0,
            );
            if p == libc::MAP_FAILED {
                return Err(std::io::Error::last_os_error());
            }
            Ok(Self {
                ptr: NonNull::new(p.cast::<AtomicU8>()).expect("mmap returned NULL"),
                len,
            })
        }
    }
}

impl Deref for CounterRegion {
    type Target = [AtomicU8];

    fn deref(&self) -> &Self::Target {
        // SAFETY: the mapping holds `len` valid AtomicU8 slots and outlives
        // the borrow.
        unsafe { std::slice::from_raw_parts(self.ptr.as_ptr(), self.len) }
    }
}

impl Drop for CounterRegion {
    fn drop(&mut self) {
        // SAFETY: unmapping the region created in `new`, still owned here.
        unsafe {
            libc::munmap(self.ptr.as_ptr().cast(), self.len);
        }
    }
}

// SAFETY: private process memory; every slot is only touched through
// atomic operations.
unsafe impl Send for CounterRegion {}
unsafe impl Sync for CounterRegion {}

/// Default expected average size (bytes) of a callchain dict entry,
/// used to estimate `expected_entries` from the region size. Picked
/// conservatively *small* so the bloom is sized for *more* entries
/// than the region can realistically hold.
pub const AVG_CALLCHAIN_ENTRY_SIZE: u64 = 256;

/// Target false-positive rate when sizing the filter.
pub const DEFAULT_FP_RATE: f64 = 0.01;

/// Lower bound on slot count to keep the filter sane on tiny regions
/// (e.g. unit tests).
const MIN_SLOTS: usize = 1024;

/// Upper bound on hash function count.
const MAX_K: usize = 16;

#[inline(always)]
fn prefetch_read(ptr: *const u8) {
    #[cfg(target_arch = "x86_64")]
    unsafe {
        use std::arch::x86_64::{_MM_HINT_T0, _mm_prefetch};
        _mm_prefetch(ptr as *const i8, _MM_HINT_T0);
    }
    #[cfg(target_arch = "aarch64")]
    unsafe {
        std::arch::asm!(
            "prfm pldl1keep, [{ptr}]",
            ptr = in(reg) ptr,
            options(nostack, preserves_flags, readonly),
        );
    }
    #[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
    {
        let _ = ptr;
    }
}

/// Counting Bloom filter whose capacity is decided at construction
/// time from the callchain dict region size.
pub struct CountingBloomFilter {
    slots: CounterRegion,
    /// Power-of-two slot count, used as a bitmask for position
    /// derivation: `pos = hash & slots_mask`.
    slots_mask: u64,
    num_hashes: usize,
    /// Counts decrements skipped because at least one of the k
    /// counters had already saturated at 255. Surfaced as
    /// `bloom_decrement_skipped` in `daemon status`.
    decrement_skipped: AtomicU64,
}

impl CountingBloomFilter {
    /// Build a counting bloom filter sized to absorb `expected_entries`
    /// fingerprints at the given false-positive rate.
    pub fn with_capacity(expected_entries: u64, fp_rate: f64) -> Self {
        let n = expected_entries.max(1) as f64;
        let p = fp_rate.clamp(1e-9, 0.5);

        let raw_m = -n * p.ln() / (std::f64::consts::LN_2 * std::f64::consts::LN_2);
        let raw_m = raw_m.ceil().max(MIN_SLOTS as f64);
        let slots = next_pow2(raw_m as u64).max(MIN_SLOTS as u64) as usize;

        let raw_k = ((slots as f64) / n) * std::f64::consts::LN_2;
        let num_hashes = (raw_k.round() as usize).clamp(1, MAX_K);

        let slots = CounterRegion::new(slots).unwrap_or_else(|e| {
            panic!(
                "callchain bloom filter: cannot map {} MiB for {} slots: {}",
                (slots * std::mem::size_of::<AtomicU8>()) / (1024 * 1024),
                slots,
                e
            )
        });

        Self {
            slots_mask: (slots.len() as u64) - 1,
            num_hashes,
            slots,
            decrement_skipped: AtomicU64::new(0),
        }
    }

    /// Build a filter sized for a callchain dict region of
    /// `region_size_bytes`.
    pub fn for_region(region_size_bytes: u64) -> Self {
        let expected = region_size_bytes / AVG_CALLCHAIN_ENTRY_SIZE;
        Self::with_capacity(expected, DEFAULT_FP_RATE)
    }

    /// Number of slots (always a power of two).
    #[inline]
    pub fn num_slots(&self) -> usize {
        self.slots.len()
    }

    /// Number of hash probes per fingerprint.
    #[inline]
    pub fn num_hashes(&self) -> usize {
        self.num_hashes
    }

    /// Total memory footprint in bytes.
    #[inline]
    pub fn capacity_bytes(&self) -> usize {
        self.slots.len() * std::mem::size_of::<AtomicU8>()
    }

    /// Cumulative count of decrements skipped because of counter
    /// saturation.
    #[inline]
    pub fn decrement_skipped(&self) -> u64 {
        self.decrement_skipped.load(Ordering::Relaxed)
    }

    /// Probably-contains query. Returns `true` if every probed counter
    /// is non-zero.
    ///
    /// `fp == 0` is the reserved "empty callchain" sentinel and is
    /// always treated as absent.
    #[inline]
    pub fn probably_contains(&self, fp: u64) -> bool {
        if fp == 0 {
            return false;
        }
        let positions = self.locate(fp);
        let first_ptr = unsafe { self.slots.as_ptr().add(positions[0] as usize) } as *const u8;
        prefetch_read(first_ptr);
        for pos in positions.iter().take(self.num_hashes) {
            if self.slots[*pos as usize].load(Ordering::Relaxed) == 0 {
                return false;
            }
        }
        true
    }

    /// Increment all k counters for `fp`. Counters saturate at 255.
    /// `fp == 0` is a no-op.
    #[inline]
    pub fn increment(&self, fp: u64) {
        if fp == 0 {
            return;
        }
        let positions = self.locate(fp);
        for pos in positions.iter().take(self.num_hashes) {
            update_counter(&self.slots[*pos as usize], |v| v.checked_add(1));
        }
    }

    /// Decrement all k counters for `fp`.
    ///
    /// Returns `true` if every counter was strictly decreased.
    /// Returns `false` if any of the probed counters had saturated at
    /// 255 (in that case no counter is touched and the
    /// `decrement_skipped` counter is incremented). `fp == 0` is a
    /// no-op and returns `true`.
    #[inline]
    pub fn decrement(&self, fp: u64) -> bool {
        if fp == 0 {
            return true;
        }
        let positions = self.locate(fp);

        // Saturation guard: if any counter is already at 255, that fp
        // has lost its precise reference count and decrementing would
        // risk a false negative for some other fp sharing the slot.
        for pos in positions.iter().take(self.num_hashes) {
            if self.slots[*pos as usize].load(Ordering::Relaxed) == u8::MAX {
                self.decrement_skipped.fetch_add(1, Ordering::Relaxed);
                return false;
            }
        }

        for pos in positions.iter().take(self.num_hashes) {
            update_counter(&self.slots[*pos as usize], |v| v.checked_sub(1));
        }
        true
    }

    /// Derive up to `MAX_K` slot positions for `fp`. Only the first
    /// `num_hashes` positions are used, but we always fill the array
    /// to keep the inner loop branch-free.
    #[inline(always)]
    fn locate(&self, fp: u64) -> [u64; MAX_K] {
        // Two independent 64-bit hashes via double-hashing on the
        // already-good fingerprint mix.
        let h1 = fp;
        let h2 = fp.rotate_left(27) ^ fp.swap_bytes().wrapping_mul(0x9E37_79B9_7F4A_7C15);

        let mut out = [0u64; MAX_K];
        let mut combined = h1;
        for slot in out.iter_mut() {
            *slot = combined & self.slots_mask;
            combined = combined.wrapping_add(h2);
        }
        out
    }
}

#[inline]
fn update_counter(slot: &AtomicU8, update: impl Fn(u8) -> Option<u8>) {
    let mut value = slot.load(Ordering::Relaxed);
    while let Some(next) = update(value) {
        match slot.compare_exchange_weak(value, next, Ordering::Relaxed, Ordering::Relaxed) {
            Ok(_) => break,
            Err(observed) => value = observed,
        }
    }
}

#[inline]
fn next_pow2(x: u64) -> u64 {
    if x <= 1 {
        return 1;
    }
    1u64 << (64 - (x - 1).leading_zeros())
}

// ============================================================================
// Tests
// ============================================================================

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sizing_is_power_of_two_and_reasonable() {
        // 512 MiB region, 256 B/entry → ~2M entries, ~9.6x slots → ~32 MiB
        let bloom = CountingBloomFilter::for_region(512 * 1024 * 1024);
        let slots = bloom.num_slots();
        assert!(slots.is_power_of_two());
        assert!(slots >= 16 * 1024 * 1024);
        assert!(slots <= 64 * 1024 * 1024);
        assert!(bloom.num_hashes() >= 4 && bloom.num_hashes() <= 12);
    }

    #[test]
    fn empty_filter_rejects_random_fps() {
        let bloom = CountingBloomFilter::with_capacity(1024, 0.01);
        for fp in [
            0x0000_0000_0000_0001u64,
            0xDEAD_BEEF_CAFE_BABEu64,
            0xFFFF_FFFF_FFFF_FFFFu64,
            0xA5A5_A5A5_A5A5_A5A5u64,
        ] {
            assert!(!bloom.probably_contains(fp));
        }
    }

    #[test]
    fn increment_then_contains_returns_true() {
        let bloom = CountingBloomFilter::with_capacity(1024, 0.01);
        for fp in [
            0x0000_0000_0000_0001u64,
            0xDEAD_BEEF_CAFE_BABEu64,
            0xFFFF_FFFF_FFFF_FFFFu64,
            0x0123_4567_89AB_CDEFu64,
        ] {
            bloom.increment(fp);
            assert!(bloom.probably_contains(fp));
        }
    }

    #[test]
    fn decrement_removes_fp() {
        let bloom = CountingBloomFilter::with_capacity(1024, 0.01);
        let fp = 0xDEAD_BEEF_CAFE_BABEu64;
        bloom.increment(fp);
        assert!(bloom.probably_contains(fp));
        assert!(bloom.decrement(fp));
        assert!(!bloom.probably_contains(fp));
    }

    #[test]
    fn double_increment_needs_double_decrement() {
        let bloom = CountingBloomFilter::with_capacity(1024, 0.01);
        let fp = 0x1234_5678_9ABC_DEF0u64;
        bloom.increment(fp);
        bloom.increment(fp);
        assert!(bloom.decrement(fp));
        assert!(bloom.probably_contains(fp));
        assert!(bloom.decrement(fp));
        assert!(!bloom.probably_contains(fp));
    }

    #[test]
    fn decrement_floors_at_zero() {
        let bloom = CountingBloomFilter::with_capacity(1024, 0.01);
        let fp = 0xAAAA_BBBB_CCCC_DDDDu64;
        // Decrement on empty filter is a no-op; counters already at 0.
        assert!(bloom.decrement(fp));
        bloom.increment(fp);
        assert!(bloom.probably_contains(fp));
    }

    #[test]
    fn saturation_makes_decrement_skip() {
        let bloom = CountingBloomFilter::with_capacity(1024, 0.01);
        let fp = 0xFEED_FACE_C0DE_0001u64;
        for _ in 0..(u8::MAX as usize + 8) {
            bloom.increment(fp);
        }
        // After saturation a decrement must be skipped.
        assert!(!bloom.decrement(fp));
        assert!(bloom.decrement_skipped() >= 1);
        // The fp remains "probably present" — the documented stuck
        // false-positive cost.
        assert!(bloom.probably_contains(fp));
    }

    #[test]
    fn zero_fp_is_short_circuited() {
        let bloom = CountingBloomFilter::with_capacity(1024, 0.01);
        assert!(!bloom.probably_contains(0));
        bloom.increment(0);
        assert!(!bloom.probably_contains(0));
        assert!(bloom.decrement(0));
    }

    #[test]
    fn false_positive_rate_is_within_target() {
        // 100k entries at p=0.01 → expect ~1% hits on never-inserted fps.
        let bloom = CountingBloomFilter::with_capacity(100_000, 0.01);

        let mut state: u64 = 0xCAFE_F00D_DEAD_BEEF;
        let mut next = || {
            state = state
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            state
        };

        for _ in 0..100_000 {
            bloom.increment(next());
        }

        let samples = 100_000usize;
        let mut hits = 0usize;
        for _ in 0..samples {
            // Probe with values disjoint from the inserted stream.
            let fp = next() ^ 0xA5A5_A5A5_5A5A_5A5A;
            if bloom.probably_contains(fp) {
                hits += 1;
            }
        }
        // Allow 3x slack over target to keep the test stable.
        assert!(
            hits < (samples * 3) / 100,
            "fp hits={} exceeded 3% (samples={})",
            hits,
            samples
        );
    }

    #[test]
    fn next_pow2_corner_cases() {
        assert_eq!(next_pow2(0), 1);
        assert_eq!(next_pow2(1), 1);
        assert_eq!(next_pow2(2), 2);
        assert_eq!(next_pow2(3), 4);
        assert_eq!(next_pow2(1024), 1024);
        assert_eq!(next_pow2(1025), 2048);
    }
}
