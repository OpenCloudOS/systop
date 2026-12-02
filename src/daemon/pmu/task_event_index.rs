// src/daemon/pmu/task_event_index.rs
//
// Structured task event storage: per-PID/TID compound records + global FIFO
// ring buffer for MMAP slots. Each PID owns a fixed-depth generation ring
// stored in the TaskRecord array; every TaskRecord remains exactly 64 bytes.
//
// Unified PID/TID model: TaskRecord handles both processes (main threads) and
// child threads, since PIDs and TIDs share the same ID namespace in Linux.
//
// MMAP model: slots are written into a global FIFO ring keyed by a monotonic
// write cursor. Convert/ps build a `pid -> Vec<MmapSlot>` index on demand by
// scanning the ring once. There is no per-PID linked list and no orphan-drop
// path — every mmap event lands in the ring regardless of fork ordering.

use std::cell::UnsafeCell;
use std::hash::Hasher;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, OnceLock};

use rustc_hash::FxHasher;

use crate::daemon::pmu::allocator::RingChunkReleaser;
use crate::daemon::writer::MmapRingWriter;

/// Granularity of the periodic `MADV_DONTNEED` released on the mmap pool.
pub const MMAP_DONTNEED_CHUNK_BYTES: usize = 2 * 1024 * 1024;

/// Number of `MmapSlot` entries per DONTNEED chunk.
pub const MMAP_DONTNEED_CHUNK_SLOTS: u32 =
    (MMAP_DONTNEED_CHUNK_BYTES / std::mem::size_of::<MmapSlot>()) as u32;

// ============================================================================
// Task Compound Record (64 bytes)
// ============================================================================

/// Default retained lifecycle generations per PID/TID.
pub const DEFAULT_PID_GENERATION_DEPTH: u32 = 4;
pub const PID_ACTIVE_NONE: u32 = u32::MAX;

/// Default MMAP pool size in MB when `[pmu].mmap_pool_mb` is unset or 0.
/// The pool is a fixed-size FIFO ring; it is NOT derived from `pid_max`.
pub const DEFAULT_MMAP_POOL_MB: u64 = 512;

/// Flags for TaskRecord.
pub const PID_FLAG_IS_ACTIVE: u16 = 0x0001;
pub const PID_FLAG_HAS_COMM: u16 = 0x0004;
pub const PID_FLAG_IS_MAIN_THREAD: u16 = 0x0008;
/// Set when a `PERF_RECORD_COMM` carrying `PERF_RECORD_MISC_COMM_EXEC`
/// has been observed for this task. An exec replaces the address space,
/// so any inherited mmap from ancestors becomes invalid afterwards;
/// convert-time fork inheritance must skip records with this bit set.
pub const PID_FLAG_HAS_EXEC: u16 = 0x0010;
const PID_FLAG_HAS_SNAPSHOT_IDENTITY: u16 = 0x0020;
const SNAPSHOT_IDENTITY_TICK_BITS: u32 = 40;
const SNAPSHOT_IDENTITY_TICK_MASK: u64 = (1u64 << SNAPSHOT_IDENTITY_TICK_BITS) - 1;

fn boot_tag(boot_id: &str) -> u64 {
    let mut hasher = FxHasher::default();
    hasher.write(boot_id.as_bytes());
    hasher.finish() & ((1u64 << (64 - SNAPSHOT_IDENTITY_TICK_BITS)) - 1)
}

pub(crate) fn task_snapshot_identity(boot_id: &str, start_ticks: u64) -> u64 {
    (boot_tag(boot_id) << SNAPSHOT_IDENTITY_TICK_BITS) | (start_ticks & SNAPSHOT_IDENTITY_TICK_MASK)
}

pub(crate) fn runtime_task_snapshot_identity(
    wall_time_ns: u64,
    wallclock_offset_ns: u64,
) -> Option<u64> {
    static BOOT_CLOCK: OnceLock<Option<(String, u64)>> = OnceLock::new();
    let (boot_id, ticks_per_second) = BOOT_CLOCK
        .get_or_init(|| {
            let boot_id = std::fs::read_to_string("/proc/sys/kernel/random/boot_id")
                .ok()?
                .trim()
                .to_owned();
            let ticks = unsafe { libc::sysconf(libc::_SC_CLK_TCK) };
            (ticks > 0 && !boot_id.is_empty()).then_some((boot_id, ticks as u64))
        })
        .as_ref()?;
    let monotonic_ns = wall_time_ns.checked_sub(wallclock_offset_ns)?;
    let mut monotonic_now = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    let mut boottime_now = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    if unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut monotonic_now) } != 0
        || unsafe { libc::clock_gettime(libc::CLOCK_BOOTTIME, &mut boottime_now) } != 0
    {
        return None;
    }
    let to_ns = |time: libc::timespec| {
        (time.tv_sec as u64)
            .saturating_mul(1_000_000_000)
            .saturating_add(time.tv_nsec as u64)
    };
    let suspend_ns = to_ns(boottime_now).saturating_sub(to_ns(monotonic_now));
    let boottime_ns = monotonic_ns.saturating_add(suspend_ns);
    let start_ticks = (boottime_ns as u128 * *ticks_per_second as u128 / 1_000_000_000u128) as u64;
    Some(task_snapshot_identity(boot_id, start_ticks))
}

pub(crate) fn same_snapshot_identity(left: u64, right: u64) -> bool {
    let left_boot = left >> SNAPSHOT_IDENTITY_TICK_BITS;
    let right_boot = right >> SNAPSHOT_IDENTITY_TICK_BITS;
    let left_ticks = left & SNAPSHOT_IDENTITY_TICK_MASK;
    let right_ticks = right & SNAPSHOT_IDENTITY_TICK_MASK;
    left_boot == right_boot && left_ticks.abs_diff(right_ticks) <= 1
}

/// Per-task compound record containing FORK + COMM + EXIT inline.
/// One record per tracked PID or TID. Co-locates all essential metadata
/// for a single 64-byte read. Handles both processes (main threads) and
/// child threads.
#[derive(Debug, Clone, Copy)]
#[repr(C)]
pub struct TaskRecord {
    // --- Identity (12B) ---
    pub id: u32,
    pub tgid: u32,
    pub ppid: u32,

    // --- Exit and fork timestamps (16B) ---
    pub exit_time_ns: u64,
    pub fork_time_ns: u64,

    // --- COMM info (16B) ---
    pub comm: [u8; 16],

    // --- State + reserved (8B) ---
    pub flags: u16,
    pub _reserved_mmap: u32,

    // --- Ordering + extension (16B) ---
    pub creation_order: u32,
    pub _reserved_count: u16,
    pub _reserved: [u8; 2],
}

const _: () = assert!(std::mem::size_of::<TaskRecord>() == 64);

impl TaskRecord {
    /// Decode one 64-byte on-disk record from a byte slice.
    ///
    /// Uses `read_unaligned` because a `pread` window buffer has no alignment
    /// guarantee relative to `TaskRecord`. Returns `None` for a short slice.
    #[inline]
    pub(crate) fn from_bytes(bytes: &[u8]) -> Option<Self> {
        if bytes.len() < std::mem::size_of::<Self>() {
            return None;
        }
        Some(unsafe { std::ptr::read_unaligned(bytes.as_ptr().cast::<Self>()) })
    }
}

/// Backward-compatibility alias so callers using `PidRecord` need no changes.
pub type PidRecord = TaskRecord;

impl TaskRecord {
    pub const ZERO: Self = Self {
        id: 0,
        tgid: 0,
        ppid: 0,
        exit_time_ns: 0,
        fork_time_ns: 0,
        comm: [0u8; 16],
        flags: 0,
        _reserved_mmap: 0,
        creation_order: 0,
        _reserved_count: 0,
        _reserved: [0u8; 2],
    };

    #[inline]
    pub fn is_active(&self) -> bool {
        self.flags & PID_FLAG_IS_ACTIVE != 0
    }

    #[inline]
    pub fn has_comm(&self) -> bool {
        self.flags & PID_FLAG_HAS_COMM != 0
    }

