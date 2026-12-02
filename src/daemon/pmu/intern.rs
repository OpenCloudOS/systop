// MMAP filename interning support for the v8 .pmu format.
//
// This module implements a single-writer intern table used by the
// Systop Writer to deduplicate MMAP record filenames on disk:
//
// `SharedFilenameDict` — interns MMAP filename byte strings.
//   Key: 64-bit FxHash of `filename_bytes` (including trailing NUL).
//   Value: `DiskSlotInfo` pointing to the persisted `FNAM` entry.
//
// ## Concurrency model
//
// The intern table is **owned exclusively by the Systop Writer thread**, i.e. the
// same thread that drains the task-tracking ring and serializes MMAP/FORK/
// EXIT/COMM records. No cross-thread access is required or allowed, so the
// map is a plain `DictFxHashMap` + `Vec` collision chain with no atomics
// or locks on the hot path.
//
// ## Hash collision handling
//
// For each fingerprint we maintain an optional collision chain of
// `(original_bytes, DiskSlotInfo)` pairs. On lookup we first try `inner`
// (single-entry fast path, ~99.9999% of traffic); on a primary slot
// byte-wise mismatch we scan the chain. On a full miss we add a fresh
// intern entry (to the chain for the primary key; as primary entry if
// `inner` was empty).
//
// ## On-disk layouts
//
// See [`FILENAME_MAGIC`] in `allocator.rs` for the authoritative byte
// layout. `serialize_filename_entry` below is the sole serializer.

use std::hash::Hasher;

use rustc_hash::FxHasher;

use super::allocator::FILENAME_MAGIC;
use super::core::pipeline::{DictFxHashMap, DiskSlotInfo};

pub(crate) const EVICTED_SLOT_OFFSET: u64 = u64::MAX;

// ============================================================================
// SlotHandle — stored disk slot wrapper
// ============================================================================

#[derive(Debug, Clone)]
pub(crate) struct SlotHandle {
    offset: u64,
    size: u32,
}

impl SlotHandle {
    #[inline]
    pub(crate) fn from_slot(slot: DiskSlotInfo) -> Self {
        Self {
            offset: slot.offset,
            size: slot.size,
        }
    }

    #[inline]
    pub(crate) fn snapshot(&self) -> DiskSlotInfo {
        DiskSlotInfo {
            offset: self.offset,
            size: self.size,
        }
    }

    #[inline]
    fn is_evicted(&self) -> bool {
        self.offset == EVICTED_SLOT_OFFSET
    }
}

// ============================================================================
// Fingerprint helper
// ============================================================================

/// Compute the 64-bit FxHash fingerprint of a filename byte string.
///
/// The caller passes the **payload bytes that will be written to disk**,
/// i.e. the NUL-terminated filename (no alignment padding). Both the
/// writer (for `get_or_intern_filename`) and the reader (for
/// byte-wise collision verification) must use this exact function.
#[inline]
pub fn filename_fingerprint(bytes: &[u8]) -> u64 {
    let mut h = FxHasher::default();
    h.write(bytes);
    h.finish()
}

// ============================================================================
// SharedFilenameDict
// ============================================================================

/// Outcome of a `get_or_intern_*` call.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InternOutcome {
    /// Fingerprint was already present; no intern entry must be written.
    Hit,
    /// Fingerprint is new (either primary or collision-chain slot).
    /// Caller **must** serialize and persist the intern entry, then call
    /// `record_filename_slot` to publish the disk location back to the
    /// intern table.
    Insert,
}

/// Single-writer MMAP filename intern table.
///
/// See module-level docs for concurrency and collision semantics.
#[derive(Default, Clone)]
pub struct SharedFilenameDict {
    /// Primary entry per fingerprint. Populated after the Systop Writer
    /// has persisted the `FNAM` slot on disk.
    inner: DictFxHashMap<FilenameEntry>,
    /// Sparse collision chain, only allocated for fingerprints that
    /// have actually collided. Expected to be empty in practice.
    collision: DictFxHashMap<Vec<FilenameEntry>>,
}

#[derive(Debug, Clone)]
struct FilenameEntry {
    /// The exact filename bytes (including trailing NUL) that generated
    /// this fingerprint. Kept in memory so byte-wise collision detection
    /// never needs to touch the mmap'd task event region.
    bytes: Vec<u8>,
    slot: SlotHandle,
}

impl SharedFilenameDict {
    pub fn new() -> Self {
        Self::default()
    }

    /// Number of unique filenames currently interned (primary + collision).
    pub fn len(&self) -> usize {
        self.inner.len() + self.collision.values().map(|v| v.len()).sum::<usize>()
    }

