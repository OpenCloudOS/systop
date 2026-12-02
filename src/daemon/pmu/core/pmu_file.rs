// PMU file format: fixed-size pre-allocated regions.
//
// Main file (.pmu) layout:
//   [PmuFileHeader]
//   [PMU Ring Buffer (NUMA 0): ring_buffer_size_mb * 1MB]
//   [PMU Ring Buffer (NUMA 1): ring_buffer_size_mb * 1MB]
//   [...]
//   [Task Event Region / TaskEventIndex]
//   [Callchain dict hash + data region]
//   [Metadata template ring + filename ring]
//
// Ring buffers overwrite oldest data. Callchain dict uses fingerprint-based
// dedup via SharedDictMap + Dict Writer. Metadata template/filename rings
// overwrite oldest entries on wrap; readers fall back to fingerprint
// validation. Systop Writer and Dict Writer both persist their data into
// dedicated regions inside the `.pmu` file.

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use super::super::allocator::{DICT_ENTRY_MAGIC, FILENAME_MAGIC};
use super::super::perf::MAX_CALLCHAIN_DEPTH;

// ============================================================================
// Constants
// ============================================================================

/// Magic bytes for the new .pmu file format
pub const PMU_MAGIC: &[u8; 8] = b"SYSTOPMU";

/// Format version.
///
/// Current format: callchain and metadata dict entries are embedded in
/// dedicated `.pmu` regions alongside ring buffers and task metadata.
///
pub const PMU_FORMAT_VERSION: u32 = 20;
pub const PMU_MIN_SUPPORTED_FORMAT_VERSION: u32 = 19;

/// Default bounded callchain dict data region size inside `.pmu`.
pub const DEFAULT_PMU_CALLCHAIN_DICT_REGION_MB: u64 = 512;

/// Default bounded metadata filename ring size inside `.pmu`.
pub const DEFAULT_PMU_METADATA_FILENAME_RING_MB: u64 = 4;

/// Flag: callchain dictionary deduplication is enabled
pub const PMU_FLAG_CALLCHAIN_DICT: u32 = 0x1;

/// Flag: period mode (fixed event count interval) instead of frequency mode.
/// When set, the `sample_freq` field in PmuFileHeader stores the period value.
pub const PMU_FLAG_PERIOD_MODE: u32 = 0x4;

/// Flag: task events (FORK/EXIT/COMM/MMAP/MMAP2) are stored in a dedicated region.
/// When set, `task_event_offset` and `task_event_size` in the header are valid.
pub const PMU_FLAG_RAW_EVENTS: u32 = 0x8;

/// Flag: scheduler timeline events share the sample ring.
pub const PMU_FLAG_TIMELINE: u32 = 1 << 4;

/// Maximum number of NUMA nodes supported in the file header.
/// Each NUMA node has its own ring buffer region with head/tail tracked in header.
pub const MAX_NUMA_NODES: usize = 16;

/// Default ring buffer size per NUMA node in MB
pub const DEFAULT_RING_BUFFER_SIZE_MB: u64 = 64;

/// Sentinel value: dict is full and callchain is written inline.
/// Reader detects this and reads inline callchain data following the sentinel.
pub const DICT_ID_INLINE: u32 = u32::MAX;

/// Stable on-disk alignment, independent of the host's system page size.
const FILE_LAYOUT_ALIGNMENT: u64 = 4096;

/// Size of the file header in bytes (v12: grown from 512 to 1024).
pub const HEADER_SIZE: u64 = 1024;

// ============================================================================
// v8 MMAP2 template intern: parsed `TMPL` payload
// ============================================================================

/// Read-only scanner for dict regions embedded in a `.pmu` file.
pub struct EmbeddedDictReader {
    fd: i32,
    dict_region_offset: u64,
    dict_region_size: u64,
    kind: EmbeddedDictReaderKind,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum EmbeddedDictReaderKind {
    Callchain,
    MetadataFilename,
}

impl EmbeddedDictReader {
    pub fn open_callchain(pmu_file: &PmuFile) -> Result<Option<Self>> {
        let layout = pmu_file.layout();
        if layout.callchain_dict_region_offset == 0 || layout.callchain_dict_region_size == 0 {
            return Ok(None);
        }
        if !Self::embedded_region_available(
            pmu_file,
            layout.callchain_dict_region_offset,
            layout.callchain_dict_region_size,
        )? {
            return Ok(None);
        }
        Ok(Some(Self {
            fd: pmu_file.raw_fd(),
            dict_region_offset: layout.callchain_dict_region_offset,
            dict_region_size: layout.callchain_dict_region_size,
            kind: EmbeddedDictReaderKind::Callchain,
        }))
    }

    pub fn open_metadata_filename(pmu_file: &PmuFile) -> Result<Option<Self>> {
        let layout = pmu_file.layout();
        if layout.metadata_filename_region_offset == 0 || layout.metadata_filename_region_size == 0
        {
            return Ok(None);
        }
        if !Self::embedded_region_available(
            pmu_file,
            layout.metadata_filename_region_offset,
            layout.metadata_filename_region_size,
        )? {
            return Ok(None);
        }
        Ok(Some(Self {
            fd: pmu_file.raw_fd(),
            dict_region_offset: layout.metadata_filename_region_offset,
            dict_region_size: layout.metadata_filename_region_size,
            kind: EmbeddedDictReaderKind::MetadataFilename,
        }))
    }

    fn embedded_region_available(
        pmu_file: &PmuFile,
        dict_region_offset: u64,
        dict_region_size: u64,
    ) -> Result<bool> {
        let file_size = pmu_file.path().metadata()?.len();
        let dict_end = dict_region_offset.saturating_add(dict_region_size);
        Ok(file_size >= dict_end)
    }

    pub fn read_callchain_dict(&self) -> Result<std::collections::HashMap<u64, (u32, Vec<u64>)>> {
        let mut entries = std::collections::HashMap::new();
        self.scan_mmap(|first_u32, region, pos| {
            if first_u32 != DICT_ENTRY_MAGIC {
                return Ok(None);
            }
            let nr = u32::from_ne_bytes(region[pos + 4..pos + 8].try_into().unwrap());
            if nr == 0 || nr > MAX_CALLCHAIN_DEPTH as u32 {
                return Ok(Some(24));
            }
            let fingerprint = u64::from_ne_bytes(region[pos + 8..pos + 16].try_into().unwrap());
            let slot_size = 16 + nr as usize * 8;
            let data_end = pos + slot_size;
            if data_end > region.len() {
                return Ok(Some(u64::MAX));
            }
            let ips = region[pos + 16..data_end]
                .chunks_exact(8)
                .map(|b| u64::from_ne_bytes(b.try_into().unwrap()))
                .collect();
            entries.insert(fingerprint, (nr, ips));
            Ok(Some(slot_size as u64))
        })?;
        Ok(entries)
    }

    pub fn read_callchain_dict_filtered(
        &self,
        wanted: &std::collections::HashSet<u64>,
    ) -> Result<std::collections::HashMap<u64, (u32, Vec<u64>)>> {
        let mut entries = std::collections::HashMap::with_capacity(wanted.len());
        if wanted.is_empty() {
            return Ok(entries);
        }
        self.scan_mmap(|first_u32, region, pos| {
            if first_u32 != DICT_ENTRY_MAGIC {
                return Ok(None);
            }
            let nr = u32::from_ne_bytes(region[pos + 4..pos + 8].try_into().unwrap());
            if nr == 0 || nr > MAX_CALLCHAIN_DEPTH as u32 {
                return Ok(Some(24));
            }
            let fingerprint = u64::from_ne_bytes(region[pos + 8..pos + 16].try_into().unwrap());
            let slot_size = 16 + nr as usize * 8;
            let data_end = pos + slot_size;
            if data_end > region.len() {
                return Ok(Some(u64::MAX));
            }
            if wanted.contains(&fingerprint) && !entries.contains_key(&fingerprint) {
                let ips = region[pos + 16..data_end]
                    .chunks_exact(8)
                    .map(|b| u64::from_ne_bytes(b.try_into().unwrap()))
                    .collect();
                entries.insert(fingerprint, (nr, ips));
            }
            Ok(Some(slot_size as u64))
        })?;
        Ok(entries)
    }

    pub fn read_filename_dict(&self) -> Result<std::collections::HashMap<u64, Vec<u8>>> {
        let mut entries = std::collections::HashMap::new();
        self.scan_mmap(|first_u32, region, pos| {
            if first_u32 != FILENAME_MAGIC {
                return Ok(None);
            }
            let fname_len =
                u32::from_ne_bytes(region[pos + 4..pos + 8].try_into().unwrap()) as usize;
            let filename_fp = u64::from_ne_bytes(region[pos + 8..pos + 16].try_into().unwrap());
            let slot_size = (16 + fname_len + 7) & !7;
            let data_end = pos + 16 + fname_len;
            if data_end > region.len() {
                return Ok(Some(u64::MAX));
            }
            entries.insert(filename_fp, region[pos + 16..data_end].to_vec());
            Ok(Some(slot_size as u64))
        })?;
        Ok(entries)
    }

    pub fn read_all_filtered(
        &self,
        wanted: &std::collections::HashSet<u64>,
    ) -> Result<std::collections::HashMap<u64, (u32, Vec<u64>)>> {
        // Callchain region only stores DICT_ENTRY entries; the filename
        // metadata lives in its own dedicated ring (see
        // `open_metadata_filename`).
        self.read_callchain_dict_filtered(wanted)
    }

    fn scan_mmap<F>(&self, mut on_entry: F) -> Result<()>
    where
        F: FnMut(u32, &[u8], usize) -> Result<Option<u64>>,
    {
        let region_size = self.dict_region_size as usize;
        if region_size == 0 {
            return Ok(());
        }

        const WINDOW_SIZE: usize = 4 * 1024 * 1024;
        let buf_cap = WINDOW_SIZE.min(region_size);
        let mut buf = vec![0u8; buf_cap];
        let mut file_pos = 0usize;
        let mut buf_start = 0usize;

        unsafe {
            libc::posix_fadvise(
                self.fd,
                self.dict_region_offset as libc::off_t,
                buf_cap as libc::off_t,
                libc::POSIX_FADV_WILLNEED,
            );
        }

        let read = unsafe {
            libc::pread(
                self.fd,
                buf.as_mut_ptr() as *mut libc::c_void,
                buf_cap,
                self.dict_region_offset as libc::off_t,
            )
        };
        if read <= 0 {
            return Ok(());
        }
        let mut buf_valid = read as usize;

        while file_pos + 16 <= region_size {
            let buf_off = file_pos - buf_start;
            if buf_off + 2048 > buf_valid && file_pos + 2048 < region_size {
                let tail = buf_valid - buf_off;
                buf.copy_within(buf_off..buf_off + tail, 0);
                buf_start = file_pos;
                let want = buf_cap - tail;
                let read_off = self.dict_region_offset + (file_pos + tail) as u64;
                let read = unsafe {
                    libc::pread(
                        self.fd,
                        buf[tail..].as_mut_ptr() as *mut libc::c_void,
                        want,
                        read_off as libc::off_t,
                    )
                };
                buf_valid = tail + if read > 0 { read as usize } else { 0 };
                continue;
            }

            if buf_off + 16 > buf_valid {
                break;
            }

            let first_u32 = u32::from_ne_bytes(buf[buf_off..buf_off + 4].try_into().unwrap());
            match on_entry(first_u32, &buf[..buf_valid], buf_off)? {
                Some(u64::MAX) => break,
                Some(stride) => file_pos += stride as usize,
                None => file_pos += 8,
            }
        }

        unsafe {
            libc::posix_fadvise(
                self.fd,
                self.dict_region_offset as libc::off_t,
                region_size as libc::off_t,
                libc::POSIX_FADV_DONTNEED,
            );
        }

        Ok(())
    }
}

// ============================================================================
// File Header (1024 bytes, fixed at file offset 0)
// ============================================================================

/// File header for the new ring-buffer based .pmu format.
///
/// All multi-byte fields are native-endian (little-endian on x86_64/aarch64).
/// The header contains offsets and sizes for all file regions, plus per-NUMA
/// ring buffer head/tail positions that are atomically updated during writes.
///
/// Runtime statistics (stats_*) are updated atomically via mmap (MAP_SHARED)
/// by reader/writer threads and read atomically by `daemon status`.
#[derive(Debug, Clone, Copy)]
#[repr(C)]
pub struct PmuFileHeader {
    // ---- Identity (16 bytes) ----
    pub magic: [u8; 8], // +0    "SYSTOPMU"
    pub version: u32,   // +8    format version (7)
    pub flags: u32,     // +12   PMU_FLAG_* bitmask

    // ---- Sampling config (32 bytes) ----
    pub sample_type: u64,        // +16   PERF_SAMPLE_* bitmask
    pub event_config: u64,       // +24   cycles/instructions/...
    pub sample_freq: u64,        // +32   sampling frequency in Hz (or period if FLAG_PERIOD_MODE)
    pub realtime_offset_ns: u64, // +40   CLOCK_REALTIME - CLOCK_MONOTONIC (ns)

    // ---- Region offsets and sizes (32 bytes) ----
    pub task_event_offset: u64, // +48   start of task event region (fixed-64B slots, 0 if not present)
    pub task_event_size: u64,   // +56   size of task event region (0 if not present)
    pub ring_buffers_offset: u64, // +64   start of first NUMA ring buffer
    pub ring_buffer_stride: u64, // +72   size of each NUMA ring buffer (all same size)

    // ---- NUMA info (8 bytes) ----
    pub num_numa_nodes: u32, // +80   number of NUMA nodes
    pub event_type: u32,     // +84   PERF_TYPE_HARDWARE / PERF_TYPE_SOFTWARE

    // ---- Per-NUMA ring buffer positions (MAX_NUMA_NODES * 8 = 128 bytes) ----
    // head = next physical write slot (writer updates this)
    // Stored as ring-local slot indices (not byte offsets), wrapping at slots_per_ring.
    pub ring_head: [u64; MAX_NUMA_NODES], // +88   per-NUMA write head (slot index)

    // 88 + 128 = 216

    // ---- Per-NUMA sample counters (MAX_NUMA_NODES × 8 = 128 bytes) ----
    // Each Reader thread atomically increments its own NUMA node's counter
    // after publishing samples. `daemon status` reads these to display
    // per-NUMA sample counts; the global total is derived by summing.
    pub stats_samples_per_numa: [u64; MAX_NUMA_NODES], // +216  per-NUMA samples processed

    // 216 + 128 = 344

    // ---- Runtime statistics (10 × u64 = 80 bytes) ----
    // Updated atomically via mmap by reader/systop threads.
    // Read atomically by `daemon status` command.
    pub stats_dropped: u64,
    pub stats_fork_count: u64,
    pub stats_exec_count: u64,
    pub stats_exit_count: u64,
    pub stats_mmap_count: u64,
    pub stats_dict_hits: u64,
    pub stats_dict_misses: u64,
    pub stats_sample_process_wake_count: u64,
    pub stats_task_wake_count: u64,
    /// Ring reader group's wall-clock (UNIX-epoch ns) at last wakeup.
    /// Every ring thread publishes via `fetch_max` right after
    /// `epoll_wait` returns; monotone and NTP-jump-safe. Zero means
    /// no ring thread has woken yet. (v11 — replaces the former
    /// `stats_task_baseline_run_ns` slot at +424.)
    pub stats_ring_last_scheduled_wall_ns: u64,

    // 344 + 80 = 424

    // ---- Dict Writer statistics (2 × u64 = 16 bytes) ----
    // Updated atomically by the Dict Writer thread via HeaderStatsWriter.
    pub stats_dict_inserts: u64,    // +424  new fingerprints inserted
    pub stats_dict_wake_count: u64, // +432  Dict Writer wakeup count

    // 424 + 16 = 440

    // ---- Task-tracking ring statistics (2 × u64 = 16 bytes) ----
    // Updated atomically by the Systop Writer thread via HeaderStatsWriter.
    // Surface the FORK/EXIT/COMM/MMAP side-band pipeline health to
    // `daemon status`: a growing `stats_task_events_lost` indicates the
    // dedicated DUMMY-fd ring buffer is overflowing (see open_task_ring).
    pub stats_task_events_read: u64, // +440  total task-ring events drained
    pub stats_task_events_lost: u64, // +448  PERF_RECORD_LOST count on task ring

    // 440 + 16 = 456

    // ---- Worker-group last-scheduled wall-clock timestamps (v11) ----
    //
    // The task writer and dict writer are single-threaded, so a plain
    // `store` would suffice — but we still use `fetch_max` in the hot
    // path so `CLOCK_REALTIME` going backwards (NTP slew) cannot make
    // `daemon status` observably regress between two consecutive reads.
    /// Task writer's wall-clock (UNIX-epoch ns) at last wakeup.
    pub stats_task_last_scheduled_wall_ns: u64, // +456

    // 456 + 8 = 464

    // ---- Trailing Dict Writer / pairing fields (4 × u64 = 32 bytes) ----
    // Owner: Dict Writer thread, updated via `HeaderStatsWriter`
    // (except `creation_timestamp_ns`, which is written once at file
    // creation by `PmuFile::create`).
    /// Dict writer's wall-clock (UNIX-epoch ns) at last wakeup.
    pub stats_dict_last_scheduled_wall_ns: u64, // +464
    /// Nanosecond `CLOCK_REALTIME` captured at `.pmu` file creation.
    pub creation_timestamp_ns: u64, // +472
    /// Cumulative count of fingerprints whose refcount dropped to zero
    pub stats_fp_evicted: u64, // +480
    /// Current `FpRefTracker.len()` snapshot (gauge, overwritten
    /// every Dict Writer wake via `store`).
    pub stats_fp_tracked: u64, // +488

    // 488 + 8 = 496

    // ---- v12 tail: chunk-size + trailing reserved (528 bytes) ----
    //
    // The ring buffer is logically sliced into fixed-size chunks; each
    // Reader acquires a chunk from `ChunkBitmap`, fills it, then
    // publishes. `daemon status` needs to walk each chunk's first /
    // last sample to report the live time range on disk, which
    // requires knowing the exact `chunk_size_kb` at read time — the
    // value is burned in here at file creation (by the daemon, from
    // `config.toml`) and is immutable for the lifetime of the file.
    /// Chunk size in KB used by the ring-buffer writers of this file.
    /// Matches `[pmu].chunk_size_kb` in `config.toml`. Zero means the
    /// file was produced by a toolchain that did not publish this
    /// field; readers should fall back to a sensible default.
    pub chunk_size_kb: u32, // +496
    pub _reserved_chunk_pad: u32, // +500 (padding to 8 B alignment)
    /// Start of the per-NUMA chunk-index region (bytes from file
    /// start). The region lives between the header and the ring
    /// buffers and stores `(first_time, last_time)` pairs per chunk,
    /// one set per NUMA node, for fast convert-side time-range scans
    /// without materialising the ring buffer pages.
    pub chunk_index_offset: u64, // +504
    /// Size in bytes of one NUMA node's chunk-index slab
    /// (= `chunks_count * 16`, page-aligned). Zero means the file was
    /// produced before the chunk-index layout existed.
    pub chunk_index_stride: u64, // +512
    // ---- Task Event Index regions (Phase C) ----
    // Zero values = feature not enabled (legacy mode).
    /// Byte offset of PID index array within this file.
    pub task_pid_ht_offset: u64, // +520
    /// PID index array length. 0 = disabled.
    pub task_pid_ht_capacity: u32, // +528
    /// Reserved padding for alignment.
    pub _task_pid_ht_pad: u32, // +532
    /// Byte offset of PID record array.
    pub task_pid_record_offset: u64, // +536
    /// Max number of PID generation record slots.
    pub task_pid_record_max: u32, // +544
    /// Retained lifecycle generations per PID/TID.
    pub task_pid_generation_depth: u32, // +548
    /// Byte offset of MMAP slot pool.
    pub task_mmap_pool_offset: u64, // +552
    /// Max number of MMAP slots.
    pub task_mmap_pool_max: u32, // +560
    /// Reserved padding.
    pub _task_mmap_pool_pad: u32, // +564
    // Total new: 48 bytes (520+48=568)