    /// Returns true when this task has executed `execve()`. Such a task
    /// no longer shares the parent's address space, so its mmap set
    /// must not be inherited from ancestors at convert time.
    #[inline]
    pub fn has_exec(&self) -> bool {
        self.flags & PID_FLAG_HAS_EXEC != 0
    }

    /// Returns true when this record represents a process main thread
    /// (i.e. the task was forked with `tid == tgid`).
    #[inline]
    pub fn is_main_thread(&self) -> bool {
        self.flags & PID_FLAG_IS_MAIN_THREAD != 0
    }

    #[inline]
    pub fn snapshot_identity(&self) -> Option<u64> {
        if self.flags & PID_FLAG_HAS_SNAPSHOT_IDENTITY == 0 {
            return None;
        }
        let high = (self._reserved_count as u32)
            | ((self._reserved[0] as u32) << 16)
            | ((self._reserved[1] as u32) << 24);
        Some(((high as u64) << 32) | self._reserved_mmap as u64)
    }

    #[inline]
    fn set_snapshot_identity(&mut self, snapshot_identity: u64) {
        let high = (snapshot_identity >> 32) as u32;
        self._reserved_mmap = snapshot_identity as u32;
        self._reserved_count = high as u16;
        self._reserved = [(high >> 16) as u8, (high >> 24) as u8];
        self.flags |= PID_FLAG_HAS_SNAPSHOT_IDENTITY;
    }
}

// ============================================================================
// MMAP Slot (64 bytes)
// ============================================================================

/// A single MMAP mapping record in the global FIFO ring.
///
/// Slots are written by a monotonic write cursor; on wrap, the oldest slot is
/// overwritten. Reverse lookup by PID is O(scan) and done once per
/// convert/ps invocation.
#[derive(Debug, Clone, Copy)]
#[repr(C)]
pub struct MmapSlot {
    // --- Core mapping (40B) ---
    pub addr: u64,
    pub len: u64,
    pub pgoff: u64,
    /// Filename fingerprint referencing an embedded metadata FNAM entry.
    pub filename_fp: u64,
    pub time_ns: u64,

    // --- Linkage (8B) ---
    pub pid: u32,
    /// 1 when the mapping is executable (PROT_EXEC), 0 otherwise.
    /// Drives PERF_RECORD_MMAP `header.misc` classification at convert time.
    pub is_exec: u32,

    // --- Reserved (16B) ---
    pub _reserved: [u64; 2],
}

const _: () = assert!(std::mem::size_of::<MmapSlot>() == 64);

impl MmapSlot {
    /// Decode one 64-byte on-disk MMAP slot from a byte slice.
    #[inline]
    pub(crate) fn from_bytes(bytes: &[u8]) -> Option<Self> {
        if bytes.len() < std::mem::size_of::<Self>() {
            return None;
        }
        Some(unsafe { std::ptr::read_unaligned(bytes.as_ptr().cast::<Self>()) })
    }
}

pub type SnapshotMmapIdentity = (u32, u64, u64, u64, u64, u32, u64);

impl MmapSlot {
    pub const ZERO: Self = Self {
        addr: 0,
        len: 0,
        pgoff: 0,
        filename_fp: 0,
        time_ns: 0,
        pid: 0,
        is_exec: 0,
        _reserved: [0u64; 2],
    };

    /// True when the slot has never been populated.
    #[inline]
    pub fn is_empty(&self) -> bool {
        self.pid == 0 && self.addr == 0 && self.len == 0
    }

    #[inline]
    pub fn snapshot_identity(&self) -> Option<u64> {
        (self._reserved[0] != 0).then_some(self._reserved[0])
    }
}

// ============================================================================
// TaskEventIndex
// ============================================================================

/// Manages the task record array and MMAP ring as a cohesive unit.
///
/// Provides the write API (on_fork, on_comm, on_exit, on_mmap) and the
/// read API (lookup, lookup_pid, build_pid_to_mmap_map) used by convert and ps.
pub struct TaskEventIndex {
    records_ptr: *mut TaskRecord,
    /// Keeps the records view alive until the last shared index is dropped.
    records_mapping: Option<crate::daemon::mapping::FileMapping>,
    /// MMAP pool backed by a file mapping; sole owner of the mmap region.
    /// `None` only when `max_mmap == 0`.
    mmap: Option<Arc<MmapRingWriter>>,
    active_generations: Vec<AtomicU32>,
    next_generations: Vec<AtomicU32>,
    /// Monotonically increasing MMAP ring write cursor.
    /// `slot_idx = (mmap_write_idx % max_mmap) as u32`.
    mmap_write_idx: u64,
    mmap_releaser: Option<RingChunkReleaser>,
    next_creation_order: u32,
    live_records: u32,
    record_full_drops: u64,
    /// MMAP mappings dropped because the ring couldn't be written
    /// (only when `max_mmap == 0`; the ring otherwise always succeeds via wrap).
    mmap_full_drops: u64,
    generation_overwrites: u64,
    /// MMAP ring slots evicted by FIFO wrap (per overwrite of a non-empty slot).
    mmap_evicted_slots: u64,
    generation_depth: u32,
    max_pids: u32,
    max_records: u32,
    /// Max MMAP pool slots (for bounds check / ring modulus).
    max_mmap: u32,
}

pub struct SharedTaskEventIndex(UnsafeCell<TaskEventIndex>);

unsafe impl Send for TaskEventIndex {}
unsafe impl Send for SharedTaskEventIndex {}
unsafe impl Sync for SharedTaskEventIndex {}

impl SharedTaskEventIndex {
    #[inline]
    pub fn new(index: TaskEventIndex) -> Arc<Self> {
        Arc::new(Self(UnsafeCell::new(index)))
    }

    #[inline]
    pub fn with<R>(&self, f: impl FnOnce(&TaskEventIndex) -> R) -> R {
        let index = unsafe { &*self.0.get() };
        f(index)
    }

    #[inline]
    pub fn with_mut<R>(&self, f: impl FnOnce(&mut TaskEventIndex) -> R) -> R {
        let index = unsafe { &mut *self.0.get() };
        f(index)
    }
}

impl TaskEventIndex {
    /// Initialize an index that owns its records mapping.
    ///
    /// # Safety
    /// The records mapping must be writable and exclusively accessible during
    /// initialization. Subsequent accesses require external synchronization.
    pub unsafe fn init_mapped(
        records: crate::daemon::mapping::FileMapping,
        max_records: u32,
        mmap: Option<Arc<MmapRingWriter>>,
        max_mmap: u32,
        generation_depth: u32,
        reused: bool,
        mmap_write_pos: u64,
    ) -> anyhow::Result<Self> {
        let records_size = (max_records as usize)
            .checked_mul(std::mem::size_of::<TaskRecord>())
            .ok_or_else(|| anyhow::anyhow!("task records size overflow"))?;
        anyhow::ensure!(
            records_size <= records.len(),
            "task records mapping is too small"
        );
        anyhow::ensure!(
            (records.as_ptr() as usize).is_multiple_of(std::mem::align_of::<TaskRecord>()),
            "task records view is not aligned"
        );
        if max_mmap > 0 {
            let pool = mmap
                .as_ref()
                .ok_or_else(|| anyhow::anyhow!("task mmap pool is missing"))?;
            let pool_size = (max_mmap as usize)
                .checked_mul(std::mem::size_of::<MmapSlot>())
                .ok_or_else(|| anyhow::anyhow!("task mmap pool size overflow"))?;
            anyhow::ensure!(pool_size <= pool.len(), "task mmap pool is too small");
            anyhow::ensure!(
                (pool.as_ptr() as usize).is_multiple_of(std::mem::align_of::<MmapSlot>()),
                "task mmap pool view is not aligned"
            );
        }
        let mut index = unsafe {
            Self::init(
                records.as_mut_ptr().cast(),
                max_records,
                mmap,
                max_mmap,
                generation_depth,
                reused,
                mmap_write_pos,
            )
        };
        index.records_mapping = Some(records);
        Ok(index)
    }

