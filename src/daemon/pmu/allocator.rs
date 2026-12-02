// Dict region store: manages mmap-backed dictionary storage in the .pmu file.
//
// Provides:
// - ExactDictFreeList: 128-bucket exact-size free list indexed by callchain
//   depth `nr`.
// - SlotRef: reference to a dict-side allocated slot.
// - TaskEventRegion: mmap-backed file I/O layer reused by dict regions.

use std::os::unix::io::RawFd;

use anyhow::{Context, Result, bail};

use crate::daemon::mapping::FileMapping;

// ============================================================================
// Constants
// ============================================================================

/// Maximum callchain depth supported by [`ExactDictFreeList`].
///
/// Mirrors `perf.rs::MAX_CALLCHAIN_DEPTH`. Dict entries whose `nr` exceeds
/// this value go through the oversized/fallback path (no bucket recycling).
pub const DICT_MAX_NR: usize = 128;

/// Granularity of `MADV_DONTNEED` reclamation on the callchain dict
/// region. Every time the [`CircularDictAllocator`] write cursor
/// crosses this many cumulative bytes, the chunk just retired is
/// released back to the kernel.
///
/// 2 MiB matches the x86-64 transparent-huge-page size and the page
/// boundary of `MADV_HUGEPAGE`-friendly mappings; the layout code in
/// `pmu_file.rs::compute_layout` rounds the dict region size down to a
/// multiple of this value so the chunk released never straddles the
/// wrap edge.
pub const CALLCHAIN_DICT_DONTNEED_CHUNK_BYTES: u64 = 2 * 1024 * 1024;

/// Magic number prefix identifying a dict entry on disk.
///
/// Written as the first 4 bytes of every dict entry slot. Readers use this
/// marker to classify dict entries deterministically.
///
/// ### Value rationale
///
/// `0xD1C7E517` renders as `"DICTE517"` in little-endian hexdump — a
/// human-readable tag that is trivial to spot when inspecting a `.pmu`
/// file with `xxd`.
///
/// ### Invariant
///
/// Any legal `perf_event_header.type` value is below ~22 (see
/// `PERF_RECORD_MAX` in `include/uapi/linux/perf_event.h`). This magic
/// is chosen several orders of magnitude higher so a plain numeric
/// collision with a real perf record type is impossible, which in turn
/// makes the scanner's magic-vs-perf classification branch-free and
/// collision-free.
///
/// ### On-disk layout (see [`ExactDictFreeList`])
///
/// ```text
/// offset 0:  [u32 DICT_ENTRY_MAGIC]
/// offset 4:  [u32 nr]
/// offset 8:  [u64 fingerprint]
/// offset 16: [u64 ips[nr]]
/// ```
pub const DICT_ENTRY_MAGIC: u32 = 0xD1C7E517;

/// Magic prefix for an MMAP2 filename intern dict entry (v8 format).
///
/// ASCII "FNAM" in little-endian: `F`(0x46) `N`(0x4E) `A`(0x41) `M`(0x4D).
/// Used as the leading `u32` of every filename dict entry so readers can
/// classify entries deterministically.
///
/// On-disk layout:
/// ```text
/// offset 0:  [u32 FILENAME_MAGIC]
/// offset 4:  [u32 len]               // byte length of filename (NUL-terminated, excluding pad)
/// offset 8:  [u64 filename_fp]
/// offset 16: [u8 bytes[len]]         // raw filename bytes including trailing NUL
/// offset ?:  [u8 pad[...]]           // pad to 8-byte alignment
/// ```
/// Total slot size = `align8(16 + len)`.
pub const FILENAME_MAGIC: u32 = 0x4D_41_4E_46;

// ============================================================================
// SlotRef
// ============================================================================

/// Reference to an allocated dict-side slot.
///
/// `size_class` is the bucket index inside [`ExactDictFreeList`] — values
/// `0..=(DICT_MAX_NR-1)` encode `nr-1` (the exact callchain depth bucket).
/// Oversized / non-recyclable slots carry `0xFF`.
///
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SlotRef {
    /// Byte offset of the slot within the dict region (relative to region base).
    pub offset: u64,
    /// Bucket index inside [`ExactDictFreeList`] (`0..=127` ⇒ `nr-1`).
    /// `0xFF` indicates oversized / non-recyclable.
    pub size_class: u8,
}

impl SlotRef {
    /// Get the actual slot size in bytes for dict-side slots.
    ///
    /// For slots allocated by [`ExactDictFreeList`] bucket index `size_class`
    /// encodes `nr - 1`, and the on-disk footprint is `16 + 8·nr` bytes
    /// (callchain dict entry layout, see `DICT_ENTRY_MAGIC` docs).
    ///
    /// For oversized slots (`size_class == 0xFF`) this returns 0 and the
    /// caller must track the real size out of band (the Dict Writer stores
    /// it in `DiskSlotInfo.size`).
    #[inline]
    pub fn slot_size(&self) -> usize {
        if (self.size_class as usize) < DICT_MAX_NR {
            let nr = self.size_class as usize + 1;
            16 + 8 * nr
        } else {
            // Oversized slot — caller must track actual size separately
            0
        }
    }
}

// ============================================================================
// BucketPolicy + BucketFreeList (shared allocator core)
// ============================================================================

/// Bucket-layout strategy for a [`BucketFreeList`].
///
/// Currently only [`ExactDictFreeList`] consumes this abstraction: dict
/// entries have 128 exact-size buckets indexed by callchain depth `nr - 1`.
///
/// A policy is a pure, stateless namespace: all methods are `fn` (not
/// `&self`) and may be called without an instance.
pub trait BucketPolicy {
    /// Number of buckets maintained by this policy.
    const NUM_BUCKETS: usize;

    /// Classify `event_size` into a bucket index in `0..NUM_BUCKETS`.
    ///
    /// Returns `None` for sizes that exceed the largest managed bucket; such
    /// sizes go through the oversized append-only path.
    fn classify(event_size: usize) -> Option<u8>;

    /// Return the fixed slot byte width of bucket `idx`. Callers guarantee
    /// `idx < NUM_BUCKETS`.
    fn slot_bytes(idx: u8) -> usize;
}

/// Generic bucket-keyed free list, parametrised by a [`BucketPolicy`].
///
/// Houses the storage-agnostic bookkeeping for [`ExactDictFreeList`]:
///
/// - per-bucket stack of recycled offsets (`free_lists`),
/// - local `u64` write position (`alloc_offset`),
/// - uniform `alloc` / `free` fast paths plus the 8-byte-aligned oversized
///   fallback.
///
/// This is a pure in-memory data structure; it is NOT persisted to disk.
/// Each instance is owned by a single thread.
pub struct BucketFreeList<P: BucketPolicy> {
    /// Per-bucket free lists. Each entry is a stack of free slot offsets.
    free_lists: Vec<Vec<u64>>,
    /// Current write position (end of allocated region). Local to this
    /// free list — no cross-thread coordination.
    write_pos: u64,
    /// Maximum byte offset that may be assigned. `0` means unlimited.
    capacity_limit: u64,
    _policy: std::marker::PhantomData<P>,
}

impl<P: BucketPolicy> BucketFreeList<P> {
    /// Create a new empty free list with unlimited growth.
    pub fn new() -> Self {
        let mut free_lists = Vec::with_capacity(P::NUM_BUCKETS);
        for _ in 0..P::NUM_BUCKETS {
            free_lists.push(Vec::new());
        }
        Self {
            free_lists,
            write_pos: 0,
            capacity_limit: 0,
            _policy: std::marker::PhantomData,
        }
    }

    /// Create a new empty free list whose first allocation will sit at
    /// `write_pos`. Used by the daemon reuse path to pick up where the
    /// previous session left off.
    pub fn with_write_pos(write_pos: u64) -> Self {
        let mut free_lists = Vec::with_capacity(P::NUM_BUCKETS);
        for _ in 0..P::NUM_BUCKETS {
            free_lists.push(Vec::new());
        }
        Self {
            free_lists,
            write_pos,
            capacity_limit: 0,
            _policy: std::marker::PhantomData,
        }
    }

    /// Create a new empty free list whose first allocation will sit at
    /// `write_pos`, and that will refuse new allocations once `write_pos`
    /// would exceed `capacity_limit`. Pass `capacity_limit = 0` for unlimited.
    pub fn with_write_pos_and_capacity(write_pos: u64, capacity_limit: u64) -> Self {
        let mut free_lists = Vec::with_capacity(P::NUM_BUCKETS);
        for _ in 0..P::NUM_BUCKETS {
            free_lists.push(Vec::new());
        }
        Self {
            free_lists,
            write_pos,
            capacity_limit,
            _policy: std::marker::PhantomData,
        }
    }

    /// Allocate a slot for an event of the given size.
    ///
    /// Fast path: `event_size` classifies into a known bucket → pop a free
    /// offset (if any) or append a new slot of `P::slot_bytes(idx)` bytes.
    ///
    /// Slow path: unrecognized size → append an 8-byte-aligned slot and
    /// return `size_class = 0xFF` (oversized / non-recyclable).
    #[inline]
    pub fn alloc(&mut self, event_size: usize) -> SlotRef {
        match P::classify(event_size) {
            Some(idx) => {
                let i = idx as usize;
                if let Some(offset) = self.free_lists[i].pop() {
                    return SlotRef {
                        offset,
                        size_class: idx,
                    };
                }
                let slot_bytes = P::slot_bytes(idx) as u64;
                let offset = self.alloc_offset(slot_bytes);
                SlotRef {
                    offset,
                    size_class: idx,
                }
            }
            None => {
                // Oversized event: append at end, no free-list management.
                let aligned = ((event_size + 7) & !7) as u64;
                let offset = self.alloc_offset(aligned);
                SlotRef {
                    offset,
                    size_class: 0xFF,
                }
            }
        }
    }

    /// Like [`alloc`], but honours `capacity_limit`.
    ///
    /// - Free-list reuse is always allowed (recycling never grows the region).
    /// - When `capacity_limit == 0` the method behaves identically to
    ///   [`alloc`] (unlimited growth).
    /// - When a new slot would push `write_pos` past `capacity_limit` the
    ///   method returns `None`.
    #[inline]
    pub fn try_alloc(&mut self, event_size: usize) -> Option<SlotRef> {
        match P::classify(event_size) {
            Some(idx) => {
                let i = idx as usize;
                // Reuse a recycled slot — never counted against capacity.
                if let Some(offset) = self.free_lists[i].pop() {
                    return Some(SlotRef {
                        offset,
                        size_class: idx,
                    });
                }
                let slot_bytes = P::slot_bytes(idx) as u64;
                if self.capacity_limit != 0 && self.write_pos + slot_bytes > self.capacity_limit {
                    return None;
                }
                let offset = self.alloc_offset(slot_bytes);
                Some(SlotRef {
                    offset,
                    size_class: idx,
                })
            }
            None => {
                // Oversized event: append at end, no free-list management.
                let aligned = ((event_size + 7) & !7) as u64;
                if self.capacity_limit != 0 && self.write_pos + aligned > self.capacity_limit {
                    return None;
                }
                let offset = self.alloc_offset(aligned);
                Some(SlotRef {
                    offset,
                    size_class: 0xFF,
                })
            }
        }
    }

    /// Set the capacity limit (bytes). `0` means unlimited.
    #[inline]
    pub fn set_capacity_limit(&mut self, limit: u64) {
        self.capacity_limit = limit;
    }

    /// Get the current capacity limit. `0` means unlimited.
    #[inline]
    pub fn capacity_limit(&self) -> u64 {
        self.capacity_limit
    }

    /// Return a slot to the bucket free list for O(1) reuse by a future
    /// allocation with the same classification.
    ///
    /// Oversized slots (`size_class == 0xFF`) are silently dropped — their
    /// byte width is not tracked at the bucket level, so they cannot be
    /// reused generically.
    #[inline]
    pub fn free(&mut self, slot: SlotRef) {
        let i = slot.size_class as usize;
        if i < P::NUM_BUCKETS {
            self.free_lists[i].push(slot.offset);
        }
        // Oversized slots are abandoned; callers that care about their
        // byte space can track sizes out of band.
    }

    /// Advance the write position by `size` bytes and return the old
    /// position as the allocated offset. Single-threaded (each free list
    /// is owned by exactly one writer thread).
    #[inline]
    fn alloc_offset(&mut self, size: u64) -> u64 {
        let offset = self.write_pos;
        self.write_pos += size;
        offset
    }