    // ---- Embedded dict/metadata regions ----
    /// Byte offset of callchain dict data region. 0 = disabled.
    pub callchain_dict_region_offset: u64, // +568
    /// Bounded byte size of callchain dict data region.
    pub callchain_dict_region_size: u64, // +576
    /// Byte offset of metadata template ring. 0 = disabled.
    /// Reserved (was metadata_template_region_offset).
    pub _reserved_metadata_template_offset: u64, // +584
    /// Bounded byte size of metadata template ring.
    pub _reserved_metadata_template_size: u64, // +592
    /// Persisted write cursor inside the template ring (mod region_size).
    pub _reserved_metadata_template_write_pos: u64, // +600
    /// Byte offset of metadata filename ring. 0 = disabled.
    pub metadata_filename_region_offset: u64, // +608
    /// Bounded byte size of metadata filename ring.
    pub metadata_filename_region_size: u64, // +616
    /// Persisted write cursor inside the filename ring (mod region_size).
    pub metadata_filename_write_pos: u64, // +624
    /// Task records dropped because the fixed task record array is full.
    pub stats_task_record_full_drops: u64, // +632
    /// MMAP mappings dropped because the fixed MMAP pool is full.
    pub stats_task_mmap_full_drops: u64, // +640
    /// Current used bytes in the embedded callchain dict region.
    pub stats_dict_region_used_bytes: u64, // +648
    /// Current size bytes of the embedded callchain dict region.
    pub stats_dict_region_size_bytes: u64, // +656
    /// MMAP filename entries persisted by the Dict Writer.
    pub stats_mmap_filename_inserts: u64, // +664
    /// MMAP2 template entries persisted by the Dict Writer.
    pub _reserved_mmap2_template_inserts: u64, // +672
    /// Task handoff events dropped because a queue was full.
    pub stats_task_prepared_dropped: u64, // +680
    /// MMAP2 aux payloads dropped because the bounded aux queue was full.
    pub _reserved_mmap2_aux_dropped: u64, // +688
    /// Current used bytes in the TaskEventIndex MMAP pool.
    pub stats_mmap_pool_used_bytes: u64, // +696
    /// Current used bytes in the metadata template ring.
    pub _reserved_metadata_template_used_bytes: u64, // +704
    /// MMAP pool slots reclaimed from evicted PID generations.
    pub stats_mmap_pool_evicted: u64, // +712
    /// Current used bytes in the metadata filename ring.
    pub stats_metadata_filename_used_bytes: u64, // +720
    /// Persisted circular write cursor inside the callchain dict region.
    /// Updated after every Dict Writer entry write; reuse path validates
    /// against `callchain_dict_region_size` and treats out-of-range as 0.
    pub callchain_dict_write_pos: u64, // +728
    /// Number of times the circular allocator wrapped past the region tail.
    pub stats_callchain_dict_wrap_count: u64, // +736
    /// Number of old entries displaced by circular overwrites (after
    /// hash-table verification).
    pub stats_callchain_dict_overwrite_count: u64, // +744
    /// Write requests rejected because the entry exceeds `region_size`.
    pub stats_callchain_dict_oversize_drop_count: u64, // +752
    /// Number of callchain fingerprints currently live in the dict region
    /// (= `fp_index.len()`). Updated each Dict Writer batch flush.
    pub stats_callchain_dict_active_count: u64, // +760
    /// Total times a Reader skipped a write because `fp_index` already
    /// held the fingerprint (in-memory dedup hit, Bloom false positive
    /// avoided through HashMap probe).
    pub stats_callchain_dict_duplicate_skipped: u64, // +768
    /// Times the counting bloom skipped a `decrement` call because at
    /// least one slot was saturated (`u8::MAX`). Non-zero indicates the
    /// filter is over-saturated and should grow on next start.
    pub stats_callchain_dict_bloom_decrement_skipped: u64, // +776
    /// Number of times the metadata template ring wrapped past its tail.
    pub _reserved_metadata_template_wraps: u64, // +784
    /// Number of times the metadata filename ring wrapped past its tail.
    pub stats_metadata_filename_wraps: u64, // +792
    /// Reader-side fingerprint mismatches reading the template ring after a wrap.
    pub _reserved_metadata_template_wrap_miss: u64, // +800
    /// Reader-side fingerprint mismatches reading the filename ring after a wrap.
    pub stats_metadata_filename_wrap_miss: u64, // +808
    /// Metadata template entries dropped because entry size exceeds region capacity.
    pub _reserved_metadata_template_oversize_drops: u64, // +816
    /// Metadata filename entries dropped because entry size exceeds region capacity.
    pub stats_metadata_filename_oversize_drops: u64, // +824
    /// Currently live template fingerprints in `SharedTemplateDict`.
    pub _reserved_metadata_template_active_count: u64, // +832
    /// Currently live filename fingerprints in `SharedFilenameDict`.
    pub stats_metadata_filename_active_count: u64, // +840
    /// Persisted FIFO write cursor for the TaskEventIndex MMAP pool.
    /// Equals the total number of MMAP mappings ever written; the live
    /// slot index is `(task_mmap_write_pos % task_mmap_pool_max)`. Read
    /// back at daemon restart under reuse so the circular pool resumes
    /// where the previous run left off instead of clobbering slot 0.
    /// Plain `u64` (NOT atomic): only the single task-writer thread ever
    /// writes it, and aligned `u64` writes are naturally atomic on
    /// x86_64/aarch64 — same model as `metadata_filename_write_pos`.
    pub task_mmap_write_pos: u64, // +848
    /// Scheduler timeline slots written in this session.
    pub stats_timeline_slots: u64, // +856
    /// Scheduler timeline events lost in this session.
    pub stats_timeline_lost: u64, // +864
    /// Wall-clock nanosecond start boundary of this timeline capture session.
    pub timeline_start_ns: u64, // +872
    /// Reserved for future header extensions.
    pub reserved_trailing: [u8; 144], // +880, total = 1024
}

// Compile-time assert: PmuFileHeader must be exactly 1024 bytes
const _: () = assert!(std::mem::size_of::<PmuFileHeader>() == 1024);

impl Default for PmuFileHeader {
    fn default() -> Self {
        Self {
            magic: *PMU_MAGIC,
            version: PMU_FORMAT_VERSION,
            flags: PMU_FLAG_CALLCHAIN_DICT,
            sample_type: 0,
            event_config: 0,
            sample_freq: 0,
            realtime_offset_ns: 0,
            task_event_offset: 0,
            task_event_size: 0,
            ring_buffers_offset: 0,
            ring_buffer_stride: 0,
            num_numa_nodes: 0,
            event_type: 0,
            ring_head: [0u64; MAX_NUMA_NODES],
            stats_samples_per_numa: [0u64; MAX_NUMA_NODES],
            stats_dropped: 0,
            stats_fork_count: 0,
            stats_exec_count: 0,
            stats_exit_count: 0,
            stats_mmap_count: 0,
            stats_dict_hits: 0,
            stats_dict_misses: 0,
            stats_sample_process_wake_count: 0,
            stats_task_wake_count: 0,
            stats_ring_last_scheduled_wall_ns: 0,
            stats_dict_inserts: 0,
            stats_dict_wake_count: 0,
            stats_task_events_read: 0,
            stats_task_events_lost: 0,
            stats_task_last_scheduled_wall_ns: 0,
            stats_dict_last_scheduled_wall_ns: 0,
            creation_timestamp_ns: 0,
            stats_fp_evicted: 0,
            stats_fp_tracked: 0,
            chunk_size_kb: 0,
            _reserved_chunk_pad: 0,
            chunk_index_offset: 0,
            chunk_index_stride: 0,
            task_pid_ht_offset: 0,
            task_pid_ht_capacity: 0,
            _task_pid_ht_pad: 0,
            task_pid_record_offset: 0,
            task_pid_record_max: 0,
            task_pid_generation_depth: 0,
            task_mmap_pool_offset: 0,
            task_mmap_pool_max: 0,
            _task_mmap_pool_pad: 0,
            callchain_dict_region_offset: 0,
            callchain_dict_region_size: 0,
            _reserved_metadata_template_offset: 0,
            _reserved_metadata_template_size: 0,
            _reserved_metadata_template_write_pos: 0,
            metadata_filename_region_offset: 0,
            metadata_filename_region_size: 0,
            metadata_filename_write_pos: 0,
            stats_task_record_full_drops: 0,
            stats_task_mmap_full_drops: 0,
            stats_dict_region_used_bytes: 0,
            stats_dict_region_size_bytes: 0,
            stats_mmap_filename_inserts: 0,
            _reserved_mmap2_template_inserts: 0,
            stats_task_prepared_dropped: 0,
            _reserved_mmap2_aux_dropped: 0,
            stats_mmap_pool_used_bytes: 0,
            _reserved_metadata_template_used_bytes: 0,
            stats_mmap_pool_evicted: 0,
            stats_metadata_filename_used_bytes: 0,
            callchain_dict_write_pos: 0,
            stats_callchain_dict_wrap_count: 0,
            stats_callchain_dict_overwrite_count: 0,
            stats_callchain_dict_oversize_drop_count: 0,
            stats_callchain_dict_active_count: 0,
            stats_callchain_dict_duplicate_skipped: 0,
            stats_callchain_dict_bloom_decrement_skipped: 0,
            _reserved_metadata_template_wraps: 0,
            stats_metadata_filename_wraps: 0,
            _reserved_metadata_template_wrap_miss: 0,
            stats_metadata_filename_wrap_miss: 0,
            _reserved_metadata_template_oversize_drops: 0,
            stats_metadata_filename_oversize_drops: 0,
            _reserved_metadata_template_active_count: 0,
            stats_metadata_filename_active_count: 0,
            task_mmap_write_pos: 0,
            stats_timeline_slots: 0,
            stats_timeline_lost: 0,
            timeline_start_ns: 0,
            reserved_trailing: [0u8; 144],
        }
    }
}

impl PmuFileHeader {
    /// Serialize header to raw bytes (for writing to file).
    pub fn to_bytes(&self) -> &[u8] {
        unsafe {
            std::slice::from_raw_parts(
                self as *const Self as *const u8,
                std::mem::size_of::<Self>(),
            )
        }
    }

    /// Deserialize header from raw bytes.
    pub fn from_bytes(bytes: &[u8; 1024]) -> Self {
        unsafe { std::ptr::read_unaligned(bytes.as_ptr() as *const Self) }
    }

    /// Validate header magic and version.
    pub fn validate(&self) -> anyhow::Result<()> {
        if &self.magic != PMU_MAGIC {
            anyhow::bail!(
                "invalid PMU file magic: expected {:?}, got {:?}",
                PMU_MAGIC,
                &self.magic
            );
        }
        if self.version < PMU_MIN_SUPPORTED_FORMAT_VERSION || self.version > PMU_FORMAT_VERSION {
            anyhow::bail!(
                "unsupported .pmu format version: expected {}..={}, got {}; \
                 use legacy systop binary for older files",
                PMU_MIN_SUPPORTED_FORMAT_VERSION,
                PMU_FORMAT_VERSION,
                self.version
            );
        }
        Ok(())
    }

    /// Clear per-session runtime counters before a reused `.pmu` is
    /// handed back to the running daemon. Persistent layout fields
    /// (offsets/sizes/cursors/file-state gauges) are kept; only the
    /// "this-session" counters/timestamps are reset so `daemon status`
    /// reflects the fresh run rather than 27-day accumulation.
    pub fn reset_session_stats(&mut self) {
        self.stats_samples_per_numa = [0u64; MAX_NUMA_NODES];
        self.stats_dropped = 0;
        self.stats_timeline_slots = 0;
        self.stats_timeline_lost = 0;
        self.timeline_start_ns = 0;
        self.stats_fork_count = 0;
        self.stats_exec_count = 0;
        self.stats_exit_count = 0;
        self.stats_mmap_count = 0;
        self.stats_dict_hits = 0;
        self.stats_dict_misses = 0;
        self.stats_sample_process_wake_count = 0;
        self.stats_task_wake_count = 0;
        self.stats_dict_inserts = 0;
        self.stats_dict_wake_count = 0;
        self.stats_task_events_read = 0;
        self.stats_task_events_lost = 0;
        self.stats_ring_last_scheduled_wall_ns = 0;
        self.stats_task_last_scheduled_wall_ns = 0;
        self.stats_dict_last_scheduled_wall_ns = 0;
        self.stats_fp_evicted = 0;
        self.stats_task_record_full_drops = 0;
        self.stats_task_mmap_full_drops = 0;
        self.stats_mmap_filename_inserts = 0;
        self.stats_task_prepared_dropped = 0;
        self.stats_mmap_pool_evicted = 0;
        self.stats_callchain_dict_wrap_count = 0;
        self.stats_callchain_dict_overwrite_count = 0;
        self.stats_callchain_dict_oversize_drop_count = 0;
        self.stats_callchain_dict_duplicate_skipped = 0;
        self.stats_callchain_dict_bloom_decrement_skipped = 0;
        self.stats_metadata_filename_wraps = 0;
        self.stats_metadata_filename_wrap_miss = 0;
        self.stats_metadata_filename_oversize_drops = 0;
    }
}

// ============================================================================
// Ring Buffer Sample Slot (32 bytes on disk; disk == memory)
// ============================================================================

/// Fixed-size sample slot in the PMU ring buffer.
///
/// On-disk layout is exactly 32 bytes (matches in-memory `#[repr(C)]` layout;
/// no manual packing required):
///   time(8) + fingerprint(8) + pid(4) + tid(4) + cpu(4)
///     + callchain_len(2) + _reserved(2) = 32 bytes
///
/// The sampled PC (`ip`) is no longer stored in the slot: it is reconstructed
/// offline from the first non-context frame of the callchain dictionary entry
/// referenced by `fingerprint`. This saves 8 B per slot and removes internal
/// alignment padding (memory/disk layout are now identical, 32 B), so the
/// hot path can write a slot via a single `ptr::copy_nonoverlapping` of 32 B.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[repr(C)]
pub struct RingSampleSlot {
    /// Timestamp (ktime_ns from perf_event)
    pub time: u64,
    /// Callchain fingerprint (64-bit hash). Zero means no callchain.
    pub fingerprint: u64,
    /// Process ID
    pub pid: u32,
    /// Thread ID
    pub tid: u32,
    /// CPU number where the sample was taken
    pub cpu: u32,
    /// Number of entries in the callchain (including leading `PERF_CONTEXT_*`
    /// markers). Bounded by `MAX_CALLCHAIN_DEPTH` (128), so `u16` suffices.
    pub callchain_len: u16,
    /// v19: reserved, ignored on read. v20: low three bits identify the
    /// record kind; remaining bits hold scheduling state and validity flags.
    /// CPU samples retain zero.
    pub _reserved: u16,
}

/// On-disk size of a single RingSampleSlot (32 bytes, no padding).
/// In-memory `size_of::<RingSampleSlot>()` is also 32 bytes — disk and
/// memory layouts are identical under `#[repr(C)]`.
pub const RING_SAMPLE_SLOT_SIZE: usize = 32;

/// Aggregated per-PID sample statistics returned by `scan_pid_stats`.
pub struct PidStatsResult {
    pub pid_counts: std::collections::HashMap<u32, u64>,
    pub time_start: u64,
    pub time_end: u64,
    pub total_samples: u64,
}

/// Read 8 bytes (a `u64` time field) at the given file offset using `pread(2)`.
///
/// Used by the convert/slice path's chunk probe: by going through the page
/// cache via a syscall we avoid materializing the file page into our process
/// mmap (no minor page fault, no RSS growth). Returns `None` on a short or
/// failed read.
#[inline]
fn pread_u64(fd: i32, offset: u64) -> Option<u64> {
    let mut buf = [0u8; 8];
    let n = unsafe {
        libc::pread(
            fd,
            buf.as_mut_ptr() as *mut libc::c_void,
            8,
            offset as libc::off_t,
        )
    };
    if n == 8 {
        Some(u64::from_ne_bytes(buf))
    } else {
        None
    }
}

/// Read a byte range at `offset` via `pread(2)` without materialising the
/// file's pages in this process' address space.
///
/// Unlike `mmap`, a skipped or short range costs no minor page faults and does
/// not grow RSS. Short reads at EOF leave the untouched tail zeroed, which is
/// exactly what an `mmap` of a sparse/pre-allocated `.pmu` region returns for
/// slots that were never written. `EINTR` is retried; other errors propagate.
///
/// Returns the number of bytes actually available from the file.
pub(crate) fn pread_exact(fd: i32, offset: u64, buf: &mut [u8]) -> Result<usize> {
    if buf.is_empty() {
        return Ok(0);
    }
    if offset > libc::off_t::MAX as u64 {
        anyhow::bail!("pread offset exceeds platform limits");
    }
    let mut done = 0usize;
    while done < buf.len() {
        let n = unsafe {
            libc::pread(
                fd,
                buf[done..].as_mut_ptr() as *mut libc::c_void,
                buf.len() - done,
                (offset + done as u64) as libc::off_t,
            )
        };
        if n < 0 {
            let err = std::io::Error::last_os_error();
            if err.kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            return Err(err)
                .with_context(|| format!("pread failed at offset {}", offset + done as u64));
        }
        if n == 0 {
            // EOF: zero the untouched tail explicitly. Callers may reuse a
            // window buffer across iterations, so relying on its initial
            // contents would be wrong — an mmap of a sparse region reads as
            // zero here too.
            buf[done..].fill(0);
            break;
        }
        done += n as usize;
    }
    Ok(done)
}

// Compile-time asserts: memory == disk == 32 B, all u64 fields 8-aligned.
const _: () = assert!(std::mem::size_of::<RingSampleSlot>() == 32);
const _: () = assert!(RING_SAMPLE_SLOT_SIZE == 32);
const _: () = assert!(std::mem::align_of::<RingSampleSlot>() == 8);

impl RingSampleSlot {
    /// CPU samples have no scheduling kind or flags in v20.
    #[inline]
    pub fn is_cpu_sample(&self) -> bool {
        self._reserved == 0
    }

    /// Check if this slot has a callchain (fingerprint != 0).
    #[inline]
    pub fn has_callchain(&self) -> bool {
        self.fingerprint != 0
    }

    /// Alias for has_callchain().
    #[inline]
    pub fn has_dict_ref(&self) -> bool {
        self.has_callchain()
    }

    /// Create a new valid sample slot.
    #[inline]
    pub fn new(
        pid: u32,
        tid: u32,
        time: u64,
        cpu: u32,
        fingerprint: u64,
        callchain_len: u16,
    ) -> Self {
        Self {
            time,
            fingerprint,
            pid,
            tid,
            cpu,
            callchain_len,
            _reserved: 0,
        }
    }

    /// Create a RingSampleSlot from a StackSample and a fingerprint.
    /// This is the primary conversion path in the pipeline.
    ///
    /// `sample.ip` is intentionally NOT copied: the sampled PC is recovered
    /// offline from the callchain dictionary entry referenced by `fingerprint`.
    #[inline]
    pub fn from_sample(sample: &super::super::perf::StackSample, fingerprint: u64) -> Self {
        // sample.callchain_len is u32 but bounded by MAX_CALLCHAIN_DEPTH (128),
        // so the cast is always lossless in practice. Clamp defensively.
        let callchain_len = sample.callchain_len.min(u16::MAX as u32) as u16;
        Self {
            time: sample.time,
            fingerprint,
            pid: sample.pid,
            tid: sample.tid,
            cpu: sample.cpu,
            callchain_len,
            _reserved: 0,
        }
    }

    /// Serialize to raw bytes (32-byte disk format; identical to in-memory
    /// layout, so this is a single 32 B memcpy).
    #[inline]
    pub fn to_bytes(&self) -> [u8; RING_SAMPLE_SLOT_SIZE] {
        let mut buf = [0u8; RING_SAMPLE_SLOT_SIZE];
        // SAFETY: `Self` is `#[repr(C)]` with `size_of == RING_SAMPLE_SLOT_SIZE`
        // and contains only integer types, so byte-wise copy is well defined.
        unsafe {
            std::ptr::copy_nonoverlapping(
                self as *const Self as *const u8,
                buf.as_mut_ptr(),
                RING_SAMPLE_SLOT_SIZE,
            );
        }
        buf
    }