    pub fn is_empty(&self) -> bool {
        self.inner.is_empty()
    }

    /// Look up `bytes` in the intern table.
    ///
    /// Returns `(filename_fp, InternOutcome, existing_slot_or_none)`:
    /// - `Hit`: second field holds `Some(DiskSlotInfo)` — reuse directly.
    /// - `Insert`: second field is `None` — caller must persist the entry
    ///   and call `record` before writing a compact MMAP record that
    ///   references it.
    pub fn lookup(&self, bytes: &[u8]) -> (u64, InternOutcome, Option<DiskSlotInfo>) {
        let fp = filename_fingerprint(bytes);

        if let Some(entry) = self.inner.get(&fp) {
            if entry.bytes.as_slice() == bytes {
                if entry.slot.is_evicted() {
                    return (fp, InternOutcome::Insert, None);
                }
                return (fp, InternOutcome::Hit, Some(entry.slot.snapshot()));
            }
            // Fingerprint matches but content differs — collision.
            if let Some(chain) = self.collision.get(&fp) {
                for e in chain {
                    if e.bytes.as_slice() == bytes {
                        if e.slot.is_evicted() {
                            return (fp, InternOutcome::Insert, None);
                        }
                        return (fp, InternOutcome::Hit, Some(e.slot.snapshot()));
                    }
                }
            }
            return (fp, InternOutcome::Insert, None);
        }

        (fp, InternOutcome::Insert, None)
    }

    /// Publish the disk location of a freshly persisted `FNAM` entry.
    ///
    /// Must be called with the exact same `bytes` passed to `lookup`
    /// (so the collision-detection byte buffer is consistent).
    pub fn record(&mut self, filename_fp: u64, bytes: &[u8], slot: DiskSlotInfo) {
        let handle = SlotHandle::from_slot(slot);
        self.record_handle(filename_fp, bytes, handle);
    }

    /// Drop every interned entry. Used by `MetadataDict::rebuild_from_rings`
    /// before a fresh scan re-populates the table.
    pub fn clear(&mut self) {
        self.inner.clear();
        self.collision.clear();
    }

    /// Force the primary fingerprint slot to `(bytes, slot)`, bypassing the
    /// Hit/Insert collision protocol. Intended for the daemon-startup
    /// `MetadataDict::rebuild_from_rings` path, where each ring scan
    /// observation is authoritative and a later occurrence of the same
    /// fingerprint must overwrite the earlier slot offset.
    pub(crate) fn force_record_primary(
        &mut self,
        filename_fp: u64,
        bytes: &[u8],
        slot: DiskSlotInfo,
    ) {
        self.inner.insert(
            filename_fp,
            FilenameEntry {
                bytes: bytes.to_vec(),
                slot: SlotHandle::from_slot(slot),
            },
        );
    }

    /// Shared helper: insert a `FilenameEntry` into the primary or
    /// collision chain based on whether the primary fingerprint slot
    /// is already occupied.
    fn record_handle(&mut self, filename_fp: u64, bytes: &[u8], slot: SlotHandle) {
        if let Some(existing) = self.inner.get_mut(&filename_fp) {
            if existing.bytes.as_slice() == bytes && existing.slot.is_evicted() {
                existing.slot = slot;
                return;
            }
            // Primary slot already occupied — we are resolving a collision.
            debug_assert!(
                existing.bytes.as_slice() != bytes,
                "record called for a filename that is already primary-interned \
                 (fp={:#x}); caller must check InternOutcome::Hit first",
                filename_fp,
            );
            self.collision
                .entry(filename_fp)
                .or_default()
                .push(FilenameEntry {
                    bytes: bytes.to_vec(),
                    slot,
                });
        } else {
            self.inner.insert(
                filename_fp,
                FilenameEntry {
                    bytes: bytes.to_vec(),
                    slot,
                },
            );
        }
    }
}

// ============================================================================
// Disk serialization
// ============================================================================

/// Serialize a filename intern entry to bytes:
/// `[magic:u32 FNAM][len:u32][filename_fp:u64][bytes:len][pad to 8B]`.
///
/// Returns a `Vec<u8>` whose length is exactly `align8(16 + bytes.len())`.
pub fn serialize_filename_entry(filename_fp: u64, bytes: &[u8]) -> Vec<u8> {
    let len = bytes.len();
    // align8(16 + len)
    let total = (16 + len + 7) & !7;
    let mut buf = vec![0u8; total];
    buf[0..4].copy_from_slice(&FILENAME_MAGIC.to_ne_bytes());
    buf[4..8].copy_from_slice(&(len as u32).to_ne_bytes());
    buf[8..16].copy_from_slice(&filename_fp.to_ne_bytes());
    buf[16..16 + len].copy_from_slice(bytes);
    buf
}