    /// Get the current write position (bytes used in the region).
    #[inline]
    pub fn write_pos(&self) -> u64 {
        self.write_pos
    }

    /// Get the number of free slots in bucket `idx`. Returns 0 for
    /// out-of-range indices.
    #[inline]
    pub fn bucket_free_count(&self, idx: usize) -> usize {
        if idx < P::NUM_BUCKETS {
            self.free_lists[idx].len()
        } else {
            0
        }
    }

    /// Sum of free slots across all buckets (diagnostics only).
    pub fn total_free_slots(&self) -> usize {
        self.free_lists.iter().map(Vec::len).sum()
    }
}

// ============================================================================
// ExactDictFreeList
// ============================================================================

/// 128-bucket exact-size free list for Dict Writer callchain entries.
///
/// Each dict entry is serialized as `magic(4) + nr(4) + fingerprint(8) +
/// ips(nr × 8)` = exactly `16 + 8·nr` bytes, where `nr ∈ 1..=128` is the
/// callchain depth. That produces 128 distinct logical sizes (24, 32, …,
/// 1040).
///
/// `ExactDictFreeList` maintains one free list per `nr` value, so a freed
/// slot is only ever reused by an entry of the *same* depth. The on-disk
/// slot layout is:
///
/// ```text
/// offset 0:  [u32 DICT_ENTRY_MAGIC]   // identifies record kind
/// offset 4:  [u32 nr]                  // callchain depth
/// offset 8:  [u64 fingerprint]         // dict map key
/// offset 16: [u64 ips[nr]]             // frame addresses
/// ```
///
/// giving a total slot size of `16 + 8·nr` bytes (already 8-byte aligned,
/// no padding required). Note `nr` sits between `magic` and `fingerprint`
/// so the first 8 bytes `[magic:4][nr:4]` exactly fill the slot that
/// previously held `[fingerprint:8]` — the layout change is zero-cost.
///
/// Internally a specialization of the generic [`BucketFreeList`] over
/// [`ExactDictPolicy`].
///
/// ## Shared write_pos mode
///
/// Local private `u64` counter; each free list owns its dict region
/// region end-to-end.
pub struct ExactDictFreeList {
    inner: BucketFreeList<ExactDictPolicy>,
}

/// Bucket layout for [`ExactDictFreeList`]: 128 exact-size classes indexed
/// by callchain depth `nr - 1` (so bucket 0 ⇒ nr = 1, bucket 127 ⇒ nr = 128).
pub struct ExactDictPolicy;

impl BucketPolicy for ExactDictPolicy {
    const NUM_BUCKETS: usize = DICT_MAX_NR;

    #[inline]
    fn classify(event_size: usize) -> Option<u8> {
        ExactDictFreeList::nr_from_size(event_size).map(|nr| (nr - 1) as u8)
    }

    #[inline]
    fn slot_bytes(idx: u8) -> usize {
        // bucket idx ⇒ nr = idx + 1
        ExactDictFreeList::slot_size_of((idx as usize) + 1)
    }
}

impl ExactDictFreeList {
    /// Create a new empty free list with unlimited growth and a private
    /// write position counter.
    pub fn new() -> Self {
        Self {
            inner: BucketFreeList::new(),
        }
    }

    /// Create a new empty free list whose first allocation will sit at
    /// `write_pos` (must be 8-byte aligned).
    pub fn with_write_pos(write_pos: u64) -> Self {
        Self {
            inner: BucketFreeList::with_write_pos(write_pos),
        }
    }

    /// Create a new empty free list whose first allocation sits at
    /// `write_pos` and that enforces a `capacity_limit` byte ceiling.
    /// Pass `capacity_limit = 0` for unlimited growth.
    pub fn with_write_pos_and_capacity(write_pos: u64, capacity_limit: u64) -> Self {
        Self {
            inner: BucketFreeList::with_write_pos_and_capacity(write_pos, capacity_limit),
        }
    }

    /// Compute the on-disk slot size for a given callchain depth `nr`.
    ///
    /// Formula: `16 + 8·nr`. The 16-byte header holds
    /// `[magic:4][nr:4][fingerprint:8]`, followed by `nr` 8-byte IP frames.
    /// Every slot is already 8-byte aligned — no padding required.
    #[inline]
    pub fn slot_size_of(nr: usize) -> usize {
        16 + 8 * nr
    }

    /// Reverse-map an entry size back to its callchain depth `nr`.
    ///
    /// Returns `Some(nr)` only when `size ≥ 24 && size ≤ 1040 &&
    /// (size - 16) % 8 == 0` and `nr ∈ 1..=DICT_MAX_NR`. Used by the Dict
    /// Writer to recycle slots during dict replacement.
    #[inline]
    pub fn nr_from_size(size: usize) -> Option<usize> {
        if size < 24 || !(size - 16).is_multiple_of(8) {
            return None;
        }
        let nr = (size - 16) / 8;
        if (1..=DICT_MAX_NR).contains(&nr) {
            Some(nr)
        } else {
            None
        }
    }

    /// Allocate a slot for a dict entry of exactly `entry_size` bytes.
    ///
    /// Fast path: `entry_size` maps to a legal `nr` → pop from
    /// `free_lists[nr-1]`, or append at `write_pos` with slot size
    /// `slot_size_of(nr)`. Returned slot carries `size_class = (nr-1) as u8`.
    ///
    /// Slow path: unrecognized size → append at 8-byte-aligned `write_pos`
    /// and return `size_class = 0xFF` (oversized / non-recyclable).
    #[inline]
    pub fn alloc(&mut self, entry_size: usize) -> SlotRef {
        self.inner.alloc(entry_size)
    }

    /// Like [`alloc`], but returns `None` when the capacity limit would be
    /// exceeded. Free-list reuse is always permitted.
    #[inline]
    pub fn try_alloc(&mut self, entry_size: usize) -> Option<SlotRef> {
        self.inner.try_alloc(entry_size)
    }

    /// Set the capacity limit (bytes). `0` means unlimited.
    #[inline]
    pub fn set_capacity_limit(&mut self, limit: u64) {
        self.inner.set_capacity_limit(limit);
    }

    /// Get the current capacity limit. `0` means unlimited.
    #[inline]
    pub fn capacity_limit(&self) -> u64 {
        self.inner.capacity_limit()
    }

    /// Return a slot to its bucket for O(1) reuse by a future entry of the
    /// same `nr`.
    ///
    /// Oversized slots (`size_class == 0xFF`) are silently dropped — their
    /// storage is abandoned, which is acceptable because illegal sizes are
    /// exceedingly rare in practice (they can only arise from external
    /// corruption of `DiskSlotInfo.size`).
    #[inline]
    pub fn free(&mut self, slot: SlotRef) {
        debug_assert!(
            (slot.size_class as usize) < DICT_MAX_NR || slot.size_class == 0xFF,
            "ExactDictFreeList::free received invalid size_class {}",
            slot.size_class
        );
        self.inner.free(slot)
    }

    /// Get the current write position (bytes used in the region).
    #[inline]
    pub fn write_pos(&self) -> u64 {
        self.inner.write_pos()
    }

    /// Get the number of free slots in the bucket for callchain depth `nr`.
    ///
    /// Returns 0 for `nr` outside `1..=DICT_MAX_NR`.
    #[inline]
    pub fn free_count(&self, nr: usize) -> usize {
        if (1..=DICT_MAX_NR).contains(&nr) {
            self.inner.bucket_free_count(nr - 1)
        } else {
            0
        }
    }

    /// Total number of recycled slots held across all 128 buckets.
    ///
    /// Useful for debug logging / `systop status` to observe bucket churn.
    #[inline]
    pub fn total_free_slots(&self) -> usize {
        self.inner.total_free_slots()
    }
}

// ============================================================================
// CircularDictAllocator
// ============================================================================

/// Outcome of a single overwrite event surfaced by
/// [`CircularDictAllocator::allocate`].
///
/// Reported once per legal callchain dict entry that lay (fully or
/// partially) inside the byte range about to be overwritten by a new
/// allocation. The Dict Writer uses `(offset, fp)` to drop the matching
/// entry from the in-`.pmu` hash table and decrement the bloom counter,
/// but only when `hash_table.get(fp).offset == offset` — see
/// requirements 3.1 / 3.2.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OverwrittenEntry {
    /// Byte offset of the displaced entry within the dict region.
    pub offset: u64,
    /// Fingerprint stored at that offset.
    pub fp: u64,
    /// On-disk size of the displaced entry in bytes (`16 + 8·nr`).
    pub size: u64,
}

/// Outcome of a successful [`CircularDictAllocator::allocate`] call.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AllocResult {
    /// Byte offset where the caller must write the new entry.
    pub offset: u64,
    /// `true` if the allocator wrapped past the region tail during
    /// this call. Surfaced so the Dict Writer can bump the
    /// `callchain_dict_wrap_count` statistic.
    pub wrapped: bool,
}

/// Bounded circular allocator for the embedded callchain dict region.
///
/// Replaces the previous `ExactDictFreeList` + `FpRefTracker` stack:
/// instead of recycling slots by callchain depth
/// and evicting low-refcount buckets when the region fills up, this
/// allocator simply advances a single `write_pos` cursor and overwrites
/// the oldest entries when the cursor wraps to 0.
///
/// ## Algorithm
///
/// On every `allocate(entry_size)`:
///
/// 1. Reject `entry_size > region_size` (oversize drop).
/// 2. If `write_pos + entry_size > region_size`, **wrap**: walk the
///    tail `[write_pos, region_size)` zeroing every legal magic so
///    later scans cannot misinterpret the stray bytes; then reset
///    `write_pos = 0` and mark `wrapped = true`.
/// 3. Walk `[write_pos, write_pos + entry_size)` parsing each legal
///    callchain entry and surface its `(offset, fp, size)` to the
///    caller via `on_overwrite` so the hash + bloom can be kept
///    consistent. Advance `pos` by the entry size; if a position
///    contains an inert magic (zeroed by an earlier wrap or a stale
///    write), advance by 8 bytes (the dict entry alignment).
/// 4. Reserve the slot, advance `write_pos` by `entry_size`, and
///    return its starting offset.
///
/// The allocator is purely book-keeping; it does not perform the actual
/// memcpy — the caller is responsible for writing the entry bytes via
/// [`TaskEventRegion::try_write_event`] (or equivalent) using the
/// returned offset.
pub struct CircularDictAllocator {
    region_size: u64,
    write_pos: u64,
    /// Cumulative bytes allocated since construction; never wraps. Used
    /// to drive the optional [`RingChunkReleaser`] regardless of
    /// `write_pos` having wrapped back to 0.
    cumulative_written: u64,
    /// Optional chunk-DONTNEED policy. `None` means the caller does not
    /// want RSS reclamation (e.g. test fixtures, very small regions).
    releaser: Option<RingChunkReleaser>,
}

impl CircularDictAllocator {
    /// Create a new allocator for a region of `region_size` bytes,
    /// starting at `initial_write_pos`.
    ///
    /// `initial_write_pos` must be `<= region_size`; out-of-range values
    /// are clamped to 0 (treated as a corruption sentinel by the reuse
    /// path).
    pub fn new(region_size: u64, initial_write_pos: u64) -> Self {
        let write_pos = if initial_write_pos > region_size {
            0
        } else {
            initial_write_pos
        };
        Self {
            region_size,
            write_pos,
            cumulative_written: 0,
            releaser: None,
        }
    }

    /// Enable per-chunk `MADV_DONTNEED` reclamation by attaching a
    /// [`RingChunkReleaser`]. The releaser is silently ignored when
    /// `chunk_bytes` does not divide `region_size` evenly (see
    /// [`RingChunkReleaser::new`] — a non-aligned configuration would
    /// straddle the wrap edge, which we refuse to do).
    pub fn with_chunk_releaser(mut self, chunk_bytes: u64) -> Self {
        self.releaser = RingChunkReleaser::new(chunk_bytes, self.region_size);
        self
    }

    /// Current write cursor (byte offset of the next allocation).
    #[inline]
    pub fn write_pos(&self) -> u64 {
        self.write_pos
    }

    /// Bounded byte size of the dict region this allocator drives.
    #[inline]
    pub fn region_size(&self) -> u64 {
        self.region_size
    }