    /// Deserialize from raw bytes (32-byte disk format).
    #[inline]
    pub fn from_bytes(bytes: &[u8; RING_SAMPLE_SLOT_SIZE]) -> Self {
        let mut slot = Self::default();
        // SAFETY: `Self` is `#[repr(C)]` with `size_of == RING_SAMPLE_SLOT_SIZE`
        // and contains only integer types, so byte-wise copy is well defined.
        unsafe {
            std::ptr::copy_nonoverlapping(
                bytes.as_ptr(),
                &mut slot as *mut Self as *mut u8,
                RING_SAMPLE_SLOT_SIZE,
            );
        }
        slot
    }
}

// ============================================================================
// File Layout Calculator
// ============================================================================

/// Default pre-allocated size for the task event region in MB.
///
/// Sized to cover several hours of continuous sampling without triggering
/// runtime `ensure_capacity()` in typical workloads (observed usage:
/// ~1 MB/min for FORK/COMM/MMAP2/EXIT raw events + dict entries). Growth
/// beyond this boundary synchronously page-faults thousands of 4 KB pages
/// Pre-allocation size for the legacy task event region.
///
/// Deprecated: the task event region (flat 64 B slots) is no longer written
/// to after the TaskEventIndex migration.  The constant is kept at 0 so that
/// `FileLayoutConfig::default()` produces a zero-sized region and existing
/// callers that still reference it continue to compile.
pub const DEFAULT_SLOT_REGION_PREALLOC_MB: u64 = 0;

/// Configuration for file layout calculation.
#[derive(Debug, Clone)]
pub struct FileLayoutConfig {
    /// Ring buffer size per NUMA node in MB
    pub ring_buffer_size_mb: u64,
    /// Number of NUMA nodes on this system
    pub num_numa_nodes: u32,
    /// Pre-allocated size for the legacy task event region in MB.
    ///
    /// Deprecated: now always forced to 0 inside `calculate_file_layout`.
    /// The flat 64 B slot region is no longer written to (replaced by
    /// `TaskEventIndex`). Field is retained for ABI compatibility with
    /// existing `FileLayoutConfig` construction sites.
    pub slot_region_prealloc_mb: u64,
    /// Ring buffer chunk size in KB. Used to size the per-NUMA
    /// chunk-index region inserted between the header and the ring
    /// buffers. Zero means the caller does not need a chunk index
    /// region (size becomes 0, layout falls back to v12 on-disk
    /// layout byte-for-byte).
    pub chunk_size_kb: u64,
    // ---- TaskEventIndex (Phase C) ----
    /// Deprecated PID index capacity field. Kept only for header layout stability.
    pub task_index_pid_ht_capacity: u32,
    /// Max PID generation record slots. 0 = disabled.
    pub task_index_max_records: u32,
    /// Retained lifecycle generations per PID/TID.
    pub task_index_generation_depth: u32,
    /// Max MMAP pool slots. 0 = disabled.
    pub task_index_max_mmap: u32,
    /// Bounded callchain dict data region size in MB. 0 = disabled.
    pub callchain_dict_region_mb: u64,
    /// Bounded metadata filename ring size in MB. 0 = disabled.
    pub metadata_filename_ring_mb: u64,
}

impl Default for FileLayoutConfig {
    fn default() -> Self {
        Self {
            ring_buffer_size_mb: DEFAULT_RING_BUFFER_SIZE_MB,
            num_numa_nodes: 1,
            slot_region_prealloc_mb: DEFAULT_SLOT_REGION_PREALLOC_MB,
            chunk_size_kb: 0,
            task_index_pid_ht_capacity: 0,
            task_index_max_records: 1 << 17, // 131072 records
            task_index_generation_depth:
                crate::daemon::pmu::task_event_index::DEFAULT_PID_GENERATION_DEPTH,
            task_index_max_mmap: 1 << 20, // 1048576 slots (8× typical pid_max/8)
            callchain_dict_region_mb: DEFAULT_PMU_CALLCHAIN_DICT_REGION_MB,
            metadata_filename_ring_mb: DEFAULT_PMU_METADATA_FILENAME_RING_MB,
        }
    }
}

fn validate_file_layout_config(config: &FileLayoutConfig) -> Result<()> {
    if config.ring_buffer_size_mb == 0 {
        bail!("ring_buffer_size_mb must be greater than 0");
    }
    if config.num_numa_nodes == 0 || config.num_numa_nodes as usize > MAX_NUMA_NODES {
        bail!(
            "num_numa_nodes must be in 1..={}, got {}",
            MAX_NUMA_NODES,
            config.num_numa_nodes
        );
    }
    Ok(())
}

/// Calculated file layout: offsets and sizes for each region.
#[derive(Debug, Clone)]
pub struct FileLayout {
    /// Total file size in bytes
    pub total_size: u64,
    /// Header region (offset 0, size 256)
    pub header_offset: u64,
    pub header_size: u64,
    /// Per-NUMA chunk-index region: sits between header and ring
    /// buffers. Zero offset/stride means the region was not allocated
    /// for this file.
    pub chunk_index_offset: u64,
    pub chunk_index_stride: u64,
    /// Task event region (fixed-64B slots carrying FORK/EXIT/COMM/MMAP*/MMAP2 events).
    pub task_event_offset: u64,
    pub task_event_size: u64,
    /// Per-NUMA ring buffer region (all same size)
    pub ring_buffers_offset: u64,
    pub ring_buffer_stride: u64,
    /// Number of sample slots per NUMA ring buffer
    pub slots_per_ring: u64,
    /// Number of NUMA nodes
    pub num_numa_nodes: u32,
    // ---- TaskEventIndex regions (Phase C) ----
    /// Deprecated PID index region. Always 0 in current format.
    pub task_index_ht_offset: u64,
    pub task_index_ht_size: u64,
    /// PID record array region offset and size.
    pub task_index_records_offset: u64,
    pub task_index_records_size: u64,
    /// MMAP slot pool region offset and size.
    pub task_index_mmap_offset: u64,
    pub task_index_mmap_size: u64,
    /// Capacities (for header writes).
    pub task_index_pid_ht_capacity: u32,
    pub task_index_max_records: u32,
    pub task_index_generation_depth: u32,
    pub task_index_max_mmap: u32,
    /// In-`.pmu` bounded callchain dict data region.
    pub callchain_dict_region_offset: u64,
    pub callchain_dict_region_size: u64,
    /// In-`.pmu` bounded metadata filename ring.
    pub metadata_filename_region_offset: u64,
    pub metadata_filename_region_size: u64,
}

/// Calculate the file layout from configuration.
///
/// Current format: main .pmu file = [Header][Ring Buffers][Task Event Region]
/// [TaskEventIndex][Callchain Dict][Metadata Dict].
///
/// All region sizes are page-aligned for mmap compatibility.
pub fn calculate_file_layout(config: &FileLayoutConfig) -> FileLayout {
    let num_numa = config.num_numa_nodes.max(1) as u64;

    // Header: fixed 256 bytes, page-aligned
    let header_offset = 0u64;
    let header_size = align_to_page(HEADER_SIZE);

    let ring_buffer_stride = align_to_page(config.ring_buffer_size_mb * 1024 * 1024);
    let slots_per_ring = ring_buffer_stride / RING_SAMPLE_SLOT_SIZE as u64;

    // Per-NUMA chunk-index region (16 B per chunk: first_time + last_time).
    // When `chunk_size_kb == 0` the region is omitted entirely and the
    // layout matches the v12 on-disk form byte-for-byte.
    let (chunk_index_offset, chunk_index_stride, chunk_index_total) = if config.chunk_size_kb > 0 {
        let chunk_bytes = config.chunk_size_kb * 1024;
        let chunk_slots = chunk_bytes / RING_SAMPLE_SLOT_SIZE as u64;
        let chunks_per_ring = if chunk_slots > 0 {
            slots_per_ring / chunk_slots
        } else {
            0
        };
        // 16 B per chunk (two u64).
        let stride = align_to_page(chunks_per_ring * 16);
        let total = stride * num_numa;
        (header_offset + header_size, stride, total)
    } else {
        (0, 0, 0)
    };

    // Ring buffers: after header + chunk-index region.
    let ring_buffers_offset = header_offset + header_size + chunk_index_total;

    // TaskEventIndex regions (Phase C): placed BEFORE the task event region
    // (after ring buffers). They are fixed-size and must not be overwritten
    // by the dynamically-growing task event region.
    let (
        task_index_ht_offset,
        task_index_ht_size,
        task_index_records_offset,
        task_index_records_size,
        task_index_mmap_offset,
        task_index_mmap_size,
        task_index_pid_ht_capacity,
        task_index_max_records,
        task_index_generation_depth,
        task_index_max_mmap,
        task_index_total_size,
    ) = if config.task_index_max_records > 0 {
        use crate::daemon::pmu::task_event_index::{
            MMAP_DONTNEED_CHUNK_SLOTS, MmapSlot, PidRecord,
        };

        let max_rec = config.task_index_max_records;
        let generation_depth = config.task_index_generation_depth.max(1);
        // Align mmap pool capacity to the DONTNEED chunk so the FIFO wrap
        // boundary always lands on a chunk boundary (avoiding split-region
        // madvise calls). Round down; clamp up to one chunk to keep the
        // periodic release path enabled.
        let raw_max_mm = config.task_index_max_mmap;
        let chunk = MMAP_DONTNEED_CHUNK_SLOTS;
        let max_mm = ((raw_max_mm / chunk) * chunk).max(chunk);
        if max_mm != raw_max_mm {
            log::info!(
                "[layout] aligned task_index_max_mmap: {} -> {} (chunk={} slots)",
                raw_max_mm,
                max_mm,
                chunk
            );
        }

        let rec_offset = ring_buffers_offset + ring_buffer_stride * num_numa;
        let rec_size = align_to_page((max_rec as u64) * std::mem::size_of::<PidRecord>() as u64);

        let mm_offset = rec_offset + rec_size;
        let mm_size = align_to_page((max_mm as u64) * std::mem::size_of::<MmapSlot>() as u64);

        let total = rec_size + mm_size;
        (
            0,
            0,
            rec_offset,
            rec_size,
            mm_offset,
            mm_size,
            0,
            max_rec,
            generation_depth,
            max_mm,
            total,
        )
    } else {
        (0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0)
    };

    // Task event region: no longer allocated (replaced by TaskEventIndex).
    // Set offset to the end of the TaskEventIndex regions (for compatibility
    // with older readers that probe task_event_offset), but size to 0.
    let task_event_offset =
        ring_buffers_offset + ring_buffer_stride * num_numa + task_index_total_size;
    let task_event_size = 0u64;

    let dict_base = task_event_offset;
    let callchain_dict_region_offset = if config.callchain_dict_region_mb > 0 {
        dict_base
    } else {
        0
    };
    // Round size DOWN to a 2 MiB multiple so the chunk-DONTNEED policy
    // attached in `spawn_dict_writer` (see `CALLCHAIN_DICT_DONTNEED_CHUNK_BYTES`)
    // never straddles the wrap edge. Zero size disables the dict path.
    let callchain_dict_region_size = {
        let raw = align_to_page(config.callchain_dict_region_mb * 1024 * 1024);
        let chunk = crate::daemon::pmu::allocator::CALLCHAIN_DICT_DONTNEED_CHUNK_BYTES;
        (raw / chunk) * chunk
    };

    let metadata_base = dict_base + callchain_dict_region_size;
    let metadata_filename_region_size =
        align_to_page(config.metadata_filename_ring_mb * 1024 * 1024);
    let metadata_filename_region_offset = if config.metadata_filename_ring_mb > 0 {
        metadata_base
    } else {
        0
    };

    let total_size = metadata_base + metadata_filename_region_size;

    FileLayout {
        total_size,
        header_offset,
        header_size,
        chunk_index_offset,
        chunk_index_stride,
        task_event_offset,
        task_event_size,
        ring_buffers_offset,
        ring_buffer_stride,
        slots_per_ring,
        num_numa_nodes: config.num_numa_nodes.max(1),
        task_index_ht_offset,
        task_index_ht_size,
        task_index_records_offset,
        task_index_records_size,
        task_index_mmap_offset,
        task_index_mmap_size,
        task_index_pid_ht_capacity,
        task_index_max_records,
        task_index_generation_depth,
        task_index_max_mmap,
        callchain_dict_region_offset,
        callchain_dict_region_size,
        metadata_filename_region_offset,
        metadata_filename_region_size,
    }
}

/// Align a size up to the nearest page boundary.
#[inline]
fn align_to_page(size: u64) -> u64 {
    (size + FILE_LAYOUT_ALIGNMENT - 1) & !(FILE_LAYOUT_ALIGNMENT - 1)
}

// ============================================================================
// PmuFile: fixed-size pre-allocated file with mmap support
// ============================================================================

use std::fs::{File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::os::unix::io::AsRawFd;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};

pub use crate::daemon::mapping::FileMapping as MmapRegion;

// ============================================================================
// HeaderStatsWriter: type-safe atomic updates to mmap'd header statistics
// ============================================================================

/// Type-safe wrapper for atomically updating runtime statistics in the
/// mmap'd PmuFileHeader.
///
/// All methods use `AtomicU64::from_ptr` + `fetch_add(Relaxed)` to update
/// the corresponding field in the shared mmap region. This is safe because:
/// - The header mmap is MAP_SHARED, so changes are visible to all mappings
/// - Each field is naturally aligned (u64 at 8-byte boundary in repr(C) struct)
/// - Relaxed ordering is sufficient for monotonic counters
///
/// Shared across all reader/writer/systop threads via `Arc<HeaderStatsWriter>`.
pub struct HeaderStatsWriter {
    mmap: MmapRegion,
}

// SAFETY: HeaderStatsWriter only performs atomic operations on the mmap region.
// MmapRegion is already Send + Sync.
unsafe impl Send for HeaderStatsWriter {}
unsafe impl Sync for HeaderStatsWriter {}

/// Declarative macro that generates a batch of counter helpers on
/// `HeaderStatsWriter`. Each entry `method_name => header_field` expands to
/// a `#[inline] pub fn method_name(&self, n: u64)` that performs an atomic
/// `fetch_add(n, Relaxed)` on the corresponding `PmuFileHeader` field via
/// the private `atomic_add` helper.
///
/// Using a macro keeps the 20+ counter definitions in a single compact
/// table instead of duplicating the 3-line body for every new statistic
/// field.
macro_rules! header_stat_counters {
    ( $( $method:ident => $field:ident ),+ $(,)? ) => {
        $(
            #[inline]
            pub fn $method(&self, n: u64) {
                unsafe {
                    self.atomic_add(std::mem::offset_of!(PmuFileHeader, $field), n);
                }
            }
        )+
    };
}

impl HeaderStatsWriter {
    /// Create a new HeaderStatsWriter from a header mmap region.
    pub fn new(mmap: MmapRegion) -> Self {
        Self { mmap }
    }

    /// Create a HeaderStatsWriter backed by anonymous mmap (for tests).
    #[cfg(test)]
    pub fn new_test() -> Self {
        let size = std::mem::size_of::<PmuFileHeader>();
        let ptr = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                size,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_PRIVATE | libc::MAP_ANONYMOUS,
                -1,
                0,
            )
        };
        assert_ne!(
            ptr,
            libc::MAP_FAILED,
            "mmap failed for test HeaderStatsWriter"
        );
        Self {
            mmap: unsafe { MmapRegion::from_raw_parts(ptr.cast(), size) },
        }
    }

    /// Atomically increment a u64 field at the given byte offset in the header.
    #[inline]
    unsafe fn atomic_add(&self, offset: usize, n: u64) {
        unsafe {
            let ptr = self.mmap.as_mut_ptr().add(offset) as *mut u64;
            std::sync::atomic::AtomicU64::from_ptr(ptr).fetch_add(n, Ordering::Relaxed);
        }
    }

    /// Atomically overwrite a u32 field at the given byte offset. Used
    /// for gauge-style statistics (e.g. `stats_fp_tracked`) where each
    /// wake fully replaces the published value rather than accumulating.
    #[inline]
    unsafe fn atomic_store_u32(&self, offset: usize, v: u32) {
        unsafe {
            let ptr = self.mmap.as_mut_ptr().add(offset) as *mut u32;
            std::sync::atomic::AtomicU32::from_ptr(ptr).store(v, Ordering::Relaxed);
        }
    }

    #[inline]
    unsafe fn atomic_store_u64(&self, offset: usize, v: u64) {
        unsafe {
            let ptr = self.mmap.as_mut_ptr().add(offset) as *mut u64;
            std::sync::atomic::AtomicU64::from_ptr(ptr).store(v, Ordering::Relaxed);
        }
    }

    /// Atomically read a u64 field at the given byte offset in the header.
    ///
    /// # Safety
    ///
    /// `offset` must be within the mapped header and 8-byte aligned, since it
    /// is cast to `*const u64` for the atomic load.
    #[inline]
    pub unsafe fn atomic_load(&self, offset: usize) -> u64 {
        unsafe {
            let ptr = self.mmap.as_ptr().add(offset) as *const u64;
            std::sync::atomic::AtomicU64::from_ptr(ptr as *mut u64).load(Ordering::Relaxed)
        }
    }

    // ------------------------------------------------------------------
    // Counter helpers — all generated from a single declarative macro.
    //
    // Each entry maps a public method name to a `PmuFileHeader` field.
    // The generated method performs `fetch_add(n, Relaxed)` on the
    // corresponding u64 via `atomic_add`. Both `inc_*` (event counters)
    // and `add_*_ns` (duration accumulators) share the same body; they
    // are only named differently for readability at call sites.
    // ------------------------------------------------------------------
    header_stat_counters! {
         inc_dropped                    => stats_dropped,
         inc_timeline_slots             => stats_timeline_slots,
         inc_timeline_lost              => stats_timeline_lost,
         inc_fork_count                 => stats_fork_count,
         inc_exec_count                 => stats_exec_count,
         inc_exit_count                 => stats_exit_count,
         inc_mmap_count                 => stats_mmap_count,
         inc_dict_hits                  => stats_dict_hits,
         inc_dict_misses                => stats_dict_misses,
         inc_sample_process_wake_count  => stats_sample_process_wake_count,
         inc_task_wake_count            => stats_task_wake_count,
         inc_dict_inserts               => stats_dict_inserts,
         inc_dict_wake_count            => stats_dict_wake_count,
         inc_task_events_read           => stats_task_events_read,
         inc_task_events_lost           => stats_task_events_lost,
         add_fp_evicted                 => stats_fp_evicted,
         add_task_record_full_drops     => stats_task_record_full_drops,
             add_task_mmap_full_drops       => stats_task_mmap_full_drops,
             add_mmap_filename_inserts      => stats_mmap_filename_inserts,
    add_task_prepared_dropped      => stats_task_prepared_dropped,
             add_mmap_pool_evicted          => stats_mmap_pool_evicted,
         add_metadata_filename_wraps      => stats_metadata_filename_wraps,
         add_metadata_filename_wrap_miss  => stats_metadata_filename_wrap_miss,
         add_metadata_filename_oversize_drops => stats_metadata_filename_oversize_drops,
         add_callchain_dict_wrap_count    => stats_callchain_dict_wrap_count,
         add_callchain_dict_overwrite_count => stats_callchain_dict_overwrite_count,
         add_callchain_dict_oversize_drop_count => stats_callchain_dict_oversize_drop_count,
     }
    // ----- Worker last-scheduled wall-clock helpers (v11) -----
    //
    // Every PMU worker thread publishes its own `CLOCK_REALTIME` (ns
    // since UNIX epoch) into the header right after `epoll_wait`
    // returns. `daemon status` reads these three words to show
    // `last scheduled` for ring / task writer / dict writer without
    // having to parse `/proc/<tid>/sched` — which historically
    // produced non-monotonic output across two consecutive `status`
    // invocations when a worker went idle.
    //
    // All three helpers use `fetch_max(Relaxed)` for two reasons:
    //   1. The ring group has N threads publishing into the same slot,
    //      so a commutative monotone reduce is required.
    //   2. `CLOCK_REALTIME` can step backwards (NTP slew). `fetch_max`
    //      guarantees a non-decreasing series even in that case, so
    //      `status` never reports an earlier time than a previous run.
    //
    // The `#[cold] cfg(test)` helper `now_wall_ns_for_tests` is public
    // below so unit tests can deterministically publish values without
    // pulling in `SystemTime::now` indirection.

    /// Ring-reader hot-path publish — single `LOCK CMPXCHG` + one
    /// `clock_gettime` vDSO call per `epoll_wait` return.
    #[inline]
    pub fn mark_ring_scheduled(&self) {
        self.publish_worker_wall_ns(
            std::mem::offset_of!(PmuFileHeader, stats_ring_last_scheduled_wall_ns),
            now_wall_ns(),
        );
    }

    /// Task-writer hot-path publish.
    #[inline]
    pub fn mark_task_scheduled(&self) {
        self.publish_worker_wall_ns(
            std::mem::offset_of!(PmuFileHeader, stats_task_last_scheduled_wall_ns),
            now_wall_ns(),
        );
    }

    /// Dict-writer hot-path publish.
    #[inline]
    pub fn mark_dict_scheduled(&self) {
        self.publish_worker_wall_ns(
            std::mem::offset_of!(PmuFileHeader, stats_dict_last_scheduled_wall_ns),
            now_wall_ns(),
        );
    }

    /// `fetch_max(Relaxed)` into the mmap'd header at `offset`.
    /// Private helper shared by the three `mark_*_scheduled` entry
    /// points above.
    #[inline]
    fn publish_worker_wall_ns(&self, offset: usize, now: u64) {
        unsafe {
            let ptr = self.mmap.as_mut_ptr().add(offset) as *const std::sync::atomic::AtomicU64;
            (*ptr).fetch_max(now, std::sync::atomic::Ordering::Relaxed);
        }
    }

    /// Atomically increment the per-NUMA sample counter for `numa_node`.
    ///
    /// Each Ring thread calls this (via `flush_ring_batch`) after
    /// publishing samples to its NUMA ring buffer. Multiple Ring threads on
    /// the same NUMA node may call concurrently — correctness is
    /// guaranteed by `fetch_add(Relaxed)`.
    #[inline]
    pub fn inc_samples_per_numa(&self, numa_node: usize, n: u64) {
        debug_assert!(numa_node < MAX_NUMA_NODES);
        unsafe {
            let base = std::mem::offset_of!(PmuFileHeader, stats_samples_per_numa);
            let offset = base + numa_node * std::mem::size_of::<u64>();
            self.atomic_add(offset, n);
        }
    }

    /// Atomically load the per-NUMA sample counter for `numa_node`.
    #[inline]
    pub fn load_samples_per_numa(&self, numa_node: usize) -> u64 {
        debug_assert!(numa_node < MAX_NUMA_NODES);
        unsafe {
            let base = std::mem::offset_of!(PmuFileHeader, stats_samples_per_numa);
            let offset = base + numa_node * std::mem::size_of::<u64>();
            self.atomic_load(offset)
        }
    }

    /// Store `task_event_size` in the header via mmap (non-atomic, single writer only).
    ///
    /// This is safe because:
    /// - Only the Systop Writer thread writes this field
    /// - u64 aligned writes are naturally atomic on x86_64/aarch64
    #[inline]
    pub fn store_task_event_size(&self, size: u64) {
        unsafe {
            let offset = std::mem::offset_of!(PmuFileHeader, task_event_size);
            let ptr = self.mmap.as_mut_ptr().add(offset) as *mut u64;
            ptr.write(size);
        }
    }

    /// Persist the callchain dict circular write cursor.
    ///
    /// Sole writer: Dict Writer thread, after every successful
    /// callchain entry write. Aligned u64 stores are atomic on
    /// supported architectures, so reuse readers see a coherent
    /// 8-byte value without locking.
    #[inline]
    pub fn store_callchain_dict_write_pos(&self, write_pos: u64) {
        unsafe {
            let offset = std::mem::offset_of!(PmuFileHeader, callchain_dict_write_pos);
            self.atomic_store_u64(offset, write_pos);
        }
    }

    /// Publish the current callchain dict gauge values. `active_count`
    /// is `fp_index.len()`, the other two are monotonic accumulators
    /// owned by the Dict Writer thread (duplicate skips) and the
    /// shared `CountingBloomFilter` (bloom decrement skips).
    #[inline]
    pub fn store_callchain_dict_gauges(
        &self,
        active_count: u64,
        duplicate_skipped: u64,
        bloom_decrement_skipped: u64,
    ) {
        unsafe {
            self.atomic_store_u64(
                std::mem::offset_of!(PmuFileHeader, stats_callchain_dict_active_count),
                active_count,
            );
            self.atomic_store_u64(
                std::mem::offset_of!(PmuFileHeader, stats_callchain_dict_duplicate_skipped),
                duplicate_skipped,
            );
            self.atomic_store_u64(
                std::mem::offset_of!(PmuFileHeader, stats_callchain_dict_bloom_decrement_skipped),
                bloom_decrement_skipped,
            );
        }
    }

    // ------------------------------------------------------------------
    // Batched flush APIs — one atomic per non-zero counter per drain pass.
    //
    // Hot paths (Ring per-sample dict hit/miss, Dict Writer per-insert,
    // Task Writer per-wake) accumulate into a stack-resident `*Batch`
    // struct and call one of these helpers at the natural batch boundary,
    // replacing O(N) `LOCK XADD` on shared cache lines with O(1). Zero
    // fields emit zero atomics.
    // ------------------------------------------------------------------

    /// Flush a Ring thread's per-drain-pass counters.
    #[inline]
    pub fn flush_ring_batch(&self, b: &RingStatsBatch, numa_node: usize) {
        if b.samples_processed > 0 {
            self.inc_samples_per_numa(numa_node, b.samples_processed);
        }
        if b.dropped > 0 {
            self.inc_dropped(b.dropped);
        }
        if b.dict_hits > 0 {
            self.inc_dict_hits(b.dict_hits);
        }
        if b.dict_misses > 0 {
            self.inc_dict_misses(b.dict_misses);
        }
        if b.wake_count > 0 {
            self.inc_sample_process_wake_count(b.wake_count);
        }
    }

    #[inline]
    pub fn store_dict_region_stats(&self, used_bytes: u64, size_bytes: u64) {
        unsafe {
            let used_offset = std::mem::offset_of!(PmuFileHeader, stats_dict_region_used_bytes);
            let size_offset = std::mem::offset_of!(PmuFileHeader, stats_dict_region_size_bytes);
            (self.mmap.as_mut_ptr().add(used_offset) as *mut u64).write(used_bytes);
            (self.mmap.as_mut_ptr().add(size_offset) as *mut u64).write(size_bytes);
        }
    }

    #[inline]
    pub fn store_metadata_filename_used_bytes(&self, used_bytes: u64) {
        unsafe {
            let offset = std::mem::offset_of!(PmuFileHeader, stats_metadata_filename_used_bytes);
            let ptr = self.mmap.as_mut_ptr().add(offset) as *mut u64;
            ptr.write(used_bytes);
        }
    }

    #[inline]
    pub fn store_metadata_filename_write_pos(&self, write_pos: u64) {
        unsafe {
            let offset = std::mem::offset_of!(PmuFileHeader, metadata_filename_write_pos);
            let ptr = self.mmap.as_mut_ptr().add(offset) as *mut u64;
            ptr.write(write_pos);
        }
    }

    /// Persist the TaskEventIndex MMAP pool FIFO write cursor.
    /// Plain `ptr.write` (not atomic): only the task-writer thread writes
    /// it, and aligned `u64` stores are naturally atomic on x86_64/aarch64.
    #[inline]
    pub fn store_task_mmap_write_pos(&self, write_pos: u64) {
        unsafe {
            let offset = std::mem::offset_of!(PmuFileHeader, task_mmap_write_pos);
            let ptr = self.mmap.as_mut_ptr().add(offset) as *mut u64;
            ptr.write(write_pos);
        }
    }

    #[inline]
    pub fn store_metadata_filename_active_count(&self, active_count: u64) {
        unsafe {
            let offset = std::mem::offset_of!(PmuFileHeader, stats_metadata_filename_active_count);
            let ptr = self.mmap.as_mut_ptr().add(offset) as *mut u64;
            ptr.write(active_count);
        }
    }

    #[inline]
    pub fn store_mmap_pool_used_bytes(&self, used_bytes: u64) {
        unsafe {
            let offset = std::mem::offset_of!(PmuFileHeader, stats_mmap_pool_used_bytes);
            let ptr = self.mmap.as_mut_ptr().add(offset) as *mut u64;
            ptr.write(used_bytes);
        }
    }

    /// Flush a Dict Writer's per-wake counters.
    #[inline]
    pub fn flush_dict_batch(&self, b: &DictThreadStatsBatch) {
        if b.dict_inserts > 0 {
            self.inc_dict_inserts(b.dict_inserts);
        }
        if b.dropped > 0 {
            self.inc_dropped(b.dropped);
        }
        if b.wake_count > 0 {
            self.inc_dict_wake_count(b.wake_count);
        }
        if b.mmap_filename_inserts > 0 {
            self.add_mmap_filename_inserts(b.mmap_filename_inserts);
        }
        if b.metadata_filename_oversize_drops > 0 {
            self.add_metadata_filename_oversize_drops(b.metadata_filename_oversize_drops);
        }
        if b.metadata_filename_wraps > 0 {
            self.add_metadata_filename_wraps(b.metadata_filename_wraps);
        }
        if b.callchain_dict_wrap_count > 0 {
            self.add_callchain_dict_wrap_count(b.callchain_dict_wrap_count);
        }
        if b.callchain_dict_overwrite_count > 0 {
            self.add_callchain_dict_overwrite_count(b.callchain_dict_overwrite_count);
        }
        if b.callchain_dict_oversize_drop_count > 0 {
            self.add_callchain_dict_oversize_drop_count(b.callchain_dict_oversize_drop_count);
        }
    }

    /// Flush a Task Writer's per-wake counters.
    /// Task-tracking counters are batched via `BatchStats::flush` separately.
    #[inline]
    pub fn flush_task_batch(&self, b: &TaskThreadStatsBatch) {
        if b.wake_count > 0 {
            self.inc_task_wake_count(b.wake_count);
        }
        if b.record_full_drops > 0 {
            self.add_task_record_full_drops(b.record_full_drops);
        }
        if b.mmap_full_drops > 0 {
            self.add_task_mmap_full_drops(b.mmap_full_drops);
        }
        if b.mmap_evicted_slots > 0 {
            self.add_mmap_pool_evicted(b.mmap_evicted_slots);
        }
        self.store_mmap_pool_used_bytes(b.mmap_pool_used_bytes);
    }
}