    /// Initialize a new TaskEventIndex over an mmap'd record array and an
    /// owned mmap pool writer.
    ///
    /// `max_mmap` is silently rounded down to a multiple of
    /// [`MMAP_DONTNEED_CHUNK_SLOTS`] so the FIFO wrap boundary always
    /// lands on a DONTNEED chunk boundary; pass a value that is already
    /// aligned to avoid losing capacity.
    ///
    /// # Safety
    /// `records_ptr` must point at a writable region of at least
    /// `max_records * size_of::<TaskRecord>()` bytes. `mmap` must be
    /// `Some` whenever `max_mmap > 0`, and its mapped region must be at
    /// least `max_mmap * size_of::<MmapSlot>()` bytes.
    pub unsafe fn init(
        records_ptr: *mut TaskRecord,
        max_records: u32,
        mmap: Option<Arc<MmapRingWriter>>,
        max_mmap: u32,
        generation_depth: u32,
        // When `true`, the array already holds records from a previous run
        // (a reused `.pmu` file): recover the in-memory index from those
        // records instead of zeroing the region, so task history survives a
        // daemon restart. When `false` (fresh file) the regions are wiped.
        reused: bool,
        // Persisted FIFO write cursor for the MMAP pool, read from the
        // file header. On reuse this continues where the previous run
        // stopped; on a fresh file it is 0.
        mmap_write_pos: u64,
    ) -> Self {
        let generation_depth = generation_depth.max(1);
        let max_pids = max_records / generation_depth;
        let mmap = if max_mmap > 0 { mmap } else { None };

        let mmap_releaser = RingChunkReleaser::new(
            MMAP_DONTNEED_CHUNK_BYTES as u64,
            (max_mmap as u64) * std::mem::size_of::<MmapSlot>() as u64,
        );

        // On reuse we recover the in-memory index from the persisted array
        // instead of wiping it, so task records survive a daemon restart.
        // Records are laid out as `id * generation_depth + gen`, so the
        // generation of slot `s` is `s % generation_depth`. On a fresh start
        // (or a non-reused file) both regions are zeroed as before.
        let mut next_creation_order: u32 = 0;
        let mut live_records: u32 = 0;
        let mmap_write_idx: u64 = if reused { mmap_write_pos } else { 0 };

        let active_generations: Vec<AtomicU32>;
        let next_generations: Vec<AtomicU32>;

        if reused && !records_ptr.is_null() && max_records > 0 {
            let mut recovered_active: Vec<u32> = vec![PID_ACTIVE_NONE; max_pids as usize];
            let mut recovered_active_order: Vec<u32> = vec![0; max_pids as usize];
            let mut recovered_active_seen: Vec<bool> = vec![false; max_pids as usize];
            let mut recovered_latest_gen: Vec<u32> = vec![PID_ACTIVE_NONE; max_pids as usize];
            let mut recovered_latest_order: Vec<u32> = vec![0; max_pids as usize];
            let mut recovered_seen: Vec<bool> = vec![false; max_pids as usize];

            for slot in 0..max_records {
                let rec = unsafe { &*records_ptr.add(slot as usize) };
                if rec.id == 0 {
                    continue;
                }
                let pid = rec.id;
                if pid >= max_pids {
                    continue;
                }
                let generation = slot % generation_depth;
                if rec.creation_order > next_creation_order {
                    next_creation_order = rec.creation_order;
                }
                if rec.is_active() {
                    live_records = live_records.saturating_add(1);
                    if !recovered_active_seen[pid as usize]
                        || rec.creation_order > recovered_active_order[pid as usize]
                    {
                        recovered_active_seen[pid as usize] = true;
                        recovered_active_order[pid as usize] = rec.creation_order;
                        recovered_active[pid as usize] = generation;
                    }
                }
                if !recovered_seen[pid as usize]
                    || rec.creation_order > recovered_latest_order[pid as usize]
                {
                    recovered_seen[pid as usize] = true;
                    recovered_latest_order[pid as usize] = rec.creation_order;
                    recovered_latest_gen[pid as usize] = generation;
                }
            }
            next_creation_order = next_creation_order.wrapping_add(1);

            let active: Vec<AtomicU32> = (0..max_pids)
                .map(|_| AtomicU32::new(PID_ACTIVE_NONE))
                .collect();
            let next: Vec<AtomicU32> = (0..max_pids).map(|_| AtomicU32::new(0)).collect();
            for pid in 0..max_pids {
                let latest_gen = recovered_latest_gen[pid as usize];
                if latest_gen != PID_ACTIVE_NONE {
                    let next_gen = (latest_gen + 1) % generation_depth;
                    next[pid as usize].store(next_gen, Ordering::Relaxed);
                }
                active[pid as usize].store(recovered_active[pid as usize], Ordering::Relaxed);
            }
            active_generations = active;
            next_generations = next;
        } else {
            active_generations = (0..max_pids)
                .map(|_| AtomicU32::new(PID_ACTIVE_NONE))
                .collect();
            next_generations = (0..max_pids).map(|_| AtomicU32::new(0)).collect();
            if !records_ptr.is_null() && max_records > 0 {
                unsafe {
                    std::ptr::write_bytes(records_ptr, 0, max_records as usize);
                }
            }
            if let Some(writer) = mmap.as_ref() {
                unsafe {
                    std::ptr::write_bytes(
                        writer.as_mut_ptr().cast::<MmapSlot>(),
                        0,
                        max_mmap as usize,
                    );
                }
            }
        }

        Self {
            records_ptr,
            records_mapping: None,
            mmap,
            active_generations,
            next_generations,
            mmap_write_idx,
            mmap_releaser,
            next_creation_order,
            live_records,
            record_full_drops: 0,
            mmap_full_drops: 0,
            generation_overwrites: 0,
            mmap_evicted_slots: 0,
            generation_depth,
            max_pids,
            max_records,
            max_mmap,
        }
    }

    #[inline]
    pub fn take_full_drops(&mut self) -> (u64, u64) {
        let drops = (self.record_full_drops, self.mmap_full_drops);
        self.record_full_drops = 0;
        self.mmap_full_drops = 0;
        drops
    }

    /// Returns `(generation_overwrites, mmap_evicted_slots)` and clears them.
    #[inline]
    pub fn take_generation_stats(&mut self) -> (u64, u64) {
        let stats = (self.generation_overwrites, self.mmap_evicted_slots);
        self.generation_overwrites = 0;
        self.mmap_evicted_slots = 0;
        stats
    }

    /// Best-effort estimate of MMAP ring bytes occupied.
    #[inline]
    pub fn mmap_used_bytes(&self) -> u64 {
        let used = self.mmap_write_idx.min(self.max_mmap as u64);
        used * std::mem::size_of::<MmapSlot>() as u64
    }

    /// Current FIFO write cursor for the MMAP pool. Persisted to the
    /// file header so reuse resumes at this point.
    #[inline]
    pub fn mmap_write_idx(&self) -> u64 {
        self.mmap_write_idx
    }

    /// Compute the task-record array capacity from the system's `pid_max`.
    /// One record slot per PID per retained generation.
    ///
    /// Note: the MMAP pool is sized independently from `[pmu].mmap_pool_mb`
    /// (see `DEFAULT_MMAP_POOL_MB`) and is NOT derived from `pid_max`.
    pub fn records_capacity_from_pid_max(pid_max: u32, generation_depth: u32) -> u32 {
        pid_max.saturating_mul(generation_depth.max(1))
    }

    // --- Record access helpers ---

    #[inline]
    fn record(&self, idx: u32) -> &TaskRecord {
        assert!(idx < self.max_records);
        unsafe { &*self.records_ptr.add(idx as usize) }
    }

    #[inline]
    fn record_mut(&mut self, idx: u32) -> &mut TaskRecord {
        assert!(idx < self.max_records);
        unsafe { &mut *self.records_ptr.add(idx as usize) }
    }

    #[inline]
    fn mmap_base_ptr(&self) -> *mut MmapSlot {
        self.mmap
            .as_ref()
            .map(|w| w.as_mut_ptr().cast::<MmapSlot>())
            .unwrap_or(std::ptr::null_mut())
    }