    /// Reserve `entry_size` bytes for a new callchain dict entry.
    ///
    /// Returns `None` when `entry_size > region_size` (oversize drop).
    /// On success, the caller must perform the actual entry write at
    /// the returned offset before any other allocation observes the
    /// region. `on_overwrite` is invoked for every legal callchain
    /// entry whose bytes will be displaced by this allocation —
    /// including entries displaced by the tail-zeroing wrap step.
    pub fn allocate<F>(
        &mut self,
        region: &mut TaskEventRegion,
        entry_size: usize,
        mut on_overwrite: F,
    ) -> Option<AllocResult>
    where
        F: FnMut(OverwrittenEntry),
    {
        if (entry_size as u64) > self.region_size || entry_size == 0 {
            return None;
        }

        let mut wrapped = false;
        // Step 1 — wrap if the new entry would not fit in the tail.
        if self.write_pos + entry_size as u64 > self.region_size {
            self.zero_tail(region);
            self.write_pos = 0;
            wrapped = true;
        }

        // Step 2 — surface every legal entry overlapping the soon-to-be
        // overwritten range. We stop at `start + entry_size` because
        // `entry_size <= region_size` implies no second wrap is needed
        // (assertion 9.3 still holds: a partial entry at the very end
        // is treated as fragmented filler).
        let start = self.write_pos;
        let end = start + entry_size as u64;
        let mut pos = start;
        while pos < end {
            match region.read_callchain_entry_at(pos) {
                Some((fp, size)) => {
                    on_overwrite(OverwrittenEntry {
                        offset: pos,
                        fp,
                        size: size as u64,
                    });
                    pos += size as u64;
                }
                None => {
                    // Inert / zeroed / stale byte: advance by the dict
                    // alignment grain so we don't get stuck in an
                    // infinite loop on malformed bytes.
                    pos += 8;
                }
            }
        }

        let offset = self.write_pos;
        self.write_pos += entry_size as u64;
        self.cumulative_written = self.cumulative_written.saturating_add(entry_size as u64);
        if let Some(releaser) = self.releaser.as_mut()
            && let Some(req) = releaser.advance(self.cumulative_written)
            && let Err(e) = region.madvise_dontneed_chunk(req.byte_offset, req.len)
        {
            log::warn!(
                "[dict] madvise_dontneed_chunk failed at offset={} len={}: {}",
                req.byte_offset,
                req.len,
                e
            );
        }
        Some(AllocResult { offset, wrapped })
    }

    /// Zero every legal callchain magic in `[write_pos, region_size)`
    /// before resetting the cursor to 0. Callers that scan the dict
    /// region linearly (filename / template / reuse) will then treat
    /// the tail bytes as inert filler instead of mistaking them for a
    /// truncated entry.
    fn zero_tail(&mut self, region: &mut TaskEventRegion) {
        let mut pos = self.write_pos;
        while pos < self.region_size {
            match region.read_callchain_entry_at(pos) {
                Some((_fp, size)) => {
                    region.clear_magic_at(pos);
                    pos += size as u64;
                }
                None => pos += 8,
            }
        }
    }
}

// ============================================================================
// MetadataRingAllocator
// ============================================================================

/// Outcome of a successful [`MetadataRingAllocator::allocate`] call.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MetadataAllocResult {
    /// Byte offset (within the ring) where the caller must write the new entry.
    pub offset: u64,
    /// `true` if the allocator wrapped past the region tail during this call.
    /// Surfaced so the Dict Writer can bump the per-ring wrap statistic.
    pub wrapped: bool,
}

/// Bounded ring-buffer allocator for an MMAP2 metadata region (template ring
/// or filename ring).
///
/// Semantics (simpler than [`CircularDictAllocator`] because the metadata
/// path explicitly accepts data loss on wrap):
///
/// 1. Reject `entry_size == 0` or `entry_size > region_size` (oversize drop —
///    caller bumps `metadata_*_oversize_drops`).
/// 2. If `write_pos + entry_size > region_size`, reset `write_pos` to 0,
///    bump `wrap_count`, and mark the result `wrapped = true`. The bytes in
///    the now-overwritten range are **not** scanned or zeroed: readers
///    revalidate via the entry's own fingerprint (see requirement 6).
/// 3. Reserve the slot, advance `write_pos` by `entry_size`, return the
///    starting offset.
///
/// The allocator is purely book-keeping; it does not perform the actual
/// memcpy — the caller writes the entry bytes via
/// [`TaskEventRegion::try_write_event`] using the returned offset.
pub struct MetadataRingAllocator {
    region_size: u64,
    write_pos: u64,
    wrap_count: u64,
}

impl MetadataRingAllocator {
    /// Create a new allocator for a region of `region_size` bytes, starting at
    /// `initial_write_pos`. Out-of-range cursors are clamped to 0.
    pub fn new(region_size: u64, initial_write_pos: u64) -> Self {
        let write_pos = if initial_write_pos > region_size {
            0
        } else {
            initial_write_pos
        };
        Self {
            region_size,
            write_pos,
            wrap_count: 0,
        }
    }

    /// Current write cursor (byte offset of the next allocation).
    #[inline]
    pub fn write_pos(&self) -> u64 {
        self.write_pos
    }

    /// Bounded byte size of the metadata ring.
    #[inline]
    pub fn region_size(&self) -> u64 {
        self.region_size
    }

    /// Number of times the allocator has wrapped past the region tail.
    #[inline]
    pub fn wrap_count(&self) -> u64 {
        self.wrap_count
    }

    /// Bytes currently used by the leading portion of the ring. Equal to
    /// `write_pos` until the first wrap, after which the ring is effectively
    /// full and the value reported is `region_size`.
    #[inline]
    pub fn used_bytes(&self) -> u64 {
        if self.wrap_count == 0 {
            self.write_pos
        } else {
            self.region_size
        }
    }

    /// Reserve `entry_size` bytes for a new metadata entry.
    ///
    /// Returns `None` when `entry_size == 0` or `entry_size > region_size`
    /// (caller must accumulate `metadata_*_oversize_drops`).
    pub fn allocate(&mut self, entry_size: usize) -> Option<MetadataAllocResult> {
        if entry_size == 0 || (entry_size as u64) > self.region_size {
            return None;
        }
        let mut wrapped = false;
        if self.write_pos + entry_size as u64 > self.region_size {
            self.write_pos = 0;
            self.wrap_count = self.wrap_count.saturating_add(1);
            wrapped = true;
        }
        let offset = self.write_pos;
        self.write_pos += entry_size as u64;
        Some(MetadataAllocResult { offset, wrapped })
    }
}

// ============================================================================
// TaskEventRegion
// ============================================================================

/// Default pre-allocation chunk size for the mmap region (16 MB).
const DEFAULT_PREALLOC_CHUNK: usize = 16 * 1024 * 1024;

/// File I/O layer for mmap-backed dict regions in a .pmu file.
///
/// Uses mmap(MAP_SHARED) for zero-syscall writes:
/// - `write_event()` copies data directly into the mmap'd region (pure memcpy, ~10ns)
/// - `flush_batch()` is a no-op (kernel handles dirty page writeback asynchronously)
/// - `sync()` calls msync(MS_SYNC) to ensure data persistence on shutdown
///
/// The region is pre-allocated (default 16 MB) and grows dynamically via
/// fallocate + mremap when the write position exceeds the current mapping.
///
/// ## Architecture
///
/// ```text
/// write_event(slot, data)    → memcpy to mmap[slot.offset]  [~10ns, zero syscall]
/// zero_slot_header(slot)     → 8-byte memset into mmap       [~5ns]
/// flush_batch()              → no-op                         [API compat]
/// sync()                     → msync(MS_SYNC)                [shutdown only]
/// ```
///
pub struct TaskEventRegion {
    /// File descriptor for the .pmu file (used for fallocate/mremap on growth).
    fd: RawFd,
    /// Absolute byte offset of the region within the .pmu file.
    base_offset: u64,
    /// Owns the system-page-aligned mapping and its logical region view.
    mapping: FileMapping,
    /// Logical region pointer, mirrored from `mapping` after successful growth.
    mmap_ptr: *mut u8,
    /// Logical region size, mirrored from `mapping` after successful growth.
    mmap_size: usize,
    /// Pre-allocation chunk size for dynamic growth (default 16 MB).
    prealloc_chunk: usize,
    /// When true, writes beyond `mmap_size` fail instead of extending the file.
    fixed_capacity: bool,
    /// Number of writes rejected because this fixed-capacity region is full.
    full_drops: u64,
    /// RSS reclamation watermark — bytes `[0, madvised_up_to)` have
    /// already been handed to the kernel via `madvise(MADV_DONTNEED)`.
    /// Monotonic; advanced by `maybe_release_behind` in fixed
    /// `MADVISE_STRIDE` steps once the write front moves far enough
    /// ahead that a full stride has safely retired.
    madvised_up_to: u64,
    /// When `true`, [`maybe_release_behind`] is a no-op and the caller is
    /// expected to drive `MADV_DONTNEED` itself via
    /// [`madvise_dontneed_chunk`]. Set by [`new_fixed_circular`] for
    /// regions whose write cursor wraps back to 0 (e.g. callchain dict),
    /// because the monotonic watermark cannot follow a circular cursor.
    disable_monotonic_dontneed: bool,
}

/// Step size for the periodic `madvise(MADV_DONTNEED)` sweep of the
/// dict region. The 64 KiB sweep budget is independent of the system
/// page size and amortises the per-syscall cost (~5–10 μs) over
/// thousands of slot writes, small enough that long-running daemons
/// keep RSS bounded to the last active stride rather than the whole
/// 16 MiB preallocation chunk.
const MADVISE_STRIDE: u64 = 64 * 1024;

impl TaskEventRegion {
    /// Current size of the mmap'd region in bytes.
    ///
    /// Callers (Dict Writer / Systop Writer observability) use this as
    /// the denominator of the fill ratio reported in `daemon status`.
    /// Reflects the most recent successful `ensure_capacity` growth.
    #[inline]
    pub fn size(&self) -> usize {
        self.mmap_size
    }

    /// Number of write attempts dropped after a fixed-capacity region filled up.
    #[inline]
    pub fn full_drops(&self) -> u64 {
        self.full_drops
    }

    /// Override the pre-allocation chunk size used by `ensure_capacity`.
    #[inline]
    pub fn set_prealloc_chunk(&mut self, chunk: usize) {
        self.prealloc_chunk = chunk;
    }

    /// Create a new mmap-backed region.
    ///
    /// - `fd`: file descriptor for the .pmu file (must remain valid for the lifetime)
    /// - `base_offset`: absolute byte offset of the region in the file
    /// - `initial_size`: initial size of the mmap'd region in bytes.
    ///   If 0, the region will be created with `DEFAULT_PREALLOC_CHUNK` (16 MB)
    ///   and the file will be extended via fallocate.
    pub fn new(fd: RawFd, base_offset: u64, initial_size: u64) -> Result<Self> {
        let size = if initial_size == 0 {
            DEFAULT_PREALLOC_CHUNK as u64
        } else {
            initial_size
        };
        let total_file_size = Self::checked_file_end(base_offset, size)?;
        if initial_size == 0 {
            Self::extend_file(fd, total_file_size)?;
        }

        // Fault pages lazily rather than populating the whole preallocation.
        let mapping = FileMapping::new(fd, base_offset, size, true)
            .with_context(|| format!("map dict region at offset={base_offset}, size={size}"))?;

        // Hint the kernel for sequential access pattern.
        //
        // NOTE: we intentionally do NOT call `madvise(MADV_HUGEPAGE)` here.
        // The task event region is a `MAP_SHARED` mapping of a regular ext4/xfs
        // file, and as of Linux 5.x the kernel does not support transparent
        // huge pages for file-backed shared mappings on ext4/xfs — only tmpfs
        // (shmem) and anonymous mappings are supported. Calling
        // `MADV_HUGEPAGE` on such a mapping is silently ignored, so we avoid
        // the misleading syscall. Verified via `/proc/vmstat` (thp_file_alloc=0)
        // and `/proc/<pid>/smaps` (FilePmdMapped=0 kB).
        //
        // With MAP_POPULATE removed, pages are faulted lazily on first
        // write. Each minor fault costs ~2-5 μs on the Systop/Dict Writer
        // hot path, but is amortised over the ~1 MiB worth of entries
        // that share a huge-page-sized range, and only paid for pages
        // actually written.
        let _ = mapping.advise_range(0, mapping.len(), libc::MADV_SEQUENTIAL);

        log::debug!(
            "TaskEventRegion: mmap backend initialized (offset=0x{:x}, size={}, lazy-fault+MADV_SEQUENTIAL)",
            base_offset,
            size
        );

        Ok(Self {
            fd,
            base_offset,
            mmap_ptr: mapping.as_mut_ptr(),
            mmap_size: mapping.len(),
            mapping,
            prealloc_chunk: DEFAULT_PREALLOC_CHUNK,
            fixed_capacity: false,
            full_drops: 0,
            madvised_up_to: 0,
            disable_monotonic_dontneed: false,
        })
    }