/// Return the current `CLOCK_REALTIME` in nanoseconds since the UNIX
/// epoch. Used by `HeaderStatsWriter::mark_{ring,task,dict}_scheduled`
/// to publish each worker's last-wakeup timestamp into the mmap'd
/// `.pmu` header. `SystemTime::now()` goes through the glibc vDSO on
/// Linux (no real syscall); the returned value is clamped to `0` on
/// the (theoretically impossible) pre-epoch case so the header word
/// remains a well-formed `u64`.
#[inline]
fn now_wall_ns() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0)
}

// ---------------------------------------------------------------------------
// Per-thread stack-resident batch accumulators.
//
// Plain `u64` counters — no atomics, no padding — so the compiler can keep
// hot fields in registers between samples. Live on the stack of the hot
// loop; flushed via `HeaderStatsWriter::flush_*_batch` at the batch boundary.
// ---------------------------------------------------------------------------

/// Per-drain-pass Ring thread counters.
#[derive(Debug, Default, Clone, Copy)]
pub struct RingStatsBatch {
    pub samples_processed: u64,
    pub dropped: u64,
    pub dict_hits: u64,
    pub dict_misses: u64,
    /// epoll wakeups + voluntary `yield_now()` reschedules.
    pub wake_count: u64,
}

impl RingStatsBatch {
    #[inline]
    pub fn new() -> Self {
        Self::default()
    }
    #[inline]
    pub fn reset(&mut self) {
        *self = Self::default();
    }
}

/// Per-wake Dict thread counters.
#[derive(Debug, Default, Clone, Copy)]
pub struct DictThreadStatsBatch {
    pub dict_inserts: u64,
    pub dropped: u64,
    /// epoll wakeups + voluntary yields.
    pub wake_count: u64,
    /// MMAP2 FNAM (filename) dict entries persisted this wake. Header
    /// flush wiring is introduced in task 9 of the refactor plan; the
    /// field is already carried here so callers can accumulate counts
    /// without type churn when that wiring lands.
    pub mmap_filename_inserts: u64,
    /// Metadata filename entries dropped because the entry size exceeds the
    /// filename ring's bounded capacity.
    pub metadata_filename_oversize_drops: u64,
    /// Number of times the metadata filename ring wrapped past its tail this wake.
    pub metadata_filename_wraps: u64,

    /// Number of times the circular allocator wrapped past the region tail this wake.
    pub callchain_dict_wrap_count: u64,
    /// Number of legal entries displaced (and unhooked from the hash table) this wake.
    pub callchain_dict_overwrite_count: u64,
    /// Number of write requests rejected because `entry_size > region_size` this wake.
    pub callchain_dict_oversize_drop_count: u64,
}

impl DictThreadStatsBatch {
    #[inline]
    pub fn new() -> Self {
        Self::default()
    }
    #[inline]
    pub fn reset(&mut self) {
        *self = Self::default();
    }
}

/// Per-wake Task Writer counters.
/// Task-tracking counters are batched separately via `BatchStats`.
#[derive(Debug, Default, Clone, Copy)]
pub struct TaskThreadStatsBatch {
    pub wake_count: u64,
    pub record_full_drops: u64,
    pub mmap_full_drops: u64,
    pub generation_overwrites: u64,
    pub mmap_evicted_slots: u64,
    pub mmap_pool_used_bytes: u64,
}

impl TaskThreadStatsBatch {
    #[inline]
    pub fn new() -> Self {
        Self::default()
    }
    #[inline]
    pub fn reset(&mut self) {
        *self = Self::default();
    }
}

/// The main PMU file handle.
///
/// Manages a fixed-size, pre-allocated .pmu file with mmap support.
/// Created at startup, the file size never changes during runtime.
pub struct PmuFile {
    file: File,
    path: PathBuf,
    header: PmuFileHeader,
    layout: FileLayout,
    readonly: bool,
}

impl PmuFile {
    /// Create a new .pmu file with the given layout configuration.
    ///
    /// This will:
    /// 1. Check available disk space
    /// 2. Create the file and pre-allocate it using fallocate(2)
    /// 3. Write the file header
    /// 4. Zero-initialize all regions
    pub fn create(
        path: &Path,
        config: &FileLayoutConfig,
        header_init: &PmuFileHeader,
    ) -> Result<Self> {
        validate_file_layout_config(config)?;
        let layout = calculate_file_layout(config);

        // Check disk space (main file only, .pmu.proc is no longer created)
        check_disk_space(path, layout.total_size)?;

        // Create file
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(true)
            .mode(if header_init.flags & PMU_FLAG_TIMELINE != 0 {
                0o600
            } else {
                0o666
            })
            .open(path)
            .with_context(|| format!("failed to create PMU file: {}", path.display()))?;

        // Pre-allocate using fallocate(2) for guaranteed space reservation
        let fd = file.as_raw_fd();
        let ret = unsafe { libc::fallocate(fd, 0, 0, layout.total_size as libc::off_t) };
        if ret != 0 {
            let err = std::io::Error::last_os_error();
            // Fallback to ftruncate if fallocate is not supported (e.g., some filesystems)
            let ret2 = unsafe { libc::ftruncate(fd, layout.total_size as libc::off_t) };
            if ret2 != 0 {
                bail!(
                    "failed to pre-allocate PMU file ({} bytes): fallocate: {}, ftruncate: {}",
                    layout.total_size,
                    err,
                    std::io::Error::last_os_error()
                );
            }
        }

        // Build the complete header with layout information
        let mut header = *header_init;
        header.magic = *PMU_MAGIC;
        header.version = PMU_FORMAT_VERSION;
        header.ring_buffers_offset = layout.ring_buffers_offset;
        header.ring_buffer_stride = layout.ring_buffer_stride;
        header.task_event_offset = layout.task_event_offset;
        header.task_event_size = layout.task_event_size;
        header.chunk_index_offset = layout.chunk_index_offset;
        header.chunk_index_stride = layout.chunk_index_stride;
        // TaskEventIndex regions (Phase C)
        header.task_pid_ht_offset = 0;
        header.task_pid_ht_capacity = 0;
        header.task_pid_record_offset = layout.task_index_records_offset;
        header.task_pid_record_max = layout.task_index_max_records;
        header.task_pid_generation_depth = layout.task_index_generation_depth;
        header.task_mmap_pool_offset = layout.task_index_mmap_offset;
        header.task_mmap_pool_max = layout.task_index_max_mmap;
        header.callchain_dict_region_offset = layout.callchain_dict_region_offset;
        header.callchain_dict_region_size = layout.callchain_dict_region_size;
        header.metadata_filename_region_offset = layout.metadata_filename_region_offset;
        header.metadata_filename_region_size = layout.metadata_filename_region_size;
        header.metadata_filename_write_pos = 0;
        // RAW_EVENTS flag is always set; task_event_size will be updated by Systop Writer on close
        header.flags |= PMU_FLAG_RAW_EVENTS;
        header.num_numa_nodes = layout.num_numa_nodes;
        header.ring_head = [0u64; MAX_NUMA_NODES];

        // Write header at offset 0
        let mut f = &file;
        f.seek(SeekFrom::Start(0))?;
        f.write_all(header.to_bytes())?;
        f.flush()?;

        let pmu_file = Self {
            file,
            path: path.to_path_buf(),
            header,
            layout,
            readonly: false,
        };

        Ok(pmu_file)
    }

    /// Open an existing .pmu file and validate its header.
    pub fn open(path: &Path) -> Result<Self> {
        Self::open_impl(path, true)
    }

    /// Open an existing .pmu file in read-only mode.
    /// Used by PmuFileReader and convert commands that don't need write access.
    pub fn open_readonly(path: &Path) -> Result<Self> {
        Self::open_impl(path, false)
    }

    fn open_impl(path: &Path, writable: bool) -> Result<Self> {
        let mut file = OpenOptions::new()
            .read(true)
            .write(writable)
            .open(path)
            .with_context(|| format!("failed to open PMU file: {}", path.display()))?;

        // Read and validate header
        let mut header_bytes = [0u8; 1024];
        file.seek(SeekFrom::Start(0))?;
        file.read_exact(&mut header_bytes)?;
        let mut header = PmuFileHeader::from_bytes(&header_bytes);
        header.validate()?;
        if writable && header.version != PMU_FORMAT_VERSION {
            bail!(
                "legacy .pmu v{} is read-only; use a new output file for v{}",
                header.version,
                PMU_FORMAT_VERSION
            );
        }
        if header.version == 19 {
            header.flags &= !PMU_FLAG_TIMELINE;
            header.stats_timeline_slots = 0;
            header.stats_timeline_lost = 0;
            header.timeline_start_ns = 0;
        }

        // Reconstruct layout from header
        let layout = FileLayout {
            total_size: {
                let meta = file.metadata()?;
                meta.len()
            },
            header_offset: 0,
            header_size: align_to_page(HEADER_SIZE),
            chunk_index_offset: header.chunk_index_offset,
            chunk_index_stride: header.chunk_index_stride,
            ring_buffers_offset: header.ring_buffers_offset,
            ring_buffer_stride: header.ring_buffer_stride,
            slots_per_ring: header.ring_buffer_stride / RING_SAMPLE_SLOT_SIZE as u64,
            num_numa_nodes: header.num_numa_nodes,
            task_event_offset: header.task_event_offset,
            task_event_size: header.task_event_size,
            // TaskEventIndex regions from header
            task_index_ht_offset: 0,
            task_index_ht_size: 0,
            task_index_records_offset: header.task_pid_record_offset,
            task_index_records_size: if header.task_pid_record_max > 0 {
                align_to_page((header.task_pid_record_max as u64) * 64)
            } else {
                0
            },
            task_index_mmap_offset: header.task_mmap_pool_offset,
            task_index_mmap_size: if header.task_mmap_pool_max > 0 {
                align_to_page((header.task_mmap_pool_max as u64) * 64)
            } else {
                0
            },
            task_index_pid_ht_capacity: header.task_pid_ht_capacity,
            task_index_max_records: header.task_pid_record_max,
            task_index_generation_depth: header.task_pid_generation_depth.max(1),
            task_index_max_mmap: header.task_mmap_pool_max,
            callchain_dict_region_offset: header.callchain_dict_region_offset,
            callchain_dict_region_size: header.callchain_dict_region_size,
            metadata_filename_region_offset: header.metadata_filename_region_offset,
            metadata_filename_region_size: header.metadata_filename_region_size,
        };

        Ok(Self {
            file,
            path: path.to_path_buf(),
            header,
            layout,
            readonly: !writable,
        })
    }

    /// Memory-map a region of a specific file descriptor.
    fn mmap_region_fd(&self, fd: i32, offset: u64, size: u64) -> Result<MmapRegion> {
        MmapRegion::new(fd, offset, size, !self.readonly)
            .with_context(|| format!("mmap failed for region at offset={offset}, size={size}"))
    }

    /// Memory-map a region of the file.
    ///
    /// Returns a type-safe MmapRegion that automatically unmaps on drop.
    /// Uses MAP_SHARED so changes are visible to other mappings and
    /// written back to the file by the OS page cache.
    pub fn mmap_region(&self, offset: u64, size: u64) -> Result<MmapRegion> {
        self.mmap_region_fd(self.file.as_raw_fd(), offset, size)
    }

    /// Memory-map the header region (for atomic updates to ring_head, etc.)
    pub fn mmap_header(&self) -> Result<MmapRegion> {
        self.mmap_region(self.layout.header_offset, self.layout.header_size)
    }

    /// Return true when this `.pmu` file contains bounded dict regions.
    pub fn has_embedded_dict_regions(&self) -> bool {
        self.layout.callchain_dict_region_offset != 0
            && self.layout.callchain_dict_region_size != 0
            && self.layout.metadata_filename_region_offset != 0
            && self.layout.metadata_filename_region_size != 0
    }

    /// Memory-map the in-`.pmu` callchain dict data region.
    pub fn mmap_callchain_dict_region(&self) -> Result<Option<MmapRegion>> {
        if self.layout.callchain_dict_region_offset == 0
            || self.layout.callchain_dict_region_size == 0
        {
            return Ok(None);
        }
        Ok(Some(self.mmap_region(
            self.layout.callchain_dict_region_offset,
            self.layout.callchain_dict_region_size,
        )?))
    }

    /// Memory-map the in-`.pmu` metadata filename ring data region.
    pub fn mmap_metadata_filename_region(&self) -> Result<Option<MmapRegion>> {
        if self.layout.metadata_filename_region_offset == 0
            || self.layout.metadata_filename_region_size == 0
        {
            return Ok(None);
        }
        Ok(Some(self.mmap_region(
            self.layout.metadata_filename_region_offset,
            self.layout.metadata_filename_region_size,
        )?))
    }

    /// Memory-map a specific NUMA node's ring buffer region.
    pub fn mmap_ring_buffer(&self, numa_node: u32) -> Result<MmapRegion> {
        if numa_node >= self.layout.num_numa_nodes {
            bail!(
                "NUMA node {} out of range (max {})",
                numa_node,
                self.layout.num_numa_nodes - 1
            );
        }
        let offset =
            self.layout.ring_buffers_offset + numa_node as u64 * self.layout.ring_buffer_stride;
        self.mmap_region(offset, self.layout.ring_buffer_stride)
    }

    /// Memory-map a specific NUMA node's chunk-index slab (the
    /// per-chunk `(first_time, last_time)` table inserted between
    /// the header and the ring buffers). Returns `Ok(None)` when
    /// the file was produced without a chunk-index region.
    pub fn mmap_chunk_index_slab(&self, numa_node: u32) -> Result<Option<MmapRegion>> {
        if self.layout.chunk_index_stride == 0 || self.layout.chunk_index_offset == 0 {
            return Ok(None);
        }
        if numa_node >= self.layout.num_numa_nodes {
            bail!(
                "NUMA node {} out of range (max {})",
                numa_node,
                self.layout.num_numa_nodes - 1
            );
        }
        let offset =
            self.layout.chunk_index_offset + numa_node as u64 * self.layout.chunk_index_stride;
        Ok(Some(
            self.mmap_region(offset, self.layout.chunk_index_stride)?,
        ))
    }

    /// Get a reference to the file header.
    pub fn header(&self) -> &PmuFileHeader {
        &self.header
    }

    /// Get a reference to the file layout.
    pub fn layout(&self) -> &FileLayout {
        &self.layout
    }

    /// Get the file path.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Get the raw file descriptor.
    pub fn raw_fd(&self) -> i32 {
        self.file.as_raw_fd()
    }

    /// Get the ring buffer byte offset for a specific NUMA node.
    pub fn ring_buffer_offset(&self, numa_node: u32) -> u64 {
        self.layout.ring_buffers_offset + numa_node as u64 * self.layout.ring_buffer_stride
    }

    /// Get the number of sample slots per ring buffer.
    pub fn slots_per_ring(&self) -> u64 {
        self.layout.slots_per_ring
    }

    /// Update the header on disk (flush current in-memory header to file).
    pub fn flush_header(&mut self) -> Result<()> {
        let f = &mut self.file;
        f.seek(SeekFrom::Start(0))?;
        f.write_all(self.header.to_bytes())?;
        f.flush()?;
        Ok(())
    }

    /// Set the ring-local ring_head for a specific NUMA node and flush the header to disk.
    pub fn set_ring_head_and_flush(&mut self, numa_node: u32, write_pos: u64) -> Result<()> {
        self.header.ring_head[numa_node as usize] = if self.layout.slots_per_ring == 0 {
            0
        } else {
            write_pos % self.layout.slots_per_ring
        };
        self.flush_header()
    }

    /// Get mutable access to the header (for setting fields before flush).
    pub fn header_mut(&mut self) -> &mut PmuFileHeader {
        &mut self.header
    }

    /// Read the persisted callchain dict circular write cursor.
    ///
    /// Returns the raw header value without bounds checking. Reuse path
    /// callers must validate it against `callchain_dict_region_size` and
    /// treat out-of-range values as 0 (corrupt sentinel).
    #[inline]
    pub fn callchain_dict_write_pos(&self) -> u64 {
        self.header.callchain_dict_write_pos
    }
}

/// Check if there is enough disk space to create a file of the given size.
pub(super) fn check_disk_space(path: &Path, required_bytes: u64) -> Result<()> {
    // Get the parent directory (or current dir if none).
    // Note: Path::parent() returns Some("") for bare filenames like "foo.data",
    // so we also need to handle the empty-string case.
    let dir = match path.parent() {
        Some(p) if p.as_os_str().is_empty() => Path::new("."),
        Some(p) => p,
        None => Path::new("."),
    };

    // Ensure parent directory exists
    if !dir.exists() {
        std::fs::create_dir_all(dir)
            .with_context(|| format!("failed to create directory: {}", dir.display()))?;
    }

    // Use statvfs to check available space
    let dir_cstr = std::ffi::CString::new(dir.to_string_lossy().as_bytes())
        .context("invalid path for statvfs")?;

    let mut stat: libc::statvfs = unsafe { std::mem::zeroed() };
    let ret = unsafe { libc::statvfs(dir_cstr.as_ptr(), &mut stat) };
    if ret != 0 {
        // Can't check space, proceed anyway with a warning
        log::warn!(
            "cannot check disk space for {}: {}",
            dir.display(),
            std::io::Error::last_os_error()
        );
        return Ok(());
    }

    let available_bytes = stat.f_bavail as u64 * stat.f_bsize as u64;
    if available_bytes < required_bytes {
        bail!(
            "insufficient disk space for PMU file: need {} bytes ({:.1} MB), \
             available {} bytes ({:.1} MB) on {}",
            required_bytes,
            required_bytes as f64 / (1024.0 * 1024.0),
            available_bytes,
            available_bytes as f64 / (1024.0 * 1024.0),
            dir.display()
        );
    }

    Ok(())
}

// ============================================================================
// ============================================================================
// RingBufferWriter: writes samples to a NUMA-specific ring buffer region
// ============================================================================

use super::super::super::writer::MmapRingWriter;

/// Writes RingSampleSlot entries to a fixed-size ring buffer region in the PMU file.
///
/// Uses mmap (MAP_SHARED) for ring buffer writes — zero-syscall memcpy
/// directly into the page cache. Old slot reads also go through mmap,
/// eliminating pread(2) overhead.
///
/// Header updates use a separate mmap (MAP_SHARED) for atomic ring_head updates.
///
/// Each NUMA node has one RingBufferWriter instance, owned by the writer thread.
///
/// **Legacy type.** After the Reader-writes-ring refactor, live sampling no
/// longer goes through `RingBufferWriter` — Readers commit slots directly
/// via `SharedNumaRingWriter`. This single-threaded writer is retained
/// purely for offline tooling (`convert`, `bench`) and tests that populate
/// a .pmu file without a running PMU profiler.
pub struct RingBufferWriter {
    /// Size of the ring buffer in bytes
    #[allow(dead_code)]
    ring_size: u64,
    /// Number of sample slots in this ring buffer
    slots_count: u64,
    /// Current write position (slot index, wraps around)
    write_pos: u64,
    /// Total samples written (monotonically increasing, for statistics)
    total_written: u64,
    /// mmap-based ring buffer writer (zero-syscall reads and writes)
    ring_mmap: MmapRingWriter,
    /// mmap'd header region (for updating ring_head atomically)
    header_mmap: MmapRegion,
    /// NUMA node index (for header ring_head update)
    numa_node: u32,
}

impl RingBufferWriter {
    /// Create a new RingBufferWriter for a specific NUMA node.
    pub fn new(pmu_file: &PmuFile, numa_node: u32) -> Result<Self> {
        let layout = pmu_file.layout();
        let ring_size = layout.ring_buffer_stride;
        let slots_count = layout.slots_per_ring;

        let ring_base_offset =
            layout.ring_buffers_offset + numa_node as u64 * layout.ring_buffer_stride;

        // mmap the ring buffer region for zero-syscall reads and writes.
        let ring_mmap = MmapRingWriter::open(pmu_file.path(), ring_base_offset, ring_size)
            .context("failed to mmap ring buffer region")?;
        log::info!(
            "RingBufferWriter NUMA {}: using {} backend (ring_size={}, slots={})",
            numa_node,
            ring_mmap.backend_name(),
            ring_size,
            slots_count
        );

        let header_mmap = pmu_file.mmap_header()?;

        Ok(Self {
            ring_size,
            slots_count,
            write_pos: 0,
            total_written: 0,
            ring_mmap,
            header_mmap,
            numa_node,
        })
    }

    /// Write a sample to the ring buffer (legacy offline-only path).
    ///
    /// Originally the Data Writer's hot path; now only used by bench
    /// and `convert` tests that populate a .pmu file without a running
    /// live PMU profiler. The Data Writer has been retired in favor of
    /// `SharedNumaRingWriter` + direct Reader-side commit.
    pub fn write_sample(&mut self, slot: &RingSampleSlot) -> Result<()> {
        let slot_idx = self.write_pos % self.slots_count;
        let byte_offset = slot_idx as usize * RING_SAMPLE_SLOT_SIZE;

        self.ring_mmap.write_at(byte_offset, &slot.to_bytes());

        self.write_pos += 1;
        self.total_written += 1;

        Ok(())
    }

    /// Publish the current `write_pos` to the mmap'd header.
    #[inline]
    pub fn flush_header_ring_head(&self) {
        self.update_header_ring_head();
    }

    /// Hint the kernel to start writing back dirty pages.
    pub fn flush(&mut self) -> Result<()> {
        self.ring_mmap.sync_async()
    }

    pub fn write_pos(&self) -> u64 {
        self.write_pos
    }
    pub fn total_written(&self) -> u64 {
        self.total_written
    }
    pub fn slots_count(&self) -> u64 {
        self.slots_count
    }