    #[inline]
    fn mmap_slot(&self, idx: u32) -> &MmapSlot {
        assert!(idx < self.max_mmap);
        unsafe { &*self.mmap_base_ptr().add(idx as usize) }
    }

    #[inline]
    fn mmap_slot_mut(&mut self, idx: u32) -> &mut MmapSlot {
        assert!(idx < self.max_mmap);
        unsafe { &mut *self.mmap_base_ptr().add(idx as usize) }
    }

    #[inline]
    fn pid_in_range(&self, id: u32) -> bool {
        id != 0 && id < self.max_pids && !self.records_ptr.is_null()
    }

    #[inline]
    fn record_index(&self, id: u32, generation: u32) -> Option<u32> {
        if !self.pid_in_range(id) || generation >= self.generation_depth {
            return None;
        }
        Some(id * self.generation_depth + generation)
    }

    #[inline]
    fn active_record_idx(&self, id: u32) -> Option<u32> {
        if !self.pid_in_range(id) {
            return None;
        }
        let generation = self.active_generations[id as usize].load(Ordering::Acquire);
        if generation == PID_ACTIVE_NONE {
            return None;
        }
        let idx = self.record_index(id, generation)?;
        let record = self.record(idx);
        (record.id == id).then_some(idx)
    }

    // --- Write API ---

    /// Handle FORK event: create a new active generation for `tid`.
    pub fn on_fork(&mut self, tid: u32, tgid: u32, ppid: u32, fork_time_ns: u64) {
        self.on_fork_with_identity(tid, tgid, ppid, fork_time_ns, None);
    }

    pub(crate) fn on_fork_with_identity(
        &mut self,
        tid: u32,
        tgid: u32,
        ppid: u32,
        fork_time_ns: u64,
        snapshot_identity: Option<u64>,
    ) {
        if !self.pid_in_range(tid) {
            self.record_full_drops = self.record_full_drops.saturating_add(1);
            return;
        }

        let generation = self.next_generations[tid as usize].load(Ordering::Relaxed);
        let idx = self
            .record_index(tid, generation)
            .expect("generation slot must be in range");
        let was_empty = self.record(idx).id == 0;
        if !was_empty {
            self.generation_overwrites = self.generation_overwrites.saturating_add(1);
        }

        let order = self.next_creation_order;
        self.next_creation_order = self.next_creation_order.wrapping_add(1);

        let is_main = tid == tgid;
        let mut flags = PID_FLAG_IS_ACTIVE;
        if is_main {
            flags |= PID_FLAG_IS_MAIN_THREAD;
        }

        let (inherited_comm, inherited_has_comm) = self.inherit_comm(tid, tgid, ppid);
        if inherited_has_comm {
            flags |= PID_FLAG_HAS_COMM;
        }

        *self.record_mut(idx) = TaskRecord {
            id: tid,
            tgid,
            ppid: if is_main { ppid } else { 0 },
            exit_time_ns: 0,
            fork_time_ns,
            comm: inherited_comm,
            flags,
            _reserved_mmap: 0,
            creation_order: order,
            _reserved_count: 0,
            _reserved: [0u8; 2],
        };
        if let Some(identity) = snapshot_identity {
            self.record_mut(idx).set_snapshot_identity(identity);
        }
        if was_empty {
            self.live_records = self.live_records.saturating_add(1);
        }
        let next = (generation + 1) % self.generation_depth;
        self.next_generations[tid as usize].store(next, Ordering::Release);
        self.active_generations[tid as usize].store(generation, Ordering::Release);
    }

    /// Register a task discovered by the startup `/proc` snapshot.
    /// Reuses the active generation only when its persisted identity proves
    /// that it is the same task; PID reuse while the daemon was stopped gets a
    /// new generation.
    pub fn on_snapshot(&mut self, tid: u32, tgid: u32, ppid: u32, snapshot_identity: u64) {
        if !self.pid_in_range(tid) {
            self.record_full_drops = self.record_full_drops.saturating_add(1);
            return;
        }

        if let Some(idx) = self.active_record_idx(tid) {
            let record = self.record(idx);
            if record.tgid == tgid
                && record
                    .snapshot_identity()
                    .is_some_and(|identity| same_snapshot_identity(identity, snapshot_identity))
            {
                let is_main = tid == tgid;
                let record = self.record_mut(idx);
                record.tgid = tgid;
                record.ppid = if is_main { ppid } else { 0 };
                record.exit_time_ns = 0;
                record.flags |= PID_FLAG_IS_ACTIVE;
                if is_main {
                    record.flags |= PID_FLAG_IS_MAIN_THREAD;
                } else {
                    record.flags &= !PID_FLAG_IS_MAIN_THREAD;
                }
                return;
            }

            self.record_mut(idx).flags &= !PID_FLAG_IS_ACTIVE;
        }

        self.on_fork_with_identity(tid, tgid, ppid, 0, Some(snapshot_identity));
    }

    /// Look up an inheritable comm for a newly forked task.
    ///
    /// Linux semantics: a child inherits the parent's comm at fork; it
    /// only changes on exec() or prctl(PR_SET_NAME). We mirror that here
    /// to plug the window between PERF_RECORD_FORK and the first
    /// PERF_RECORD_COMM (or to cover the case where COMM was lost due
    /// to task-ring overflow).
    ///
    /// Lookup order:
    /// 1. For threads (`tid != tgid`): the process main-thread record
    ///    under `tgid` — most accurate, since sibling threads share comm.
    /// 2. For main threads (or when (1) misses): the parent's latest
    ///    active record under `ppid`.
    fn inherit_comm(&self, tid: u32, tgid: u32, ppid: u32) -> ([u8; 16], bool) {
        if tid != tgid
            && let Some(idx) = self.active_record_idx(tgid)
        {
            let parent = self.record(idx);
            if parent.has_comm() {
                return (parent.comm, true);
            }
        }
        if ppid != 0
            && ppid != tid
            && let Some(idx) = self.active_record_idx(ppid)
        {
            let parent = self.record(idx);
            if parent.has_comm() {
                return (parent.comm, true);
            }
        }
        ([0u8; 16], false)
    }

    /// Handle COMM event: update the active generation in-place.
    pub fn on_comm(&mut self, tid: u32, comm: &[u8], is_exec: bool) {
        let Some(record_idx) = self.active_record_idx(tid) else {
            return;
        };
        let record = self.record_mut(record_idx);
        let len = comm.len().min(16);
        record.comm[..len].copy_from_slice(&comm[..len]);
        if len < 16 {
            record.comm[len..].fill(0);
        }
        record.flags |= PID_FLAG_HAS_COMM;
        if is_exec {
            record.flags |= PID_FLAG_HAS_EXEC;
        }
    }

    /// Handle EXIT event: store the exit time and clear IS_ACTIVE on the active generation.
    pub fn on_exit(&mut self, tid: u32, exit_time_ns: u64) {
        let Some(record_idx) = self.active_record_idx(tid) else {
            return;
        };
        let record = self.record_mut(record_idx);
        record.exit_time_ns = exit_time_ns;
        record.flags &= !PID_FLAG_IS_ACTIVE;
        if self.pid_in_range(tid) {
            self.active_generations[tid as usize].store(PID_ACTIVE_NONE, Ordering::Release);
        }
    }