    /// Create a fixed-capacity region that never extends the backing file.
    pub fn new_fixed(fd: RawFd, base_offset: u64, size: u64) -> Result<Self> {
        if size == 0 {
            bail!("fixed-capacity region must not be empty");
        }
        let mut region = Self::new(fd, base_offset, size)?;
        region.fixed_capacity = true;
        Ok(region)
    }

    /// Construct a fixed-capacity region whose writer wraps back to 0
    /// (i.e. is driven by [`CircularDictAllocator`]). Disables the
    /// monotonic `madvised_up_to` watermark — that watermark cannot
    /// follow a circular cursor and would silently stop releasing pages
    /// after the first wrap. The caller is expected to drive
    /// `MADV_DONTNEED` per chunk via [`madvise_dontneed_chunk`].
    pub fn new_fixed_circular(fd: RawFd, base_offset: u64, size: u64) -> Result<Self> {
        let mut region = Self::new_fixed(fd, base_offset, size)?;
        region.disable_monotonic_dontneed = true;
        Ok(region)
    }

    /// Issue `MADV_DONTNEED` on `[byte_offset, byte_offset + len)` of
    /// this region. Used by ring-buffer style writers (callchain dict,
    /// mmap pool) to release a completed chunk back to the kernel.
    ///
    /// Only complete system pages inside the logical range are advised.
    /// Empty interiors are skipped; ranges outside the region are errors.
    pub fn madvise_dontneed_chunk(&self, byte_offset: usize, len: usize) -> Result<()> {
        self.mapping
            .advise_range(byte_offset, len, libc::MADV_DONTNEED)
            .context("madvise_dontneed_chunk failed")?;
        Ok(())
    }

    /// Release every complete system page of the region.
    /// Returns the number of bytes released.
    pub fn madvise_dontneed_all(&self) -> std::io::Result<usize> {
        self.mapping.advise_all(libc::MADV_DONTNEED)
    }

    /// Write raw event bytes to a slot (hot path).
    ///
    /// Pure memcpy into the mmap'd region — zero system calls.
    /// Automatically extends the mapping if the slot exceeds the current size.
    ///
    /// - `slot`: the allocated slot reference (provides file offset within region)
    /// - `data`: raw event bytes (perf_event_header + body)
    pub fn write_event(&mut self, slot: &SlotRef, data: &[u8]) {
        let _ = self.try_write_event(slot, data);
    }

    pub fn try_write_event(&mut self, slot: &SlotRef, data: &[u8]) -> bool {
        if self.mmap_ptr.is_null() {
            return false;
        }

        let slot_size = slot.slot_size();
        let write_size = if slot_size > 0 && slot_size > data.len() {
            slot_size
        } else {
            data.len()
        };
        let Some(end) = self.checked_write_end(slot.offset, write_size) else {
            return false;
        };

        // Ensure the mmap region is large enough
        if end > self.mmap_size && self.ensure_capacity(end).is_err() {
            self.record_capacity_drop();
            return false;
        }

        unsafe {
            let dst = self.mmap_ptr.add(slot.offset as usize);
            // Copy event data
            std::ptr::copy_nonoverlapping(data.as_ptr(), dst, data.len());
            // Zero-pad to slot size if needed
            if slot_size > 0 && data.len() < slot_size {
                std::ptr::write_bytes(dst.add(data.len()), 0, slot_size - data.len());
            }
        }
        self.maybe_release_behind(end as u64);
        true
    }

    /// Write `data` at byte offset `offset` (no slot abstraction, no zero-pad).
    ///
    /// Used by the metadata ring-buffer path, which does not classify entries
    /// into size buckets and therefore has no `SlotRef` to consult. Returns
    /// `false` if the mmap is not yet attached or the region cannot be grown
    /// to cover `[offset, offset + data.len())`.
    pub fn try_write_at(&mut self, offset: u64, data: &[u8]) -> bool {
        if self.mmap_ptr.is_null() || data.is_empty() {
            return false;
        }
        let Some(end) = self.checked_write_end(offset, data.len()) else {
            return false;
        };
        if end > self.mmap_size && self.ensure_capacity(end).is_err() {
            self.record_capacity_drop();
            return false;
        }
        unsafe {
            std::ptr::copy_nonoverlapping(
                data.as_ptr(),
                self.mmap_ptr.add(offset as usize),
                data.len(),
            );
        }
        self.maybe_release_behind(end as u64);
        true
    }

    /// Zero-copy companion to [`write_event`].
    ///
    /// Ensures the mmap region is large enough to hold the whole slot,
    /// then returns a mutable slice **into the mmap region itself**. The
    /// caller performs one memcpy (e.g. directly from a perf ring buffer)
    /// into this slice, eliminating an intermediate heap allocation.
    ///
    /// The returned slice has length `max(data_len, slot_size)`. The
    /// first `data_len` bytes are the caller's responsibility to write;
    /// any remaining bytes (when `slot_size > data_len`) are zeroed by
    /// this function so slot padding stays deterministic for the reader.
    ///
    /// Returns `None` if the mmap failed during init or the extend
    /// operation fails. In that case the caller MUST NOT write anything.
    ///
    /// Lifetime: the slice is valid for as long as `&mut self` is borrowed
    /// and the region is not remapped. Because `ensure_capacity` may have
    /// been called *before* this returns, the slice is stable for the
    /// duration of one call.
    #[inline]
    pub fn reserve_slot(&mut self, slot: &SlotRef, data_len: usize) -> Option<&mut [u8]> {
        if self.mmap_ptr.is_null() {
            return None;
        }

        let slot_size = slot.slot_size();
        let write_size = if slot_size > 0 && slot_size > data_len {
            slot_size
        } else {
            data_len
        };
        let end = self.checked_write_end(slot.offset, write_size)?;

        if end > self.mmap_size && self.ensure_capacity(end).is_err() {
            self.record_capacity_drop();
            return None;
        }

        // Zero out the padding tail first so the caller only has to
        // memcpy the event body. This is one `memset` (kernel-side
        // `rep stosb`) that AV-optimises well and costs < 5 ns per
        // task event on modern hardware.
        unsafe {
            if slot_size > 0 && data_len < slot_size {
                let pad_ptr = self.mmap_ptr.add(slot.offset as usize + data_len);
                std::ptr::write_bytes(pad_ptr, 0, slot_size - data_len);
            }

            let dst_ptr = self.mmap_ptr.add(slot.offset as usize);
            // maybe_release_behind advises only the region that is at
            // least MADVISE_STRIDE behind `end`, so the slice we are
            // about to return is never part of the advised range.
            self.maybe_release_behind(end as u64);
            Some(std::slice::from_raw_parts_mut(dst_ptr, write_size))
        }
    }

    /// Flush all pending writes as a batch.
    ///
    /// No-op for mmap backend — the kernel handles dirty page writeback
    /// asynchronously. Kept for API compatibility with callers.
    pub fn flush_batch(&mut self) -> Result<()> {
        Ok(())
    }

    /// Return the serialized dict entry size at `offset` when the mmap'd
    /// bytes contain a known dict entry header.
    #[inline]
    pub fn dict_entry_size_at(&self, offset: u64) -> Option<usize> {
        if self.mmap_ptr.is_null() {
            return None;
        }
        let start = usize::try_from(offset).ok()?;
        if start.checked_add(16)? > self.mmap_size {
            return None;
        }

        unsafe {
            let ptr = self.mmap_ptr.add(start);
            let magic = u32::from_ne_bytes(std::ptr::read_unaligned(ptr as *const [u8; 4]));
            match magic {
                DICT_ENTRY_MAGIC => {
                    let nr =
                        u32::from_ne_bytes(std::ptr::read_unaligned(ptr.add(4) as *const [u8; 4]))
                            as usize;
                    let size = 16usize.checked_add(nr.checked_mul(8)?)?;
                    (start.checked_add(size)? <= self.mmap_size).then_some(size)
                }
                FILENAME_MAGIC => {
                    let len =
                        u32::from_ne_bytes(std::ptr::read_unaligned(ptr.add(4) as *const [u8; 4]))
                            as usize;
                    let size = (16usize.checked_add(len)?.checked_add(7)?) & !7;
                    (start.checked_add(size)? <= self.mmap_size).then_some(size)
                }
                _ => None,
            }
        }
    }

    /// Read a callchain dict entry header at `offset` returning `(fingerprint, entry_size)`.
    ///
    /// Returns `None` when the magic mismatches, `nr` is out of range, or
    /// the entry would overflow the mmap region. Used by
    /// [`CircularDictAllocator`] to enumerate live entries in an
    /// about-to-be-overwritten range.
    #[inline]
    pub fn read_callchain_entry_at(&self, offset: u64) -> Option<(u64, usize)> {
        if self.mmap_ptr.is_null() {
            return None;
        }
        let start = usize::try_from(offset).ok()?;
        if start.checked_add(16)? > self.mmap_size {
            return None;
        }
        unsafe {
            let ptr = self.mmap_ptr.add(start);
            let magic = u32::from_ne_bytes(std::ptr::read_unaligned(ptr as *const [u8; 4]));
            if magic != DICT_ENTRY_MAGIC {
                return None;
            }
            let nr =
                u32::from_ne_bytes(std::ptr::read_unaligned(ptr.add(4) as *const [u8; 4])) as usize;
            if nr == 0 || nr > DICT_MAX_NR {
                return None;
            }
            let size = 16 + 8 * nr;
            if start.checked_add(size)? > self.mmap_size {
                return None;
            }
            let fp = u64::from_ne_bytes(std::ptr::read_unaligned(ptr.add(8) as *const [u8; 8]));
            Some((fp, size))
        }
    }

    /// Zero the 4-byte magic at `offset` so subsequent scans treat the
    /// position as an inert filler. Used by wrap-around fragmentation.
    #[inline]
    pub fn clear_magic_at(&mut self, offset: u64) {
        if self.mmap_ptr.is_null() {
            return;
        }
        let Ok(start) = usize::try_from(offset) else {
            return;
        };
        if start.checked_add(4).is_none_or(|end| end > self.mmap_size) {
            return;
        }
        unsafe {
            let dst = self.mmap_ptr.add(start);
            std::ptr::write_bytes(dst, 0, 4);
        }
    }

    /// Zero out the first 8 bytes of `slot` so dict readers treat it as free.
    ///
    /// This is the counterpart to `ExactDictFreeList::free`: the slot's offset
    /// goes back onto the per-class free list for reuse, and its on-disk header
    /// is zeroed so readers do not surface a stale dict entry.
    #[inline]
    pub fn zero_slot_header(&mut self, slot: &SlotRef) {
        if self.mmap_ptr.is_null() {
            return;
        }
        let Some(end) = usize::try_from(slot.offset)
            .ok()
            .and_then(|start| start.checked_add(8))
        else {
            return;
        };
        // Guard against a slot whose page has not been faulted in yet
        // (shouldn't happen — the slot was allocated and written earlier —
        // but be defensive to avoid SIGBUS on truncated mappings).
        if end > self.mmap_size {
            return;
        }
        unsafe {
            let dst = self.mmap_ptr.add(slot.offset as usize);
            std::ptr::write_bytes(dst, 0, 8);
        }
    }

    /// Sync all data to disk.
    ///
    /// Calls msync(MS_SYNC) to ensure all dirty pages are written back.
    /// Should be called on shutdown for data integrity.
    pub fn sync(&mut self) -> Result<()> {
        self.mapping
            .sync(libc::MS_SYNC)
            .context("msync failed for mmap-backed region")
    }

    /// Get the base offset of this region in the file.
    #[inline]
    pub fn base_offset(&self) -> u64 {
        self.base_offset
    }