    /// Read a slot from the ring buffer via mmap (zero-syscall).
    #[inline]
    fn read_slot_from_mmap(&self, slot_idx: usize) -> RingSampleSlot {
        let byte_offset = slot_idx * RING_SAMPLE_SLOT_SIZE;
        let mut buf = [0u8; RING_SAMPLE_SLOT_SIZE];
        self.ring_mmap.read_at(byte_offset, &mut buf);
        RingSampleSlot::from_bytes(&buf)
    }

    /// Fast path for `write_sample` Step 2: read only the 4-byte `pid`
    /// field from a slot without allocating and deserializing the full
    /// 32-byte `RingSampleSlot` struct.
    ///
    /// Layout anchor: `pid` lives at `bytes[16..20]` of each slot (after
    /// `time: u64` and `fingerprint: u64`). Keep this in sync with
    /// `RingSampleSlot::to_bytes` and `RING_SAMPLE_SLOT_PID_OFFSET`.
    #[inline]
    fn read_slot_pid_from_mmap(&self, slot_idx: usize) -> u32 {
        let pid_offset = slot_idx * RING_SAMPLE_SLOT_SIZE + RING_SAMPLE_SLOT_PID_OFFSET;
        let mut buf = [0u8; 4];
        self.ring_mmap.read_at(pid_offset, &mut buf);
        u32::from_ne_bytes(buf)
    }

    fn update_header_ring_head(&self) {
        let head = if self.slots_count == 0 {
            0
        } else {
            self.write_pos % self.slots_count
        };
        let ring_head_base = std::mem::offset_of!(PmuFileHeader, ring_head);
        let ring_head_offset = ring_head_base + self.numa_node as usize * 8;
        unsafe {
            let ptr = self.header_mmap.as_mut_ptr().add(ring_head_offset);
            let head_ptr = ptr as *mut u64;
            std::sync::atomic::AtomicU64::from_ptr(head_ptr).store(head, Ordering::Release);
        }
    }
}

impl Drop for RingBufferWriter {
    fn drop(&mut self) {
        // Flush any remaining buffered data to disk before dropping
        if let Err(e) = self.flush() {
            log::error!(
                "RingBufferWriter NUMA {}: flush on drop failed: {}",
                self.numa_node,
                e
            );
        }
    }
}

// ============================================================================
// SharedNumaRingWriter: multi-Reader shared mmap ring writer (per NUMA node)
// ============================================================================

/// Byte offset of the `pid` field within a serialized `RingSampleSlot`.
///
/// Layout anchor: `RingSampleSlot::to_bytes` writes `time: u64` at `[0..8]`,
/// `fingerprint: u64` at `[8..16]`, and `pid: u32` at `[16..20]`. Readers use
/// this constant to peek at an old slot's pid without deserializing the
/// entire 32-byte slot.
pub const RING_SAMPLE_SLOT_PID_OFFSET: usize = 16;

/// Byte offset of the `fingerprint` field within a serialized `RingSampleSlot`.
///
/// Layout anchor: `RingSampleSlot::to_bytes` writes `time: u64` at `[0..8]`
/// followed by `fingerprint: u64` at `[8..16]`. Readers use this constant
/// to peek at an old slot's fingerprint (before overwriting it) so they can
/// accumulate a `Dec` in their thread-local `fp_delta` for the callchain
/// refcount pipeline.
pub const RING_SAMPLE_SLOT_FP_OFFSET: usize = 8;

/// A shared, `Arc`-wrapped ring buffer writer that supports concurrent
/// multi-Reader writes into a single per-NUMA ring buffer region.
///
/// Each NUMA node has exactly one `SharedNumaRingWriter`, shared by all
/// Reader threads pinned to CPUs of that NUMA node. Readers coordinate
/// their write positions via the `write_pos` atomic counter:
///
/// 1. On each epoll wakeup a Reader calls `fetch_add_slots(N)` exactly
///    once to reserve a contiguous run of `N` slot indices `[seq0 ..
///    seq0 + N)`.
/// 2. The Reader then writes its slots sequentially by calling
///    `write_slot_at(seq0 + i, &slot)` for `i ∈ [0, N)`.
/// 3. When a slot index satisfies `seq >= slots_count`, the Reader first
///    calls `read_old_pid_at(seq)` to learn the pid being overwritten
///    (so it can attribute a Dec to that pid in its refcount delta).
/// 4. After finishing the N writes, the Reader calls
///    `publish_ring_head(seq0 + N)` to update the mmap'd header so that
///    consumers (`daemon status`, `convert`, `pmu top`) can see the new
///    write head.
///
/// # Why this is safe without per-slot synchronization
///
/// `MmapRingWriter::write_at` is a pure `ptr::copy_nonoverlapping` into a
/// MAP_SHARED region. Two Reader threads will never target overlapping
/// byte ranges as long as they reserve disjoint `seq` runs via the
/// `write_pos` atomic counter — which `fetch_add` guarantees. Because
/// `slots_count` is orders of magnitude larger than the number of
/// concurrent Readers per NUMA (thousands of slots vs. tens of Readers),
/// two Readers are effectively never racing on the same cache line.
///
/// All fields that are mutated after construction are behind either an
/// atomic type or an mmap pointer, so `&self` methods suffice.
pub struct SharedNumaRingWriter {
    /// Monotonically-increasing slot sequence counter. Reader calls
    /// `fetch_add_slots(N)` to reserve `[seq0, seq0 + N)`.
    write_pos: AtomicU64,
    /// Number of 36B slots in this ring buffer (wraps occur modulo this).
    slots_count: u64,
    /// NUMA node index this writer belongs to (indexes into
    /// `header.ring_head[numa_node]`).
    numa_node: u32,
    /// mmap handle for the ring buffer region (zero-syscall memcpy).
    ring_mmap: MmapRingWriter,
    /// mmap handle for the file header (for atomic `ring_head[numa]`
    /// updates). Kept alive for the lifetime of this writer.
    header_mmap: MmapRegion,
    /// mmap handle for this NUMA node's chunk-index slab (the
    /// per-chunk `(first_time, last_time)` table). `None` when the
    /// file was produced without a chunk-index region.
    chunk_index_mmap: Option<MmapRegion>,

    // ---- Chunk bitmap fields ----
    /// Per-chunk occupancy bitmap for overwrite protection.
    chunk_bitmap: Arc<ChunkBitmap>,
    /// Number of slots per chunk (= chunk_bytes / RING_SAMPLE_SLOT_SIZE).
    chunk_slots: u64,
    /// Chunk size in bytes (page-aligned).
    chunk_bytes: u64,
    /// Total number of chunks in this ring.
    chunks_count: u32,
}

// ============================================================================
// ChunkBitmap: per-chunk occupancy bitmap for overwrite protection
// ============================================================================

/// Cache-line aligned `AtomicU64` wrapper to prevent false sharing
/// between bitmap words accessed by different Reader threads.
#[repr(align(64))]
struct AlignedAtomicU64(AtomicU64);

/// Per-chunk occupancy bitmap.
///
/// Each bit in the bitmap corresponds to one chunk in the ring buffer.
/// `0 = FREE`, `1 = OWNED`. Readers acquire chunks via CAS and release
/// them after writing all slots + issuing `madvise(DONTNEED)`.
///
/// The bitmap lives in daemon heap memory (not in the .pmu file) and
/// does not affect the on-disk format.
pub struct ChunkBitmap {
    /// Bitmap words: each u64 manages 64 chunks.
    words: Vec<AlignedAtomicU64>,
    /// Total number of chunks.
    chunks_count: u32,
    /// Monotonically-advancing hint for the next chunk to try.
    next_chunk_hint: AtomicU64,
}

impl ChunkBitmap {
    /// Create a new bitmap with all chunks FREE and the next-chunk hint
    /// starting at 0.
    pub fn new(chunks_count: u32) -> Self {
        Self::with_hint(chunks_count, 0)
    }

    /// Create a new bitmap with all chunks FREE but seed the next-chunk
    /// hint at `initial_hint` (a chunk index, may exceed `chunks_count`).
    ///
    /// The hint only selects the first chunk to *try*; `acquire()` still
    /// scans modulo `chunks_count` and skips OWNED chunks, so any value is
    /// safe. Seeding it matters on file reuse: the persisted `ring_head`
    /// points at the next chunk to be written, and starting the scan there
    /// keeps the new session appending after the previous run's data
    /// instead of wrapping back to chunk 0 and immediately overwriting
    /// data that `ring_head`-based readers may still be consuming.
    pub fn with_hint(chunks_count: u32, initial_hint: u64) -> Self {
        let num_words = (chunks_count as usize).div_ceil(64);
        let mut words = Vec::with_capacity(num_words);
        for _ in 0..num_words {
            words.push(AlignedAtomicU64(AtomicU64::new(0)));
        }
        Self {
            words,
            chunks_count,
            next_chunk_hint: AtomicU64::new(initial_hint),
        }
    }

    /// Try to acquire a FREE chunk. Returns `Some(chunk_idx)` on success,
    /// `None` if all chunks are OWNED (ring saturated).
    ///
    /// Scans at most `chunks_count` positions starting from a hint.
    /// Uses `Acquire` on success to synchronize with the previous
    /// owner's `Release` in `release()`.
    pub fn acquire(&self) -> Option<u32> {
        let start = self.next_chunk_hint.fetch_add(1, Ordering::Relaxed) as u32;
        let n = self.chunks_count;
        for offset in 0..n {
            let idx = (start.wrapping_add(offset)) % n;
            let word_idx = (idx / 64) as usize;
            let bit = idx % 64;
            let mask = 1u64 << bit;

            let word = &self.words[word_idx].0;
            let old = word.load(Ordering::Relaxed);
            if old & mask != 0 {
                // Bit already set (OWNED) — skip without CAS.
                continue;
            }
            // Try CAS: FREE (0) → OWNED (1).
            if word
                .compare_exchange_weak(old, old | mask, Ordering::Acquire, Ordering::Relaxed)
                .is_ok()
            {
                // Advance hint so other threads start past this chunk.
                self.next_chunk_hint
                    .fetch_max((idx + 1) as u64, Ordering::Relaxed);
                return Some(idx);
            }
            // CAS failed (contention) — try next chunk.
        }
        None // All chunks OWNED.
    }

    /// Release an OWNED chunk back to FREE.
    ///
    /// Uses `Release` ordering so that all slot writes performed by the
    /// owner happen-before the next `acquire()` of this chunk.
    pub fn release(&self, chunk_idx: u32) {
        debug_assert!(
            chunk_idx < self.chunks_count,
            "release: chunk_idx {} out of range (chunks_count={})",
            chunk_idx,
            self.chunks_count
        );
        let word_idx = (chunk_idx / 64) as usize;
        let bit = chunk_idx % 64;
        let mask = 1u64 << bit;

        let word = &self.words[word_idx].0;
        let prev = word.fetch_and(!mask, Ordering::Release);
        debug_assert!(
            prev & mask != 0,
            "release: chunk {} was not OWNED (double release?)",
            chunk_idx
        );
    }

    /// Count the number of currently OWNED chunks (popcount scan).
    ///
    /// Only called from `daemon status` — not on the hot path.
    pub fn owned_count(&self) -> u32 {
        let mut count = 0u32;
        for w in &self.words {
            count += w.0.load(Ordering::Relaxed).count_ones();
        }
        // Mask out any phantom bits beyond chunks_count.
        count.min(self.chunks_count)
    }
}

// SAFETY: ChunkBitmap is safe to share across threads — all access
// goes through AtomicU64 operations.
unsafe impl Send for ChunkBitmap {}
unsafe impl Sync for ChunkBitmap {}

/// Result of a successful `acquire_chunk()` call.
#[derive(Debug, Clone, Copy)]
pub struct AcquiredChunk {
    /// Physical chunk index within the ring (0..chunks_count).
    pub chunk_idx: u32,
    /// First slot index (physical ring offset) of this chunk.
    pub slot_start: u64,
}

impl SharedNumaRingWriter {
    /// Create a new `SharedNumaRingWriter` for the given NUMA node.
    ///
    /// Opens two mmap regions against `pmu_file`'s underlying file:
    ///   * the ring buffer slab for this NUMA node (for slot writes);
    ///   * the file header (for `ring_head[numa]` updates).
    ///
    /// Chunk-bitmap overwrite protection and madvise(DONTNEED) RSS
    /// reclamation are always enabled (no legacy path).
    pub fn new(
        pmu_file: &PmuFile,
        numa_node: u32,
        num_readers: usize,
        chunk_size_kb: u64,
    ) -> Result<Self> {
        let layout = pmu_file.layout();
        let ring_size = layout.ring_buffer_stride;
        let slots_count = layout.slots_per_ring;

        let ring_base_offset =
            layout.ring_buffers_offset + numa_node as u64 * layout.ring_buffer_stride;

        let ring_mmap = MmapRingWriter::open(pmu_file.path(), ring_base_offset, ring_size)
            .context("failed to mmap ring buffer region for SharedNumaRingWriter")?;

        let header_mmap = pmu_file.mmap_header()?;

        let chunk_index_mmap = pmu_file
            .mmap_chunk_index_slab(numa_node)
            .context("failed to mmap chunk-index slab for SharedNumaRingWriter")?;

        // Compute chunk bitmap parameters from configurable chunk_size_kb.
        let chunk_bytes = chunk_size_kb * 1024; // Configurable chunk size, already page-aligned
        let chunk_slots = chunk_bytes / RING_SAMPLE_SLOT_SIZE as u64;
        let chunks_count = (slots_count / chunk_slots) as u32;

        anyhow::ensure!(
            chunks_count > 0,
            "SharedNumaRingWriter NUMA {}: ring too small for {} KiB chunks \
             (slots_count={}, chunk_slots={})",
            numa_node,
            chunk_size_kb,
            slots_count,
            chunk_slots
        );

        if (chunks_count as usize) < 4 * num_readers {
            log::warn!(
                "SharedNumaRingWriter NUMA {}: only {} chunks for {} readers \
                 (< 4×readers). CAS contention will be high — consider \
                 increasing ring_buffer_size_mb.",
                numa_node,
                chunks_count,
                num_readers
            );
        }

        // Reuse-aware initial write position: the on-disk `ring_head[numa_node]`
        // is the ring-local slot that will be allocated next. For freshly
        // created files this is 0; for reopened files it is already wrapped.
        let initial_write_pos = pmu_file
            .header()
            .ring_head
            .get(numa_node as usize)
            .copied()
            .unwrap_or(0);

        // Seed the chunk bitmap's scan hint at the chunk that `ring_head`
        // points to, so a reused file appends after the previous run's
        // data instead of restarting at chunk 0 and overwriting chunks
        // that `ring_head`-based consumers may still be reading.
        let initial_chunk_hint = if chunk_slots > 0 {
            initial_write_pos / chunk_slots
        } else {
            0
        };

        log::info!(
            "SharedNumaRingWriter NUMA {}: {} backend, ring_size={}, slots={}, \
             chunk_bytes={}, chunk_slots={}, chunks={}, initial_write_pos={}, \
             initial_chunk_hint={}",
            numa_node,
            ring_mmap.backend_name(),
            ring_size,
            slots_count,
            chunk_bytes,
            chunk_slots,
            chunks_count,
            initial_write_pos,
            initial_chunk_hint,
        );

        Ok(Self {
            write_pos: AtomicU64::new(initial_write_pos),
            slots_count,
            numa_node,
            ring_mmap,
            header_mmap,
            chunk_index_mmap,
            chunk_bitmap: Arc::new(ChunkBitmap::with_hint(chunks_count, initial_chunk_hint)),
            chunk_slots,
            chunk_bytes,
            chunks_count,
        })
    }

    /// Number of 36-byte slots in this NUMA ring buffer.
    #[inline]
    pub fn slots_count(&self) -> u64 {
        self.slots_count
    }

    /// Current write position (slot index, monotonically increasing).
    ///
    /// Uses `Relaxed` because this is only read for diagnostics or for
    /// the final `publish_ring_head` on shutdown — neither requires
    /// synchronization with the per-slot writes themselves.
    #[inline]
    pub fn write_pos(&self) -> u64 {
        self.write_pos.load(Ordering::Relaxed)
    }

    /// Atomically reserve `n` contiguous slot indices starting at
    /// `seq0` and return `seq0`.
    ///
    /// Uses `Relaxed` ordering: the individual slot writes go into
    /// independent mmap byte ranges, so no happens-before relationship
    /// is needed between reserving a seq and writing that seq — Readers
    /// on different CPUs never touch the same slot because the reserved
    /// ranges are disjoint.
    #[inline]
    pub fn fetch_add_slots(&self, n: u64) -> u64 {
        self.write_pos.fetch_add(n, Ordering::Relaxed)
    }

    /// Write a `RingSampleSlot` at the given reserved seq.
    ///
    /// Internally computes `slot_idx = seq % slots_count` and memcpys
    /// `slot.to_bytes()` into the corresponding 32-byte window in the
    /// mmap ring. Pure `ptr::copy_nonoverlapping` — no system calls.
    #[inline]
    pub fn write_slot_at(&self, seq: u64, slot: &RingSampleSlot) {
        let slot_idx = (seq % self.slots_count) as usize;
        let byte_offset = slot_idx * RING_SAMPLE_SLOT_SIZE;
        self.ring_mmap.write_at(byte_offset, &slot.to_bytes());
    }

    /// Peek at the 4-byte `pid` field of the slot currently occupying
    /// `seq % slots_count` (i.e. the slot about to be overwritten when
    /// `seq >= slots_count`). Allows the Reader to attribute a Dec to
    /// the pid being evicted without deserializing the full 36B slot.
    #[inline]
    pub fn read_old_pid_at(&self, seq: u64) -> u32 {
        let slot_idx = (seq % self.slots_count) as usize;
        let pid_offset = slot_idx * RING_SAMPLE_SLOT_SIZE + RING_SAMPLE_SLOT_PID_OFFSET;
        let mut buf = [0u8; 4];
        self.ring_mmap.read_at(pid_offset, &mut buf);
        u32::from_ne_bytes(buf)
    }

    /// Peek at the 8-byte `fingerprint` field of the slot currently
    /// occupying `seq % slots_count` (i.e. the slot about to be
    /// overwritten when `seq >= slots_count`). Returns 0 when the old
    /// slot had no callchain; callers skip the Dec in that case.
    ///
    /// Structurally identical to `read_old_pid_at`: a single
    /// `ptr::copy_nonoverlapping` of 8 bytes from the mmap region. No
    /// syscall, no atomic op, no shared-memory write — safe to call on
    /// the Reader hot path.
    #[inline]
    pub fn read_old_fp_at(&self, seq: u64) -> u64 {
        let slot_idx = (seq % self.slots_count) as usize;
        let fp_offset = slot_idx * RING_SAMPLE_SLOT_SIZE + RING_SAMPLE_SLOT_FP_OFFSET;
        let mut buf = [0u8; 8];
        self.ring_mmap.read_at(fp_offset, &mut buf);
        u64::from_ne_bytes(buf)
    }

    /// Publish the given sequence end as the authoritative ring-local
    /// next write slot for this NUMA node.
    ///
    /// `ring_head` is persisted as a physical slot index and therefore
    /// wraps at `slots_count`; consumers use `stats_samples_per_numa` or
    /// chunk-index entries to determine whether the ring has filled.
    #[inline]
    pub fn publish_ring_head(&self, seq_end: u64) {
        self.publish_ring_head_wrapped(seq_end);
    }

    /// Publish `seq_end % slots_count` to `ring_head[numa]`.
    #[inline]
    pub fn publish_ring_head_wrapped(&self, seq_end: u64) {
        let head = if self.slots_count == 0 {
            0
        } else {
            seq_end % self.slots_count
        };
        let ring_head_base = std::mem::offset_of!(PmuFileHeader, ring_head);
        let ring_head_offset = ring_head_base + self.numa_node as usize * 8;
        unsafe {
            let ptr = self.header_mmap.as_mut_ptr().add(ring_head_offset);
            let head_ptr = ptr as *mut u64;
            AtomicU64::from_ptr(head_ptr).store(head, Ordering::Release);
        }
    }

    // ================================================================
    // Chunk-bitmap API
    // ================================================================

    /// Number of slots per chunk.
    #[inline]
    pub fn chunk_slots(&self) -> u64 {
        self.chunk_slots
    }

    /// Total number of chunks in this ring.
    #[inline]
    pub fn chunks_count(&self) -> u32 {
        self.chunks_count
    }

    /// Try to acquire a FREE chunk. Returns `Some(AcquiredChunk)` on
    /// success, `None` if all chunks are OWNED (ring saturated).
    pub fn acquire_chunk(&self) -> Option<AcquiredChunk> {
        let chunk_idx = self.chunk_bitmap.acquire()?;
        let slot_start = chunk_idx as u64 * self.chunk_slots;
        Some(AcquiredChunk {
            chunk_idx,
            slot_start,
        })
    }