    /// Handle MMAP event: write the slot into the global FIFO ring.
    ///
    /// Returns:
    /// - `None` if the write landed on a previously empty slot.
    /// - `Some(old_filename_fp)` if the write overwrote a non-empty slot whose
    ///   `filename_fp` was non-zero.
    ///
    /// `mmap_evicted_slots` is incremented every time a non-empty slot is
    /// overwritten by FIFO wrap.
    pub fn on_mmap(
        &mut self,
        pid: u32,
        addr: u64,
        len: u64,
        pgoff: u64,
        filename_fp: u64,
        time_ns: u64,
        is_exec: bool,
    ) -> Option<u64> {
        if self.max_mmap == 0 || self.mmap.is_none() {
            self.mmap_full_drops = self.mmap_full_drops.saturating_add(1);
            return None;
        }

        let slot_idx = (self.mmap_write_idx % self.max_mmap as u64) as u32;
        let old = *self.mmap_slot(slot_idx);
        let was_occupied = !old.is_empty();
        let evicted_fp = if was_occupied {
            self.mmap_evicted_slots = self.mmap_evicted_slots.saturating_add(1);
            (old.filename_fp != 0).then_some(old.filename_fp)
        } else {
            None
        };

        let snapshot_identity = self
            .active_record_idx(pid)
            .and_then(|idx| self.record(idx).snapshot_identity())
            .unwrap_or(0);
        *self.mmap_slot_mut(slot_idx) = MmapSlot {
            addr,
            len,
            pgoff,
            filename_fp,
            time_ns,
            pid,
            is_exec: if is_exec { 1 } else { 0 },
            _reserved: [snapshot_identity, 0],
        };

        self.mmap_write_idx = self.mmap_write_idx.saturating_add(1);
        self.maybe_release_mmap_chunk();
        evicted_fp
    }

    /// Drive the [`RingChunkReleaser`] from the FIFO write cursor.
    fn maybe_release_mmap_chunk(&mut self) {
        let Some(releaser) = self.mmap_releaser.as_mut() else {
            return;
        };
        let cursor_bytes = self
            .mmap_write_idx
            .saturating_mul(std::mem::size_of::<MmapSlot>() as u64);
        let Some(req) = releaser.advance(cursor_bytes) else {
            return;
        };
        let Some(writer) = self.mmap.as_ref() else {
            return;
        };
        if let Err(e) = writer.madvise_dontneed(req.byte_offset, req.len) {
            log::warn!(
                "[task] mmap madvise_dontneed failed at offset={} len={}: {}",
                req.byte_offset,
                req.len,
                e
            );
        }
    }

    /// Hand both index regions back to the kernel once startup has finished
    /// touching them.
    ///
    /// [`Self::init`] wipes a fresh file's regions (or scans every record of a
    /// reused one), and the task snapshot then writes the existing tasks and
    /// maps, so both end up resident while only a sliver is live:
    /// - the PID record array is `pid_max x generation_depth x 64 B` — 192 MiB
    ///   at `pid_max` 786432 — for a few thousand live tasks;
    /// - the MMAP pool is `[pmu].mmap_pool_mb` (2 GiB on the tuned hosts) for a
    ///   few MiB of maps.
    ///
    /// The pages are clean file-backed data: dropping them costs nothing, and
    /// the next record or map write re-faults the same page cache. Returns
    /// the number of bytes released.
    pub fn release_resident_pages(&self) -> std::io::Result<usize> {
        // Only advise memory this index owns; borrowed record arrays are left alone.
        let records = self
            .records_mapping
            .as_ref()
            .map_or(Ok(0), |mapping| mapping.advise_all(libc::MADV_DONTNEED))?;
        let pool = self
            .mmap
            .as_ref()
            .map_or(Ok(0), |mmap| mmap.madvise_dontneed_all())?;
        Ok(records + pool)
    }

    /// Cumulative bytes already handed to the kernel via `MADV_DONTNEED`.
    #[cfg(test)]
    fn mmap_dontneed_released_bytes(&self) -> u64 {
        self.mmap_releaser
            .as_ref()
            .map(|r| r.released_up_to())
            .unwrap_or(0)
    }

    // --- Read API (for convert / ps) ---

    /// Lookup the newest retained task record by its PID or TID.
    pub fn lookup(&self, id: u32) -> Option<&TaskRecord> {
        if let Some(record_idx) = self.active_record_idx(id) {
            return Some(self.record(record_idx));
        }
        self.iter_generations(id)
            .max_by_key(|record| record.creation_order)
    }

    /// Lookup a task record by PID. Alias for [`lookup`].
    #[inline]
    pub fn lookup_pid(&self, pid: u32) -> Option<&TaskRecord> {
        self.lookup(pid)
    }

    /// Iterate retained generation records for a PID/TID.
    pub fn iter_generations(&self, id: u32) -> GenerationIter<'_> {
        GenerationIter {
            index: self,
            id,
            generation: 0,
        }
    }

    /// Collect identities of mappings previously written by a startup snapshot.
    pub fn snapshot_mmap_identities(&self) -> std::collections::HashSet<SnapshotMmapIdentity> {
        let mut identities = std::collections::HashSet::new();
        if self.mmap.is_none() || self.max_mmap == 0 {
            return identities;
        }
        let occupied_slots = self.mmap_write_idx.min(self.max_mmap as u64) as u32;
        for i in 0..occupied_slots {
            let slot = *self.mmap_slot(i);
            if !slot.is_empty()
                && slot.time_ns == 0
                && let Some(snapshot_identity) = slot.snapshot_identity()
            {
                identities.insert((
                    slot.pid,
                    slot.addr,
                    slot.len,
                    slot.pgoff,
                    slot.filename_fp,
                    slot.is_exec,
                    snapshot_identity,
                ));
            }
        }
        identities
    }

    /// Make the persisted startup snapshot authoritative in one ring scan.
    pub fn prune_snapshot_mmaps(
        &mut self,
        snapshotted_pids: &std::collections::HashSet<u32>,
        current: &std::collections::HashSet<SnapshotMmapIdentity>,
    ) {
        if self.mmap.is_none() || self.max_mmap == 0 {
            return;
        }
        let occupied_slots = self.mmap_write_idx.min(self.max_mmap as u64) as u32;
        for i in 0..occupied_slots {
            let slot = *self.mmap_slot(i);
            if slot.is_empty() || slot.time_ns != 0 || !snapshotted_pids.contains(&slot.pid) {
                continue;
            }
            let identity = (
                slot.pid,
                slot.addr,
                slot.len,
                slot.pgoff,
                slot.filename_fp,
                slot.is_exec,
                slot.snapshot_identity().unwrap_or(0),
            );
            if !current.contains(&identity) {
                *self.mmap_slot_mut(i) = MmapSlot::ZERO;
            }
        }
    }

    /// Scan the entire MMAP ring once and group non-empty slots by PID.
    /// Each PID's vector is sorted by `time_ns` ascending.
    pub fn build_pid_to_mmap_map(&self) -> std::collections::HashMap<u32, Vec<MmapSlot>> {
        let mut map: std::collections::HashMap<u32, Vec<MmapSlot>> =
            std::collections::HashMap::new();
        if self.mmap.is_none() || self.max_mmap == 0 {
            return map;
        }
        for i in 0..self.max_mmap {
            let slot = *self.mmap_slot(i);
            if slot.is_empty() {
                continue;
            }
            map.entry(slot.pid).or_default().push(slot);
        }
        for slots in map.values_mut() {
            slots.sort_by_key(|s| s.time_ns);
        }
        map
    }

    /// Number of tracked PID/TID generation records.
    pub fn pid_count(&self) -> u32 {
        self.live_records
    }
}

/// Iterator over retained generation records for a PID/TID.
pub struct GenerationIter<'a> {
    index: &'a TaskEventIndex,
    id: u32,
    generation: u32,
}

impl<'a> Iterator for GenerationIter<'a> {
    type Item = &'a TaskRecord;