    /// Borrow the first `len` bytes of the mmap window.
    ///
    /// Used by the metadata ring rebuilder at daemon startup to parse the
    /// ring in place. The ring is sized by `metadata_filename_ring_mb` (64 MiB
    /// on the tuned hosts), so copying it into a `Vec` just to walk it cost a
    /// full-size heap allocation — 64 MiB that the allocator arena had to
    /// hold. Returns an empty slice when the region was not successfully
    /// mapped or `len` exceeds the mapped size.
    pub fn as_bytes(&self, len: usize) -> &[u8] {
        if self.mmap_ptr.is_null() || len == 0 || len > self.mmap_size {
            return &[];
        }
        // SAFETY: `mmap_ptr` maps `mmap_size` bytes and `len <= mmap_size`;
        // the borrow is tied to `&self`, and the ring is only rewritten by
        // the dict writer after this startup-time rebuild completes.
        unsafe { std::slice::from_raw_parts(self.mmap_ptr, len) }
    }

    #[inline]
    fn record_capacity_drop(&mut self) {
        if self.fixed_capacity {
            self.full_drops = self.full_drops.saturating_add(1);
        }
    }

    // --- Private helpers ---

    #[inline]
    fn checked_write_end(&mut self, offset: u64, len: usize) -> Option<usize> {
        let end = usize::try_from(offset)
            .ok()
            .and_then(|start| start.checked_add(len));
        if end.is_none() {
            self.record_capacity_drop();
        }
        end
    }

    /// Release RSS for pages that the write front has safely moved
    /// past, in fixed `MADVISE_STRIDE` (64 KiB) steps.
    ///
    /// Called at the end of every slot write. `write_end` is the byte
    /// offset just past the current write (`slot.offset + slot_size`).
    /// We keep one stride of "write-behind cushion" unadvised so that
    /// a still-dirty page never gets DONTNEED'd: the region we advise
    /// is always inside `[madvised_up_to, write_end - STRIDE)`.
    /// The watermark uses system-page boundaries relative to the owner's
    /// logical view, preserving partial pages for the next sweep.
    ///
    /// `madvised_up_to` is monotonic — free-list slot reuse (which
    /// writes to offsets below the high-water mark) never advances it,
    /// so a recycled slot on an already-DONTNEED'd page simply pays a
    /// single minor page-fault the next time it is written. Reuse is
    /// rare enough (dict eviction + fork/exit recycle) that this is
    /// strictly cheaper than the alternative of keeping 100s of MiB
    /// of cold RSS resident forever.
    ///
    /// `MAP_SHARED` semantics: `MADV_DONTNEED` on a shared file-backed
    /// mapping flushes dirty pages to the page cache first, then drops
    /// the process RSS. File content survives; a subsequent read
    /// faults the page back in from the page cache (or disk, if the
    /// page has been written back and evicted).
    #[inline]
    fn maybe_release_behind(&mut self, write_end: u64) {
        if self.mmap_ptr.is_null() || self.disable_monotonic_dontneed {
            return;
        }
        // Cushion: do not advise the stride that contains (or sits
        // just behind) the write head — it likely still has unflushed
        // stores from the current or adjacent slot writes.
        if write_end <= MADVISE_STRIDE {
            return;
        }
        let target = write_end - MADVISE_STRIDE;
        if target.saturating_sub(self.madvised_up_to) < MADVISE_STRIDE {
            return;
        }
        let Ok(page_size) = crate::daemon::mapping::page_size() else {
            return;
        };
        let delta = (self.mapping.as_ptr() as usize % page_size) as u64;
        let Some(absolute_target) = delta.checked_add(target) else {
            return;
        };
        let Some(aligned_target) = (absolute_target & !((page_size as u64) - 1)).checked_sub(delta)
        else {
            return;
        };
        if aligned_target <= self.madvised_up_to {
            return;
        }
        let Ok(advise_off) = usize::try_from(self.madvised_up_to) else {
            return;
        };
        let Ok(advise_len) = usize::try_from(aligned_target - self.madvised_up_to) else {
            return;
        };
        if matches!(
            self.mapping
                .advise_range(advise_off, advise_len, libc::MADV_DONTNEED),
            Ok(true)
        ) {
            self.madvised_up_to = aligned_target;
        }
    }

    /// Extend the mmap region to accommodate at least `required_size` bytes.
    ///
    /// Rounds up to the next `prealloc_chunk` boundary (default 16 MB).
    /// Extends the file before resizing the owning mapping. A failed resize
    /// leaves the previous mapping and its logical view intact.
    fn ensure_capacity(&mut self, required_size: usize) -> Result<()> {
        if required_size <= self.mmap_size {
            return Ok(());
        }
        if self.fixed_capacity {
            bail!(
                "fixed-capacity region full: required {} bytes, capacity {} bytes",
                required_size,
                self.mmap_size
            );
        }
        if self.prealloc_chunk == 0 {
            bail!("preallocation chunk must not be zero");
        }
        let new_size = required_size
            .checked_add(self.prealloc_chunk - 1)
            .and_then(|size| (size / self.prealloc_chunk).checked_mul(self.prealloc_chunk))
            .context("region growth size overflow")?;
        let new_size_u64 = u64::try_from(new_size).context("region size exceeds u64")?;
        let total_file_size = Self::checked_file_end(self.base_offset, new_size_u64)?;
        Self::extend_file(self.fd, total_file_size)?;

        let old_size = self.mmap_size;
        self.mapping
            .resize(self.fd, new_size_u64)
            .context("resize dict region")?;
        self.mmap_ptr = self.mapping.as_mut_ptr();
        self.mmap_size = self.mapping.len();

        // Hint only complete newly added pages; keep faults asynchronous.
        let added_size = self.mmap_size - old_size;
        let _ = self
            .mapping
            .advise_range(old_size, added_size, libc::MADV_SEQUENTIAL);
        let _ = self
            .mapping
            .advise_range(old_size, added_size, libc::MADV_WILLNEED);
        Ok(())
    }

    fn checked_file_end(base_offset: u64, size: u64) -> Result<libc::off_t> {
        let view_size = usize::try_from(size).context("region size exceeds usize")?;
        let page = crate::daemon::mapping::page_size()?;
        let delta = (base_offset % page as u64) as usize;
        // Reject physical mapping overflow before changing the backing file.
        view_size
            .checked_add(delta)
            .and_then(|len| len.checked_add(page - 1))
            .map(|len| len & !(page - 1))
            .filter(|&len| len <= isize::MAX as usize)
            .context("region mapping length overflow")?;
        let end = base_offset
            .checked_add(size)
            .context("region file range overflow")?;
        libc::off_t::try_from(end).context("region file range exceeds off_t")
    }

    fn extend_file(fd: RawFd, total_file_size: libc::off_t) -> Result<()> {
        let mut stat = std::mem::MaybeUninit::<libc::stat>::uninit();
        if unsafe { libc::fstat(fd, stat.as_mut_ptr()) } != 0 {
            return Err(std::io::Error::last_os_error()).context("stat dict region file");
        }
        let current_size = unsafe { stat.assume_init() }.st_size;
        if current_size < 0 {
            bail!("dict region file has negative size");
        }
        if current_size >= total_file_size {
            return Ok(());
        }
        let ret = unsafe { libc::fallocate(fd, 0, current_size, total_file_size - current_size) };
        if ret != 0 {
            let allocation_error = std::io::Error::last_os_error();
            if unsafe { libc::ftruncate(fd, total_file_size) } != 0 {
                return Err(std::io::Error::last_os_error()).with_context(|| {
                    format!(
                        "extend dict file to {total_file_size} bytes; fallocate: {allocation_error}"
                    )
                });
            }
        }
        Ok(())
    }
}

// SAFETY: TaskEventRegion is safe to send between threads.
// The mmap_ptr points to a MAP_SHARED region backed by a file descriptor.
// The pointer is only used from the owning thread (Systop Writer).
unsafe impl Send for TaskEventRegion {}

// ============================================================================
// RingChunkReleaser
// ============================================================================

/// Decides when a circular ring should release a completed chunk back to
/// the kernel via `MADV_DONTNEED`.
///
/// Tracks a per-ring write cursor (in bytes from ring base) and a
/// `released_up_to` watermark expressed in *cumulative bytes written*.
/// Each chunk is `chunk_bytes` long; whenever the cumulative cursor
/// crosses the next chunk boundary, [`advance`](Self::advance) returns
/// the byte offset (modulo ring size) of the chunk the caller should
/// release. The releaser itself never issues a syscall — it is purely
/// the policy half of the split, so it is trivially testable.
///
/// `ring_bytes` MUST be a non-zero multiple of `chunk_bytes`; otherwise
/// the released chunk would straddle the wrap edge.
pub struct RingChunkReleaser {
    chunk_bytes: u64,
    ring_bytes: u64,
    /// Cumulative bytes written (monotonic, never wraps).
    write_cursor: u64,
    /// Cumulative bytes already released (always a multiple of `chunk_bytes`).
    released_up_to: u64,
}

/// Result of [`RingChunkReleaser::advance`] — the caller should issue
/// `MADV_DONTNEED` for `[byte_offset, byte_offset + len)` inside the ring.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ChunkReleaseRequest {
    pub byte_offset: usize,
    pub len: usize,
}

impl RingChunkReleaser {
    /// Construct a releaser. Returns `None` when the configuration cannot
    /// produce wrap-safe chunk releases — that is, when `chunk_bytes` is
    /// zero or `ring_bytes` is not a non-zero multiple of `chunk_bytes`.
    /// Callers should treat `None` as "DONTNEED disabled for this ring".
    pub fn new(chunk_bytes: u64, ring_bytes: u64) -> Option<Self> {
        if chunk_bytes == 0 || ring_bytes < chunk_bytes || !ring_bytes.is_multiple_of(chunk_bytes) {
            return None;
        }
        Some(Self {
            chunk_bytes,
            ring_bytes,
            write_cursor: 0,
            released_up_to: 0,
        })
    }

    /// Update the cumulative write cursor and return a release request
    /// when at least one full `chunk_bytes` has retired since the last
    /// release. The returned offset is always inside `[0, ring_bytes)`
    /// and the chunk never straddles the wrap edge — guaranteed by the
    /// `ring_bytes % chunk_bytes == 0` invariant enforced in `new`.
    pub fn advance(&mut self, new_cursor: u64) -> Option<ChunkReleaseRequest> {
        if new_cursor < self.write_cursor {
            return None;
        }
        self.write_cursor = new_cursor;
        if self.write_cursor < self.released_up_to + self.chunk_bytes {
            return None;
        }
        let byte_offset = (self.released_up_to % self.ring_bytes) as usize;
        let len = self.chunk_bytes as usize;
        self.released_up_to = self.released_up_to.saturating_add(self.chunk_bytes);
        Some(ChunkReleaseRequest { byte_offset, len })
    }

    pub fn chunk_bytes(&self) -> u64 {
        self.chunk_bytes
    }

    pub fn released_up_to(&self) -> u64 {
        self.released_up_to
    }
}

// ============================================================================
// Tests
// ============================================================================

#[cfg(test)]
mod tests {
    use super::*;

    // --- TaskEventRegion tests (mmap backend) ---

    /// Helper: create a temp file pre-allocated to the given size.
    fn create_prealloc_tempfile(total_size: u64) -> tempfile::NamedTempFile {
        let tmpfile = tempfile::NamedTempFile::new().unwrap();
        tmpfile.as_file().set_len(total_size).unwrap();
        tmpfile
    }

    #[test]
    fn test_region_nonzero_offset_grow_sync_roundtrip() {
        use std::os::unix::{fs::FileExt, io::AsRawFd};

        let page = crate::daemon::mapping::page_size().unwrap();
        let base_offset = 4096;
        let initial_size = 4096;
        let file = create_prealloc_tempfile(base_offset + initial_size);
        file.as_file().write_all_at(b"prefix", 0).unwrap();
        let mut region = TaskEventRegion::new(file.as_raw_fd(), base_offset, initial_size).unwrap();
        region.set_prealloc_chunk(page);
        assert!(region.try_write_at(0, b"first"));
        assert!(region.try_write_at(initial_size - 4, b"tail"));
        let last = (page * 3 + 123) as u64;
        assert!(region.try_write_at(last, b"grown"));
        assert_eq!(region.mmap_ptr, region.mapping.as_mut_ptr());
        assert_eq!(region.size(), region.mapping.len());
        assert!(region.size() > initial_size as usize);
        region.sync().unwrap();
        for (offset, expected) in [
            (0, &b"prefix"[..]),
            (base_offset, &b"first"[..]),
            (base_offset + initial_size - 4, &b"tail"[..]),
            (base_offset + last, &b"grown"[..]),
        ] {
            let mut bytes = vec![0; expected.len()];
            file.as_file().read_exact_at(&mut bytes, offset).unwrap();
            assert_eq!(bytes, expected);
        }
    }