    /// Release an OWNED chunk. Calls `madvise(DONTNEED)` on this
    /// chunk to reclaim RSS, then clears the bitmap bit.
    ///
    /// Returns:
    ///   - `Ok(true)` if madvise was issued successfully
    ///   - `Ok(false)` if madvise was skipped (e.g. zero-length)
    ///   - `Err(io::Error)` if madvise failed
    pub fn release_chunk(&self, chunk_idx: u32) -> std::io::Result<bool> {
        if chunk_idx >= self.chunks_count {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "chunk index out of range",
            ));
        }
        let advised = (|| {
            let len = usize::try_from(self.chunk_slots)
                .ok()
                .and_then(|slots| slots.checked_mul(RING_SAMPLE_SLOT_SIZE))
                .ok_or_else(|| {
                    std::io::Error::new(std::io::ErrorKind::InvalidInput, "chunk length overflow")
                })?;
            let offset = (chunk_idx as usize).checked_mul(len).ok_or_else(|| {
                std::io::Error::new(std::io::ErrorKind::InvalidInput, "chunk offset overflow")
            })?;
            self.ring_mmap.madvise_dontneed(offset, len)
        })();
        // Reclamation is optional; the completed chunk must always be reusable.
        self.chunk_bitmap.release(chunk_idx);
        advised
    }

    /// Mark a chunk as "in-flight" by clearing its `first_time` entry
    /// in the chunk-index slab. Convert-side readers treat
    /// `first_time == 0` as a sentinel meaning "writer is currently
    /// filling this chunk or the chunk has never been released" and
    /// skip the chunk. A no-op when the file has no chunk-index
    /// region.
    ///
    /// Called by the Reader immediately after `acquire_chunk`, before
    /// writing any samples. Uses `Relaxed` — nothing on the convert
    /// side synchronises against this store; the sentinel is only
    /// observed once it is cleared again by
    /// [`publish_chunk_index_from_slots`] with a `Release` store.
    #[inline]
    pub fn mark_chunk_inflight(&self, chunk_idx: u32) {
        let Some(mmap) = self.chunk_index_mmap.as_ref() else {
            return;
        };
        debug_assert!(chunk_idx < self.chunks_count);
        unsafe {
            let base = mmap.as_mut_ptr().add(chunk_idx as usize * 16);
            let first_ptr = base as *mut u64;
            AtomicU64::from_ptr(first_ptr).store(0, Ordering::Relaxed);
        }
    }

    /// Publish the `(first_time, last_time)` pair for a just-filled
    /// chunk. Reads the `time` field of the first and last slot
    /// directly out of the ring mmap — both slots are guaranteed to
    /// be in L1 (they were just written by the caller) so the two
    /// 8 B loads are effectively free.
    ///
    /// Stores `last_time` with `Relaxed` first, then `first_time`
    /// with `Release` so a convert-side `Acquire` load of `first_time`
    /// that observes a non-zero value is guaranteed to also observe
    /// the companion `last_time`. A no-op when the file has no
    /// chunk-index region.
    ///
    /// `slot_start` is the physical ring-slot index of the chunk's
    /// first slot; `n_slots` is the number of slots actually filled
    /// (== `chunk_slots`).
    #[inline]
    pub fn publish_chunk_index_from_slots(&self, chunk_idx: u32, slot_start: u64, n_slots: u32) {
        let Some(mmap) = self.chunk_index_mmap.as_ref() else {
            return;
        };
        debug_assert!(chunk_idx < self.chunks_count);
        debug_assert!(n_slots > 0);
        let mut first_time = self.read_time_at_ring_idx(slot_start);
        let mut last_time = self.read_time_at_ring_idx(slot_start + (n_slots as u64 - 1));
        let timeline = unsafe {
            (*(self.header_mmap.as_ptr() as *const PmuFileHeader)).flags & PMU_FLAG_TIMELINE != 0
        };
        if timeline {
            first_time = u64::MAX;
            last_time = 0;
            for i in 0..n_slots as u64 {
                let time = self.read_time_at_ring_idx(slot_start + i);
                if time != 0 {
                    first_time = first_time.min(time);
                    last_time = last_time.max(time);
                }
            }
            if first_time == u64::MAX {
                first_time = 0;
            }
        }
        for i in n_slots as u64..self.chunk_slots {
            self.write_slot_at_ring_idx(slot_start + i, &RingSampleSlot::default());
        }
        unsafe {
            let base = mmap.as_mut_ptr().add(chunk_idx as usize * 16);
            let first_ptr = base as *mut u64;
            let last_ptr = base.add(8) as *mut u64;
            AtomicU64::from_ptr(last_ptr).store(last_time, Ordering::Relaxed);
            AtomicU64::from_ptr(first_ptr).store(first_time, Ordering::Release);
        }
    }

    /// Read the 8-byte `time` field (slot offset 0) of the slot at
    /// the given physical ring index. Used by
    /// [`publish_chunk_index_from_slots`] to reconstruct the chunk's
    /// time range from the ring buffer itself, avoiding any local
    /// caching on the Reader hot path.
    #[inline]
    fn read_time_at_ring_idx(&self, ring_slot_idx: u64) -> u64 {
        let slot_idx = (ring_slot_idx % self.slots_count) as usize;
        let byte_offset = slot_idx * RING_SAMPLE_SLOT_SIZE;
        let mut buf = [0u8; 8];
        self.ring_mmap.read_at(byte_offset, &mut buf);
        u64::from_ne_bytes(buf)
    }

    /// Write a `RingSampleSlot` at a physical ring slot index
    /// (chunk-bitmap mode: slot_idx is already a ring-local index,
    /// not a global monotonic seq).
    #[inline]
    pub fn write_slot_at_ring_idx(&self, ring_slot_idx: u64, slot: &RingSampleSlot) {
        let slot_idx = (ring_slot_idx % self.slots_count) as usize;
        let byte_offset = slot_idx * RING_SAMPLE_SLOT_SIZE;
        self.ring_mmap.write_at(byte_offset, &slot.to_bytes());
    }

    /// Peek at the 4-byte `pid` field at a physical ring slot index
    /// (chunk-bitmap mode).
    #[inline]
    pub fn read_old_pid_at_ring_idx(&self, ring_slot_idx: u64) -> u32 {
        let slot_idx = (ring_slot_idx % self.slots_count) as usize;
        let pid_offset = slot_idx * RING_SAMPLE_SLOT_SIZE + RING_SAMPLE_SLOT_PID_OFFSET;
        let mut buf = [0u8; 4];
        self.ring_mmap.read_at(pid_offset, &mut buf);
        u32::from_ne_bytes(buf)
    }

    /// Peek at the 8-byte `fingerprint` field at a physical ring slot index
    /// (chunk-bitmap mode).
    ///
    /// Callers (Reader threads) invoke this immediately **before**
    /// overwriting a slot that has already been occupied one full ring
    /// trip ago, so they can record a `Dec` for the old fingerprint in
    /// their thread-local `fp_delta`. Returns 0 when the old slot had
    /// no callchain (`fingerprint == 0`), in which case the caller
    /// should skip the Dec.
    ///
    /// Structurally identical to `read_old_pid_at_ring_idx`: a single
    /// `ptr::copy_nonoverlapping` of 8 bytes from the mmap region. No
    /// syscall, no atomic op, no shared-memory write.
    #[inline]
    pub fn read_old_fp_at_ring_idx(&self, ring_slot_idx: u64) -> u64 {
        let slot_idx = (ring_slot_idx % self.slots_count) as usize;
        let fp_offset = slot_idx * RING_SAMPLE_SLOT_SIZE + RING_SAMPLE_SLOT_FP_OFFSET;
        let mut buf = [0u8; 8];
        self.ring_mmap.read_at(fp_offset, &mut buf);
        u64::from_ne_bytes(buf)
    }

    /// Get a reference to the chunk bitmap (for `daemon status` popcount).
    pub fn chunk_bitmap(&self) -> &ChunkBitmap {
        &self.chunk_bitmap
    }

    /// Hint the kernel to start writeback of dirty ring pages (MS_ASYNC).
    ///
    /// Optional: MAP_SHARED pages are written back by the kernel on its
    /// own schedule. Call this on shutdown to nudge writeback sooner.
    pub fn sync_async(&self) -> Result<()> {
        self.ring_mmap.sync_async()
    }
}

// SAFETY: `SharedNumaRingWriter` contains an `AtomicU64`, an
// `MmapRingWriter` (which owns a MAP_SHARED mmap and a File), and an
// `MmapRegion` (also MAP_SHARED, already `Send + Sync`). All mutating
// access goes through atomics or disjoint mmap byte ranges, so it is
// safe to share `&SharedNumaRingWriter` across threads.
unsafe impl Send for SharedNumaRingWriter {}
unsafe impl Sync for SharedNumaRingWriter {}

// ============================================================================
// PmuFileReader: read samples from a new-format .pmu file
// ============================================================================

use super::super::perf::MemMapping;

/// Reader for new-format .pmu files.
///
/// Reads ring buffer samples from each NUMA node, resolves callchain
/// dict references, and reads process metadata from the mmap'd process maps.
pub struct PmuFileReader {
    pmu_file: PmuFile,
}

/// A process entry read from the PMU file's process map.
#[derive(Debug, Clone)]
pub struct ReadProcessEntry {
    pub pid: u32,
    pub comm: String,
    pub maps: Vec<MemMapping>,
}

/// Returns `true` if `ip` is a `PERF_CONTEXT_*` marker rather than a real
/// instruction pointer.
///
/// The kernel defines markers as negative i64 constants in
/// `include/uapi/linux/perf_event.h`:
///
/// ```text
///   PERF_CONTEXT_HV         = (__u64)-32
///   PERF_CONTEXT_KERNEL     = (__u64)-128
///   PERF_CONTEXT_USER       = (__u64)-512
///   PERF_CONTEXT_GUEST      = (__u64)-2048
///   PERF_CONTEXT_GUEST_KERNEL = (__u64)-2176
///   PERF_CONTEXT_GUEST_USER   = (__u64)-2560
///   PERF_CONTEXT_MAX        = (__u64)-4095
/// ```
///
/// All markers satisfy `ip >= PERF_CONTEXT_MAX` (`0xfffffffffffff001`),
/// and no legal user/kernel virtual address lies in that range on
/// x86_64 or aarch64, so a single range check is sufficient.
#[inline]
#[cfg(test)]
fn is_perf_context_marker(ip: u64) -> bool {
    const PERF_CONTEXT_MAX: u64 = (-4095_i64) as u64;
    ip >= PERF_CONTEXT_MAX
}

impl PmuFileReader {
    /// Open a .pmu file for reading.
    pub fn open(path: &Path) -> Result<Self> {
        let pmu_file = PmuFile::open_readonly(path)?;
        Ok(Self { pmu_file })
    }

    /// Get a reference to the underlying PmuFile.
    pub fn pmu_file(&self) -> &PmuFile {
        &self.pmu_file
    }

    /// Get the file header.
    pub fn header(&self) -> &PmuFileHeader {
        self.pmu_file.header()
    }

    /// Read valid samples from all NUMA ring buffers, sorted by time.
    ///
    /// `time_range`: optional `(from_ns, to_ns)` window. When supplied the
    /// ring scan exits each NUMA ring as soon as `slot.time > to_ns`
    /// (monotone write order guarantees no later slots can be in-window),
    /// and skips slots with `slot.time < from_ns`. This makes the hot path
    /// proportional to the window size rather than the full ring.
    ///
    /// v9: the caller is responsible for opening the sibling `.dict`
    /// via `DictFileReader` and supplying the `fingerprint_dict` so
    /// per-sample callchains can be resolved. Passing an empty map is
    /// valid and simply leaves every sample's `callchain_len = 0` and
    /// `ip = 0` (callers that don't need callchain resolution, e.g.
    /// `systop status --brief`, can pass `&HashMap::new()`).
    ///
    /// Scan the ring for all slots in
    /// `[from_ns, to_ns]` and return them along with the set of fingerprints
    /// they reference.
    ///
    /// This is decoupled from callchain resolution so the caller can load
    /// only the fingerprints actually observed in the window from the dict
    /// file — a critical memory-bandwidth optimisation. Loading the full
    /// callchain HashMap from a long-running daemon's `.dict` (256 MiB =
    /// ~2M entries) materialises ~1 GiB of `Vec<u64>` allocations and
    /// triggers tens of millions of THP-clearing page faults; with the
    /// fingerprint set we typically need only a few thousand entries.
    ///
    /// Page-fault aware design (same as the old combined path):
    ///   * chunk probes (first/last 8 B) use `pread(2)` against the page
    ///     cache, so skipped chunks cause **zero** user-space page faults
    ///     and do not pollute process RSS.
    ///   * matched chunks are read into a per-chunk heap buffer via a
    ///     single `pread(2)` of `chunk_bytes`. Nothing is mmap'd in this
    ///     path.
    ///   * fault budget = O(window-size / chunk_size), independent of
    ///     ring-buffer size.
    pub fn scan_window_slots(
        &self,
        from_ns: Option<u64>,
        to_ns: Option<u64>,
    ) -> Result<(Vec<RingSampleSlot>, std::collections::HashSet<u64>)> {
        self.scan_window_slots_bounded(from_ns, to_ns, usize::MAX, None)
    }

    pub fn scan_window_slots_bounded(
        &self,
        from_ns: Option<u64>,
        to_ns: Option<u64>,
        max_slots: usize,
        task: Option<(u32, Option<u32>)>,
    ) -> Result<(Vec<RingSampleSlot>, std::collections::HashSet<u64>)> {
        let layout = self.pmu_file.layout();
        let header = self.pmu_file.header();

        let chunk_kb = if header.chunk_size_kb == 0 {
            1024
        } else {
            header.chunk_size_kb as u64
        };
        let chunk_slots = (chunk_kb * 1024 / RING_SAMPLE_SLOT_SIZE as u64).max(1);
        let chunk_bytes = (chunk_slots as usize) * RING_SAMPLE_SLOT_SIZE;
        anyhow::ensure!(
            max_slots == usize::MAX || chunk_bytes <= 16 * 1024 * 1024,
            "timeline PMU chunk exceeds input memory budget"
        );

        let fd = self.pmu_file.raw_fd();
        let mut slots: Vec<RingSampleSlot> = Vec::new();
        let mut fps: std::collections::HashSet<u64> = std::collections::HashSet::new();

        let has_window = from_ns.is_some() || to_ns.is_some();

        let mut stat_chunks_total: u64 = 0;
        let mut stat_chunks_indexed: u64 = 0;
        let mut stat_chunks_read: u64 = 0;
        let mut stat_chunks_skipped: u64 = 0;

        for numa_node in 0..layout.num_numa_nodes {
            let total_slots = layout.slots_per_ring;
            let has_chunk_index = layout.chunk_index_stride > 0 && layout.chunk_index_offset > 0;
            let (_head, valid_count, start_idx) = self.ring_live_bounds(numa_node, has_chunk_index);
            if valid_count == 0 {
                continue;
            }

            let total_chunks = (total_slots / chunk_slots).max(1);
            if total_chunks == 0 {
                continue;
            }
            let first_chunk = (start_idx / chunk_slots).min(total_chunks - 1);
            let live_chunks = valid_count.div_ceil(chunk_slots).min(total_chunks);

            let ring_base = self.pmu_file.ring_buffer_offset(numa_node);

            // ---- Stage A: determine which chunks overlap the window. ----
            //
            // When a chunk-index region exists, read the pre-computed
            // (first_time, last_time) pairs — 16 B per chunk, no ring
            // buffer page faults. Otherwise fall back to pread of
            // slot[0].time for each live chunk.

            let matched_chunks: Vec<u64> = if has_window {
                let mut matched = Vec::new();

                // Optionally mmap the chunk-index slab for this NUMA node.
                let index_mmap = if has_chunk_index {
                    self.pmu_file
                        .mmap_chunk_index_slab(numa_node)
                        .ok()
                        .flatten()
                } else {
                    None
                };

                for chunk_off in 0..live_chunks {
                    stat_chunks_indexed += 1;
                    let chunk_idx = (first_chunk + chunk_off) % total_chunks;

                    let (first_time, last_time_opt) = if let Some(ref idx_mmap) = index_mmap {
                        let entry_off = chunk_idx as usize * 16;
                        if entry_off + 16 <= idx_mmap.len() {
                            let (ft, lt) = unsafe {
                                let base = idx_mmap.as_ptr().add(entry_off);
                                let ft =
                                    AtomicU64::from_ptr(base as *mut u64).load(Ordering::Acquire);
                                let lt = AtomicU64::from_ptr(base.add(8) as *mut u64)
                                    .load(Ordering::Relaxed);
                                (ft, lt)
                            };
                            (ft, if lt != 0 { Some(lt) } else { None })
                        } else {
                            // Out of bounds — fall back to pread.
                            let chunk_first_slot = chunk_idx * chunk_slots;
                            let off = ring_base + chunk_first_slot * RING_SAMPLE_SLOT_SIZE as u64;
                            (pread_u64(fd, off).unwrap_or(0), None)
                        }
                    } else {
                        let chunk_first_slot = chunk_idx * chunk_slots;
                        let off = ring_base + chunk_first_slot * RING_SAMPLE_SLOT_SIZE as u64;
                        (pread_u64(fd, off).unwrap_or(0), None)
                    };

                    // first_time == 0 → inflight or never written; skip.
                    if first_time == 0 {
                        stat_chunks_skipped += 1;
                        continue;
                    }

                    if let Some(to) = to_ns
                        && first_time > to
                    {
                        stat_chunks_skipped += 1;
                        continue;
                    }
                    if let Some(from) = from_ns
                        && first_time < from
                    {
                        // Use last_time from index if available;
                        // otherwise pread the last slot.
                        let last_time = last_time_opt.unwrap_or_else(|| {
                            let chunk_first_slot = chunk_idx * chunk_slots;
                            let chunk_file_offset =
                                ring_base + chunk_first_slot * RING_SAMPLE_SLOT_SIZE as u64;
                            let slots_remaining = valid_count - chunk_off * chunk_slots;
                            let chunk_valid = slots_remaining.min(chunk_slots);
                            let last_slot_off = chunk_valid.saturating_sub(1);
                            let last_file_offset =
                                chunk_file_offset + last_slot_off * RING_SAMPLE_SLOT_SIZE as u64;
                            pread_u64(fd, last_file_offset).unwrap_or(0)
                        });
                        if last_time != 0 && last_time < from {
                            stat_chunks_skipped += 1;
                            continue;
                        }
                    }
                    matched.push(chunk_idx);
                }
                matched
            } else {
                // No window: visit every live chunk, but skip empty ones
                // (first_time == 0) via chunk-index when available.
                let index_mmap = if has_chunk_index {
                    self.pmu_file
                        .mmap_chunk_index_slab(numa_node)
                        .ok()
                        .flatten()
                } else {
                    None
                };

                let mut matched = Vec::new();
                for chunk_off in 0..live_chunks {
                    let chunk_idx = (first_chunk + chunk_off) % total_chunks;

                    let first_time = if let Some(ref idx_mmap) = index_mmap {
                        let entry_off = chunk_idx as usize * 16;
                        if entry_off + 16 <= idx_mmap.len() {
                            unsafe {
                                AtomicU64::from_ptr(idx_mmap.as_ptr().add(entry_off) as *mut u64)
                                    .load(Ordering::Relaxed)
                            }
                        } else {
                            1 // out of bounds — assume valid
                        }
                    } else {
                        let off =
                            ring_base + chunk_idx * chunk_slots * RING_SAMPLE_SLOT_SIZE as u64;
                        pread_u64(fd, off).unwrap_or(0)
                    };

                    if first_time == 0 {
                        stat_chunks_skipped += 1;
                        stat_chunks_indexed += 1;
                        continue;
                    }
                    stat_chunks_indexed += 1;
                    matched.push(chunk_idx);
                }
                matched
            };

            stat_chunks_total += live_chunks;

            // ---- Stage B: pread matched chunks with fadvise prefetch. ----
            let mut chunk_buf: Vec<u8> = vec![0u8; chunk_bytes];
            let matched_len = matched_chunks.len();

            for (i, &chunk_idx) in matched_chunks.iter().enumerate() {
                let chunk_first_slot = chunk_idx * chunk_slots;
                let chunk_file_offset =
                    ring_base + (chunk_first_slot * RING_SAMPLE_SLOT_SIZE as u64);

                // Prefetch next chunk while we process this one.
                if i + 1 < matched_len {
                    let next_idx = matched_chunks[i + 1];
                    let next_offset =
                        ring_base + (next_idx * chunk_slots * RING_SAMPLE_SLOT_SIZE as u64);
                    unsafe {
                        libc::posix_fadvise(
                            fd,
                            next_offset as libc::off_t,
                            chunk_bytes as libc::off_t,
                            libc::POSIX_FADV_WILLNEED,
                        );
                    }
                }

                let read = unsafe {
                    libc::pread(
                        fd,
                        chunk_buf.as_mut_ptr() as *mut libc::c_void,
                        chunk_bytes,
                        chunk_file_offset as libc::off_t,
                    )
                };
                if read <= 0 {
                    continue;
                }
                let got = (read as usize).min(chunk_bytes);
                stat_chunks_read += 1;

                let slot_count = got / RING_SAMPLE_SLOT_SIZE;
                for slot_off in 0..slot_count {
                    let off = slot_off * RING_SAMPLE_SLOT_SIZE;
                    let mut buf = [0u8; RING_SAMPLE_SLOT_SIZE];
                    buf.copy_from_slice(&chunk_buf[off..off + RING_SAMPLE_SLOT_SIZE]);
                    let mut slot = RingSampleSlot::from_bytes(&buf);
                    if header.version == 19 {
                        slot._reserved = 0;
                    }

                    if slot.fingerprint == 0 && slot.time == 0 {
                        continue;
                    }
                    if let Some(to) = to_ns
                        && slot.time > to
                    {
                        continue;
                    }
                    if let Some(from) = from_ns
                        && slot.time < from
                    {
                        continue;
                    }

                    if let Some((pid, tid)) = task
                        && (!slot.is_cpu_sample()
                            || slot.pid != pid
                            || tid.is_some_and(|id| slot.tid != id))
                    {
                        continue;
                    }
                    anyhow::ensure!(
                        slots.len() < max_slots,
                        "timeline PMU sample limit exceeded; narrow the window"
                    );
                    if slot.fingerprint != 0 {
                        fps.insert(slot.fingerprint);
                    }
                    slots.push(slot);
                }
            }
        }

        log::info!(
            "[ring-scan] chunks total={} indexed={} read={} skipped={} slots={} unique_fps={} chunk_kb={}",
            stat_chunks_total,
            stat_chunks_indexed,
            stat_chunks_read,
            stat_chunks_skipped,
            slots.len(),
            fps.len(),
            chunk_kb,
        );

        Ok((slots, fps))
    }