    fn next(&mut self) -> Option<Self::Item> {
        while self.generation < self.index.generation_depth {
            let generation = self.generation;
            self.generation += 1;
            let Some(idx) = self.index.record_index(self.id, generation) else {
                return None;
            };
            let record = self.index.record(idx);
            if record.id == self.id {
                return Some(record);
            }
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    #[test]
    fn mapped_records_survive_file_close_and_shared_owner_handoff() {
        use std::os::fd::AsRawFd;
        let file = tempfile::tempfile().unwrap();
        let offset = 4096;
        let max_records = 128;
        let size = max_records as u64 * std::mem::size_of::<TaskRecord>() as u64;
        file.set_len(offset + size).unwrap();
        let mapping =
            crate::daemon::mapping::FileMapping::new(file.as_raw_fd(), offset, size, true).unwrap();
        let mut index = unsafe {
            TaskEventIndex::init_mapped(mapping, max_records, None, 0, 4, false, 0).unwrap()
        };
        drop(file);
        index.on_fork(10, 10, 1, 100);
        let shared = SharedTaskEventIndex::new(index);
        let retained = Arc::clone(&shared);
        drop(shared);
        retained.with(|index| {
            assert!(index.records_mapping.is_some());
            assert_eq!(index.lookup(10).unwrap().fork_time_ns, 100);
        });
    }

    #[test]
    fn mapped_records_reject_short_or_misaligned_views() {
        use std::os::fd::AsRawFd;
        let file = tempfile::tempfile().unwrap();
        file.set_len(8192).unwrap();
        for (offset, size) in [(4096, 63), (4097, 64)] {
            let mapping =
                crate::daemon::mapping::FileMapping::new(file.as_raw_fd(), offset, size, true)
                    .unwrap();
            assert!(
                unsafe { TaskEventIndex::init_mapped(mapping, 1, None, 0, 1, false, 0) }.is_err()
            );
        }
    }

    fn create_index(
        max_records: u32,
        max_mmap: u32,
    ) -> (Vec<TaskRecord>, tempfile::NamedTempFile, TaskEventIndex) {
        let record_slots = max_records.saturating_mul(DEFAULT_PID_GENERATION_DEPTH);
        let mut records = vec![TaskRecord::ZERO; record_slots as usize];

        let raw_pool_bytes = (max_mmap as u64) * std::mem::size_of::<MmapSlot>() as u64;
        const PAGE: u64 = 4096;
        let pool_bytes = raw_pool_bytes.div_ceil(PAGE) * PAGE;

        let tmp = tempfile::NamedTempFile::new().expect("tempfile");
        let mmap = if pool_bytes > 0 {
            tmp.as_file().set_len(pool_bytes).expect("tempfile set_len");
            Some(Arc::new(
                MmapRingWriter::open(tmp.path(), 0, pool_bytes).expect("mmap tempfile"),
            ))
        } else {
            None
        };

        let index = unsafe {
            TaskEventIndex::init(
                records.as_mut_ptr(),
                record_slots,
                mmap,
                max_mmap,
                DEFAULT_PID_GENERATION_DEPTH,
                false,
                0,
            )
        };
        (records, tmp, index)
    }

    #[test]
    fn record_layouts_remain_64_bytes() {
        assert_eq!(std::mem::size_of::<TaskRecord>(), 64);
        assert_eq!(std::mem::size_of::<MmapSlot>(), 64);
    }

    #[test]
    fn reuse_recovers_existing_records() {
        let (mut records, _tmp, mut idx) = create_index(2000, 0);
        idx.on_fork(10, 10, 1, 100);
        idx.on_fork(11, 11, 1, 200);
        idx.on_exit(10, 300); // pid 10 -> gen0 exited
        idx.on_fork(10, 10, 1, 400); // pid 10 -> gen1 active
        idx.on_exit(11, 250); // pid 11 -> exited
        let r11_order = idx.lookup_pid(11).unwrap().creation_order;

        // Simulate a daemon restart that reuses the same file: re-init over
        // the already-populated buffer WITHOUT wiping it.
        drop(idx);
        let mut index = unsafe {
            TaskEventIndex::init(
                records.as_mut_ptr(),
                2000 * DEFAULT_PID_GENERATION_DEPTH,
                None,
                0,
                DEFAULT_PID_GENERATION_DEPTH,
                true,
                37,
            )
        };

        // Records survive the restart. Copy them out (TaskRecord is Copy) so
        // the immutable borrow ends before the mutating `on_fork` below.
        let r10 = *index.lookup_pid(10).expect("pid 10 preserved");
        assert!(r10.is_active());
        assert_eq!(r10.fork_time_ns, 400);
        let r11 = *index.lookup_pid(11).expect("pid 11 preserved");
        assert!(!r11.is_active());

        // live_records is recovered (only pid 10 is still alive).
        assert_eq!(index.pid_count(), 1);

        // MMAP FIFO cursor resumes from the persisted header value.
        assert_eq!(index.mmap_write_idx(), 37);

        // A new fork continues after the recovered max creation_order.
        index.on_fork(12, 12, 1, 500);
        let r12 = *index.lookup_pid(12).unwrap();
        assert!(r12.creation_order > r11_order);
        assert!(r12.creation_order > r10.creation_order);
    }

    #[test]
    fn snapshot_reuses_same_task_across_restart() {
        let (mut records, _tmp, mut idx) = create_index(100, 0);
        idx.on_snapshot(42, 42, 1, 1234);
        idx.on_comm(42, b"worker", false);
        let original = *idx.lookup_pid(42).unwrap();
        drop(idx);

        let mut index = unsafe {
            TaskEventIndex::init(
                records.as_mut_ptr(),
                100 * DEFAULT_PID_GENERATION_DEPTH,
                None,
                0,
                DEFAULT_PID_GENERATION_DEPTH,
                true,
                0,
            )
        };
        index.on_snapshot(42, 42, 7, 1234);

        let record = index.lookup_pid(42).unwrap();
        assert_eq!(record.creation_order, original.creation_order);
        assert_eq!(record.ppid, 7);
        assert_eq!(record.snapshot_identity(), Some(1234));
        assert_eq!(index.iter_generations(42).count(), 1);
        assert_eq!(index.take_generation_stats().0, 0);
    }

    #[test]
    fn snapshot_reuses_runtime_fork_identity_with_tick_rounding() {
        let (_records, _tmp, mut idx) = create_index(100, 0);
        let runtime_identity = task_snapshot_identity("boot-a", 1234);
        idx.on_fork_with_identity(42, 42, 1, 100, Some(runtime_identity));
        let original_order = idx.lookup_pid(42).unwrap().creation_order;

        idx.on_snapshot(42, 42, 7, task_snapshot_identity("boot-a", 1235));

        let record = idx.lookup_pid(42).unwrap();
        assert_eq!(record.creation_order, original_order);
        assert_eq!(record.ppid, 7);
        assert_eq!(idx.iter_generations(42).count(), 1);
    }

    #[test]
    fn snapshot_allocates_generation_after_pid_reuse() {
        let (_records, _tmp, mut idx) = create_index(100, 0);
        idx.on_snapshot(42, 42, 1, 1234);
        let original_order = idx.lookup_pid(42).unwrap().creation_order;

        idx.on_snapshot(42, 42, 9, 5678);

        let record = idx.lookup_pid(42).unwrap();
        assert!(record.creation_order > original_order);
        assert_eq!(record.ppid, 9);
        assert_eq!(record.snapshot_identity(), Some(5678));
        assert_eq!(idx.iter_generations(42).count(), 2);
        assert_eq!(
            idx.iter_generations(42).filter(|r| r.is_active()).count(),
            1
        );
    }

    #[test]
    fn fork_creates_record() {
        let (_rec, _mm, mut idx) = create_index(1001, 100);
        idx.on_fork(1000, 1000, 1, 123456);
        assert_eq!(idx.pid_count(), 1);

        let record = idx.lookup_pid(1000).unwrap();
        assert_eq!(record.id, 1000);
        assert_eq!(record.ppid, 1);
        assert_eq!(record.fork_time_ns, 123456);
        assert!(record.is_active());
    }

    #[test]
    fn comm_updates_in_place() {
        let (_rec, _mm, mut idx) = create_index(100, 100);
        idx.on_fork(42, 42, 1, 0);
        idx.on_comm(42, b"hello", false);

        let record = idx.lookup_pid(42).unwrap();
        assert!(record.has_comm());
        assert_eq!(&record.comm[..5], b"hello");
        assert_eq!(record.comm[5], 0);
    }

    #[test]
    fn fork_inherits_parent_comm() {
        let (_rec, _mm, mut idx) = create_index(100, 100);
        idx.on_fork(10, 10, 1, 0);
        idx.on_comm(10, b"bash", false);

        idx.on_fork(20, 20, 10, 1000);
        let child = idx.lookup_pid(20).unwrap();
        assert!(child.has_comm());
        assert_eq!(&child.comm[..4], b"bash");
        assert_eq!(child.comm[4], 0);
    }

    #[test]
    fn fork_thread_inherits_main_thread_comm() {
        let (_rec, _mm, mut idx) = create_index(100, 100);
        idx.on_fork(50, 50, 1, 0);
        idx.on_comm(50, b"worker", false);

        idx.on_fork(51, 50, 1, 100);
        let thread = idx.lookup_pid(51).unwrap();
        assert!(thread.has_comm());
        assert_eq!(&thread.comm[..6], b"worker");
        assert_eq!(thread.comm[6], 0);
    }

    #[test]
    fn fork_without_known_parent_has_no_comm() {
        let (_rec, _mm, mut idx) = create_index(100, 100);
        idx.on_fork(60, 60, 99, 0);

        let record = idx.lookup_pid(60).unwrap();
        assert!(!record.has_comm());
        assert_eq!(record.comm, [0u8; 16]);
    }

    #[test]
    fn exit_sets_time_and_clears_active() {
        let (_rec, _mm, mut idx) = create_index(100, 100);
        idx.on_fork(42, 42, 1, 100);
        idx.on_exit(42, 200);

        let record = idx.lookup_pid(42).unwrap();
        assert!(!record.is_active());
        assert_eq!(record.exit_time_ns, 200);
    }

    #[test]
    fn mmap_scan_finds_all_slots_for_pid() {
        let (_rec, _mm, mut idx) = create_index(100, 100);
        idx.on_fork(42, 42, 1, 0);
        assert_eq!(idx.on_mmap(42, 0x1000, 0x1000, 0, 0xAA, 100, true), None);
        assert_eq!(idx.on_mmap(42, 0x2000, 0x2000, 0, 0xBB, 200, true), None);
        assert_eq!(idx.on_mmap(42, 0x3000, 0x3000, 0, 0xCC, 300, true), None);

        let map = idx.build_pid_to_mmap_map();
        let slots = map.get(&42).expect("pid 42 must have slots");
        assert_eq!(slots.len(), 3);
        assert_eq!(slots[0].filename_fp, 0xAA);
        assert_eq!(slots[1].filename_fp, 0xBB);
        assert_eq!(slots[2].filename_fp, 0xCC);

        let fps: HashSet<u64> = slots.iter().map(|s| s.filename_fp).collect();
        assert_eq!(fps, [0xAA, 0xBB, 0xCC].into_iter().collect());
    }

    /// Releasing the startup-resident pages must not lose index state: both
    /// regions are `MAP_SHARED` file mappings in production, so records and
    /// maps written before the release are still there afterwards.
    #[test]
    fn release_resident_pages_keeps_records_and_maps() {
        use std::os::fd::AsRawFd;
        let page = crate::daemon::mapping::page_size().unwrap();
        let record_slots = 100 * DEFAULT_PID_GENERATION_DEPTH;
        let records_bytes = (record_slots as u64 * 64).div_ceil(4096) * 4096;
        let records_file = tempfile::NamedTempFile::new().unwrap();
        records_file.as_file().set_len(records_bytes).unwrap();
        let records = crate::daemon::mapping::FileMapping::new(
            records_file.as_file().as_raw_fd(),
            0,
            records_bytes,
            true,
        )
        .unwrap();
        let pool_bytes = 2 * page as u64;
        let pool_file = tempfile::NamedTempFile::new().unwrap();
        pool_file.as_file().set_len(pool_bytes).unwrap();
        let pool = Arc::new(MmapRingWriter::open(pool_file.path(), 0, pool_bytes).unwrap());

        let mut idx = unsafe {
            TaskEventIndex::init_mapped(
                records,
                record_slots,
                Some(pool),
                100,
                DEFAULT_PID_GENERATION_DEPTH,
                false,
                0,
            )
            .unwrap()
        };
        let identity = task_snapshot_identity("boot-a", 1234);
        idx.on_snapshot(42, 42, 1, identity);
        idx.on_mmap(42, 0x1000, 0x1000, 0, 0xAA, 100, true);

        // Only complete system pages are released; a trailing partial page
        // is not known to belong to the mapping.
        let released = idx.release_resident_pages().unwrap();
        assert_eq!(released, (records_bytes as usize & !(page - 1)) + 2 * page);
        assert_eq!(idx.lookup(42).map(|r| r.tgid), Some(42));
        assert_eq!(idx.build_pid_to_mmap_map()[&42][0].addr, 0x1000);
    }

    #[test]
    fn mmap_slot_carries_active_task_identity() {
        let (_rec, _mm, mut idx) = create_index(100, 100);
        let identity = task_snapshot_identity("boot-a", 1234);
        idx.on_snapshot(42, 42, 1, identity);
        idx.on_mmap(42, 0x1000, 0x1000, 0, 0xAA, 100, true);

        let slot = idx.build_pid_to_mmap_map()[&42][0];
        assert_eq!(slot.snapshot_identity(), Some(identity));
    }

    #[test]
    fn snapshot_mmaps_are_authoritative_for_current_task_identity() {
        let (_rec, _mm, mut idx) = create_index(100, 100);
        let identity = task_snapshot_identity("boot-a", 1234);
        idx.on_snapshot(42, 42, 1, identity);
        idx.on_mmap(42, 0x1000, 0x1000, 0, 0xAA, 0, true);
        idx.on_mmap(42, 0x2000, 0x1000, 0, 0xBB, 0, true);
        let current = [(42, 0x1000, 0x1000, 0, 0xAA, 1, identity)]
            .into_iter()
            .collect();

        idx.prune_snapshot_mmaps(&[42].into_iter().collect(), &current);

        let slots = idx.build_pid_to_mmap_map();
        assert_eq!(slots[&42].len(), 1);
        assert_eq!(slots[&42][0].addr, 0x1000);
    }

    #[test]
    fn snapshot_mmap_identities_exclude_runtime_mappings() {
        let (_rec, _mm, mut idx) = create_index(100, 100);
        let identity = task_snapshot_identity("boot-a", 1234);
        idx.on_snapshot(42, 42, 1, identity);
        idx.on_mmap(42, 0x1000, 0x1000, 0, 0xAA, 0, true);
        idx.on_mmap(42, 0x2000, 0x1000, 0, 0xBB, 100, true);

        let identities = idx.snapshot_mmap_identities();
        assert_eq!(identities.len(), 1);
        assert!(identities.contains(&(42, 0x1000, 0x1000, 0, 0xAA, 1, identity)));
    }

    #[test]
    fn mmap_accepts_orphans_without_active_generation() {
        let (_rec, _mm, mut idx) = create_index(100, 100);
        // No fork for pid 99 — should still land in the ring.
        assert_eq!(idx.on_mmap(99, 0x1000, 0x1000, 0, 0xDE, 50, true), None);

        let map = idx.build_pid_to_mmap_map();
        let slots = map.get(&99).expect("orphan mmap must be retained");
        assert_eq!(slots.len(), 1);
        assert_eq!(slots[0].filename_fp, 0xDE);
    }

    #[test]
    fn ring_wrap_returns_old_filename_fp_for_filename_decrement() {
        // max_mmap = 2: third write wraps onto slot 0 (oldest).
        let (_rec, _mm, mut idx) = create_index(43, 2);
        idx.on_fork(42, 42, 0, 0);
        assert_eq!(idx.on_mmap(42, 0x1000, 0x1000, 0, 0xAA, 100, true), None);
        assert_eq!(idx.on_mmap(42, 0x2000, 0x1000, 0, 0xBB, 200, true), None);

        let evicted = idx.on_mmap(42, 0x3000, 0x1000, 0, 0xCC, 300, true);
        assert_eq!(evicted, Some(0xAA));

        let (_gen_overwrites, evicted_count) = idx.take_generation_stats();
        assert_eq!(evicted_count, 1);

        let map = idx.build_pid_to_mmap_map();
        let slots = map.get(&42).expect("pid 42 must have slots");
        let fps: HashSet<u64> = slots.iter().map(|s| s.filename_fp).collect();
        assert_eq!(fps, [0xBB, 0xCC].into_iter().collect());
    }

    #[test]
    fn mmap_pool_full_overwrites_oldest_slot() {
        let (_rec, _mm, mut idx) = create_index(43, 2);
        idx.on_fork(42, 42, 0, 0);
        assert_eq!(idx.on_mmap(42, 0x1000, 0x1000, 0, 0xAA, 100, true), None);
        assert_eq!(idx.on_mmap(42, 0x2000, 0x1000, 0, 0xBB, 200, true), None);
        let evicted = idx.on_mmap(42, 0x3000, 0x1000, 0, 0xCC, 300, true);
        assert_eq!(evicted, Some(0xAA));
        assert_eq!(idx.take_generation_stats(), (0, 1));

        let map = idx.build_pid_to_mmap_map();
        let slots = map.get(&42).unwrap();
        assert_eq!(slots.len(), 2);
    }

    #[test]
    fn ring_wrap_with_zero_old_filename_fp_returns_none() {
        let (_rec, _mm, mut idx) = create_index(43, 1);
        idx.on_fork(42, 42, 0, 0);
        assert_eq!(idx.on_mmap(42, 0x1000, 0x1000, 0, 0, 100, true), None);
        let evicted = idx.on_mmap(42, 0x2000, 0x1000, 0, 0xBB, 200, true);
        assert_eq!(evicted, None);
        assert_eq!(idx.take_generation_stats().1, 1);
    }

    #[test]
    fn lookup_nonexistent_returns_none() {
        let (_rec, _mm, idx) = create_index(100, 100);
        assert!(idx.lookup_pid(999).is_none());
    }

    #[test]
    fn creation_order_monotonic() {
        let (_rec, _mm, mut idx) = create_index(100, 100);
        idx.on_fork(1, 1, 0, 0);
        idx.on_fork(2, 2, 0, 0);
        idx.on_fork(3, 3, 0, 0);

        assert_eq!(idx.lookup_pid(1).unwrap().creation_order, 0);
        assert_eq!(idx.lookup_pid(2).unwrap().creation_order, 1);
        assert_eq!(idx.lookup_pid(3).unwrap().creation_order, 2);
    }

    #[test]
    fn many_pids_stress() {
        let (_rec, _mm, mut idx) = create_index(2000, 2000);
        for pid in 1u32..=1000 {
            idx.on_fork(pid, pid, pid.saturating_sub(1), pid as u64 * 100);
            idx.on_comm(pid, format!("proc-{}", pid).as_bytes(), false);
            if pid % 10 == 0 {
                idx.on_mmap(pid, 0x400000, 0x1000, 0, pid as u64, pid as u64, true);
            }
        }
        assert_eq!(idx.pid_count(), 1000);

        let map = idx.build_pid_to_mmap_map();
        let slots_500 = map.get(&500).expect("pid 500 must have one slot");
        assert_eq!(slots_500.len(), 1);
        assert_eq!(slots_500[0].filename_fp, 500);

        assert!(map.get(&501).is_none());
    }

    #[test]
    fn end_to_end_write_then_convert_lookup() {
        let (_rec, _mm, mut idx) = create_index(2000, 4000);

        let long_lived: Vec<u32> = (1..=5).collect();
        let exited_pids: Vec<u32> = (100..=199).collect();

        for &pid in &long_lived {
            idx.on_fork(pid, pid, 1, pid as u64 * 1000);
            idx.on_comm(pid, format!("long-{}", pid).as_bytes(), false);
            for m in 0..20u64 {
                idx.on_mmap(
                    pid,
                    0x400000 + m * 0x1000,
                    0x1000,
                    0,
                    (pid as u64) * 100 + m,
                    pid as u64 * 1000 + m,
                    true,
                );
            }
        }

        for &pid in &exited_pids {
            let ppid = long_lived[pid as usize % long_lived.len()];
            idx.on_fork(pid, pid, ppid, pid as u64 * 100);
            idx.on_comm(pid, b"sh", false);
            idx.on_exit(pid, pid as u64 * 100 + 50);
        }

        let pid_map = idx.build_pid_to_mmap_map();

        let sample_pids: HashSet<u32> = [1, 2, 100, 110, 120, 130, 140, 150, 160, 170]
            .into_iter()
            .collect();

        let mut visited = HashSet::new();
        let mut queue: std::collections::VecDeque<u32> = sample_pids.iter().copied().collect();
        let mut mmap_count = 0u32;

        while let Some(pid) = queue.pop_front() {
            if pid == 0 || !visited.insert(pid) {
                continue;
            }
            let Some(record) = idx.lookup_pid(pid) else {
                continue;
            };

            if let Some(slots) = pid_map.get(&pid) {
                mmap_count += slots.len() as u32;
            } else {
                queue.push_back(record.ppid);
            }
        }

        assert!(visited.len() <= 15);
        assert!(mmap_count > 0);
        assert!(mmap_count <= 100);
    }

    #[test]
    fn child_thread_record() {
        let (_rec, _mm, mut idx) = create_index(100, 100);
        idx.on_fork(42, 42, 1, 1000);
        idx.on_fork(43, 42, 0, 1001);
        idx.on_comm(43, b"worker-1", false);

        let main = idx.lookup(42).unwrap();
        assert!(main.is_main_thread());
        assert_eq!(main.tgid, 42);
        assert_eq!(main.ppid, 1);

        let child = idx.lookup(43).unwrap();
        assert!(!child.is_main_thread());
        assert_eq!(child.tgid, 42);
        assert_eq!(child.ppid, 0);
        assert!(child.has_comm());
    }

    #[test]
    fn out_of_range_pid_is_dropped() {
        let (_rec, _mm, mut idx) = create_index(3, 16);
        idx.on_fork(1, 1, 0, 0);
        idx.on_fork(2, 2, 0, 0);
        idx.on_fork(3, 3, 0, 0);

        assert_eq!(idx.pid_count(), 2);
        assert!(idx.lookup_pid(3).is_none());
    }

    #[test]
    fn dontneed_does_not_trigger_below_chunk_capacity() {
        let (_rec, _mm, mut idx) = create_index(64, 100);
        for i in 0..150u32 {
            idx.on_mmap(1, i as u64, 0x1000, 0, i as u64, i as u64, true);
        }
        assert_eq!(idx.mmap_dontneed_released_bytes(), 0);
    }

    #[test]
    fn dontneed_advances_at_each_chunk_boundary() {
        let chunk = MMAP_DONTNEED_CHUNK_SLOTS;
        let chunk_bytes = MMAP_DONTNEED_CHUNK_BYTES as u64;
        let max_mm = chunk * 2;
        let (_rec, _mm, mut idx) = create_index(64, max_mm);

        for i in 0..(chunk as u64 - 1) {
            idx.on_mmap(1, i, 0x1000, 0, i, i, true);
        }
        assert_eq!(idx.mmap_dontneed_released_bytes(), 0);

        idx.on_mmap(1, chunk as u64, 0x1000, 0, 0, 0, true);
        assert_eq!(idx.mmap_dontneed_released_bytes(), chunk_bytes);

        for i in (chunk as u64 + 1)..=(2 * chunk as u64) {
            idx.on_mmap(1, i, 0x1000, 0, i, i, true);
        }
        assert_eq!(idx.mmap_dontneed_released_bytes(), 2 * chunk_bytes);
    }

    #[test]
    fn dontneed_walks_through_wrap_without_straddling_boundary() {
        let chunk = MMAP_DONTNEED_CHUNK_SLOTS;
        let chunk_bytes = MMAP_DONTNEED_CHUNK_BYTES as u64;
        let max_mm = chunk;
        let (_rec, _mm, mut idx) = create_index(64, max_mm);

        for i in 0..(3 * chunk as u64) {
            idx.on_mmap(1, i, 0x1000, 0, i, i, true);
        }
        assert_eq!(idx.mmap_dontneed_released_bytes(), 3 * chunk_bytes);
        assert_eq!(idx.mmap_write_idx, 3 * chunk as u64);
    }
}