    #[test]
    fn test_region_zero_initial_size_preserves_existing_file_tail() {
        use std::os::unix::{fs::FileExt, io::AsRawFd};

        let base_offset = 4096;
        let file_size = base_offset + DEFAULT_PREALLOC_CHUNK as u64 + 4096;
        let file = create_prealloc_tempfile(file_size);
        file.as_file().write_all_at(b"tail", file_size - 4).unwrap();
        let mut region = TaskEventRegion::new(file.as_raw_fd(), base_offset, 0).unwrap();
        assert_eq!(region.size(), DEFAULT_PREALLOC_CHUNK);
        assert!(region.try_write_at(0, b"first"));
        region.sync().unwrap();
        assert_eq!(file.as_file().metadata().unwrap().len(), file_size);
        let mut tail = [0; 4];
        file.as_file()
            .read_exact_at(&mut tail, file_size - 4)
            .unwrap();
        assert_eq!(&tail, b"tail");
    }

    #[test]
    fn test_region_constructors_reject_invalid_ranges_and_descriptors() {
        use std::os::unix::io::AsRawFd;

        let file = create_prealloc_tempfile(8192);
        let fd = file.as_raw_fd();
        let readonly = std::fs::File::open(file.path()).unwrap();
        assert!(TaskEventRegion::new(-1, 0, 4096).is_err());
        assert!(TaskEventRegion::new(-1, 0, 0).is_err());
        assert!(TaskEventRegion::new(readonly.as_raw_fd(), 0, 4096).is_err());
        assert!(TaskEventRegion::new(fd, 4096, 4097).is_err());
        assert!(TaskEventRegion::new(fd, u64::MAX, 2).is_err());
        assert!(TaskEventRegion::new(fd, u64::MAX, 0).is_err());
        assert!(TaskEventRegion::new(fd, 0, u64::MAX).is_err());
        assert!(TaskEventRegion::new_fixed(fd, 4096, 0).is_err());
        assert!(TaskEventRegion::new_fixed_circular(fd, 4096, 0).is_err());
        assert_eq!(file.as_file().metadata().unwrap().len(), 8192);
    }

    #[test]
    fn test_region_growth_and_write_overflow_preserve_mapping() {
        use std::os::unix::io::AsRawFd;

        let file = create_prealloc_tempfile(8192);
        let mut region = TaskEventRegion::new(file.as_raw_fd(), 4096, 4096).unwrap();
        assert!(region.try_write_at(0, b"saved"));
        let old_ptr = region.mmap_ptr;
        let slot = SlotRef {
            offset: u64::MAX,
            size_class: 0xFF,
        };
        assert!(!region.try_write_at(u64::MAX, b"bad"));
        assert!(!region.try_write_event(&slot, b"bad"));
        assert!(region.reserve_slot(&slot, usize::MAX).is_none());
        region.zero_slot_header(&slot);
        region.clear_magic_at(u64::MAX);
        assert!(region.dict_entry_size_at(u64::MAX).is_none());
        assert!(region.read_callchain_entry_at(u64::MAX).is_none());
        for chunk in [0, usize::MAX, 4096] {
            region.set_prealloc_chunk(chunk);
            assert!(region.ensure_capacity(usize::MAX).is_err());
        }
        region.set_prealloc_chunk(1);
        assert!(region.ensure_capacity(isize::MAX as usize).is_err());
        assert!(TaskEventRegion::checked_file_end(0, isize::MAX as u64).is_err());
        let mut zero_offset = TaskEventRegion::new(file.as_raw_fd(), 0, 4096).unwrap();
        zero_offset.set_prealloc_chunk(1);
        assert!(zero_offset.ensure_capacity(isize::MAX as usize).is_err());
        assert_eq!(region.mmap_ptr, old_ptr);
        assert_eq!(region.size(), 4096);
        assert_eq!(region.as_bytes(5), b"saved");
        assert_eq!(file.as_file().metadata().unwrap().len(), 8192);
    }

    #[test]
    fn test_region_failed_file_growth_keeps_old_data_writable() {
        use std::os::unix::io::AsRawFd;

        let file = create_prealloc_tempfile(8192);
        let readonly = std::fs::File::open(file.path()).unwrap();
        let mut region = TaskEventRegion::new(file.as_raw_fd(), 4096, 4096).unwrap();
        assert!(region.try_write_at(0, b"saved"));
        let old_ptr = region.mmap_ptr;
        region.fd = readonly.as_raw_fd();
        region.set_prealloc_chunk(4096);
        assert!(!region.try_write_at(4096, b"bad"));
        assert_eq!(region.mmap_ptr, old_ptr);
        assert_eq!(region.size(), 4096);
        assert_eq!(region.as_bytes(5), b"saved");
        assert!(region.try_write_at(0, b"still"));
        region.sync().unwrap();
        assert_eq!(region.as_bytes(5), b"still");
        assert_eq!(file.as_file().metadata().unwrap().len(), 8192);
    }

    #[test]
    fn test_region_advice_skips_partial_neighbor_pages() {
        use std::os::unix::io::AsRawFd;

        let page = crate::daemon::mapping::page_size().unwrap();
        let base = (page / 2) as u64;
        let len = page * 2;
        let file = create_prealloc_tempfile(base + len as u64);
        let region = TaskEventRegion::new_fixed(file.as_raw_fd(), base, len as u64).unwrap();
        // Invalid advice succeeds only when no syscall touches a partial page.
        assert!(!region.mapping.advise_range(0, page / 2, -1).unwrap());
        assert!(
            !region
                .mapping
                .advise_range(page * 3 / 2, page / 2, -1)
                .unwrap()
        );
        assert!(region.mapping.advise_range(page / 2, page, -1).is_err());
        region.madvise_dontneed_chunk(0, len).unwrap();
        region.madvise_dontneed_chunk(len, 0).unwrap();
        assert!(region.madvise_dontneed_chunk(len, 1).is_err());
        assert!(region.madvise_dontneed_chunk(usize::MAX, 1).is_err());
    }

    #[test]
    fn test_region_nonzero_offset_watermark_tracks_system_page_boundaries() {
        use std::os::unix::io::AsRawFd;

        let page = crate::daemon::mapping::page_size().unwrap() as u64;
        let base = 4096;
        let size = 16 * MADVISE_STRIDE.max(page);
        let file = create_prealloc_tempfile(base + size);
        let mut region = TaskEventRegion::new(file.as_raw_fd(), base, size).unwrap();
        let step = MADVISE_STRIDE.max(page);
        let mut previous = 0;
        for write_end in (4..12).map(|n| n * step) {
            region.maybe_release_behind(write_end);
            assert!(region.madvised_up_to > previous);
            assert_eq!((base + region.madvised_up_to) % page, 0);
            assert!(region.madvised_up_to <= write_end - MADVISE_STRIDE);
            previous = region.madvised_up_to;
        }
    }

    #[test]
    fn test_raw_event_region_write_and_flush() {
        use std::os::unix::io::AsRawFd;

        let base_offset: u64 = 0;
        let region_size: u64 = 4096;
        let tmpfile = create_prealloc_tempfile(base_offset + region_size);
        let fd = tmpfile.as_file().as_raw_fd();

        let mut region = TaskEventRegion::new(fd, base_offset, region_size).unwrap();

        // Write a fake FORK event (32 bytes)
        let slot = SlotRef {
            offset: 0,
            size_class: 0,
        };
        let mut data = vec![0u8; 32];
        data[0..4].copy_from_slice(&7u32.to_ne_bytes()); // type_
        data[4..6].copy_from_slice(&0u16.to_ne_bytes()); // misc
        data[6..8].copy_from_slice(&32u16.to_ne_bytes()); // size

        region.write_event(&slot, &data);

        // Sync to ensure data is written via msync
        region.sync().unwrap();

        // Read it back via pread
        let mut read_buf = vec![0u8; 32];
        unsafe {
            libc::pread(
                fd,
                read_buf.as_mut_ptr() as *mut libc::c_void,
                32,
                base_offset as libc::off_t,
            );
        }
        assert_eq!(&read_buf[..8], &data[..8]); // header matches
    }

    #[test]
    fn test_raw_event_region_with_base_offset() {
        use std::os::unix::io::AsRawFd;

        // On 64 KiB hosts this file offset lies inside the first system page.
        let base_offset: u64 = 4096;
        let region_size: u64 = 4096;
        let tmpfile = create_prealloc_tempfile(base_offset + region_size);
        let fd = tmpfile.as_file().as_raw_fd();

        let mut region = TaskEventRegion::new(fd, base_offset, region_size).unwrap();

        let slot = SlotRef {
            offset: 0,
            size_class: 0,
        };
        let data = vec![0xAB; 32];
        region.write_event(&slot, &data);
        region.sync().unwrap();

        // Verify data was written at the correct file offset
        let mut verify_buf = vec![0u8; 32];
        unsafe {
            libc::pread(
                fd,
                verify_buf.as_mut_ptr() as *mut libc::c_void,
                32,
                base_offset as libc::off_t,
            );
        }
        assert_eq!(&verify_buf[..32], &data[..32]);
    }

    #[test]
    fn test_raw_event_region_dynamic_growth() {
        use std::os::unix::io::AsRawFd;

        let base_offset: u64 = 4096;
        // Start with a small region that will need to grow
        let initial_size: u64 = 4096; // Only 4KB — 100 events × 64B = 6400B will force growth
        let tmpfile = create_prealloc_tempfile(base_offset + initial_size);
        let fd = tmpfile.as_file().as_raw_fd();

        let mut region = TaskEventRegion::new(fd, base_offset, initial_size).unwrap();

        // Write multiple events at increasing offsets (simulating dynamic growth)
        let mut write_pos: u64 = 0;
        let num_events: u64 = 100;
        for i in 0..num_events {
            let slot = SlotRef {
                offset: write_pos,
                size_class: 0xFF,
            };
            write_pos += 64;
            let mut data = vec![0u8; 32];
            data[0..4].copy_from_slice(&7u32.to_ne_bytes()); // FORK type
            data[8..12].copy_from_slice(&(i as u32).to_ne_bytes()); // pid
            region.write_event(&slot, &data);
        }

        region.sync().unwrap();

        // Verify the last event was written correctly at its fixed-64B offset
        let last_offset = base_offset + (num_events - 1) * 64;
        let mut verify_buf = vec![0u8; 32];
        let read = unsafe {
            libc::pread(
                fd,
                verify_buf.as_mut_ptr() as *mut libc::c_void,
                32,
                last_offset as libc::off_t,
            )
        };
        assert_eq!(read, 32);
        let pid = u32::from_ne_bytes(verify_buf[8..12].try_into().unwrap());
        assert_eq!(pid, (num_events - 1) as u32);
    }

    #[test]
    fn test_raw_event_region_batch_flush_noop() {
        use std::os::unix::io::AsRawFd;

        let base_offset: u64 = 0;
        let region_size: u64 = 4096;
        let tmpfile = create_prealloc_tempfile(base_offset + region_size);
        let fd = tmpfile.as_file().as_raw_fd();

        let mut region = TaskEventRegion::new(fd, base_offset, region_size).unwrap();

        // Write 3 events
        for i in 0..3u32 {
            let slot = SlotRef {
                offset: (i as u64) * 32,
                size_class: 0,
            };
            let mut data = vec![0u8; 32];
            data[0..4].copy_from_slice(&(i + 1).to_ne_bytes());
            region.write_event(&slot, &data);
        }

        // flush_batch is a no-op for mmap backend
        region.flush_batch().unwrap();
        region.sync().unwrap();

        // Verify all 3 events were written (mmap writes are immediate)
        for i in 0..3u32 {
            let mut buf = vec![0u8; 32];
            unsafe {
                libc::pread(
                    fd,
                    buf.as_mut_ptr() as *mut libc::c_void,
                    32,
                    (i as u64 * 32) as libc::off_t,
                );
            }
            let type_ = u32::from_ne_bytes(buf[0..4].try_into().unwrap());
            assert_eq!(type_, i + 1);
        }
    }