    /// Lightweight scan for `pmu ps`: iterate all live chunks and aggregate
    /// per-PID sample counts plus global time range, without allocating a
    /// Vec of all slots. Memory usage is O(unique PIDs) instead of O(total
    /// samples).
    pub fn scan_pid_stats(
        &self,
        from_ns: Option<u64>,
        to_ns: Option<u64>,
        cpu_filter: Option<&std::collections::HashSet<u32>>,
    ) -> Result<PidStatsResult> {
        let layout = self.pmu_file.layout();
        let header = self.pmu_file.header();

        let chunk_kb = if header.chunk_size_kb == 0 {
            1024
        } else {
            header.chunk_size_kb as u64
        };
        let chunk_slots = (chunk_kb * 1024 / RING_SAMPLE_SLOT_SIZE as u64).max(1);
        let chunk_bytes = (chunk_slots as usize) * RING_SAMPLE_SLOT_SIZE;

        let fd = self.pmu_file.raw_fd();
        let mut chunk_buf: Vec<u8> = vec![0u8; chunk_bytes];

        let mut pid_counts: std::collections::HashMap<u32, u64> = std::collections::HashMap::new();
        let mut time_start: u64 = u64::MAX;
        let mut time_end: u64 = 0;
        let mut total_samples: u64 = 0;

        let mut stat_chunks_total: u64 = 0;
        let mut stat_chunks_read: u64 = 0;
        let mut stat_chunks_skipped: u64 = 0;

        for numa_node in 0..layout.num_numa_nodes {
            let total_slots_ring = layout.slots_per_ring;
            let has_chunk_index = layout.chunk_index_stride > 0 && layout.chunk_index_offset > 0;
            let (_head, valid_count, start_idx) = self.ring_live_bounds(numa_node, has_chunk_index);
            if valid_count == 0 {
                continue;
            }

            let total_chunks = (total_slots_ring / chunk_slots).max(1);
            if total_chunks == 0 {
                continue;
            }
            let first_chunk = (start_idx / chunk_slots).min(total_chunks - 1);
            let live_chunks = valid_count.div_ceil(chunk_slots).min(total_chunks);

            let ring_base = self.pmu_file.ring_buffer_offset(numa_node);

            let index_mmap = if has_chunk_index {
                self.pmu_file
                    .mmap_chunk_index_slab(numa_node)
                    .ok()
                    .flatten()
            } else {
                None
            };

            stat_chunks_total += live_chunks;

            for chunk_off in 0..live_chunks {
                let chunk_idx = (first_chunk + chunk_off) % total_chunks;

                // Skip empty/out-of-window chunks via chunk-index.
                let (first_time, last_time_opt) = if let Some(ref idx_mmap) = index_mmap {
                    let entry_off = chunk_idx as usize * 16;
                    if entry_off + 16 <= idx_mmap.len() {
                        let (ft, lt) = unsafe {
                            let base = idx_mmap.as_ptr().add(entry_off);
                            let ft = AtomicU64::from_ptr(base as *mut u64).load(Ordering::Relaxed);
                            let lt = AtomicU64::from_ptr(base.add(8) as *mut u64)
                                .load(Ordering::Relaxed);
                            (ft, lt)
                        };
                        (ft, if lt != 0 { Some(lt) } else { None })
                    } else {
                        (1, None)
                    }
                } else {
                    let off = ring_base + chunk_idx * chunk_slots * RING_SAMPLE_SLOT_SIZE as u64;
                    (pread_u64(fd, off).unwrap_or(0), None)
                };

                if first_time == 0 {
                    stat_chunks_skipped += 1;
                    continue;
                }

                if let Some(to) = to_ns
                    && first_time > to
                {
                    stat_chunks_skipped += 1;
                    continue;
                }
                if let Some(from) = from_ns
                    && first_time < from
                {
                    let last_time = last_time_opt.unwrap_or_else(|| {
                        let chunk_first_slot = chunk_idx * chunk_slots;
                        let chunk_file_offset =
                            ring_base + chunk_first_slot * RING_SAMPLE_SLOT_SIZE as u64;
                        let slots_remaining = valid_count - chunk_off * chunk_slots;
                        let chunk_valid = slots_remaining.min(chunk_slots);
                        let last_slot_off = chunk_valid.saturating_sub(1);
                        let last_file_offset =
                            chunk_file_offset + last_slot_off * RING_SAMPLE_SLOT_SIZE as u64;
                        pread_u64(fd, last_file_offset).unwrap_or(0)
                    });
                    if last_time != 0 && last_time < from {
                        stat_chunks_skipped += 1;
                        continue;
                    }
                }

                // pread the full chunk.
                let chunk_first_slot = chunk_idx * chunk_slots;
                let chunk_file_offset =
                    ring_base + (chunk_first_slot * RING_SAMPLE_SLOT_SIZE as u64);
                let want = chunk_bytes;
                let read = unsafe {
                    libc::pread(
                        fd,
                        chunk_buf.as_mut_ptr() as *mut libc::c_void,
                        want,
                        chunk_file_offset as libc::off_t,
                    )
                };
                if read <= 0 {
                    continue;
                }
                let got = (read as usize).min(want);
                stat_chunks_read += 1;

                let slot_count = got / RING_SAMPLE_SLOT_SIZE;
                for slot_off in 0..slot_count {
                    let off = slot_off * RING_SAMPLE_SLOT_SIZE;
                    if header.version >= 20
                        && u16::from_ne_bytes([chunk_buf[off + 30], chunk_buf[off + 31]]) != 0
                    {
                        continue;
                    }
                    let time = u64::from_ne_bytes([
                        chunk_buf[off],
                        chunk_buf[off + 1],
                        chunk_buf[off + 2],
                        chunk_buf[off + 3],
                        chunk_buf[off + 4],
                        chunk_buf[off + 5],
                        chunk_buf[off + 6],
                        chunk_buf[off + 7],
                    ]);
                    if time == 0 {
                        continue;
                    }
                    if let Some(to) = to_ns
                        && time > to
                    {
                        continue;
                    }
                    if let Some(from) = from_ns
                        && time < from
                    {
                        continue;
                    }
                    if let Some(cf) = cpu_filter {
                        let cpu = u32::from_ne_bytes([
                            chunk_buf[off + 24],
                            chunk_buf[off + 25],
                            chunk_buf[off + 26],
                            chunk_buf[off + 27],
                        ]);
                        if !cf.contains(&cpu) {
                            continue;
                        }
                    }
                    let pid = u32::from_ne_bytes([
                        chunk_buf[off + 16],
                        chunk_buf[off + 17],
                        chunk_buf[off + 18],
                        chunk_buf[off + 19],
                    ]);

                    if time < time_start {
                        time_start = time;
                    }
                    if time > time_end {
                        time_end = time;
                    }
                    *pid_counts.entry(pid).or_insert(0) += 1;
                    total_samples += 1;
                }
            }
        }

        if time_start == u64::MAX {
            time_start = 0;
        }

        log::info!(
            "[pid-stats-scan] chunks total={} read={} skipped={} total_samples={} unique_pids={}",
            stat_chunks_total,
            stat_chunks_read,
            stat_chunks_skipped,
            total_samples,
            pid_counts.len(),
        );

        Ok(PidStatsResult {
            pid_counts,
            time_start,
            time_end,
            total_samples,
        })
    }

    /// Get the total number of valid samples across all NUMA ring buffers.
    ///
    /// Sums `stats_samples_per_numa[0..num_numa_nodes]` from the header —
    /// the monotonic per-NUMA counters that Readers bump only after a
    /// chunk is fully written and released. This avoids the over-count
    /// caused by `ring_head` being advanced at chunk-acquire time.
    pub fn total_samples(&self) -> u64 {
        let header = self.pmu_file.header();
        let n = header.num_numa_nodes as usize;
        header.stats_samples_per_numa[..n].iter().sum()
    }

    /// Fallback sample count for fixtures that do not update `stats_samples_per_numa`.
    /// With wrapped `ring_head` this can only count the pre-wrap prefix.
    pub fn total_samples_from_ring_head(&self) -> u64 {
        let header = self.pmu_file.header();
        let layout = self.pmu_file.layout();
        let n = header.num_numa_nodes as usize;
        header.ring_head[..n]
            .iter()
            .map(|&h| h.min(layout.slots_per_ring))
            .sum()
    }

    fn ring_live_bounds(&self, numa_node: u32, has_chunk_index: bool) -> (u64, u64, u64) {
        let header = self.pmu_file.header();
        let layout = self.pmu_file.layout();
        let total_slots = layout.slots_per_ring;
        if total_slots == 0 {
            return (0, 0, 0);
        }
        let head = header
            .ring_head
            .get(numa_node as usize)
            .copied()
            .unwrap_or(0)
            % total_slots;
        let samples = header
            .stats_samples_per_numa
            .get(numa_node as usize)
            .copied()
            .unwrap_or(0);
        let valid_count = if has_chunk_index {
            total_slots
        } else if samples > 0 {
            samples.min(total_slots)
        } else {
            head.min(total_slots)
        };
        let start_idx = if valid_count >= total_slots { head } else { 0 };
        (head, valid_count, start_idx)
    }

    /// Get the `newest` sample time across all NUMA ring buffers.
    ///
    /// `ring_head` is a ring-local next write slot and may be 0 after
    /// wrap. To find the real newest on-disk timestamp we linearly scan
    /// backwards from `ring_head` with modular arithmetic and return the
    /// first slot whose `time` field is non-zero.
    ///
    /// Returns `None` if no NUMA ring has any published sample yet.
    /// Time is wall-clock (CLOCK_REALTIME) nanoseconds.
    pub fn sample_newest_time(&self) -> Result<Option<u64>> {
        let layout = self.pmu_file.layout();
        let header = self.pmu_file.header();
        let total_slots = layout.slots_per_ring;
        if total_slots == 0 {
            return Ok(None);
        }

        let chunk_kb = if header.chunk_size_kb == 0 {
            1024
        } else {
            header.chunk_size_kb as u64
        };
        let chunk_slots = (chunk_kb * 1024 / RING_SAMPLE_SLOT_SIZE as u64).max(1);
        // Bound the scan: head may lead the last-written slot by at
        // most the number of chunks in-flight simultaneously. Two
        // chunks is a very conservative upper bound; clamp by ring
        // size so we never walk past the ring.
        let max_lookback = (chunk_slots.saturating_mul(2)).min(total_slots);

        let mut global_max: u64 = 0;
        let mut found_any = false;

        for numa_node in 0..layout.num_numa_nodes {
            let has_chunk_index = layout.chunk_index_stride > 0 && layout.chunk_index_offset > 0;
            let (head, valid_span, _) = self.ring_live_bounds(numa_node, has_chunk_index);
            if valid_span == 0 {
                continue;
            }

            let ring_mmap = self.pmu_file.mmap_ring_buffer(numa_node)?;
            let mmap_bytes = ring_mmap.len();

            // Walk back from the physical slot before ring_head.
            let steps = valid_span.min(max_lookback);
            for step in 1..=steps {
                let slot_idx = (head + total_slots - (step % total_slots)) % total_slots;
                let byte_offset = (slot_idx as usize) * RING_SAMPLE_SLOT_SIZE;
                if byte_offset + 8 > mmap_bytes {
                    break;
                }
                let mut buf = [0u8; 8];
                unsafe {
                    let src = ring_mmap.as_ptr().add(byte_offset);
                    std::ptr::copy_nonoverlapping(src, buf.as_mut_ptr(), 8);
                }
                let t = u64::from_ne_bytes(buf);
                if t > 0 {
                    if t > global_max {
                        global_max = t;
                    }
                    found_any = true;
                    break;
                }
            }
        }

        if found_any {
            Ok(Some(global_max))
        } else {
            Ok(None)
        }
    }

    /// Per-NUMA live sample time range by walking chunk boundaries.
    ///
    /// Unlike [`Self::sample_newest_time`] (which only finds the latest
    /// timestamp), this scans each live chunk's leading `time` field
    /// (bytes [0..8] of its first slot) and aggregates min/max. The
    /// ring buffer is sliced into fixed `chunk_size_kb` chunks (header
    /// `chunk_size_kb`, defaults to 1024 KB when absent).
    ///
    /// `ring_head` is advanced at chunk **acquire** time, so the chunk
    /// containing `ring_head` (and possibly a handful of neighbouring
    /// chunks being filled concurrently by other Readers) may have a
    /// zeroed first slot. We treat `first_slot.time == 0` as "not yet
    /// written" and simply skip that probe — the adjacent chunks still
    /// provide a tight min/max envelope.
    ///
    /// Cost: 1 × 8 B `time` read per chunk, touching one cache line
    /// every `chunk_size_kb * 1024` bytes. For the common case of
    /// 4 GiB × 4 NUMA with 16 KiB chunks that's ≈ 1 M chunks; we cap
    /// total probes at `MAX_PROBES` and stride if the raw chunk count
    /// exceeds that to keep the `daemon status` latency budget.
    ///
    /// Returns `Vec` indexed `[0..num_numa_nodes)`; each element is
    /// `Some((min_time, max_time))` or `None` if that NUMA ring has no
    /// published samples yet. Times are wall-clock (CLOCK_REALTIME) ns.
    pub fn sample_time_range_per_numa(&self) -> Result<Vec<Option<(u64, u64)>>> {
        let layout = self.pmu_file.layout();

        // Fast path: use the chunk-index region when present.
        if layout.chunk_index_stride > 0 && layout.chunk_index_offset > 0 {
            return self.sample_time_range_per_numa_from_index();
        }

        // Fallback: walk ring buffer slot[0] of each chunk via mmap.
        self.sample_time_range_per_numa_legacy()
    }

    /// Fast path: read `(first_time, last_time)` pairs directly from
    /// the chunk-index region. Each entry is 16 B; `first_time == 0`
    /// means the chunk is inflight or never released — skip it.
    fn sample_time_range_per_numa_from_index(&self) -> Result<Vec<Option<(u64, u64)>>> {
        let layout = self.pmu_file.layout();
        let header = self.pmu_file.header();
        let num_numa = layout.num_numa_nodes as usize;
        let total_slots = layout.slots_per_ring;

        let chunk_kb = if header.chunk_size_kb == 0 {
            1024
        } else {
            header.chunk_size_kb as u64
        };
        let chunk_slots = (chunk_kb * 1024 / RING_SAMPLE_SLOT_SIZE as u64).max(1);
        let chunks_count = total_slots / chunk_slots;

        let mut out = vec![None; num_numa];
        if chunks_count == 0 {
            return Ok(out);
        }

        for numa_node in 0..layout.num_numa_nodes {
            let index_mmap = match self.pmu_file.mmap_chunk_index_slab(numa_node)? {
                Some(m) => m,
                None => continue,
            };
            let mmap_bytes = index_mmap.len();

            let mut min_time: u64 = u64::MAX;
            let mut max_time: u64 = 0;
            let mut found_any = false;

            for ci in 0..chunks_count {
                let entry_offset = ci as usize * 16;
                if entry_offset + 16 > mmap_bytes {
                    break;
                }
                let (ft, lt) = unsafe {
                    let base = index_mmap.as_ptr().add(entry_offset);
                    let ft = AtomicU64::from_ptr(base as *mut u64).load(Ordering::Acquire);
                    let lt = AtomicU64::from_ptr(base.add(8) as *mut u64).load(Ordering::Relaxed);
                    (ft, lt)
                };
                // first_time == 0 → inflight or never written; skip.
                if ft == 0 {
                    continue;
                }
                if ft < min_time {
                    min_time = ft;
                }
                if lt > max_time {
                    max_time = lt;
                }
                found_any = true;
            }

            if found_any {
                out[numa_node as usize] = Some((min_time, max_time));
            }
        }

        Ok(out)
    }