/// Parse a `FNAM` entry and return `(filename_fp, payload_bytes, total_entry_size)`.
///
/// `payload_bytes` borrows the filename bytes (length `len`, including the
/// trailing NUL that the writer included). `total_entry_size` is the
/// 8-byte-aligned total size on disk (`align8(16 + len)`).
pub fn parse_filename_entry(bytes: &[u8]) -> Option<(u64, &[u8], usize)> {
    if bytes.len() < 16 {
        return None;
    }
    let magic = u32::from_ne_bytes(bytes[0..4].try_into().ok()?);
    if magic != FILENAME_MAGIC {
        return None;
    }
    let len = u32::from_ne_bytes(bytes[4..8].try_into().ok()?) as usize;
    let filename_fp = u64::from_ne_bytes(bytes[8..16].try_into().ok()?);
    let total = (16 + len + 7) & !7;
    if bytes.len() < 16 + len {
        return None;
    }
    Some((filename_fp, &bytes[16..16 + len], total))
}

// ============================================================================
// Tests
// ============================================================================

#[cfg(test)]
mod tests {
    use super::*;

    fn dummy_slot(offset: u64, size: u32) -> DiskSlotInfo {
        DiskSlotInfo { offset, size }
    }

    #[test]
    fn filename_dict_miss_then_hit() {
        let mut dict = SharedFilenameDict::new();
        let b = b"/usr/lib/libc.so.6\0";

        let (fp1, outcome1, existing) = dict.lookup(b);
        assert_eq!(outcome1, InternOutcome::Insert);
        assert!(existing.is_none());

        dict.record(fp1, b, dummy_slot(128, 40));

        let (fp2, outcome2, existing2) = dict.lookup(b);
        assert_eq!(fp1, fp2);
        assert_eq!(outcome2, InternOutcome::Hit);
        assert_eq!(existing2.unwrap().offset, 128);
        assert_eq!(existing2.unwrap().size, 40);

        assert_eq!(dict.len(), 1);
    }

    #[test]
    fn filename_dict_different_strings_independent_entries() {
        let mut dict = SharedFilenameDict::new();
        let a = b"/lib/libc.so.6\0";
        let b = b"/lib/libm.so.6\0";

        let (fp_a, _, _) = dict.lookup(a);
        dict.record(fp_a, a, dummy_slot(0, 24));

        let (fp_b, outcome, _) = dict.lookup(b);
        assert_eq!(outcome, InternOutcome::Insert);
        assert_ne!(
            fp_a, fp_b,
            "different filenames must produce different fingerprints"
        );
        dict.record(fp_b, b, dummy_slot(24, 24));

        assert_eq!(dict.len(), 2);
    }

    #[test]
    fn filename_dict_handles_injected_collision() {
        let mut dict = SharedFilenameDict::new();
        let a = b"alpha\0";
        let b = b"beta-collides\0";
        let fake_fp: u64 = 0xDEAD_BEEF_CAFE_BABE;

        dict.record(fake_fp, a, dummy_slot(0, 16));
        dict.record(fake_fp, b, dummy_slot(16, 24));

        assert_eq!(dict.len(), 2);
    }

    #[test]
    fn filename_entry_serialization_layout() {
        let name = b"/bin/ls\0";
        let fp: u64 = 0x0123_4567_89AB_CDEF;
        let buf = serialize_filename_entry(fp, name);

        // align8(16 + 8) == 24
        assert_eq!(buf.len(), 24);
        assert_eq!(&buf[0..4], &FILENAME_MAGIC.to_ne_bytes());
        let len = u32::from_ne_bytes(buf[4..8].try_into().unwrap());
        assert_eq!(len as usize, name.len());
        let fp_out = u64::from_ne_bytes(buf[8..16].try_into().unwrap());
        assert_eq!(fp_out, fp);
        assert_eq!(&buf[16..24], name);

        let (fp_parsed, payload, total) = parse_filename_entry(&buf).unwrap();
        assert_eq!(fp_parsed, fp);
        assert_eq!(payload, name);
        assert_eq!(total, buf.len());
    }

    #[test]
    fn filename_entry_padding_preserved() {
        // len=1 → header(16) + 1 + pad(7) = 24
        let buf = serialize_filename_entry(0xDEAD, b"x");
        assert_eq!(buf.len(), 24);
        assert_eq!(buf[17..24], [0u8; 7]);
    }
}