    #[test]
    fn test_raw_event_region_zero_initial_size() {
        use std::os::unix::io::AsRawFd;

        // When initial_size is 0, TaskEventRegion should auto-allocate DEFAULT_PREALLOC_CHUNK
        let tmpfile = tempfile::NamedTempFile::new().unwrap();
        let fd = tmpfile.as_file().as_raw_fd();

        let base_offset: u64 = 0;
        let mut region = TaskEventRegion::new(fd, base_offset, 0).unwrap();

        // Should be able to write events
        let slot = SlotRef {
            offset: 0,
            size_class: 0,
        };
        let data = vec![0xCD; 32];
        region.write_event(&slot, &data);
        region.sync().unwrap();

        // Verify
        let mut verify_buf = vec![0u8; 32];
        unsafe {
            libc::pread(
                fd,
                verify_buf.as_mut_ptr() as *mut libc::c_void,
                32,
                base_offset as libc::off_t,
            );
        }
        assert_eq!(&verify_buf[..32], &data[..32]);
    }

    #[test]
    fn test_raw_event_region_drop_unmaps() {
        use std::os::unix::io::AsRawFd;

        let base_offset: u64 = 0;
        let region_size: u64 = 4096;
        let tmpfile = create_prealloc_tempfile(base_offset + region_size);
        let fd = tmpfile.as_file().as_raw_fd();

        // Create and immediately drop — should not panic or leak
        let region = TaskEventRegion::new(fd, base_offset, region_size).unwrap();
        drop(region);
        // If we get here without SIGSEGV or panic, munmap worked correctly
    }

    #[test]
    fn test_slot_ref_slot_size() {
        // Dict-side SlotRef: size_class encodes nr-1, slot_size = 16 + 8·nr.
        assert_eq!(
            SlotRef {
                offset: 0,
                size_class: 0
            }
            .slot_size(),
            24
        ); // nr=1
        assert_eq!(
            SlotRef {
                offset: 0,
                size_class: 1
            }
            .slot_size(),
            32
        ); // nr=2
        assert_eq!(
            SlotRef {
                offset: 0,
                size_class: 9
            }
            .slot_size(),
            96
        ); // nr=10
        assert_eq!(
            SlotRef {
                offset: 0,
                size_class: 127
            }
            .slot_size(),
            1040
        ); // nr=128
        assert_eq!(
            SlotRef {
                offset: 0,
                size_class: 0xFF
            }
            .slot_size(),
            0
        ); // oversized
    }

    // --- madvise(MADV_DONTNEED) RSS release watermark tests ---

    #[test]
    fn test_madvise_watermark_short_writes_do_not_trigger() {
        use std::os::unix::io::AsRawFd;

        // Region large enough to host several strides.
        let base_offset: u64 = 0;
        let region_size: u64 = 16 * MADVISE_STRIDE;
        let tmpfile = create_prealloc_tempfile(region_size);
        let fd = tmpfile.as_file().as_raw_fd();
        let mut region = TaskEventRegion::new(fd, base_offset, region_size).unwrap();
        let mut write_pos: u64 = 0;

        // Write a handful of 64-B slots — far less than one stride (64 KiB).
        // madvised_up_to must stay at 0 throughout.
        for _ in 0..16 {
            let s = SlotRef {
                offset: write_pos,
                size_class: 0xFF,
            };
            write_pos += 64;
            let bytes = vec![0xAAu8; 64];
            region.write_event(&s, &bytes);
            assert_eq!(region.madvised_up_to, 0);
        }
    }

    #[test]
    fn test_madvise_watermark_advances_in_stride_steps() {
        use std::os::unix::io::AsRawFd;

        let base_offset: u64 = 0;
        let region_size: u64 = 16 * MADVISE_STRIDE;
        let tmpfile = create_prealloc_tempfile(region_size);
        let fd = tmpfile.as_file().as_raw_fd();
        let mut region = TaskEventRegion::new(fd, base_offset, region_size).unwrap();
        let mut write_pos: u64 = 0;

        // Write straight past 3 strides — by the time the write front
        // sits at 3·STRIDE, we must have advised roughly the first
        // (3·STRIDE − cushion) worth of pages, i.e. at least 1·STRIDE.
        let total_bytes = 3 * MADVISE_STRIDE as usize;
        let slot_size = 64usize;
        let n_slots = total_bytes / slot_size;
        let bytes = vec![0xBBu8; slot_size];
        for _ in 0..n_slots {
            let s = SlotRef {
                offset: write_pos,
                size_class: 0xFF,
            };
            write_pos += 64;
            region.write_event(&s, &bytes);
        }
        // Front at 3·STRIDE ⇒ cushion 1·STRIDE ⇒ advise up to 2·STRIDE.
        assert!(
            region.madvised_up_to >= MADVISE_STRIDE,
            "expected at least one full stride advised, got {}",
            region.madvised_up_to
        );
        assert!(
            region.madvised_up_to < 3 * MADVISE_STRIDE,
            "advised watermark {} must stay behind the write front {}",
            region.madvised_up_to,
            total_bytes
        );
        // The watermark follows runtime system-page boundaries.
        let page = crate::daemon::mapping::page_size().unwrap() as u64;
        assert_eq!((base_offset + region.madvised_up_to) % page, 0);
    }

    #[test]
    fn test_madvise_watermark_monotonic_under_slot_reuse() {
        use std::os::unix::io::AsRawFd;

        let base_offset: u64 = 0;
        let region_size: u64 = 16 * MADVISE_STRIDE;
        let tmpfile = create_prealloc_tempfile(region_size);
        let fd = tmpfile.as_file().as_raw_fd();
        let mut region = TaskEventRegion::new(fd, base_offset, region_size).unwrap();
        let mut write_pos: u64 = 0;

        // Phase 1: push the write front past 3 strides to prime the watermark.
        let slot_size = 64usize;
        let n_slots = (3 * MADVISE_STRIDE as usize) / slot_size;
        let bytes = vec![0xCCu8; slot_size];
        let mut all_slots = Vec::with_capacity(n_slots);
        for _ in 0..n_slots {
            let s = SlotRef {
                offset: write_pos,
                size_class: 0xFF,
            };
            write_pos += 64;
            region.write_event(&s, &bytes);
            all_slots.push(s);
        }
        let wm_after_fresh = region.madvised_up_to;
        assert!(wm_after_fresh > 0);

        // Phase 2: re-write the first 100 slots. Writes now target offsets
        // BELOW the watermark — they must not advance or rewind it.
        for reused in all_slots.iter().take(100) {
            // Reused offsets sit in the already-advised range.
            assert!(reused.offset < wm_after_fresh);
            let reused = SlotRef {
                offset: reused.offset,
                size_class: 0xFF,
            };
            region.write_event(&reused, &bytes);
        }
        assert_eq!(
            region.madvised_up_to, wm_after_fresh,
            "watermark rewound or advanced on slot reuse"
        );
    }

    // --- ExactDictFreeList tests ---

    #[test]
    fn test_exact_slot_size_of() {
        // New layout: slot_size = 16 + 8·nr (no padding — magic(4) + nr(4) +
        // fingerprint(8) + ips(8·nr) is already 8-byte aligned).
        assert_eq!(ExactDictFreeList::slot_size_of(1), 24);
        assert_eq!(ExactDictFreeList::slot_size_of(2), 32);
        assert_eq!(ExactDictFreeList::slot_size_of(10), 96);
        assert_eq!(ExactDictFreeList::slot_size_of(64), 528);
        assert_eq!(ExactDictFreeList::slot_size_of(127), 1032);
        assert_eq!(ExactDictFreeList::slot_size_of(128), 1040);
    }

    #[test]
    fn test_exact_nr_from_size() {
        // Legal sizes: 16 + 8·nr for nr in 1..=128
        assert_eq!(ExactDictFreeList::nr_from_size(24), Some(1));
        assert_eq!(ExactDictFreeList::nr_from_size(32), Some(2));
        assert_eq!(ExactDictFreeList::nr_from_size(96), Some(10));
        assert_eq!(ExactDictFreeList::nr_from_size(528), Some(64));
        assert_eq!(ExactDictFreeList::nr_from_size(1032), Some(127));
        assert_eq!(ExactDictFreeList::nr_from_size(1040), Some(128));

        // 104 is also legal: (104-16)/8 = 11, so nr=11.
        assert_eq!(ExactDictFreeList::nr_from_size(104), Some(11));

        // Illegal sizes: wrong mod-8 residue, out of range, or too small.
        assert_eq!(ExactDictFreeList::nr_from_size(0), None);
        assert_eq!(ExactDictFreeList::nr_from_size(17), None); // (17-16)=1, not divisible by 8
        assert_eq!(ExactDictFreeList::nr_from_size(23), None); // below minimum (24)
        assert_eq!(ExactDictFreeList::nr_from_size(103), None); // (103-16)=87, not divisible by 8
        assert_eq!(ExactDictFreeList::nr_from_size(1048), None); // nr=129 > DICT_MAX_NR
        assert_eq!(ExactDictFreeList::nr_from_size(10240), None); // nr=1278 > DICT_MAX_NR
    }

    #[test]
    fn test_exact_alloc_free_reuse() {
        let mut fl = ExactDictFreeList::new();

        // Allocate for nr in {1, 2, 64, 127, 128}, record offsets,
        // free them, reallocate — offsets must be reused.
        for &nr in &[1usize, 2, 64, 127, 128] {
            let entry_size = 16 + 8 * nr;
            let slot1 = fl.alloc(entry_size);
            assert_eq!(
                slot1.size_class as usize,
                nr - 1,
                "slot for nr={} should carry size_class={}",
                nr,
                nr - 1
            );
            // Offset must be 8-byte aligned
            assert_eq!(
                slot1.offset % 8,
                0,
                "offset {} must be 8-byte aligned",
                slot1.offset
            );

            let offset_before = slot1.offset;
            fl.free(slot1);
            assert_eq!(fl.free_count(nr), 1);

            let slot2 = fl.alloc(entry_size);
            assert_eq!(
                slot2.offset, offset_before,
                "free→alloc must reuse the same offset for nr={}",
                nr
            );
            assert_eq!(slot2.size_class as usize, nr - 1);
            assert_eq!(fl.free_count(nr), 0);
        }
    }

    #[test]
    fn test_exact_separate_buckets() {
        // A slot freed in bucket nr=A must NOT be reused by alloc for nr=B.
        let mut fl = ExactDictFreeList::new();

        let s_nr5 = fl.alloc(16 + 8 * 5); // bucket 4
        let s_nr10 = fl.alloc(16 + 8 * 10); // bucket 9
        fl.free(s_nr5);

        // alloc for nr=10 must not return s_nr5's offset
        let s_nr10_again = fl.alloc(16 + 8 * 10);
        assert_ne!(s_nr10_again.offset, s_nr5.offset);
        assert_eq!(s_nr10_again.size_class, 9);

        // alloc for nr=5 reuses the freed slot
        let s_nr5_reuse = fl.alloc(16 + 8 * 5);
        assert_eq!(s_nr5_reuse.offset, s_nr5.offset);

        // s_nr10's bucket is still untouched (one slot in use, none free)
        assert_eq!(fl.free_count(10), 0);
        // Ensure we referenced it so the binding isn't unused
        let _ = s_nr10;
    }

    #[test]
    fn test_exact_oversized_fallback() {
        let mut fl = ExactDictFreeList::new();

        // Illegal entry size → oversized path
        let slot = fl.alloc(10240);
        assert_eq!(slot.size_class, 0xFF);

        // free on oversized is a no-op; no bucket accumulates a slot
        fl.free(slot);
        assert_eq!(fl.total_free_slots(), 0);

        // Another oversized alloc advances write_pos past the first one
        let slot2 = fl.alloc(10240);
        assert_ne!(slot2.offset, slot.offset);
        assert_eq!(slot2.size_class, 0xFF);
    }

    #[test]
    fn test_exact_write_pos_tracks_allocations() {
        let mut fl = ExactDictFreeList::new();
        assert_eq!(fl.write_pos(), 0);

        fl.alloc(16 + 8); // nr=1  slot_size=24
        assert_eq!(fl.write_pos(), 24);

        fl.alloc(16 + 8 * 128); // nr=128 slot_size=1040
        assert_eq!(fl.write_pos(), 24 + 1040);
    }