    /// Legacy fallback: walk ring buffer mmap reading slot[0].time of
    /// each chunk. Used when the file has no chunk-index region.
    fn sample_time_range_per_numa_legacy(&self) -> Result<Vec<Option<(u64, u64)>>> {
        const MAX_PROBES: u64 = 64 * 1024;

        let layout = self.pmu_file.layout();
        let header = self.pmu_file.header();
        let total_slots = layout.slots_per_ring;
        let num_numa = layout.num_numa_nodes as usize;

        let chunk_kb = if header.chunk_size_kb == 0 {
            1024
        } else {
            header.chunk_size_kb as u64
        };
        let chunk_bytes = chunk_kb * 1024;
        let chunk_slots = (chunk_bytes / RING_SAMPLE_SLOT_SIZE as u64).max(1);
        let chunks_count = total_slots / chunk_slots;

        let mut out = vec![None; num_numa];
        if chunks_count == 0 {
            return Ok(out);
        }

        let probes_budget_per_numa = (MAX_PROBES / num_numa.max(1) as u64).max(1);
        let max_tail_lookback = (chunk_slots.saturating_mul(2)).min(total_slots);

        for numa_node in 0..layout.num_numa_nodes {
            let (head, valid_count, start_idx) = self.ring_live_bounds(numa_node, false);
            if valid_count == 0 {
                continue;
            }

            let live_chunks: u64 = valid_count.div_ceil(chunk_slots).min(chunks_count);
            if live_chunks == 0 {
                continue;
            }

            let stride: u64 = live_chunks.div_ceil(probes_budget_per_numa).max(1);

            let ring_mmap = self.pmu_file.mmap_ring_buffer(numa_node)?;
            let mmap_bytes = ring_mmap.len();

            let base_chunk: u64 = (start_idx / chunk_slots).min(chunks_count - 1);

            let mut min_time: u64 = u64::MAX;
            let mut max_time: u64 = 0;
            let mut found_any = false;

            let mut offset: u64 = 0;
            while offset < live_chunks {
                let chunk_idx = (base_chunk + offset) % chunks_count;
                let slot_idx = chunk_idx * chunk_slots;
                let byte_offset = (slot_idx as usize) * RING_SAMPLE_SLOT_SIZE;
                if byte_offset + 8 > mmap_bytes {
                    break;
                }

                let mut buf = [0u8; 8];
                unsafe {
                    let src = ring_mmap.as_ptr().add(byte_offset);
                    std::ptr::copy_nonoverlapping(src, buf.as_mut_ptr(), 8);
                }
                let t = u64::from_ne_bytes(buf);
                if t != 0 {
                    if t < min_time {
                        min_time = t;
                    }
                    if t > max_time {
                        max_time = t;
                    }
                    found_any = true;
                }

                offset += stride;
            }

            {
                let steps = valid_count.min(max_tail_lookback);
                for step in 1..=steps {
                    let slot_idx = (head + total_slots - (step % total_slots)) % total_slots;
                    let byte_offset = (slot_idx as usize) * RING_SAMPLE_SLOT_SIZE;
                    if byte_offset + 8 > mmap_bytes {
                        break;
                    }
                    let mut buf = [0u8; 8];
                    unsafe {
                        let src = ring_mmap.as_ptr().add(byte_offset);
                        std::ptr::copy_nonoverlapping(src, buf.as_mut_ptr(), 8);
                    }
                    let t = u64::from_ne_bytes(buf);
                    if t != 0 {
                        if t < min_time {
                            min_time = t;
                        }
                        if t > max_time {
                            max_time = t;
                        }
                        found_any = true;
                        break;
                    }
                }
            }

            if found_any {
                out[numa_node as usize] = Some((min_time, max_time));
            }
        }

        Ok(out)
    }
}
// ============================================================================
// Tests
// ============================================================================

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn file_layout_views_roundtrip_on_system_pages() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("page-layout.pmu");
        let config = FileLayoutConfig {
            ring_buffer_size_mb: 1,
            num_numa_nodes: 2,
            chunk_size_kb: 16,
            task_index_max_records: 128,
            task_index_max_mmap: 128,
            callchain_dict_region_mb: 2,
            metadata_filename_ring_mb: 1,
            ..Default::default()
        };
        let file = PmuFile::create(&path, &config, &PmuFileHeader::default()).unwrap();
        let layout = file.layout().clone();
        assert_eq!(layout.header_size, 4096);
        assert_eq!(layout.chunk_index_stride, 4096);
        let regions = [
            (layout.chunk_index_offset, layout.chunk_index_stride),
            (
                layout.chunk_index_offset + layout.chunk_index_stride,
                layout.chunk_index_stride,
            ),
            (layout.ring_buffers_offset, layout.ring_buffer_stride),
            (
                layout.ring_buffers_offset + layout.ring_buffer_stride,
                layout.ring_buffer_stride,
            ),
            (
                layout.task_index_records_offset,
                layout.task_index_records_size,
            ),
            (layout.task_index_mmap_offset, layout.task_index_mmap_size),
            (
                layout.callchain_dict_region_offset,
                layout.callchain_dict_region_size,
            ),
            (
                layout.metadata_filename_region_offset,
                layout.metadata_filename_region_size,
            ),
        ];
        for (i, &(offset, size)) in regions.iter().enumerate() {
            assert_eq!(offset % 4096, 0);
            let view = file.mmap_region(offset, size).unwrap();
            assert_eq!(view.len() as u64, size);
            unsafe {
                let bytes = view.as_mut_slice();
                bytes[0] = i as u8 + 1;
                bytes[size as usize - 1] = i as u8 + 17;
            }
            view.sync(libc::MS_SYNC).unwrap();
        }
        drop(file);
        let reader = PmuFileReader::open(&path).unwrap();
        for (i, &(offset, size)) in regions.iter().enumerate() {
            let view = reader.pmu_file().mmap_region(offset, size).unwrap();
            assert_eq!(unsafe { view.as_slice()[0] }, i as u8 + 1);
            assert_eq!(unsafe { view.as_slice()[size as usize - 1] }, i as u8 + 17);
        }
        assert_eq!(std::fs::metadata(&path).unwrap().len(), layout.total_size);
        drop(reader);
        let reused = PmuFile::open(&path).unwrap();
        assert_eq!(
            reused.layout().task_index_records_offset,
            layout.task_index_records_offset
        );
        assert_eq!(reused.layout().total_size, layout.total_size);
    }

    #[test]
    fn subpage_chunks_are_released_even_when_advice_is_skipped() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("small-chunks.pmu");
        let config = FileLayoutConfig {
            ring_buffer_size_mb: 1,
            chunk_size_kb: 16,
            task_index_max_records: 128,
            task_index_max_mmap: 128,
            callchain_dict_region_mb: 2,
            metadata_filename_ring_mb: 1,
            ..Default::default()
        };
        let file = PmuFile::create(&path, &config, &PmuFileHeader::default()).unwrap();
        let writer = SharedNumaRingWriter::new(&file, 0, 1, 16).unwrap();
        let mut acquired = Vec::new();
        while let Some(chunk) = writer.acquire_chunk() {
            acquired.push(chunk);
        }
        let chunk = &acquired[0];
        let issued = writer.release_chunk(chunk.chunk_idx).unwrap();
        if crate::daemon::mapping::page_size().unwrap() > 16 * 1024 {
            assert!(!issued);
        }
        assert_eq!(writer.acquire_chunk().unwrap().chunk_idx, chunk.chunk_idx);
        assert!(writer.release_chunk(writer.chunks_count()).is_err());
    }

    #[test]
    fn test_header_size() {
        assert_eq!(std::mem::size_of::<PmuFileHeader>(), 1024);
    }

    #[test]
    fn test_header_roundtrip() {
        let mut header = PmuFileHeader::default();
        header.sample_type = 0x1234;
        header.event_config = 42;
        header.sample_freq = 999;
        header.num_numa_nodes = 2;
        header.ring_head[0] = 100;
        header.ring_head[1] = 200;
        header.chunk_size_kb = 16;

        let bytes: [u8; 1024] =
            unsafe { std::ptr::read(header.to_bytes().as_ptr() as *const [u8; 1024]) };
        let restored = PmuFileHeader::from_bytes(&bytes);

        assert_eq!(restored.magic, *PMU_MAGIC);
        assert_eq!(restored.version, PMU_FORMAT_VERSION);
        assert_eq!(restored.sample_type, 0x1234);
        assert_eq!(restored.event_config, 42);
        assert_eq!(restored.sample_freq, 999);
        assert_eq!(restored.num_numa_nodes, 2);
        assert_eq!(restored.ring_head[0], 100);
        assert_eq!(restored.ring_head[1], 200);
        assert_eq!(restored.chunk_size_kb, 16);
    }

    #[test]
    fn test_header_validate_ok() {
        let header = PmuFileHeader::default();
        assert!(header.validate().is_ok());
    }

    #[test]
    fn test_header_validate_bad_magic() {
        let mut header = PmuFileHeader::default();
        header.magic = *b"BADMAGIC";
        assert!(header.validate().is_err());
    }

    #[test]
    fn test_header_validate_bad_version() {
        let mut header = PmuFileHeader::default();
        header.version = 99;
        assert!(header.validate().is_err());
    }

    #[test]
    fn test_ring_sample_slot_size() {
        assert_eq!(RING_SAMPLE_SLOT_SIZE, 32);
        assert_eq!(std::mem::size_of::<RingSampleSlot>(), RING_SAMPLE_SLOT_SIZE);
    }

    #[test]
    fn test_ring_sample_slot_roundtrip() {
        // Current slot layout: no `ip` field; `callchain_len` is now stored in
        // the slot. Verify field preservation across to_bytes / from_bytes.
        let slot = RingSampleSlot::new(42, 43, 1234567890, 5, 7, 11);
        assert!(slot.has_callchain());
        assert_eq!(slot.pid, 42);
        assert_eq!(slot.tid, 43);
        assert_eq!(slot.time, 1234567890);
        assert_eq!(slot.cpu, 5);
        assert_eq!(slot.fingerprint, 7);
        assert_eq!(slot.callchain_len, 11);

        let bytes = slot.to_bytes();
        let restored = RingSampleSlot::from_bytes(&bytes);
        assert_eq!(restored.pid, 42);
        assert_eq!(restored.tid, 43);
        assert_eq!(restored.time, 1234567890);
        assert_eq!(restored.cpu, 5);
        assert_eq!(restored.fingerprint, 7);
        assert_eq!(restored.callchain_len, 11);
    }

    #[test]
    fn test_ring_sample_slot_default() {
        let slot = RingSampleSlot::default();
        assert!(!slot.has_callchain()); // fingerprint=0 means no callchain
        assert_eq!(slot.fingerprint, 0);
        assert_eq!(slot.callchain_len, 0);
    }

    #[test]
    fn test_ring_sample_slot_no_callchain() {
        let slot = RingSampleSlot::new(1, 1, 100, 0, 0, 0);
        assert!(!slot.has_callchain());
    }

    #[test]
    fn test_ring_sample_slot_callchain_len_boundaries() {
        // 0 / 1 / MAX_CALLCHAIN_DEPTH must round-trip without truncation.
        for &len in &[
            0u16,
            1u16,
            super::super::super::perf::MAX_CALLCHAIN_DEPTH as u16,
        ] {
            let slot = RingSampleSlot::new(1, 1, 1, 0, 0xDEAD, len);
            let bytes = slot.to_bytes();
            let restored = RingSampleSlot::from_bytes(&bytes);
            assert_eq!(restored.callchain_len, len);
        }
    }

    #[test]
    fn test_file_layout_default() {
        let config = FileLayoutConfig::default();
        let layout = calculate_file_layout(&config);

        // Header is at offset 0
        assert_eq!(layout.header_offset, 0);
        assert_eq!(layout.header_size, FILE_LAYOUT_ALIGNMENT); // 512 bytes aligned to 4096

        // Ring buffers follow header directly in main file
        assert_eq!(layout.ring_buffers_offset, FILE_LAYOUT_ALIGNMENT);
        assert_eq!(layout.ring_buffer_stride % FILE_LAYOUT_ALIGNMENT, 0);

        // task_event_offset is after ring buffers + TaskEventIndex regions
        assert!(layout.task_event_offset > layout.ring_buffers_offset + layout.ring_buffer_stride);
        // TaskEventIndex is between ring buffers and task event offset
        assert_eq!(layout.task_index_ht_offset, 0);
        assert_eq!(layout.task_index_ht_size, 0);
        assert!(layout.task_index_mmap_offset < layout.task_event_offset);
        // task_event_size is 0: the flat slot region is no longer allocated.
        assert_eq!(layout.task_event_size, 0u64);

        // TaskEventIndex regions follow ring buffers
        assert!(layout.task_index_records_offset > 0);
        assert_eq!(
            layout.task_index_records_offset,
            layout.ring_buffers_offset + layout.ring_buffer_stride
        );
        assert!(layout.task_index_mmap_offset > layout.task_index_records_offset);

        // v18 embeds bounded callchain and metadata dict regions after the
        // task-index area; the on-disk callchain hashtable is gone.
        assert_eq!(
            layout.callchain_dict_region_offset,
            layout.task_event_offset
        );
        assert!(layout.metadata_filename_region_offset > layout.callchain_dict_region_offset);
        assert_eq!(
            layout.total_size,
            layout.metadata_filename_region_offset + layout.metadata_filename_region_size,
        );
    }

    #[test]
    fn test_file_layout_callchain_dict_region_sized_correctly() {
        // Layout rounds the dict region DOWN to the chunk-DONTNEED granularity
        // (2 MiB), so a 5 MiB request lands on 4 MiB.
        let config = FileLayoutConfig {
            callchain_dict_region_mb: 5,
            ..Default::default()
        };
        let layout = calculate_file_layout(&config);

        assert_eq!(layout.callchain_dict_region_size, 4 * 1024 * 1024);
    }

    #[test]
    fn test_file_layout_multi_numa() {
        let config = FileLayoutConfig {
            ring_buffer_size_mb: 32,
            num_numa_nodes: 4,
            ..Default::default()
        };
        let layout = calculate_file_layout(&config);

        assert_eq!(layout.num_numa_nodes, 4);
        assert_eq!(layout.ring_buffer_stride, 32 * 1024 * 1024); // 32MB, already page-aligned

        assert!(layout.total_size > layout.task_event_offset);
        assert_eq!(
            layout.total_size,
            layout.metadata_filename_region_offset + layout.metadata_filename_region_size,
        );

        // Verify slots per ring
        assert_eq!(
            layout.slots_per_ring,
            layout.ring_buffer_stride / RING_SAMPLE_SLOT_SIZE as u64
        );
    }

    #[test]
    fn test_file_layout_page_alignment() {
        let config = FileLayoutConfig {
            ring_buffer_size_mb: 1,
            num_numa_nodes: 1,
            ..Default::default()
        };
        let layout = calculate_file_layout(&config);

        // All offsets and sizes must be page-aligned
        assert_eq!(layout.header_size % FILE_LAYOUT_ALIGNMENT, 0);
        assert_eq!(layout.ring_buffers_offset % FILE_LAYOUT_ALIGNMENT, 0);
        assert_eq!(layout.ring_buffer_stride % FILE_LAYOUT_ALIGNMENT, 0);
    }

    #[test]
    fn test_align_to_page() {
        assert_eq!(align_to_page(0), 0);
        assert_eq!(align_to_page(1), 4096);
        assert_eq!(align_to_page(4096), 4096);
        assert_eq!(align_to_page(4097), 8192);
        assert_eq!(align_to_page(8000), 8192);
    }

    // ---- PmuFile tests ----

    #[test]
    fn legacy_slots_ignore_reserved_and_cannot_be_reused() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("legacy.pmu");
        let config = FileLayoutConfig {
            ring_buffer_size_mb: 1,
            num_numa_nodes: 1,
            ..Default::default()
        };
        let mut file = PmuFile::create(&path, &config, &PmuFileHeader::default()).unwrap();
        let mut writer = RingBufferWriter::new(&file, 0).unwrap();
        let mut slot = RingSampleSlot::new(12, 12, 100, 0, 0, 0);
        slot._reserved = 0xffff;
        writer.write_sample(&slot).unwrap();
        file.header_mut().version = 19;
        file.header_mut().ring_head[0] = 1;
        file.header_mut().stats_samples_per_numa[0] = 1;
        file.flush_header().unwrap();
        drop(writer);
        drop(file);
        assert!(PmuFile::open(&path).is_err());
        let reader = PmuFileReader::open(&path).unwrap();
        let (slots, _) = reader.scan_window_slots(None, None).unwrap();
        assert_eq!(slots.len(), 1);
        assert!(slots[0].is_cpu_sample());
        assert_eq!(
            reader
                .scan_pid_stats(None, None, None)
                .unwrap()
                .total_samples,
            1
        );
    }

    #[test]
    fn mixed_chunk_index_covers_out_of_order_slots_and_clears_tail() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("mixed.pmu");
        let config = FileLayoutConfig {
            ring_buffer_size_mb: 1,
            num_numa_nodes: 1,
            chunk_size_kb: 16,
            ..Default::default()
        };
        let mut header = PmuFileHeader::default();
        header.flags |= PMU_FLAG_TIMELINE;
        let file = PmuFile::create(&path, &config, &header).unwrap();
        let writer = SharedNumaRingWriter::new(&file, 0, 1, 16).unwrap();
        let chunk = writer.acquire_chunk().unwrap();
        writer.mark_chunk_inflight(chunk.chunk_idx);
        for (index, time) in [300, 100, 200].into_iter().enumerate() {
            let mut slot = RingSampleSlot::new(12, 12, time, 0, 0, 0);
            if index != 0 {
                slot._reserved = 1;
            }
            writer.write_slot_at_ring_idx(chunk.slot_start + index as u64, &slot);
        }
        writer.write_slot_at_ring_idx(
            chunk.slot_start + 3,
            &RingSampleSlot::new(99, 99, 150, 0, 0, 0),
        );
        writer.publish_ring_head_wrapped(chunk.slot_start + writer.chunk_slots());
        writer.publish_chunk_index_from_slots(chunk.chunk_idx, chunk.slot_start, 3);
        writer.release_chunk(chunk.chunk_idx).unwrap();
        let reader = PmuFileReader::open(&path).unwrap();
        let (slots, _) = reader.scan_window_slots(Some(90), Some(210)).unwrap();
        assert_eq!(slots.len(), 2);
        assert!(slots.iter().all(|slot| slot.pid == 12));
        assert!(
            reader
                .scan_window_slots_bounded(Some(90), Some(210), 1, None)
                .is_err()
        );
        assert_eq!(
            reader
                .scan_window_slots_bounded(Some(90), Some(210), 2, None)
                .unwrap()
                .0
                .len(),
            2
        );
        assert!(
            reader
                .scan_window_slots_bounded(Some(90), Some(210), 0, Some((99, None)))
                .unwrap()
                .0
                .is_empty()
        );
        assert_eq!(
            reader
                .scan_pid_stats(None, None, None)
                .unwrap()
                .total_samples,
            1
        );
    }

    #[test]
    fn test_pmu_file_create_and_open() {
        let tmpdir = tempfile::tempdir().unwrap();
        let path = tmpdir.path().join("test.pmu");

        let config = FileLayoutConfig {
            ring_buffer_size_mb: 1,
            num_numa_nodes: 2,
            ..Default::default()
        };
        let mut header = PmuFileHeader::default();
        header.sample_type = 0x1F;
        header.sample_freq = 999;
        header.event_config = 0;

        // Create
        let pmu_file = PmuFile::create(&path, &config, &header).unwrap();
        let layout = pmu_file.layout().clone();
        assert_eq!(pmu_file.header().version, PMU_FORMAT_VERSION);
        assert_eq!(pmu_file.header().sample_type, 0x1F);
        assert_eq!(pmu_file.header().num_numa_nodes, 2);

        // File size should match layout
        let metadata = std::fs::metadata(&path).unwrap();
        assert_eq!(metadata.len(), layout.total_size);

        // .pmu.proc file should NOT be created
        let proc_path = path.with_extension("pmu.proc");
        assert!(!proc_path.exists(), ".pmu.proc file should not be created");

        drop(pmu_file);

        // Open
        let pmu_file2 = PmuFile::open(&path).unwrap();
        assert_eq!(pmu_file2.header().version, PMU_FORMAT_VERSION);
        assert_eq!(pmu_file2.header().sample_type, 0x1F);
        assert_eq!(pmu_file2.header().num_numa_nodes, 2);
        assert_eq!(pmu_file2.layout().total_size, layout.total_size);
    }

    #[test]
    fn test_pmu_file_mmap_ring_buffer() {
        let tmpdir = tempfile::tempdir().unwrap();
        let path = tmpdir.path().join("test_ring.pmu");

        let config = FileLayoutConfig {
            ring_buffer_size_mb: 1,
            num_numa_nodes: 2,
            ..Default::default()
        };
        let header = PmuFileHeader::default();
        let pmu_file = PmuFile::create(&path, &config, &header).unwrap();

        // mmap NUMA 0 ring buffer
        let ring0 = pmu_file.mmap_ring_buffer(0).unwrap();
        assert_eq!(ring0.len(), 1024 * 1024); // 1MB

        // mmap NUMA 1 ring buffer
        let ring1 = pmu_file.mmap_ring_buffer(1).unwrap();
        assert_eq!(ring1.len(), 1024 * 1024);

        // NUMA 2 should fail
        assert!(pmu_file.mmap_ring_buffer(2).is_err());

        // Write a sample slot to NUMA 0 (no ip, callchain_len=3)
        let slot = RingSampleSlot::new(42, 43, 999, 0, 7, 3);
        let slot_bytes = slot.to_bytes();
        unsafe {
            let dest = ring0.as_mut_ptr();
            std::ptr::copy_nonoverlapping(slot_bytes.as_ptr(), dest, RING_SAMPLE_SLOT_SIZE);
        }

        // Read back
        unsafe {
            let src = ring0.as_ptr();
            let mut buf = [0u8; RING_SAMPLE_SLOT_SIZE];
            std::ptr::copy_nonoverlapping(src, buf.as_mut_ptr(), RING_SAMPLE_SLOT_SIZE);
            let read_slot = RingSampleSlot::from_bytes(&buf);
            assert_eq!(read_slot.pid, 42);
            assert_eq!(read_slot.tid, 43);
            assert_eq!(read_slot.time, 999);
            assert_eq!(read_slot.fingerprint, 7);
            assert_eq!(read_slot.callchain_len, 3);
        }
    }

    #[test]
    fn test_pmu_file_header_roundtrip_via_file() {
        let tmpdir = tempfile::tempdir().unwrap();
        let path = tmpdir.path().join("test_header_rt.pmu");

        let config = FileLayoutConfig {
            ring_buffer_size_mb: 1,
            num_numa_nodes: 2,
            ..Default::default()
        };
        let mut header = PmuFileHeader::default();
        header.sample_type = 0xABCD;
        header.sample_freq = 4999;
        header.event_config = 42;
        header.event_type = 1;
        header.flags = PMU_FLAG_CALLCHAIN_DICT | PMU_FLAG_PERIOD_MODE;

        let pmu_file = PmuFile::create(&path, &config, &header).unwrap();
        drop(pmu_file);

        // Re-open and verify all header fields
        let pmu_file = PmuFile::open(&path).unwrap();
        let h = pmu_file.header();
        assert_eq!(h.magic, *PMU_MAGIC);
        assert_eq!(h.version, PMU_FORMAT_VERSION);
        assert_eq!(h.sample_type, 0xABCD);
        assert_eq!(h.sample_freq, 4999);
        assert_eq!(h.event_config, 42);
        assert_eq!(h.event_type, 1);
        assert_eq!(
            h.flags,
            PMU_FLAG_CALLCHAIN_DICT | PMU_FLAG_PERIOD_MODE | PMU_FLAG_RAW_EVENTS
        );
        assert_eq!(h.num_numa_nodes, 2);
        assert!(h.ring_buffers_offset > 0);
        assert!(h.ring_buffer_stride > 0);
    }

    #[test]
    fn test_is_perf_context_marker() {
        // Real IPs must not be classified as markers.
        assert!(!is_perf_context_marker(0));
        assert!(!is_perf_context_marker(0x1000));
        assert!(!is_perf_context_marker(0x7fff_ffff_ffff_ffff));
        assert!(!is_perf_context_marker(0xffff_8000_dead_beef));
        // Markers all live in `[PERF_CONTEXT_MAX, u64::MAX]`.
        //   PERF_CONTEXT_HV     = (-32_i64) as u64
        //   PERF_CONTEXT_KERNEL = (-128_i64) as u64
        //   PERF_CONTEXT_USER   = (-512_i64) as u64
        //   PERF_CONTEXT_MAX    = (-4095_i64) as u64
        assert!(is_perf_context_marker((-32_i64) as u64));
        assert!(is_perf_context_marker((-128_i64) as u64));
        assert!(is_perf_context_marker((-512_i64) as u64));
        assert!(is_perf_context_marker((-4095_i64) as u64));
        // One below PERF_CONTEXT_MAX is NOT a marker.
        assert!(!is_perf_context_marker((-4096_i64) as u64));
    }

    #[test]
    fn test_offline_ip_recovery_skips_perf_context_markers() {
        // Simulates the offline `read_all_samples` recovery of `sample.ip`
        // from a callchain dict entry: the first non-`PERF_CONTEXT_*`
        // frame MUST become `sample.ip`.
        const PERF_CONTEXT_KERNEL: u64 = (-128_i64) as u64;
        const PERF_CONTEXT_USER: u64 = (-512_i64) as u64;

        // Kernel-only chain: first real frame after the marker.
        let ips = [
            PERF_CONTEXT_KERNEL,
            0xffff_8000_1111_2222,
            0xffff_8000_3333_4444,
        ];
        let mut recovered = 0u64;
        for &ip in &ips {
            if !is_perf_context_marker(ip) {
                recovered = ip;
                break;
            }
        }
        assert_eq!(recovered, 0xffff_8000_1111_2222);

        // Kernel + user chain: still picks the first real frame.
        let ips = [
            PERF_CONTEXT_KERNEL,
            0xffff_8000_aaaa_bbbb,
            PERF_CONTEXT_USER,
            0x0000_7fff_cccc_dddd,
        ];
        let mut recovered = 0u64;
        for &ip in &ips {
            if !is_perf_context_marker(ip) {
                recovered = ip;
                break;
            }
        }
        assert_eq!(recovered, 0xffff_8000_aaaa_bbbb);

        // All-markers (pathological): no real frame → recovered stays 0.
        let ips = [PERF_CONTEXT_KERNEL, PERF_CONTEXT_USER];
        let mut recovered = 0u64;
        for &ip in &ips {
            if !is_perf_context_marker(ip) {
                recovered = ip;
                break;
            }
        }
        assert_eq!(recovered, 0);
    }

    // ================================================================
    // ChunkBitmap unit tests
    // ================================================================

    #[test]
    fn test_chunk_bitmap_acquire_all_free() {
        let bm = ChunkBitmap::new(16);
        // First acquire on an all-FREE bitmap should succeed.
        let idx = bm.acquire().expect("should acquire from all-free bitmap");
        assert!(idx < 16);
        bm.release(idx);
    }

    #[test]
    fn test_chunk_bitmap_acquire_all_owned() {
        let bm = ChunkBitmap::new(4);
        // Acquire all 4 chunks.
        let mut acquired = Vec::new();
        for _ in 0..4 {
            acquired.push(bm.acquire().expect("should acquire"));
        }
        // Next acquire should return None.
        assert!(bm.acquire().is_none(), "should return None when all owned");
        // Release all.
        for idx in acquired {
            bm.release(idx);
        }
    }

    #[test]
    fn test_chunk_bitmap_acquire_skip_owned() {
        let bm = ChunkBitmap::new(8);
        // Acquire chunk 0, then acquire again — should skip chunk 0.
        let first = bm.acquire().unwrap();
        let second = bm.acquire().unwrap();
        assert_ne!(first, second, "second acquire should skip the owned chunk");
        bm.release(first);
        bm.release(second);
    }

    #[test]
    fn test_chunk_bitmap_with_hint_starts_at_ring_head_chunk() {
        // Simulates file reuse: `ring_head` points at slot 455*42 (chunk 42
        // start). The first acquire must try from chunk 42, not chunk 0.
        let bm = ChunkBitmap::with_hint(1024, 42);
        let idx = bm.acquire().expect("should acquire");
        assert_eq!(idx, 42, "first acquire should start at the ring_head chunk");
        bm.release(idx);
    }

    #[test]
    fn test_chunk_bitmap_with_hint_wraps_out_of_range() {
        // A hint beyond chunks_count is allowed; acquire() scans modulo
        // chunks_count so it still succeeds (on an all-free bitmap).
        let bm = ChunkBitmap::with_hint(16, 5000);
        let idx = bm
            .acquire()
            .expect("should acquire even with out-of-range hint");
        assert!(idx < 16);
        assert_eq!(idx, 5000 % 16);
        bm.release(idx);
    }

    #[test]
    fn test_chunk_bitmap_hint_monotonic() {
        let bm = ChunkBitmap::new(64);
        // Acquire several chunks and verify hint advances.
        let mut prev_hint = 0u64;
        for _ in 0..10 {
            let _idx = bm.acquire().unwrap();
            let hint = bm.next_chunk_hint.load(Ordering::Relaxed);
            assert!(
                hint >= prev_hint,
                "hint should be monotonically non-decreasing"
            );
            prev_hint = hint;
        }
        // Release all.
        // (We don't track which ones we acquired, but owned_count tells us.)
        assert_eq!(bm.owned_count(), 10);
    }

    #[test]
    fn test_chunk_bitmap_release_clears_bit() {
        let bm = ChunkBitmap::new(8);
        let idx = bm.acquire().unwrap();
        assert_eq!(bm.owned_count(), 1);
        bm.release(idx);
        assert_eq!(bm.owned_count(), 0);
        // Re-acquire should succeed and may return the same index.
        let idx2 = bm.acquire().unwrap();
        assert!(idx2 < 8);
        bm.release(idx2);
    }

    #[test]
    fn test_chunk_bitmap_owned_count() {
        let bm = ChunkBitmap::new(128);
        assert_eq!(bm.owned_count(), 0);
        let mut acquired = Vec::new();
        for _ in 0..10 {
            acquired.push(bm.acquire().unwrap());
        }
        assert_eq!(bm.owned_count(), 10);
        for idx in &acquired[..5] {
            bm.release(*idx);
        }
        assert_eq!(bm.owned_count(), 5);
        for idx in &acquired[5..] {
            bm.release(*idx);
        }
        assert_eq!(bm.owned_count(), 0);
    }

    /// Multi-threaded stress test: 8 threads concurrently acquire/release
    /// chunks, with 1 slow thread that sleeps 10ms per chunk. Verifies
    /// no panics, no double-acquire, and all chunks released at the end.
    ///
    /// Run with: `cargo test --release -- --ignored chunk_bitmap_stress`
    #[test]
    #[ignore]
    fn test_chunk_bitmap_stress() {
        use std::sync::{
            Arc,
            atomic::{AtomicBool, AtomicU64, Ordering},
        };
        use std::thread;
        use std::time::Duration;

        let chunks_count = 256u32;
        let bm = Arc::new(ChunkBitmap::new(chunks_count));
        let stop = Arc::new(AtomicBool::new(false));
        let total_acquires = Arc::new(AtomicU64::new(0));
        let total_backpressure = Arc::new(AtomicU64::new(0));

        let num_threads = 8;
        let mut handles = Vec::new();

        for tid in 0..num_threads {
            let bm = Arc::clone(&bm);
            let stop = Arc::clone(&stop);
            let total_acquires = Arc::clone(&total_acquires);
            let total_backpressure = Arc::clone(&total_backpressure);

            handles.push(thread::spawn(move || {
                let is_slow = tid == 0;
                let mut local_acquires = 0u64;
                let mut local_backpressure = 0u64;

                while !stop.load(Ordering::Relaxed) {
                    match bm.acquire() {
                        Some(chunk_idx) => {
                            local_acquires += 1;
                            if is_slow {
                                thread::sleep(Duration::from_millis(10));
                            } else {
                                std::hint::spin_loop();
                            }
                            bm.release(chunk_idx);
                        }
                        None => {
                            local_backpressure += 1;
                            thread::yield_now();
                        }
                    }
                }

                total_acquires.fetch_add(local_acquires, Ordering::Relaxed);
                total_backpressure.fetch_add(local_backpressure, Ordering::Relaxed);
            }));
        }

        // Run for 3 seconds.
        thread::sleep(Duration::from_secs(3));
        stop.store(true, Ordering::Relaxed);

        for h in handles {
            h.join().expect("thread panicked");
        }

        let acquires = total_acquires.load(Ordering::Relaxed);
        let backpressure = total_backpressure.load(Ordering::Relaxed);

        assert_eq!(
            bm.owned_count(),
            0,
            "some chunks still owned after all threads stopped"
        );
        assert!(
            acquires > 100,
            "too few acquires: {} (expected > 100 in 3s)",
            acquires
        );

        eprintln!(
            "chunk_bitmap_stress: {} acquires, {} backpressure events in 3s",
            acquires, backpressure
        );
    }
}