    #[test]
    fn test_exact_total_free_slots() {
        let mut fl = ExactDictFreeList::new();

        let s1 = fl.alloc(16 + 8 * 5);
        let s2 = fl.alloc(16 + 8 * 5);
        let s3 = fl.alloc(16 + 8 * 100);

        assert_eq!(fl.total_free_slots(), 0);

        fl.free(s1);
        fl.free(s2);
        fl.free(s3);

        assert_eq!(fl.total_free_slots(), 3);
        assert_eq!(fl.free_count(5), 2);
        assert_eq!(fl.free_count(100), 1);
        assert_eq!(fl.free_count(42), 0); // untouched bucket
        assert_eq!(fl.free_count(0), 0); // out of range
        assert_eq!(fl.free_count(129), 0); // out of range
    }

    /// Mirrors the replacement path in `dict_writer::process_dict_write`:
    ///
    ///   1. alloc(entry_size_old) → record (offset, size)
    ///   2. on replacement: ExactDictFreeList::nr_from_size(size) → reconstruct
    ///      SlotRef and free it back to bucket[nr-1].
    ///   3. next alloc for the same nr must reuse that offset.
    ///
    /// This is the requirement-3 end-to-end contract without pulling in the
    /// real `process_dict_write` (which depends on mmap-backed
    /// `HeaderStatsWriter` — too heavy for a pure unit test).
    #[test]
    fn test_exact_replacement_path_recycles_old_slot() {
        let mut fl = ExactDictFreeList::new();

        // First write: nr=7 → entry_size = 16 + 56 = 72
        let entry_size_old = 16 + 8 * 7;
        let slot_old = fl.alloc(entry_size_old);
        let recorded_offset = slot_old.offset;
        let recorded_size = entry_size_old as u32; // what dict_writer stores in DiskSlotInfo

        // Second write for the same fingerprint happens to also have nr=7
        // (or any nr — we want to ensure bucket[nr-1] is correctly recycled).
        // Simulate `process_dict_write` replacement:
        let reconstructed = match ExactDictFreeList::nr_from_size(recorded_size as usize) {
            Some(old_nr) => SlotRef {
                offset: recorded_offset,
                size_class: (old_nr - 1) as u8,
            },
            None => SlotRef {
                offset: recorded_offset,
                size_class: 0xFF,
            },
        };
        assert_eq!(reconstructed.size_class, 6, "nr=7 → bucket 6");
        fl.free(reconstructed);
        assert_eq!(fl.free_count(7), 1);

        // Next alloc for the same nr reuses the recycled offset — offset must NOT advance.
        let slot_new = fl.alloc(entry_size_old);
        assert_eq!(
            slot_new.offset, recorded_offset,
            "replacement path must reuse the old offset"
        );
        assert_eq!(fl.free_count(7), 0);
    }

    /// Replacement path with a corrupt / non-canonical DiskSlotInfo.size:
    /// the free-list must not pollute any exact bucket; it accepts the
    /// 0xFF sentinel and silently drops the slot (see requirement 3.2).
    #[test]
    fn test_exact_replacement_path_invalid_size_falls_back() {
        let mut fl = ExactDictFreeList::new();

        // Pretend a corrupt DiskSlotInfo recorded size=99 (not 16+8·nr).
        let corrupt_size: u32 = 99;
        let corrupt_offset: u64 = 4096;

        let reconstructed = match ExactDictFreeList::nr_from_size(corrupt_size as usize) {
            Some(old_nr) => SlotRef {
                offset: corrupt_offset,
                size_class: (old_nr - 1) as u8,
            },
            None => SlotRef {
                offset: corrupt_offset,
                size_class: 0xFF,
            },
        };
        assert_eq!(reconstructed.size_class, 0xFF);

        fl.free(reconstructed);
        // No bucket is polluted.
        assert_eq!(fl.total_free_slots(), 0);
        for nr in 1..=DICT_MAX_NR {
            assert_eq!(fl.free_count(nr), 0, "bucket {} must be clean", nr);
        }
    }

    // -------------------------------------------------------------------------
    // BucketFreeList capacity_limit tests
    // -------------------------------------------------------------------------

    /// Each ExactDict slot for nr=1 is 24 bytes. A capacity of exactly 48 bytes
    /// should allow exactly two allocations and then return None.
    #[test]
    fn bucket_free_list_capacity_limit_blocks_growth() {
        let entry_size = ExactDictFreeList::slot_size_of(1); // 24 bytes (nr=1)
        let mut fl = ExactDictFreeList::with_write_pos_and_capacity(0, 48);

        let s1 = fl.try_alloc(entry_size);
        assert!(s1.is_some(), "first alloc should succeed");

        let s2 = fl.try_alloc(entry_size);
        assert!(s2.is_some(), "second alloc should succeed");

        let s3 = fl.try_alloc(entry_size);
        assert!(s3.is_none(), "third alloc should be blocked by capacity");

        assert_eq!(fl.write_pos(), 48);
    }

    /// Once capacity is hit, freeing a slot and re-allocating it must succeed
    /// because reuse never advances write_pos.
    #[test]
    fn bucket_free_list_free_slot_bypasses_capacity() {
        let entry_size = ExactDictFreeList::slot_size_of(1); // 24 bytes (nr=1)
        let mut fl = ExactDictFreeList::with_write_pos_and_capacity(0, 24);

        let slot = fl.try_alloc(entry_size).expect("first alloc must succeed");
        assert!(
            fl.try_alloc(entry_size).is_none(),
            "capacity should be exhausted"
        );

        // Return the slot; the recycled offset must be reusable.
        fl.free(slot);
        let reused = fl.try_alloc(entry_size);
        assert!(reused.is_some(), "recycled slot must bypass capacity check");
        // write_pos must not have moved
        assert_eq!(fl.write_pos(), 24);
    }

    /// capacity_limit == 0 means unlimited: we should be able to allocate
    /// many slots without hitting any ceiling.
    #[test]
    fn bucket_free_list_zero_capacity_means_unlimited() {
        let entry_size = ExactDictFreeList::slot_size_of(1); // 24 bytes (nr=1)
        let mut fl = ExactDictFreeList::with_write_pos_and_capacity(0, 0);

        for i in 0..1000u64 {
            let slot = fl.try_alloc(entry_size);
            assert!(
                slot.is_some(),
                "alloc {i} should succeed with unlimited capacity"
            );
        }
        assert_eq!(fl.write_pos(), 24 * 1000);
    }

    // -------------------------------------------------------------------------
    // MetadataRingAllocator tests
    // -------------------------------------------------------------------------

    #[test]
    fn metadata_ring_alloc_advances_cursor() {
        let mut ring = MetadataRingAllocator::new(1024, 0);
        let r = ring.allocate(72).expect("first alloc fits");
        assert_eq!(r.offset, 0);
        assert!(!r.wrapped);
        assert_eq!(ring.write_pos(), 72);
        assert_eq!(ring.wrap_count(), 0);
        assert_eq!(ring.used_bytes(), 72);

        let r2 = ring.allocate(40).expect("second alloc fits");
        assert_eq!(r2.offset, 72);
        assert!(!r2.wrapped);
        assert_eq!(ring.write_pos(), 112);
    }

    #[test]
    fn metadata_ring_wraps_when_tail_too_small() {
        // Region size 100, two 60-byte allocs: the second cannot fit in the
        // tail and must wrap to offset 0.
        let mut ring = MetadataRingAllocator::new(100, 0);
        let r1 = ring.allocate(60).expect("first alloc fits");
        assert_eq!(r1.offset, 0);
        assert!(!r1.wrapped);

        let r2 = ring.allocate(60).expect("second alloc must wrap");
        assert_eq!(r2.offset, 0, "wrap must reset write_pos to 0");
        assert!(r2.wrapped);
        assert_eq!(ring.wrap_count(), 1);
        assert_eq!(ring.write_pos(), 60);
        // After wrap, the ring is treated as fully populated.
        assert_eq!(ring.used_bytes(), 100);
    }

    #[test]
    fn metadata_ring_rejects_oversize_entry() {
        let mut ring = MetadataRingAllocator::new(64, 0);
        assert!(
            ring.allocate(0).is_none(),
            "zero-size entry must be rejected"
        );
        assert!(
            ring.allocate(65).is_none(),
            "entry larger than region must be rejected"
        );
        assert_eq!(ring.write_pos(), 0);
        assert_eq!(ring.wrap_count(), 0);
        // Boundary: exactly region_size is allowed.
        let r = ring
            .allocate(64)
            .expect("entry exactly fitting region size is allowed");
        assert_eq!(r.offset, 0);
        assert_eq!(ring.write_pos(), 64);
    }

    #[test]
    fn metadata_ring_initial_write_pos_clamps_when_out_of_range() {
        let ring = MetadataRingAllocator::new(128, 999);
        assert_eq!(
            ring.write_pos(),
            0,
            "out-of-range initial write_pos must clamp to 0"
        );
    }

    #[test]
    fn metadata_ring_wrap_count_accumulates_across_wraps() {
        let mut ring = MetadataRingAllocator::new(80, 0);
        // 40-byte entries; ring fits two of them with no slack.
        for _ in 0..2 {
            let r = ring.allocate(40).expect("first two allocs fit");
            assert!(!r.wrapped);
        }
        assert_eq!(ring.wrap_count(), 0);

        // Third alloc wraps.
        let r = ring.allocate(40).expect("third alloc wraps");
        assert!(r.wrapped);
        assert_eq!(r.offset, 0);
        assert_eq!(ring.wrap_count(), 1);

        // Fourth alloc fits without wrapping again (write_pos is now 40).
        let r = ring.allocate(40).expect("fourth alloc fits in new lap");
        assert!(!r.wrapped);
        assert_eq!(ring.wrap_count(), 1);

        // Fifth alloc wraps again.
        let r = ring.allocate(40).expect("fifth alloc wraps");
        assert!(r.wrapped);
        assert_eq!(ring.wrap_count(), 2);
    }

    // --- RingChunkReleaser tests ---

    #[test]
    fn ring_chunk_releaser_rejects_invalid_geometry() {
        assert!(RingChunkReleaser::new(0, 4096).is_none());
        assert!(RingChunkReleaser::new(2048, 0).is_none());
        assert!(
            RingChunkReleaser::new(2048, 3000).is_none(),
            "ring_bytes must be a multiple of chunk_bytes",
        );
        assert!(RingChunkReleaser::new(2048, 2048).is_some());
        assert!(RingChunkReleaser::new(2048, 8192).is_some());
    }

    #[test]
    fn ring_chunk_releaser_emits_request_on_each_chunk_boundary() {
        let mut r = RingChunkReleaser::new(1024, 4096).unwrap();

        assert_eq!(r.advance(512), None);
        assert_eq!(r.advance(1023), None);

        let req = r.advance(1024).expect("crossing first boundary releases");
        assert_eq!(
            req,
            ChunkReleaseRequest {
                byte_offset: 0,
                len: 1024
            }
        );
        assert_eq!(r.released_up_to(), 1024);

        // No new boundary until cursor reaches 2048.
        assert_eq!(r.advance(2047), None);
        let req = r.advance(2048).expect("crossing second boundary releases");
        assert_eq!(
            req,
            ChunkReleaseRequest {
                byte_offset: 1024,
                len: 1024
            }
        );
    }

    #[test]
    fn ring_chunk_releaser_wraps_offset_without_straddling_boundary() {
        // Ring = 4 chunks of 1 KiB.
        let mut r = RingChunkReleaser::new(1024, 4096).unwrap();
        for chunk_idx in 0..4 {
            let cursor = (chunk_idx + 1) * 1024;
            let req = r.advance(cursor).expect("each chunk boundary releases");
            assert_eq!(req.byte_offset, (chunk_idx as usize) * 1024);
            assert_eq!(req.len, 1024);
        }

        // 5th chunk: offset must wrap back to 0, never produce 4096.
        let req = r.advance(5 * 1024).expect("post-wrap chunk releases");
        assert_eq!(req.byte_offset, 0, "offset must wrap to ring start");
        assert_eq!(req.len, 1024);

        // 6th chunk: offset = 1024.
        let req = r.advance(6 * 1024).unwrap();
        assert_eq!(req.byte_offset, 1024);
    }

    #[test]
    fn ring_chunk_releaser_ignores_backwards_cursor() {
        let mut r = RingChunkReleaser::new(1024, 4096).unwrap();
        assert!(r.advance(2048).is_some());
        // Backwards advance is silently ignored; no spurious release.
        assert_eq!(r.advance(1500), None);
        assert_eq!(r.released_up_to(), 1024);
    }
}
