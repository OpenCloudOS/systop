// PMU hotspot profiler for daemon mode
//
// Uses perf_event_open to sample system hotspot functions.
// Reads samples from mmap ring buffer (zero-copy) and writes
// to custom .pmu binary format for maximum compatibility.
// Use `systop pmu convert` to convert .pmu files to perf.data.
//
// PMU profiler runs independently with its own reader/writer threads
// per NUMA node. Lifecycle is managed directly by runtime.rs.

use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::ptr;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Instant;

use anyhow::{Context, Result, bail};

use super::super::perf::{
    DWARF_REGS_COUNT, DWARF_REGS_MASK, DwarfSampleData, MAX_CALLCHAIN_DEPTH, MemMapping,
    PERF_COUNT_HW_BRANCH_MISSES, PERF_COUNT_HW_CACHE_MISSES, PERF_COUNT_HW_CPU_CYCLES,
    PERF_COUNT_HW_INSTRUCTIONS, PERF_COUNT_SW_CPU_CLOCK, PERF_RECORD_COMM, PERF_RECORD_EXIT,
    PERF_RECORD_FORK, PERF_RECORD_LOST, PERF_RECORD_MMAP, PERF_SAMPLE_REGS_USER,
    PERF_SAMPLE_STACK_USER, PerfEvent, PerfEventAttr, RawEventBytes, StackSample, new_hw_freq_attr,
    new_hw_period_attr, new_sw_freq_attr, new_sw_period_attr, new_task_tracking_attr,
};
use super::super::thread::{DEFAULT_STACK_SIZE, NumaTopology, ThreadHandle, spawn_on_cpus};
use super::super::util::{likely, unlikely};
use super::counting_bloom::CountingBloomFilter;
use super::pipeline::DictWriteRequest;
use super::pipeline::NumaPipeline;

use super::pmu_file::{
    FileLayoutConfig, HeaderStatsWriter, PMU_FLAG_PERIOD_MODE, PmuFile, PmuFileHeader,
};
use super::task::{TaskThreadArgs, TaskThreadStats, task_thread_main};

use crate::collector::sysfs::parse_cpu_list;

use crate::daemon::mapping::page_size;

/// PMU profiler configuration
#[derive(Debug, Clone, Default)]
pub struct PmuProfileConfig {
    /// Sampling event type (default: PERF_COUNT_HW_CPU_CYCLES)
    pub event_type: u64,
    /// Sampling frequency in Hz (99~9999, default 999)
    pub sample_freq: u64,
    /// Sampling period (fixed event count interval) for period mode.
    /// Default: 10_000_000 (~300Hz @ 3GHz for cycles event).
    pub sample_period: u64,
    /// Use frequency mode (true) or period mode (false)
    pub use_freq: bool,
    /// Sample type bitmask persisted in .pmu/perf.data output.
    pub sample_type: u64,
    /// Actual kernel ring sample layout used by reader threads.
    pub runtime_sample_type: u64,
    /// Per-CPU perf mmap ring buffer size in pages (must be power of 2).
    /// Computed from `perf_ringbuf_kb` config divided by system page size.
    pub mmap_pages: u32,
    /// Output file path for .pmu files
    pub output_path: String,
    /// Per-NUMA ring buffer size in MB (default: 64).
    /// Each NUMA node gets one ring buffer of this size.
    pub ring_buffer_size_mb: u64,
    /// Bounded callchain dict data region size in MB.
    pub callchain_dict_region_mb: u64,
    /// Bounded mmap metadata filename ring size in MB.
    pub metadata_filename_ring_mb: u64,
    /// Enable runtime PERF_RECORD_MMAP side-band events on the task-tracking fd.
    pub mmap_events: bool,

    /// Enable live DWARF unwind in reader threads.
    /// When true, perf events include PERF_SAMPLE_REGS_USER + PERF_SAMPLE_STACK_USER
    /// and reader threads perform DWARF-based stack unwinding.
    /// Defaults to true when built with the `ebpf` feature, otherwise false.
    pub live_dwarf_unwind: bool,
    /// Stack snapshot size in bytes for DWARF unwind (default: 8192).
    /// Controls `perf_event_attr.sample_stack_user`. Clamped to [512, 65536].
    pub dwarf_stack_size: u32,
    /// Restrict timeline capture to these process ids. Empty captures every task.
    pub timeline_pids: Vec<u32>,
    /// Exclude idle (swapper) samples from PMU profiling.
    /// When true, sets `perf_event_attr.exclude_idle = 1` to filter idle
    /// samples at the kernel level. Default: true.
    pub exclude_idle: bool,
    /// Exclude guest (VM) samples from PMU profiling.
    /// When true, sets `perf_event_attr.exclude_guest = 1` so the PMU
    /// stops counting during VM execution (hardware-level, zero overhead).
    /// Only host cycles are sampled. Default: false.
    pub exclude_guest: bool,
    /// Exclude user-space samples (CPL=3). Default: false.
    pub exclude_user: bool,
    /// Exclude kernel-space samples (CPL=0). Default: false.
    pub exclude_kernel: bool,
    /// Exclude hypervisor samples. Default: false.
    pub exclude_hv: bool,
    /// Exclude host samples (sample only guest/VM).
    /// Mutually exclusive in intent with `exclude_guest`. Default: false.
    pub exclude_host: bool,
    /// Target CPUs: only trace these specific CPUs.
    /// When non-empty, perf_event_open is called only for these CPUs
    /// (instead of all online CPUs). Reader count is capped at the
    /// number of target CPUs. Empty = trace all CPUs (default).
    pub target_cpus: Vec<u32>,
    /// Target PIDs: only trace these specific processes.
    /// When non-empty, perf_event_open is called with these PIDs
    /// (instead of pid=-1 for all processes). Empty = trace all (default).
    pub target_pids: Vec<i32>,
    /// Ring-thread yield budget: number of samples to process before yielding.
    /// 0 = disabled (no yield, zero overhead). When > 0, the ring thread
    /// calls `yield_now()` after processing this many samples.
    pub ring_yield_budget: u32,
    /// Task-writer yield budget: number of task events (FORK/EXIT/COMM/MMAP)
    /// processed inside `drain_prepared` before yielding. 0 = disabled.
    pub task_yield_budget: u32,
    /// Dict writer yield budget: number of dict-entry writes to complete
    /// before yielding. 0 = disabled (no yield, zero overhead).
    pub dict_yield_budget: u32,
    /// PID to exclude from sampling (typically systop's own PID).
    /// When non-zero, Reader threads silently drop samples and process
    /// lifecycle events (FORK/EXIT/COMM/MMAP) from this PID.
    /// This eliminates "unknown" entries caused by systop's own threads
    /// being created after the /proc snapshot. Default: current process PID.
    pub exclude_pid: u32,
    /// PMU configuration containing chunk size and other runtime parameters.
    /// This field allows passing daemon configuration to the PMU profiler.
    pub pmu_config: Option<crate::daemon::pmu::config::PmuConfig>,
    /// `CLOCK_REALTIME - CLOCK_MONOTONIC` (ns), captured fresh at every daemon
    /// startup. Reader threads add this session constant to every sample and
    /// side-band timestamp so on-disk `time` is wall-clock (comparable across
    /// reboots). Set in `PmuProfiler::init`, not by the caller.
    pub wallclock_offset_ns: u64,
}

/// Per-CPU PMU profiler statistics
#[derive(Debug, Default)]
pub struct PmuStats {
    pub total_samples: u64,
    pub dropped_samples: u64,
    pub avg_read_time_us: u64,
    pub max_read_time_us: u64,
    pub overbudget_count: u64,
}

/// Truncate a callchain at the first invalid IP.
///
/// The kernel FP unwinder blindly follows frame pointers on the user stack.
/// If the stack contains arbitrary data (e.g. a buffer holding /proc/PID/maps
/// content), the unwinder will chase those bytes as frame pointers, producing
/// garbage IPs such as small integers or ASCII strings.
///

/// Mmap-based ring buffer for reading perf samples (zero-copy)
pub(crate) struct MmapRingBuffer {
    /// mmap base address (perf_event_mmap_page + data pages)
    base: *mut u8,
    /// Total mmap size: (1 + mmap_pages) * PAGE_SIZE
    mmap_size: usize,
    /// Data area size in bytes: mmap_pages * PAGE_SIZE
    data_size: usize,
    /// Bitmask for data area offset wrapping: data_size - 1.
    /// Since data_size is always a power of 2 (mmap_pages * PAGE_SIZE,
    /// where mmap_pages is power of 2), we can replace expensive modulo
    /// operations with a single bitwise AND. Saves ~3ns per read_u64_at
    /// call (integer division → bitwise AND).
    data_mask: usize,
    /// Our read position (tail)
    tail: u64,
}

// SAFETY: MmapRingBuffer is only accessed from a single thread (daemon loop)
unsafe impl Send for MmapRingBuffer {}

/// perf_event_mmap_page layout (partial, for reading head/tail)
#[repr(C)]
struct PerfMmapPage {
    version: u32,
    compat_version: u32,
    lock: u32,
    index: u32,
    offset: i64,
    time_enabled: u64,
    time_running: u64,
    capabilities: u64,
    pmc_width: u16,
    time_shift: u16,
    time_mult: u32,
    time_offset: u64,
    time_zero: u64,
    size: u32,
    _reserved1: u32,
    time_cycles: u64,
    time_mask: u64,
    _reserved2: [u8; 928],
    data_head: u64,
    data_tail: u64,
    data_offset: u64,
    data_size: u64,
    aux_head: u64,
    aux_tail: u64,
    aux_offset: u64,
    aux_size: u64,
}

/// perf_event_header from kernel
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub(crate) struct PerfEventHeader {
    pub(crate) type_: u32,
    pub(crate) misc: u16,
    pub(crate) size: u16,
}

const PERF_RECORD_SAMPLE: u32 = 9;

impl MmapRingBuffer {
    /// Create a new ring buffer by mmap-ing the perf event fd
    pub(crate) fn new(fd: RawFd, mmap_pages: u32) -> Result<Self> {
        let ps = page_size()?;
        anyhow::ensure!(
            mmap_pages.is_power_of_two(),
            "perf ring page count must be a nonzero power of two"
        );
        let data_size = (mmap_pages as usize)
            .checked_mul(ps)
            .context("perf ring size overflow")?;
        let mmap_size = data_size
            .checked_add(ps)
            .filter(|&size| size <= isize::MAX as usize)
            .context("perf mapping size overflow")?;

        let base = unsafe {
            libc::mmap(
                ptr::null_mut(),
                mmap_size,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_SHARED,
                fd,
                0,
            )
        };

        if base == libc::MAP_FAILED {
            bail!(
                "mmap failed for perf event fd {}: {}",
                fd,
                std::io::Error::last_os_error()
            );
        }

        // Optimization #4: madvise hints for the data region.
        // MADV_SEQUENTIAL tells the kernel to aggressively read-ahead pages,
        // which helps when the reader wakes up and drains the ring buffer
        // sequentially. This reduces page fault latency on first access.
        unsafe {
            let data_ptr = (base as *mut u8).add(ps) as *mut libc::c_void;
            libc::madvise(data_ptr, data_size, libc::MADV_SEQUENTIAL);
        }

        Ok(Self {
            base: base as *mut u8,
            mmap_size,
            data_size,
            data_mask: data_size - 1,
            tail: 0,
        })
    }

    /// Read data_head from perf_event_mmap_page (atomic load)
    #[inline(always)]
    pub(crate) fn data_head(&self) -> u64 {
        let page = self.base as *const PerfMmapPage;
        unsafe {
            let head_ptr = &(*page).data_head as *const u64;
            // Atomic load with acquire ordering
            (head_ptr as *const AtomicU64)
                .as_ref()
                .unwrap()
                .load(Ordering::Acquire)
        }
    }

    /// Return the current reader tail position.
    ///
    /// Used by the drain-first epoll gate to check whether the ring
    /// still has unread data before blocking in `epoll_wait`, guarding
    /// against the `perf_output_put_handle` cmpxchg race where a
    /// concurrent writer's wakeup is silently dropped.
    #[inline(always)]
    pub(crate) fn tail(&self) -> u64 {
        self.tail
    }

    /// Write data_tail to mmap page (with memory barrier).
    /// Commits the current read position (self.tail) to the kernel.
    #[inline(always)]
    pub(crate) fn set_data_tail(&mut self) {
        let page = self.base as *mut PerfMmapPage;
        unsafe {
            // Store-release to make our reads visible to kernel
            let tail_ptr = &mut (*page).data_tail as *mut u64;
            (tail_ptr as *mut AtomicU64)
                .as_ref()
                .unwrap()
                .store(self.tail, Ordering::Release);
        }
    }

    /// Pointer to start of data area (after mmap page)
    #[inline(always)]
    pub(crate) fn data_base(&self) -> *const u8 {
        unsafe { self.base.add(self.mmap_size - self.data_size) }
    }

    /// **Zero-copy task-event peeker.**
    ///
    /// Peek at the next event without advancing `tail` or allocating.
    /// Returns the 8-byte `perf_event_header` parsed from the ring, or
    /// `None` if the ring is empty / the header is malformed.
    ///
    /// On `Some(header)` the caller **must** eventually either
    /// 1. call [`consume_raw_event_into`] to copy the body elsewhere and
    ///    advance `tail`, or
    /// 2. call [`skip_raw_event`] to advance `tail` without copying
    ///    (used for records we drop, e.g. unknown types).
    ///
    /// Not calling one of those leaves the tail pointing at the same
    /// event forever — the kernel will refuse to reclaim ring space and
    /// the ring will eventually overflow.
    #[inline]
    pub(crate) fn peek_raw_event_header(&self) -> Option<PerfEventHeader> {
        let head = self.data_head();
        if self.tail >= head {
            return None;
        }
        let offset = (self.tail as usize) & self.data_mask;
        let header: PerfEventHeader = self.read_struct(offset);
        if header.size == 0 {
            // Defensive: malformed header, caller will skip this ring
            // until next head advance.
            return None;
        }
        Some(header)
    }

    /// Copy the next event body **directly** into `dst` and advance the
    /// tail past it. Zero intermediate buffers — one memcpy from the
    /// kernel ring to `dst`.
    ///
    /// `dst.len()` must be at least `header.size` (the size returned by
    /// [`peek_raw_event_header`]). The entire event, including its 8-byte
    /// header, is written into `dst[0..header.size]`.
    ///
    /// Returns the number of bytes written (== `header.size`). Returns
    /// `0` if the ring is empty (no event was at `tail`); callers should
    /// treat this as "nothing to do" and not reinterpret `dst`.
    ///
    /// Safety: the method handles the ring-buffer wraparound internally
    /// via two `copy_nonoverlapping` calls when an event straddles the
    /// end of the mmap region.
    #[inline]
    pub(crate) fn consume_raw_event_into(&mut self, dst: &mut [u8]) -> usize {
        let head = self.data_head();
        if self.tail >= head {
            return 0;
        }
        let offset = (self.tail as usize) & self.data_mask;
        let header: PerfEventHeader = self.read_struct(offset);
        if header.size == 0 {
            return 0;
        }
        let total = header.size as usize;
        debug_assert!(
            dst.len() >= total,
            "consume_raw_event_into: dst too small ({} < {})",
            dst.len(),
            total,
        );

        let data_size = self.data_size;
        let data_mask = self.data_mask;
        unsafe {
            let base = self.data_base();
            let first_chunk = (data_size - offset).min(total);
            ptr::copy_nonoverlapping(base.add(offset), dst.as_mut_ptr(), first_chunk);
            if first_chunk < total {
                let remaining = total - first_chunk;
                let wrap_offset = (offset + first_chunk) & data_mask;
                ptr::copy_nonoverlapping(
                    base.add(wrap_offset),
                    dst.as_mut_ptr().add(first_chunk),
                    remaining,
                );
            }
        }

        self.tail += header.size as u64;
        total
    }

    /// Advance `tail` past the next event without copying it. Used for
    /// records we intend to drop (unknown types) where allocating a
    /// destination buffer would be wasteful.
    ///
    /// Returns the header of the skipped event (so the caller can still
    /// parse the type for statistics), or `None` if the ring is empty.
    #[inline]
    pub(crate) fn skip_raw_event(&mut self) -> Option<PerfEventHeader> {
        let head = self.data_head();
        if self.tail >= head {
            return None;
        }
        let offset = (self.tail as usize) & self.data_mask;
        let header: PerfEventHeader = self.read_struct(offset);
        if header.size == 0 {
            return None;
        }
        self.tail += header.size as u64;
        Some(header)
    }

    /// Zero-copy variant for PERF_RECORD_LOST: reads the `lost` counter
    /// (at `header + 16`) directly from the ring without copying the
    /// whole body. Advances `tail`.
    ///
    /// Returns `Some(lost_count)` on success, `None` if the ring is
    /// empty or the event is too short to contain the lost field.
    #[inline]
    pub(crate) fn consume_lost_count(&mut self) -> Option<u64> {
        let head = self.data_head();
        if self.tail >= head {
            return None;
        }
        let offset = (self.tail as usize) & self.data_mask;
        let header: PerfEventHeader = self.read_struct(offset);
        if header.size == 0 || (header.size as usize) < 24 {
            // Still advance past the event so we don't get stuck.
            if header.size > 0 {
                self.tail += header.size as u64;
            }
            return None;
        }

        // `lost` is at byte offset +16 from the record start.
        // Handle wraparound for the 8-byte field specifically.
        let lost_off = (self.tail as usize + 16) & self.data_mask;
        let lost: u64 = if lost_off + 8 <= self.data_size {
            unsafe {
                let p = self.data_base().add(lost_off) as *const u64;
                ptr::read_unaligned(p)
            }
        } else {
            // Field straddles wrap: read via two halves.
            let mut buf = [0u8; 8];
            let first = self.data_size - lost_off;
            unsafe {
                ptr::copy_nonoverlapping(self.data_base().add(lost_off), buf.as_mut_ptr(), first);
                ptr::copy_nonoverlapping(self.data_base(), buf.as_mut_ptr().add(first), 8 - first);
            }
            u64::from_ne_bytes(buf)
        };

        self.tail += header.size as u64;
        Some(lost)
    }

    /// Read a struct from ring buffer at offset (handles wraparound).
    /// The no-wraparound fast path is the common case (~99.99%);
    /// wraparound only happens when a record straddles the ring boundary.
    #[inline(always)]
    fn read_struct<T: Copy>(&self, offset: usize) -> T {
        let size = std::mem::size_of::<T>();
        let data_base = self.data_base();
        let data_size = self.data_size;

        unsafe {
            if likely(offset + size <= data_size) {
                // No wraparound (hot path)
                ptr::read_unaligned(data_base.add(offset) as *const T)
            } else {
                // Wraparound: copy to stack buffer (cold path)
                self.read_struct_wrapped::<T>(offset)
            }
        }
    }

    /// Cold path for ring buffer wraparound reads.
    #[cold]
    #[inline(never)]
    fn read_struct_wrapped<T: Copy>(&self, offset: usize) -> T {
        let size = std::mem::size_of::<T>();
        let data_base = self.data_base();
        let data_mask = self.data_mask;

        unsafe {
            // Use stack-allocated buffer instead of vec! to avoid heap alloc.
            // Max struct size we read is PerfEventHeader (8 bytes) or u64 (8 bytes).
            let mut buf = [0u8; 16];
            debug_assert!(
                size <= 16,
                "read_struct_wrapped: struct too large: {}",
                size
            );
            for i in 0..size {
                let idx = (offset + i) & data_mask;
                buf[i] = *data_base.add(idx);
            }
            ptr::read_unaligned(buf.as_ptr() as *const T)
        }
    }

    /// Read u64 from ring buffer at offset (handles wraparound).
    /// Uses bitmask instead of modulo — ~3ns faster per call.
    #[inline(always)]
    fn read_u64_at(&self, offset: usize) -> u64 {
        self.read_struct::<u64>(offset & self.data_mask)
    }

    /// Read u32 from ring buffer at offset (handles wraparound).
    /// Uses bitmask instead of modulo — ~3ns faster per call.
    #[inline(always)]
    fn read_u32_at(&self, offset: usize) -> u32 {
        self.read_struct::<u32>(offset & self.data_mask)
    }

    /// Compute callchain fingerprint directly from ring buffer (zero-copy hash).
    ///
    /// Optimization #3: reads IPs directly from the mmap'd ring buffer and
    /// computes FxHash without copying to StackSample.callchain first.
    /// On dict hit (~82%), the entire callchain memcpy is skipped.
    ///
    /// `callchain_offset` is the byte offset of the first IP in the ring buffer
    /// (i.e., the position right after the `nr` field).
    /// `depth` is the number of IPs to hash (already clamped to MAX_CALLCHAIN_DEPTH).
    ///
    /// Returns the fingerprint. The caller should then check the dict;
    /// only on miss should `copy_callchain_from_ring` be called.
    ///
    /// Returns `(fingerprint, effective_depth)`. `effective_depth` may be
    /// shorter than `depth` when an FP unwind loop is detected and truncated
    /// (only possible when `depth == MAX_CALLCHAIN_DEPTH`). The caller MUST
    /// use `effective_depth` for both the ring slot's `callchain_len` and the
    /// subsequent `copy_callchain_from_ring`, so the persisted chain matches
    /// the fingerprint.
    #[inline(always)]
    pub(crate) fn hash_callchain_in_ring(
        &self,
        callchain_offset: usize,
        depth: usize,
    ) -> (super::callchain::CallchainFingerprint, usize) {
        // A cyclic FP-unwind pattern can only fill the chain up to the cap,
        // so loop detection is armed only at exactly the cap depth.
        let detect_loop = depth == MAX_CALLCHAIN_DEPTH;
        unsafe {
            super::callchain::CallchainFingerprint::from_ring_buffer(
                self.data_base(),
                callchain_offset,
                depth,
                self.data_mask,
                self.data_size,
                detect_loop,
            )
        }
    }

    /// Copy callchain IPs from ring buffer into the caller's StackSample.
    ///
    /// Called only on dict miss (~18% of samples). On dict hit, the callchain
    /// copy is completely skipped — saving ~104 bytes of memcpy per sample.
    #[inline(always)]
    pub(crate) fn copy_callchain_from_ring(
        &self,
        callchain_offset: usize,
        depth: usize,
        out: &mut [u64],
    ) {
        let callchain_bytes = depth * 8;
        let masked_pos = callchain_offset & self.data_mask;
        if likely(masked_pos + callchain_bytes <= self.data_size) {
            unsafe {
                ptr::copy_nonoverlapping(
                    self.data_base().add(masked_pos) as *const u64,
                    out.as_mut_ptr(),
                    depth,
                );
            }
        } else {
            for i in 0..depth {
                let ip_offset = (callchain_offset + i * 8) & self.data_mask;
                out[i] =
                    unsafe { ptr::read_unaligned(self.data_base().add(ip_offset) as *const u64) };
            }
        }
    }

    /// Read next event from ring buffer, dispatching by record type.
    ///
    /// Returns `PerfEvent::Sample` for PERF_RECORD_SAMPLE (hot path),
    /// `PerfEvent::Fork/Exit/Comm/Mmap` for process lifecycle events,
    /// or `PerfEvent::None` for unknown/skipped event types.
    ///
    /// Optimization #3 (zero-copy hash): For SAMPLE events, the callchain
    /// is NOT copied into `out.callchain`. Instead, the ring buffer offset
    /// and depth are written to `callchain_ring_info` as `(offset, depth)`.
    /// The caller should use `hash_callchain_in_ring()` to compute the
    /// fingerprint directly from ring buffer memory, and only call
    /// `copy_callchain_from_ring()` on dict miss.
    /// Note: `set_data_tail()` must NOT be called before the callchain
    /// is copied, as the kernel may overwrite the ring buffer data.
    #[inline(always)]
    pub(crate) fn read_event(
        &mut self,
        out: &mut StackSample,
        callchain_ring_info: &mut (usize, usize),
    ) -> PerfEvent {
        let head = self.data_head();
        if self.tail >= head {
            return PerfEvent::None;
        }

        let offset = (self.tail as usize) & self.data_mask;

        // Read perf_event_header
        let header = self.read_struct::<PerfEventHeader>(offset);
        if unlikely(header.size == 0) {
            return PerfEvent::None;
        }

        if unlikely(self.tail + header.size as u64 > head) {
            return PerfEvent::None;
        }

        let hdr_size = std::mem::size_of::<PerfEventHeader>();

        // Hot path: PERF_RECORD_SAMPLE (>99% of events)
        if likely(header.type_ == PERF_RECORD_SAMPLE) {
            // Optimization #1: Software prefetch the NEXT event's header.
            // While we parse the current sample (~300-500ns), the CPU can
            // fetch the next event's cache line from DRAM in parallel,
            // hiding ~80-100ns of memory latency.
            let next_offset = (self.tail + header.size as u64) as usize & self.data_mask;
            #[cfg(target_arch = "x86_64")]
            unsafe {
                std::arch::x86_64::_mm_prefetch(
                    self.data_base().add(next_offset) as *const i8,
                    std::arch::x86_64::_MM_HINT_T0,
                );
            }
            #[cfg(target_arch = "aarch64")]
            unsafe {
                let addr = self.data_base().add(next_offset) as *const i8;
                std::arch::asm!("prfm pldl1keep, [{addr}]", addr = in(reg) addr, options(nostack, preserves_flags));
            }

            // Inline the fixed sample layout for the hot path.
            let mut pos = offset + hdr_size;

            out.ip = self.read_u64_at(pos);
            pos += 8;
            out.pid = self.read_u32_at(pos);
            out.tid = self.read_u32_at(pos + 4);
            pos += 8;
            out.time = self.read_u64_at(pos);
            pos += 8;
            out.cpu = self.read_u32_at(pos);
            pos += 8;

            let nr = self.read_u64_at(pos) as u32;
            pos += 8;
            let depth = (nr as usize).min(MAX_CALLCHAIN_DEPTH);

            // Zero-copy optimization: do NOT copy callchain here.
            // Record the ring buffer position so the caller can:
            // 1. Compute fingerprint directly from ring buffer (hash_callchain_in_ring)
            // 2. Copy only on dict miss (copy_callchain_from_ring)
            *callchain_ring_info = (pos, depth);

            // We still need callchain_len for truncation, but we can't
            // truncate without reading the IPs. For now, set raw depth;
            // truncation will be done after copy (if needed).
            out.callchain_len = depth as u32;
            self.tail += header.size as u64;
            return PerfEvent::Sample;
        }

        // Cold path: process lifecycle events
        let event_size = header.size as usize;
        // Sanity check: skip events larger than 64KB
        let raw_bytes = if event_size <= 65536 {
            Some(self.copy_raw_event_bytes(offset, event_size))
        } else {
            None
        };
        let event = self.parse_non_sample_event(
            header.type_,
            offset + hdr_size,
            event_size - hdr_size,
            raw_bytes,
        );
        self.tail += header.size as u64;
        event
    }

    /// Read next event from ring buffer, including DWARF unwind data for samples.
    ///
    /// This is the DWARF-enabled variant of `read_event`. For PERF_RECORD_SAMPLE,
    /// it also parses PERF_SAMPLE_REGS_USER and PERF_SAMPLE_STACK_USER.
    #[inline(always)]
    pub(crate) fn read_event_with_dwarf(
        &mut self,
        sample_type: u64,
        out: &mut StackSample,
        dwarf_out: &mut DwarfSampleData,
    ) -> PerfEvent {
        let head = self.data_head();
        if self.tail >= head {
            return PerfEvent::None;
        }

        let offset = (self.tail as usize) & self.data_mask;

        // Read perf_event_header
        let header = self.read_struct::<PerfEventHeader>(offset);
        if unlikely(header.size == 0) {
            return PerfEvent::None;
        }

        // Partial-write guard — see `read_event` for the full rationale.
        // A record whose header is visible may still have its tail
        // mid-write under high load; advancing tail past the snapshotted
        // head would corrupt the kernel's ring space accounting and
        // silently stop sampling on this CPU.
        if unlikely(self.tail + header.size as u64 > head) {
            return PerfEvent::None;
        }

        let hdr_size = std::mem::size_of::<PerfEventHeader>();

        // Hot path: PERF_RECORD_SAMPLE
        if likely(header.type_ == PERF_RECORD_SAMPLE) {
            // Optimization #1: Software prefetch the NEXT event's header.
            let next_offset = (self.tail + header.size as u64) as usize & self.data_mask;
            #[cfg(target_arch = "x86_64")]
            unsafe {
                std::arch::x86_64::_mm_prefetch(
                    self.data_base().add(next_offset) as *const i8,
                    std::arch::x86_64::_MM_HINT_T0,
                );
            }
            #[cfg(target_arch = "aarch64")]
            unsafe {
                let addr = self.data_base().add(next_offset) as *const i8;
                std::arch::asm!("prfm pldl1keep, [{addr}]", addr = in(reg) addr, options(nostack, preserves_flags));
            }

            let mut pos = offset + hdr_size;
            dwarf_out.reset();

            out.ip = self.read_u64_at(pos);
            pos += 8;
            out.pid = self.read_u32_at(pos);
            out.tid = self.read_u32_at(pos + 4);
            pos += 8;
            out.time = self.read_u64_at(pos);
            pos += 8;
            out.cpu = self.read_u32_at(pos);
            pos += 8;

            let nr = self.read_u64_at(pos) as u32;
            pos += 8;
            let depth = (nr as usize).min(MAX_CALLCHAIN_DEPTH);
            let callchain_bytes = depth * 8;
            let masked_pos = pos & self.data_mask;
            if likely(masked_pos + callchain_bytes <= self.data_size) {
                unsafe {
                    ptr::copy_nonoverlapping(
                        self.data_base().add(masked_pos) as *const u64,
                        out.callchain.as_mut_ptr(),
                        depth,
                    );
                }
            } else {
                for i in 0..depth {
                    out.callchain[i] = self.read_u64_at(pos + i * 8);
                }
            }
            pos += nr as usize * 8;
            out.callchain_len = depth as u32;

            // Parse PERF_SAMPLE_REGS_USER
            if sample_type & PERF_SAMPLE_REGS_USER != 0 {
                dwarf_out.regs_abi = self.read_u64_at(pos);
                pos += 8;
                if dwarf_out.regs_abi != 0 {
                    for i in 0..DWARF_REGS_COUNT {
                        dwarf_out.regs[i] = self.read_u64_at(pos);
                        pos += 8;
                    }
                }
            }

            // Parse PERF_SAMPLE_STACK_USER
            if sample_type & PERF_SAMPLE_STACK_USER != 0 {
                let stack_size = self.read_u64_at(pos);
                pos += 8;
                if stack_size > 0 {
                    let size = stack_size as usize;
                    dwarf_out.stack_data.clear();
                    dwarf_out.stack_data.reserve(size);
                    let masked_pos = pos & self.data_mask;
                    if likely(masked_pos + size <= self.data_size) {
                        unsafe {
                            let src = self.data_base().add(masked_pos);
                            dwarf_out.stack_data.set_len(size);
                            ptr::copy_nonoverlapping(src, dwarf_out.stack_data.as_mut_ptr(), size);
                        }
                    } else {
                        dwarf_out.stack_data.resize(size, 0);
                        for i in 0..size {
                            let idx = (pos + i) & self.data_mask;
                            dwarf_out.stack_data[i] = unsafe { *self.data_base().add(idx) };
                        }
                    }
                    pos += size;
                    dwarf_out.stack_dyn_size = self.read_u64_at(pos);
                } else {
                    dwarf_out.stack_data.clear();
                    dwarf_out.stack_dyn_size = 0;
                }
            }

            self.tail += header.size as u64;
            return PerfEvent::Sample;
        }

        // Cold path: process lifecycle events
        let event_size = header.size as usize;
        // Sanity check: skip events larger than 64KB
        let raw_bytes = if event_size <= 65536 {
            Some(self.copy_raw_event_bytes(offset, event_size))
        } else {
            None
        };
        let event = self.parse_non_sample_event(
            header.type_,
            offset + hdr_size,
            event_size - hdr_size,
            raw_bytes,
        );
        self.tail += header.size as u64;
        event
    }

    pub(crate) fn discard_unread_records(&mut self) {
        self.tail = self.data_head();
        self.set_data_tail();
    }

    /// Copy raw event bytes from ring buffer, handling wraparound.
    /// Returns a RawEventBytes containing the complete perf_event_header + body.
    #[cold]
    fn copy_raw_event_bytes(&self, offset: usize, size: usize) -> RawEventBytes {
        let mut buf = vec![0u8; size];
        let masked_offset = offset & self.data_mask;

        if likely(masked_offset + size <= self.data_size) {
            // No wraparound: single memcpy
            unsafe {
                ptr::copy_nonoverlapping(
                    self.data_base().add(masked_offset),
                    buf.as_mut_ptr(),
                    size,
                );
            }
        } else {
            // Wraparound: copy in two segments
            let first_part = self.data_size - masked_offset;
            unsafe {
                ptr::copy_nonoverlapping(
                    self.data_base().add(masked_offset),
                    buf.as_mut_ptr(),
                    first_part,
                );
                ptr::copy_nonoverlapping(
                    self.data_base(),
                    buf.as_mut_ptr().add(first_part),
                    size - first_part,
                );
            }
        }

        RawEventBytes::new(buf)
    }

    /// Parse a non-SAMPLE event from the ring buffer.
    /// Called on the cold path for FORK/EXIT/COMM/MMAP events.
    #[cold]
    fn parse_non_sample_event(
        &self,
        type_: u32,
        body_offset: usize,
        body_size: usize,
        raw_bytes: Option<RawEventBytes>,
    ) -> PerfEvent {
        match type_ {
            PERF_RECORD_FORK => {
                // Layout: pid(u32) + ppid(u32) + tid(u32) + ptid(u32) + time(u64)
                if body_size < 24 {
                    return PerfEvent::None;
                }
                let pid = self.read_u32_at(body_offset);
                let ppid = self.read_u32_at(body_offset + 4);
                // tid at +8, ptid at +12 (skip)
                let time = self.read_u64_at(body_offset + 16);
                // comm is not needed here — the kernel pushes PERF_RECORD_COMM
                // automatically (attr.comm=1) on exec(), and perf report's
                // thread__fork() inherits comm from the parent thread.
                PerfEvent::Fork {
                    pid,
                    ppid,
                    time,
                    raw_bytes,
                }
            }
            PERF_RECORD_EXIT => {
                // Layout: pid(u32) + ppid(u32) + tid(u32) + ptid(u32) + time(u64)
                if body_size < 24 {
                    return PerfEvent::None;
                }
                let pid = self.read_u32_at(body_offset);
                let tid = self.read_u32_at(body_offset + 8);
                PerfEvent::Exit {
                    pid,
                    tid,
                    raw_bytes,
                }
            }
            PERF_RECORD_COMM => {
                // Layout: pid(u32) + tid(u32) + comm(variable, null-terminated)
                if body_size < 8 {
                    return PerfEvent::None;
                }
                let pid = self.read_u32_at(body_offset);
                // tid at +4 (skip)
                PerfEvent::Comm { pid, raw_bytes }
            }
            PERF_RECORD_MMAP => {
                // Kernel MMAP event (type=1): just capture raw bytes, no structured parsing needed
                PerfEvent::Mmap { raw_bytes }
            }
            PERF_RECORD_LOST => {
                // Layout: id(u64) + lost(u64)
                if body_size < 16 {
                    return PerfEvent::None;
                }
                let id = self.read_u64_at(body_offset);
                let lost = self.read_u64_at(body_offset + 8);
                PerfEvent::Lost { id, lost }
            }
            _ => {
                // Unknown event type, skip
                PerfEvent::None
            }
        }
    }
}

impl Drop for MmapRingBuffer {
    fn drop(&mut self) {
        unsafe {
            libc::munmap(self.base as *mut libc::c_void, self.mmap_size);
        }
    }
}

struct StartupThread {
    handle: Option<ThreadHandle<()>>,
    shutdown: Arc<super::super::eventfd::EventFd>,
}

impl Drop for StartupThread {
    fn drop(&mut self) {
        if self.handle.is_some() {
            self.shutdown.notify();
        }
    }
}

/// PMU profiler internal state.
/// Uses Per-NUMA pipeline: N reader threads + 1 writer thread per NUMA node.
struct ProfilerState {
    /// Per-NUMA pipeline handles
    pipelines: Vec<NumaPipeline>,
    /// NUMA topology (for stats display)
    topology: NumaTopology,
    /// Global Systop Writer thread handle (task-event writer)
    task_writer_handle: Option<ThreadHandle<()>>,
    /// Shutdown eventfd for the global Systop Writer thread.
    /// Signaled on graceful shutdown to wake up its epoll_wait immediately.
    task_shutdown_efd: Option<Arc<super::super::eventfd::EventFd>>,
    /// Global Dict Writer thread handle (callchain dict persistence).
    dict_writer_handle: Option<ThreadHandle<()>>,
    /// Shutdown eventfd for the Dict Writer thread.
    dict_writer_shutdown_efd: Option<Arc<super::super::eventfd::EventFd>>,
    /// Shared header stats writer (mmap'd to .pmu file header)
    header_stats: Arc<HeaderStatsWriter>,
    /// Keep the .pmu file open so that its fd (used by TaskEventRegion)
    /// remains valid for the profiler's lifetime.
    _pmu_file: PmuFile,
    /// Global `task_prepared_pushed` counter, kept here so
    /// `daemon status` can read it at any time.
    task_prepared_pushed: Arc<std::sync::atomic::AtomicU64>,
    /// Global `task_prepared_dropped` counter.
    task_prepared_dropped: Arc<std::sync::atomic::AtomicU64>,
    /// Dict Writer cross-thread statistics. Carries both the
    /// callchain `dict_inserts` / `dict_wake_count` /
    /// `dict_duplicate_requests` counters *and* the
    /// MMAP `mmap_filename_inserts` / `mmap_filename_bytes`
    /// counters that `daemon status` surfaces to operators.
    dict_writer_stats: Arc<super::callchain::DictThreadStats>,
    /// Wakeup efd for the task writer (used to trigger convert clone).
    task_writer_wakeup_efd: Arc<super::super::eventfd::EventFd>,
    /// Wakeup efd for the dict writer (used to trigger convert clone).
    dict_writer_wakeup_efd: Arc<super::super::eventfd::EventFd>,
    timeline_stats: Arc<crate::daemon::pmu::sched::TimelineStats>,
}

/// Per-NUMA node data collected during open_events_only, used later
/// by start_pipelines to create the reader/writer threads.
struct PerNodeOpenData {
    node_id: usize,
    cpus: Vec<u32>,
    fds: Vec<i32>,
    ring_buffers: Vec<MmapRingBuffer>,
    sched_inputs: Vec<Option<crate::daemon::pmu::sched::SchedInput>>,
}

/// Per-CPU PMU profiler instance.
///
/// Uses Per-NUMA lock-free MPSC pipeline architecture with
/// dedicated reader/writer threads per NUMA node.
/// On single-NUMA systems, runs a single pipeline (1 reader + 1 writer).
pub struct PmuProfiler {
    config: PmuProfileConfig,
    /// Per-CPU perf event file descriptors (for cleanup on drop)
    perf_fds: Vec<OwnedFd>,
    /// Event type and config (needed for rotation)
    event_type: u32,
    event_config: u64,
    /// Statistics
    stats: PmuStats,
    /// When the current file was created (for time-based rotation)
    current_file_created: Instant,
    /// Pipeline state
    state: ProfilerState,
}

/// Shared resources created during init, passed to writer and pipeline threads.
struct SharedResources {
    header_stats: Arc<HeaderStatsWriter>,
    task_channel: Arc<concurrent_queue::ConcurrentQueue<DictWriteRequest>>,
    /// Global fingerprint Counting Bloom filter. Shared between the Dict Writer
    /// (sole updater via `increment` / `decrement`) and all Reader threads
    /// (lock-free probers via `probably_contains`). Sized at startup based on
    /// the configured callchain dict region size.
    fp_bloom: Arc<CountingBloomFilter>,
    /// EventFd used by Reader threads to wake up the Systop (task)
    /// Writer after pushing a `PreparedTaskEvent` into a per-Reader
    /// `prepared_queue`. One `Arc<EventFd>` handed to:
    ///   • every Reader (notifier) via `RingThreadArgs`, and
    ///   • the Systop Writer (listener) via `TaskThreadArgs`.
    task_writer_wakeup: Option<Arc<super::super::eventfd::EventFd>>,
    /// EventFd used by Reader threads to wake up the Dict Writer after
    /// a callchain dict miss is pushed onto `task_channel` (see
    /// `ring.rs`). Only the Dict Writer listens on this fd.
    dict_writer_wakeup: Option<Arc<super::super::eventfd::EventFd>>,
    shutdown_efd: Option<Arc<super::super::eventfd::EventFd>>,
    /// Structured task event index shared by ring readers and task writer.
    task_event_index: Option<Arc<crate::daemon::pmu::task_event_index::SharedTaskEventIndex>>,
    /// Per-Reader bounded SPSC queue of `PreparedTaskEvent` PODs used
    /// for the Reader → Systop Writer handoff. `Some(vec)` once the
    /// queues are allocated; each element corresponds to one Reader
    /// (flat-indexed across all NUMA nodes, in the same order Readers
    /// are spawned).
    ///
    /// Capacity is `task_queue_capacity_per_cpu * nproc`; on
    /// overflow Readers drop the event and increment
    /// `task_prepared_dropped`.
    /// Shared bounded queue of `PreparedTaskEvent` PODs for the
    /// Reader → Systop Writer handoff. One global instance shared by
    /// all Readers.
    prepared_queue:
        std::sync::Arc<concurrent_queue::ConcurrentQueue<super::ring::PreparedTaskEvent>>,
    /// Shared bounded auxiliary queue for MMAP filename intern material
    /// (see `MmapAuxData`). One global instance; associated to the
    /// primary queue purely by `filename_fp`.
    mmap_aux_queue: std::sync::Arc<concurrent_queue::ConcurrentQueue<super::ring::MmapAuxData>>,
    /// Global `task_prepared_pushed` counter. Readers increment on each
    /// successful primary-queue push; observability reads it directly.
    task_prepared_pushed: std::sync::Arc<std::sync::atomic::AtomicU64>,
    /// Global `task_prepared_dropped` counter (queue-full drops).
    task_prepared_dropped: std::sync::Arc<std::sync::atomic::AtomicU64>,
    /// Per-CPU `TaskRingCpu` slots populated by `init()` before Reader
    /// spawn. The index matches the Reader index used in
    /// `prepared_queues` (i.e. the same flat order as
    /// `ProfilerTopology` spawn). Each Reader takes its own slot
    /// during `start_pipelines` and drives `drain_to_prepared` on
    /// every wake.
    task_ring_per_cpu: Vec<Option<TaskRingCpu>>,
}

impl PmuProfiler {
    #[cfg(feature = "timeline")]
    pub(crate) fn taskstate_session(&self) -> crate::daemon::timeline::taskstate::PmuSession {
        let file = &self.state._pmu_file;
        crate::daemon::timeline::taskstate::PmuSession {
            path: file.path().to_path_buf(),
            header: *file.header(),
            file_size: file.layout().total_size,
            offset_ns: self.config.wallclock_offset_ns,
        }
    }

    pub fn timeline_counters(&self) -> crate::daemon::pmu::sched::TimelineCounters {
        self.state.timeline_stats.snapshot()
    }

    /// Snapshot of per-Reader task-event handoff counters for `daemon
    /// status`. Returns the global `(pushed, dropped)` counters as
    /// `Relaxed`-loaded snapshots.
    ///
    /// `dropped > 0` means the bounded task handoff queue rejected events.
    pub fn task_prepared_counters(&self) -> (u64, u64) {
        use std::sync::atomic::Ordering;
        (
            self.state.task_prepared_pushed.load(Ordering::Relaxed),
            self.state.task_prepared_dropped.load(Ordering::Relaxed),
        )
    }

    /// Snapshot of MMAP dict write counters the Dict Writer has
    /// persisted since startup. Returns a tuple of
    /// `(filename_inserts, template_inserts, filename_bytes,
    /// template_bytes, alloc_failures)`. `daemon status` displays
    /// these alongside the existing callchain `dict_inserts` so
    /// operators can see if the Reader-preprocessing refactor's
    /// FNAM side channel is actually seeing traffic.
    pub fn mmap_dict_counters(&self) -> (u64, u64) {
        use std::sync::atomic::Ordering;
        let s = &self.state.dict_writer_stats;
        (
            s.mmap_filename_inserts.load(Ordering::Relaxed),
            s.mmap_filename_bytes.load(Ordering::Relaxed),
        )
    }

    /// Return `true` when a per-Reader task handoff queue dropped at
    /// least one event, or (in the future) the dict-miss MPSC channel
    /// rejected a push.
    pub fn has_prepared_queue_overflow(&self) -> bool {
        use std::sync::atomic::Ordering;
        self.state.task_prepared_dropped.load(Ordering::Relaxed) > 0
    }

    /// Capture `CLOCK_REALTIME - CLOCK_MONOTONIC` (ns) as a session constant.
    /// Reader threads add this to each ktime so on-disk timestamps are
    /// wall-clock. Both clocks are read back-to-back so the delta is exact to
    /// within the two syscalls' latency.
    fn capture_wallclock_offset_ns() -> u64 {
        let mut mono = libc::timespec {
            tv_sec: 0,
            tv_nsec: 0,
        };
        let mut real = libc::timespec {
            tv_sec: 0,
            tv_nsec: 0,
        };
        unsafe {
            libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut mono);
            libc::clock_gettime(libc::CLOCK_REALTIME, &mut real);
        }
        let mono_ns = mono.tv_sec as u64 * 1_000_000_000 + mono.tv_nsec as u64;
        let real_ns = real.tv_sec as u64 * 1_000_000_000 + real.tv_nsec as u64;
        real_ns.wrapping_sub(mono_ns)
    }

    /// Initialize: open perf_event fd + mmap ring buffer for each online CPU.
    /// If hardware PMU events fail (e.g. in VMs), automatically falls back to software cpu-clock.
    ///
    /// Detects NUMA topology and spawns Per-NUMA reader/writer thread pairs
    /// connected by lock-free MPSC channels. On single-NUMA systems, runs
    /// a single pipeline (1 reader + 1 writer).
    pub fn init(
        mut config: PmuProfileConfig,
        reuse: Option<crate::daemon::pmu::reuse::ReuseHandles>,
    ) -> Result<Self> {
        config.runtime_sample_type = config.sample_type;
        let timeline = false;
        let timeline_stats = Arc::new(crate::daemon::pmu::sched::TimelineStats::default());

        // Step 1: Clamp sampling parameters based on kernel limits
        let (sample_freq, sample_period, use_freq) = Self::clamp_sample_params(&config);

        // Step 2: Detect NUMA topology and filter by online/target CPUs
        let (topology, online_cpus) = Self::detect_topology(&config)?;

        // Step 3: Build perf_event_attr with all config flags
        let attr = Self::build_perf_attr(&config, use_freq, sample_freq, sample_period);

        // Step 4: Probe hardware PMU, fallback to software if needed
        let use_attr = Self::probe_and_select_attr(
            &config,
            attr,
            use_freq,
            sample_freq,
            sample_period,
            &online_cpus,
        )?;
        config.runtime_sample_type = use_attr.sample_type;

        // Capture the wall-clock offset FRESH on every startup (both New and
        // Reused). Reader threads add this to every sample/side-band ktime so
        // the on-disk `time` is CLOCK_REALTIME ns. On reuse the previous
        // session's monotonic base is gone, so the header's stored offset must
        // NOT be trusted — only this fresh capture keeps new samples' wall
        // time correct and comparable with the older, already-baked samples.
        config.wallclock_offset_ns = Self::capture_wallclock_offset_ns();

        // Step 5: Either reuse the caller-opened `.pmu` (default behavior
        // for restarts) or create a fresh `.pmu`. The reuse branch keeps
        // the on-disk header untouched: existing `creation_timestamp_ns`,
        // `realtime_offset_ns`, `ring_head[*]` and task/dict region stats
        // all survive across daemon restarts.
        let (mut pmu_file, is_reused) = match reuse {
            Some(handles) => {
                log::info!(
                    "PmuProfiler: reusing existing pmu={}",
                    handles.pmu_file.path().display(),
                );
                (handles.pmu_file, true)
            }
            None => {
                let p = Self::create_pmu_file(
                    &config,
                    &use_attr,
                    &topology,
                    use_freq,
                    sample_freq,
                    sample_period,
                )?;
                (p, false)
            }
        };

        // Step 6: Create shared resources (channels, eventfds, regions)
        let mut shared = Self::create_shared_resources(&pmu_file, &config)?;

        // Step 6b (V2): Open the dedicated task-event fd BEFORE snapshot.
        //
        // This is a **fail-fast permission gate**: if the kernel refuses to
        // open a system-wide `PERF_COUNT_SW_DUMMY` fd (typically because
        // `kernel.perf_event_paranoid > 1` combined with no `CAP_PERFMON`),
        // we abort startup here rather than limping along in a degraded
        // state. There is no V1 fallback — see the requirements document.
        //
        // Opening the task fds now (before sample fds and snapshot) also
        // guarantees the kernel starts accumulating FORK/EXIT/COMM events
        // into the task ring *before* any process discovery or sampling begins.
        // MMAP is included when `mmap_events` is enabled.
        //
        // Implementation note: because `perf_event_open(pid=-1, cpu=-1)` is
        // rejected with EINVAL, we open one fd per online CPU and use
        // SET_OUTPUT to funnel all events into a single shared ring buffer
        // (the same technique `perf record` uses).
        let task_ring = open_task_ring(&online_cpus, config.mmap_events).map_err(|e| {
            log::error!(
                "systop v2 startup aborted: cannot open task-event fd. \
                 This daemon requires `kernel.perf_event_paranoid <= 1` or \
                 `CAP_PERFMON`. Underlying error: {:#}",
                e
            );
            e
        })?;

        // ── perf-style startup sequence ──────────────────────────────
        // Modeled after perf record's __cmd_record():
        //   1. perf_event_open() + ENABLE  (ring buffer starts receiving)
        //   2. record__synthesize()        (scan /proc for existing procs)
        //   3. main loop                   (read ring buffer)
        //
        // This guarantees zero event loss:
        //   - Processes alive before T0 → captured by /proc snapshot
        //   - Processes created after T0 → FORK/COMM in ring buffer
        //   - Processes created during snapshot → both (deduplicated)
        //
        // Previously, reader threads started immediately in Step 7,
        // consuming ring buffer events before the snapshot ran.
        // Processes whose /proc entry vanished before the snapshot
        // could be lost if task event processing was delayed.
        // ─────────────────────────────────────────────────────────────

        // Step 7a: Open perf events on all CPUs with disabled=1.
        // Events start receiving immediately (disabled=0 + ENABLE in
        // open_events_on_cpus). Ring buffers accumulate events safely.
        let (all_perf_fds, per_node_data) = Self::open_events_only(&config, &topology, &use_attr)?;

        // Step 7b: Spawn the global Systop Writer thread.
        // The writer scans /proc to snapshot all existing processes.
        // While the snapshot runs, the kernel ring buffer accumulates
        // FORK/COMM/MMAP events for any newly created processes.
        // A snapshot_done EventFd is signaled once the snapshot and
        // kernel MMAP record are fully written and flushed.
        //
        // Each writer owns its own `.pmu` region (Systop Writer: task-event
        // region; Dict Writer: callchain dict region), so the former shared
        // `Arc<AtomicU64>` write-position counter has been retired. Each free
        // list allocates from its own local `u64`.

        // Build Dict Writer's callchain region over the bounded in-`.pmu`
        // callchain dict region. Metadata gets its own region in spawn_dict_writer.
        // `new_fixed_circular` disables the legacy monotonic
        // `madvised_up_to` watermark — the wrap-around cursor used by
        // `CircularDictAllocator` makes that watermark stop releasing
        // pages after the first lap. The chunk-level releaser attached
        // below in `spawn_dict_writer` drives `MADV_DONTNEED` instead.
        let mut dict_region = super::super::allocator::TaskEventRegion::new_fixed_circular(
            pmu_file.raw_fd(),
            pmu_file.layout().callchain_dict_region_offset,
            pmu_file.layout().callchain_dict_region_size,
        )
        .context("failed to map callchain dictionary")?;
        dict_region.set_prealloc_chunk(16 * 1024 * 1024);

        // v18: the on-disk callchain dict hashtable is gone. The shared
        // counting bloom is the sole dedup structure; on reuse it is
        // rebuilt by scanning the region.
        let (dict_initial_write_pos, dict_live_entries): (u64, u64) = if is_reused {
            crate::daemon::pmu::reuse::scan_callchain_dict_for_reuse(
                &pmu_file,
                shared.fp_bloom.as_ref(),
            )?
        } else {
            (0, 0)
        };

        if is_reused {
            let header = pmu_file.header();
            let n = header.num_numa_nodes as usize;
            let samples_total: u64 = header.stats_samples_per_numa[..n].iter().sum();
            log::info!(
                "reusing existing .pmu: pmu={} creation_timestamp_ns={} \
                 ring_head={:?} task_event_size={} dict_region_used_bytes={} samples_total={}",
                pmu_file.path().display(),
                header.creation_timestamp_ns,
                &header.ring_head[..n],
                header.task_event_size,
                dict_initial_write_pos,
                samples_total,
            );
        }

        // Reader-owned task rings: unbundle the freshly-opened
        // `task_ring` into per-CPU slots here (before the Systop
        // Writer starts). Each Reader takes its CPU's ring out of
        // `task_ring_per_cpu` when `spawn` lands in `start_pipelines`.
        shared.task_ring_per_cpu = task_ring.into_per_cpu().into_iter().map(Some).collect();
        log::info!(
            "Reader-owned task rings: migrated {} per-CPU fds to Reader slots",
            shared.task_ring_per_cpu.len(),
        );

        let snapshot_done = Arc::new(
            super::super::eventfd::EventFd::new()
                .context("failed to create snapshot_done eventfd")?,
        );
        let dict_writer_stats = Arc::new(super::callchain::DictThreadStats::new());
        let task_writer_handle = Self::spawn_task_writer(
            &config,
            &topology,
            &mut shared,
            pmu_file.path().to_path_buf(),
            Arc::clone(&snapshot_done),
            pmu_file.header().task_event_size,
            pmu_file.layout(),
            &pmu_file,
            Arc::clone(&dict_writer_stats),
            is_reused,
        )?;

        let mut task_writer = StartupThread {
            handle: Some(task_writer_handle),
            shutdown: Arc::clone(shared.shutdown_efd.as_ref().expect("task shutdown eventfd")),
        };

        // Step 7c: Spawn the Dict Writer thread (after Systop Writer, before readers).
        // Dict Writer handles callchain dictionary persistence via `memcpy` into
        // the embedded `.pmu` callchain dict region.
        let dict_shutdown_efd = Arc::new(
            super::super::eventfd::EventFd::new()
                .context("failed to create dict_writer shutdown eventfd")?,
        );
        let (dict_writer_handle, dict_writer_stats) = Self::spawn_dict_writer(
            &config,
            &topology,
            &mut shared,
            dict_region,
            dict_live_entries,
            Arc::clone(&dict_shutdown_efd),
            dict_initial_write_pos,
            Arc::clone(&dict_writer_stats),
        )?;

        let mut dict_writer = StartupThread {
            handle: Some(dict_writer_handle),
            shutdown: Arc::clone(&dict_shutdown_efd),
        };
        let sched_fds: Vec<RawFd> = per_node_data
            .iter()
            .flat_map(|n| n.sched_inputs.iter().flatten().flat_map(|s| s.fds()))
            .collect();

        // Step 7d: Wait for the snapshot to complete, then start reader
        // and data-writer threads. Events accumulated in the ring buffer
        // during the snapshot are drained by the readers, ensuring no
        // FORK/COMM is missed for processes created after ENABLE.
        snapshot_done.wait();
        log::info!("Snapshot done signal received, starting reader/writer pipelines");
        if timeline {
            let start = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)?
                .as_nanos() as u64;
            pmu_file.header_mut().timeline_start_ns = start;
            let header = pmu_file.mmap_header()?;
            unsafe {
                let ptr = header
                    .as_mut_ptr()
                    .add(std::mem::offset_of!(PmuFileHeader, timeline_start_ns))
                    as *mut u64;
                std::sync::atomic::AtomicU64::from_ptr(ptr)
                    .store(start, std::sync::atomic::Ordering::Release);
            }
        }

        let pipelines = Self::start_pipelines(
            &config,
            &topology,
            per_node_data,
            &pmu_file,
            &mut shared,
            Arc::clone(&timeline_stats),
        )?;

        // Step 7e: All Reader threads are now spawned and blocked in
        // `epoll_wait` on their respective sample fds. Flip every
        // sample event from `disabled=1` to enabled so the kernel
        // starts producing samples. This avoids the well-known
        // "ring fills before the reader exists" deadlock where the
        // kernel stops emitting samples (and EPOLLIN wakeups) as
        // soon as the 1 MiB per-CPU perf ring is full.
        //
        // Mirrors `perf record`'s `evlist__enable()` ordering:
        //   - open (disabled)
        //   - mmap
        //   - spawn reader threads
        //   - enable   ← you are here
        let sample_enable_failures = Self::enable_all_sample_events(
            &all_perf_fds
                .iter()
                .map(AsRawFd::as_raw_fd)
                .collect::<Vec<_>>(),
        );
        if timeline && sample_enable_failures > 0 {
            for fd in &all_perf_fds {
                unsafe {
                    perf_event_open_sys::ioctls::DISABLE(fd.as_raw_fd(), 0);
                }
            }
            for pipeline in &pipelines {
                if let Some(efd) = &pipeline.shutdown_efd {
                    efd.notify();
                }
            }
            bail!(
                "timeline: failed to enable {} sample CPU inputs",
                sample_enable_failures
            );
        }
        if let Some(failed) = sched_fds
            .iter()
            .find(|&&fd| unsafe { perf_event_open_sys::ioctls::ENABLE(fd, 0) } != 0)
        {
            for &fd in &sched_fds {
                unsafe {
                    perf_event_open_sys::ioctls::DISABLE(fd, 0);
                }
            }
            for fd in &all_perf_fds {
                unsafe {
                    perf_event_open_sys::ioctls::DISABLE(fd.as_raw_fd(), 0);
                }
            }
            for pipeline in &pipelines {
                if let Some(efd) = &pipeline.shutdown_efd {
                    efd.notify();
                }
            }
            bail!(
                "timeline: enabling fd {} failed: {}",
                failed,
                std::io::Error::last_os_error()
            );
        }

        log::info!(
            "PMU profiler initialized: {} NUMA node(s), {} total perf events",
            pipelines.len(),
            all_perf_fds.len(),
        );

        let total_readers: usize = pipelines.iter().map(|p| p.ring_handles.len()).sum();
        let breakdown: Vec<String> = pipelines
            .iter()
            .map(|p| format!("n{}={}", p.numa_node, p.ring_handles.len()))
            .collect();
        let reader_mode = config
            .pmu_config
            .as_ref()
            .map(|p| p.ring_reader_threads)
            .unwrap_or_default();
        log::info!(
            "PMU ring_reader_threads = {}, total readers = {} ({})",
            reader_mode.as_str(),
            total_readers,
            breakdown.join(", "),
        );

        Ok(Self {
            config,
            perf_fds: all_perf_fds,
            event_type: use_attr.type_,
            event_config: use_attr.config,
            stats: PmuStats::default(),
            current_file_created: Instant::now(),
            state: ProfilerState {
                pipelines,
                topology,
                task_writer_handle: task_writer.handle.take(),
                task_shutdown_efd: shared.shutdown_efd,
                dict_writer_handle: dict_writer.handle.take(),
                dict_writer_shutdown_efd: Some(dict_shutdown_efd),
                header_stats: shared.header_stats,
                _pmu_file: pmu_file,
                task_prepared_pushed: shared.task_prepared_pushed,
                task_prepared_dropped: shared.task_prepared_dropped,
                dict_writer_stats,
                timeline_stats,
                task_writer_wakeup_efd: shared
                    .task_writer_wakeup
                    .expect("task_writer_wakeup must be set"),
                dict_writer_wakeup_efd: shared
                    .dict_writer_wakeup
                    .expect("dict_writer_wakeup must be set"),
            },
        })
    }

    /// Step 1: Read kernel max_sample_rate and clamp freq/period accordingly.
    fn clamp_sample_params(config: &PmuProfileConfig) -> (u64, u64, bool) {
        let max_sample_rate = read_max_sample_rate();
        let min_period = if max_sample_rate > 0 {
            1_000_000_000u64.div_ceil(max_sample_rate)
        } else {
            100_000
        };
        let max_freq = if max_sample_rate > 0 {
            max_sample_rate
        } else {
            9999
        };

        let sample_freq = config.sample_freq.clamp(99, max_freq);
        let sample_period = config.sample_period.clamp(min_period, 1_000_000_000);
        let use_freq = config.use_freq;

        log::info!(
            "kernel perf_event_max_sample_rate={}, derived min_period={}, max_freq={}",
            max_sample_rate,
            min_period,
            max_freq
        );

        if !use_freq && sample_period <= min_period {
            log::warn!(
                "PMU period {} is at kernel minimum (max_sample_rate={}). \
                 This may generate excessive sampling interrupts. \
                 Consider using a larger period (e.g. 10000000 for ~300Hz @ 3GHz).",
                sample_period,
                max_sample_rate
            );
        }

        (sample_freq, sample_period, use_freq)
    }

    /// Step 2: Detect NUMA topology, filter by online CPUs and target_cpus.
    /// Returns the filtered topology and the full online CPU list.
    fn detect_topology(config: &PmuProfileConfig) -> Result<(NumaTopology, Vec<u32>)> {
        let topology = NumaTopology::detect()?;
        log::info!(
            "Detected {} NUMA node(s): {:?}",
            topology.num_nodes(),
            topology
                .nodes
                .iter()
                .map(|n| (n.node_id, n.cpus.len()))
                .collect::<Vec<_>>()
        );

        let online_cpus = get_online_cpus()?;
        let topology = topology.filter_cpus(&online_cpus);

        let topology = if !config.target_cpus.is_empty() {
            let filtered = topology.filter_cpus(&config.target_cpus);
            let total_target: usize = filtered.nodes.iter().map(|n| n.cpus.len()).sum();
            log::info!(
                "target_cpus filter applied: tracing {} CPUs across {} NUMA node(s)",
                total_target,
                filtered.num_nodes()
            );
            if total_target == 0 {
                anyhow::bail!(
                    "target_cpus filter resulted in 0 CPUs — check that the specified CPUs are online"
                );
            }
            filtered
        } else {
            topology
        };

        Ok((topology, online_cpus))
    }

    /// Step 3: Build perf_event_attr from config with DWARF, exclude, and wakeup flags.
    fn build_perf_attr(
        config: &PmuProfileConfig,
        use_freq: bool,
        sample_freq: u64,
        sample_period: u64,
    ) -> PerfEventAttr {
        let mut attr = if use_freq {
            new_hw_freq_attr(config.event_type, sample_freq, config.sample_type)
        } else {
            new_hw_period_attr(config.event_type, sample_period, config.sample_type)
        };

        if config.live_dwarf_unwind {
            attr.sample_regs_user = DWARF_REGS_MASK;
            attr.sample_stack_user = config.dwarf_stack_size;
            log::info!(
                "DWARF unwind enabled: sample_regs_user=0x{:x}, sample_stack_user={}",
                attr.sample_regs_user,
                config.dwarf_stack_size
            );
        }

        if config.exclude_idle {
            attr.set_exclude_idle(1);
            log::info!("exclude_idle=1: idle samples will be filtered by kernel");
        }

        if config.exclude_guest {
            attr.set_exclude_guest(1);
            log::info!("exclude_guest=1: guest/VM samples will be filtered by hardware");
        }
        if config.exclude_user {
            attr.set_exclude_user(1);
            log::info!("exclude_user=1: user-space samples will be filtered by kernel");
        }
        if config.exclude_kernel {
            attr.set_exclude_kernel(1);
            log::info!("exclude_kernel=1: kernel-space samples will be filtered by kernel");
        }
        if config.exclude_hv {
            attr.set_exclude_hv(1);
            log::info!("exclude_hv=1: hypervisor samples will be filtered by kernel");
        }
        if config.exclude_host {
            attr.set_exclude_host(1);
            log::info!("exclude_host=1: host samples will be filtered by hardware");
        }

        // Intentionally leave `wakeup_events == 0` and `watermark == 0`.
        //
        // This hands wakeup policy to the kernel's default fallback in
        // `kernel/events/ring_buffer.c::ring_buffer_init`, which sets
        //   `rb->watermark = perf_data_size(rb) / 2`
        // i.e. fire EPOLLIN whenever the ring accumulates ~half of its
        // mmap size in unread bytes. This is the same configuration
        // `perf record` uses (see tools/perf/util/evsel.c where
        // `attr->watermark = 0` and `attr->wakeup_events` is only set
        // for `--no-buffering`).
        //
        // Why not `wakeup_events`? The kernel's event-count wakeup path
        //   `if (++rb->events >= wakeup_events) rb->wakeup++`
        // only advances `rb->events` when the kernel successfully writes
        // a sample. If the ring fills up before the reader drains, the
        // kernel stops writing, `rb->events` freezes, and no further
        // EPOLLIN ever fires \u2014 a hard deadlock for the reader.
        //
        // The byte-distance watermark path is immune to that trap: it
        // only depends on `head - rb->wakeup` and is re-armed every time
        // the reader drains, so steady-state operation is self-healing.
        //
        // The reader's main loop is also structured as `drain-first,
        // then poll` (see reader.rs), so it is not actually reliant on
        // any kernel wakeup arriving \u2014 it will simply observe new
        // `data_head` values on its next drain pass. The kernel wakeup
        // merely prevents a CPU-spinning busy loop when the ring is
        // empty.
        log::info!(
            "sample fd wakeup: kernel default (watermark = mmap_size / 2); \
             reader uses drain-first loop for deadlock immunity"
        );

        attr
    }

    /// Step 4: Probe hardware PMU event on a test CPU. Falls back to software
    /// cpu-clock if hardware is unavailable. Handles exclude_idle and DWARF
    /// compatibility detection.
    fn probe_and_select_attr(
        config: &PmuProfileConfig,
        attr: PerfEventAttr,
        use_freq: bool,
        sample_freq: u64,
        sample_period: u64,
        online_cpus: &[u32],
    ) -> Result<PerfEventAttr> {
        // Helper: close test fds returned by a probe open
        let close_test_fds = |fds: Vec<RawFd>| {
            for fd in fds {
                unsafe {
                    libc::close(fd);
                }
            }
        };

        // Try the primary attr on the first online CPU
        match Self::open_events_on_cpus(&attr, &[online_cpus[0]], config.mmap_pages, &[]) {
            Ok((fds, _, _)) if !fds.is_empty() => {
                close_test_fds(fds);
                log::info!(
                    "Using hardware PMU event (type={}, config={}, mode={})",
                    attr.type_,
                    attr.config,
                    if use_freq { "freq" } else { "period" }
                );

                return Ok(attr);
            }
            _ => {}
        }

        // Primary open failed — try diagnosing the cause

        // Case A: exclude_idle might be unsupported
        if config.exclude_idle {
            let mut retry_attr = attr;
            retry_attr.set_exclude_idle(0);
            if let Ok((fds, _, _)) =
                Self::open_events_on_cpus(&retry_attr, &[online_cpus[0]], config.mmap_pages, &[])
                && !fds.is_empty()
            {
                close_test_fds(fds);
                log::warn!(
                    "Kernel does not support exclude_idle for this event type. \
                         Continuing without idle filtering."
                );
                return Ok(retry_attr);
            }
        }

        // Case B: DWARF flags might be unsupported
        if config.live_dwarf_unwind && !config.exclude_idle {
            let non_dwarf_type =
                config.sample_type & !(PERF_SAMPLE_REGS_USER | PERF_SAMPLE_STACK_USER);
            let test_attr = if use_freq {
                new_hw_freq_attr(config.event_type, sample_freq, non_dwarf_type)
            } else {
                new_hw_period_attr(config.event_type, sample_period, non_dwarf_type)
            };
            if let Ok((fds, _, _)) =
                Self::open_events_on_cpus(&test_attr, &[online_cpus[0]], config.mmap_pages, &[])
                && !fds.is_empty()
            {
                close_test_fds(fds);
                bail!(
                    "Kernel does not support PERF_SAMPLE_REGS_USER/PERF_SAMPLE_STACK_USER. \
                         Please set live_dwarf_unwind = false in your config file."
                );
            }
        }

        // All hardware probes failed — fall back to software cpu-clock
        Ok(Self::build_sw_fallback_attr(
            config,
            use_freq,
            sample_freq,
            sample_period,
        ))
    }

    /// Step 5: Create the `.pmu` output file.
    fn create_pmu_file(
        config: &PmuProfileConfig,
        use_attr: &PerfEventAttr,
        topology: &NumaTopology,
        use_freq: bool,
        sample_freq: u64,
        sample_period: u64,
    ) -> Result<PmuFile> {
        // Chunk size must be resolved before building the file layout so
        // the per-NUMA chunk-index region can be sized correctly. Falls
        // back to 1 MiB when no `PmuConfig` is attached (e.g. defaulted
        // benches). Saturating cast: operator-provided values are already
        // validated into a sensible KB range.
        let chunk_size_kb = config
            .pmu_config
            .as_ref()
            .map(|pmu_cfg| pmu_cfg.chunk_size_kb)
            .unwrap_or(16);

        let pid_max = crate::daemon::util::read_pid_max();
        let task_pid_generation_depth = config
            .pmu_config
            .as_ref()
            .map(|pmu_cfg| pmu_cfg.task_pid_generation_depth)
            .unwrap_or(crate::daemon::pmu::task_event_index::DEFAULT_PID_GENERATION_DEPTH)
            .max(1);
        let tei_max_records =
            crate::daemon::pmu::task_event_index::TaskEventIndex::records_capacity_from_pid_max(
                pid_max,
                task_pid_generation_depth,
            );
        // MMAP pool size comes solely from `[pmu].mmap_pool_mb`; when unset/0
        // it falls back to a fixed built-in default. It is NOT derived from
        // pid_max.
        let mmap_pool_bytes = config
            .pmu_config
            .as_ref()
            .map(|c| c.mmap_pool_bytes())
            .unwrap_or(crate::daemon::pmu::task_event_index::DEFAULT_MMAP_POOL_MB * 1024 * 1024);
        let tei_max_mmap = (mmap_pool_bytes / 64) as u32;
        log::info!(
            "[pmu] TaskEventIndex capacity: records={} (pid_max={}), mmap={} slots ({} MB pool)",
            tei_max_records,
            pid_max,
            tei_max_mmap,
            mmap_pool_bytes / 1024 / 1024,
        );
        let pmu_file_config = FileLayoutConfig {
            ring_buffer_size_mb: config.ring_buffer_size_mb,
            num_numa_nodes: topology.num_nodes() as u32,
            slot_region_prealloc_mb: Default::default(),
            chunk_size_kb,
            task_index_pid_ht_capacity: 0,
            task_index_max_records: tei_max_records,
            task_index_max_mmap: tei_max_mmap,
            task_index_generation_depth: task_pid_generation_depth,
            callchain_dict_region_mb: config.callchain_dict_region_mb,
            metadata_filename_ring_mb: config.metadata_filename_ring_mb,
            ..Default::default()
        };

        let mut pmu_header = PmuFileHeader::default();
        pmu_header.sample_type = use_attr.sample_type;
        pmu_header.event_type = use_attr.type_;
        pmu_header.event_config = use_attr.config;
        pmu_header.sample_freq = if use_freq { sample_freq } else { sample_period };
        if !use_freq {
            pmu_header.flags |= PMU_FLAG_PERIOD_MODE;
        }
        // Persist the ring-buffer chunk size so `daemon status` and
        // `systop convert` can walk each per-NUMA chunk without
        // re-reading `config.toml`.
        pmu_header.chunk_size_kb = chunk_size_kb.min(u32::MAX as u64) as u32;

        // Capture CLOCK_MONOTONIC + CLOCK_REALTIME atomically so the
        // per-sample tick↔wall translation and file identity share the
        // same reference.
        let (mono_ns, real_ns) = {
            let mut mono = libc::timespec {
                tv_sec: 0,
                tv_nsec: 0,
            };
            let mut real = libc::timespec {
                tv_sec: 0,
                tv_nsec: 0,
            };
            unsafe {
                libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut mono);
                libc::clock_gettime(libc::CLOCK_REALTIME, &mut real);
            }
            let mono_ns = mono.tv_sec as u64 * 1_000_000_000 + mono.tv_nsec as u64;
            let real_ns = real.tv_sec as u64 * 1_000_000_000 + real.tv_nsec as u64;
            (mono_ns, real_ns)
        };
        pmu_header.realtime_offset_ns = real_ns.wrapping_sub(mono_ns);
        pmu_header.creation_timestamp_ns = real_ns;
        log::info!(
            "realtime_offset_ns={} (CLOCK_REALTIME - CLOCK_MONOTONIC)",
            pmu_header.realtime_offset_ns
        );

        let pmu_path = std::path::Path::new(&config.output_path).to_path_buf();
        let pmu_file = PmuFile::create(&pmu_path, &pmu_file_config, &pmu_header)
            .context("failed to create .pmu file")?;
        log::info!(
            ".pmu created: path={} creation_timestamp_ns={}",
            pmu_file.path().display(),
            real_ns,
        );

        Ok(pmu_file)
    }

    /// Step 6: Create all shared resources needed by writer and pipeline threads.
    fn create_shared_resources(
        pmu_file: &PmuFile,
        config: &PmuProfileConfig,
    ) -> Result<SharedResources> {
        let header_stats_mmap = pmu_file
            .mmap_header()
            .context("failed to mmap header for HeaderStatsWriter")?;
        let header_stats = Arc::new(HeaderStatsWriter::new(header_stats_mmap));

        // Callchain dict-write queue. Bounded (not unbounded): under
        // Dict Writer backpressure a full queue drops the request instead
        // of growing without limit and exhausting the `disallow_os_alloc`
        // arena. Reader-side `push` returns `Err(PushError::Full(..))`
        // on full, which `handle_dict_lookup` counts and drops — the
        // fingerprint stays absent in the Bloom filter, so it is retried
        // on the next sample rather than permanently lost.
        let dict_queue_cap = config
            .pmu_config
            .as_ref()
            .map(|c| c.dict_queue_capacity_per_cpu)
            .unwrap_or(super::ring::DICT_QUEUE_CAPACITY_PER_CPU)
            .saturating_mul(get_online_cpus().map(|c| c.len()).unwrap_or(0).max(1))
            .max(1);
        let task_channel: Arc<concurrent_queue::ConcurrentQueue<DictWriteRequest>> =
            Arc::new(concurrent_queue::ConcurrentQueue::bounded(dict_queue_cap));

        // Size the counting Bloom filter to the configured callchain dict
        // region so its capacity tracks the number of entries the region can
        // physically hold. The fingerprint→offset hash table now lives in the
        // dict writer's private memory, so the Bloom filter is the only
        // structure shared with Reader threads.
        let region_bytes = pmu_file.layout().callchain_dict_region_size;
        let fp_bloom = Arc::new(CountingBloomFilter::for_region(region_bytes));
        log::info!(
            "CountingBloomFilter allocated: region_bytes={}, slots={}, num_hashes={}, bytes={}",
            region_bytes,
            fp_bloom.num_slots(),
            fp_bloom.num_hashes(),
            fp_bloom.capacity_bytes(),
        );

        // One eventfd per consumer thread — Systop Writer and Dict
        // Writer now have fully independent wake channels so the
        // `daemon status` counters (`wake=` in each thread's slice
        // accounting) accurately reflect *who* was actually
        // notified, and so Reader-side notify code can target the
        // right listener without collateral wakes.
        let make_efd = |label: &str| -> Option<Arc<super::super::eventfd::EventFd>> {
            match super::super::eventfd::EventFd::new() {
                Ok(efd) => Some(Arc::new(efd)),
                Err(e) => {
                    log::error!("Failed to create {} eventfd: {}", label, e);
                    None
                }
            }
        };
        let task_writer_wakeup = make_efd("task-writer wakeup");
        let dict_writer_wakeup = make_efd("dict-writer wakeup");

        let shutdown_efd: Option<Arc<super::super::eventfd::EventFd>> =
            match super::super::eventfd::EventFd::new() {
                Ok(efd) => Some(Arc::new(efd)),
                Err(e) => {
                    log::error!("Failed to create systop shutdown eventfd: {}", e);
                    None
                }
            };

        // raw_event_region (flat 64 B slots) has been removed: task_event_size is
        // now 0 and the region is replaced by TaskEventIndex.  No mmap needed.

        // Pre-allocate the shared bounded prepared queue + shared
        // bounded aux queue. Queues are owned by `Arc`; a clone lands in
        // each Reader's `RingThreadArgs`, and a flat-index view stays
        // here for the Systop Writer to drain.
        // The prepared / aux queues are single shared instances sized
        // `per_cpu * nproc`, where `per_cpu` comes from
        // `task_queue_capacity_per_cpu` in `[pmu]` (unset falls back to
        // the built-in default).
        //
        // NOTE: the multiplier is the number of ONLINE CPUs (`nproc`),
        // NOT `reader_count`. Task events (fork/exit/comm/mmap) are
        // captured on every CPU regardless of `target_cpus`, so the
        // handoff pressure scales with total cores, not the traced subset.
        let queue_per_cpu = config
            .pmu_config
            .as_ref()
            .map(|c| c.task_queue_capacity_per_cpu)
            .unwrap_or(super::ring::TASK_QUEUE_CAPACITY_PER_CPU);
        let nproc = get_online_cpus().map(|c| c.len()).unwrap_or(0).max(1);
        let queue_cap = queue_per_cpu.saturating_mul(nproc).max(1);
        let prepared_queue = Arc::new(concurrent_queue::ConcurrentQueue::bounded(queue_cap));
        let mmap_aux_queue = Arc::new(concurrent_queue::ConcurrentQueue::bounded(queue_cap));
        let task_prepared_pushed = Arc::new(std::sync::atomic::AtomicU64::new(0));
        let task_prepared_dropped = Arc::new(std::sync::atomic::AtomicU64::new(0));

        Ok(SharedResources {
            header_stats,
            task_channel,
            fp_bloom,
            task_writer_wakeup,
            dict_writer_wakeup,
            shutdown_efd,
            task_event_index: None,
            prepared_queue,
            mmap_aux_queue,
            task_prepared_pushed,
            task_prepared_dropped,
            task_ring_per_cpu: Vec::new(),
        })
    }

    /// Step 7: Spawn the global Systop Writer thread.
    fn spawn_task_writer(
        config: &PmuProfileConfig,
        topology: &NumaTopology,
        shared: &mut SharedResources,
        pmu_file_path: std::path::PathBuf,
        snapshot_done: Arc<super::super::eventfd::EventFd>,
        initial_task_event_write_pos: u64,
        pmu_layout: &super::pmu_file::FileLayout,
        pmu_file: &PmuFile,
        metadata_stats: Arc<super::callchain::DictThreadStats>,
        // `true` when reusing an existing `.pmu` file: the task-record array
        // already holds prior-run records that must be recovered, not wiped.
        reused: bool,
    ) -> Result<ThreadHandle<()>> {
        use super::super::allocator::{MetadataRingAllocator, TaskEventRegion};
        use super::mmap2::MetadataDict;
        use crate::daemon::pmu::task_event_index::{SharedTaskEventIndex, TaskEventIndex};

        // raw_event_region field has been removed from SharedResources; nothing to take.
        let _ = initial_task_event_write_pos; // no longer needed

        anyhow::ensure!(
            pmu_layout.task_index_max_records > 0,
            "TaskEventIndex requires nonzero record capacity"
        );
        let records = pmu_file
            .mmap_region(
                pmu_layout.task_index_records_offset,
                pmu_layout.task_index_records_size,
            )
            .context("failed to map TaskEventIndex records")?;
        let mmap = if pmu_layout.task_index_max_mmap > 0 {
            Some(Arc::new(
                crate::daemon::writer::MmapRingWriter::open(
                    &pmu_file_path,
                    pmu_layout.task_index_mmap_offset,
                    pmu_layout.task_index_mmap_size,
                )
                .context("failed to map TaskEventIndex mmap pool")?,
            ))
        } else {
            None
        };
        let task_event_index = unsafe {
            TaskEventIndex::init_mapped(
                records,
                pmu_layout.task_index_max_records,
                mmap,
                pmu_layout.task_index_max_mmap,
                pmu_layout.task_index_generation_depth,
                reused,
                pmu_file.header().task_mmap_write_pos,
            )?
        };
        log::info!(
            "[task] TaskEventIndex initialized: max_records={}, depth={}, max_mmap={}",
            pmu_layout.task_index_max_records,
            pmu_layout.task_index_generation_depth,
            pmu_layout.task_index_max_mmap,
        );
        // Reader-owned task rings are the only supported topology:
        // `PmuProfiler::init` moved the per-CPU fds into
        // `shared.task_ring_per_cpu` before we got here. The Systop
        // Writer no longer owns a `TaskRing` — it consumes task
        // events through the per-Reader `prepared_queues` only.
        let systop_writer_stats = Arc::new(TaskThreadStats::new());
        let task_event_index = SharedTaskEventIndex::new(task_event_index);
        shared.task_event_index = Some(Arc::clone(&task_event_index));
        let metadata_filename_region = TaskEventRegion::new_fixed(
            pmu_file.raw_fd(),
            pmu_file.layout().metadata_filename_region_offset,
            pmu_file.layout().metadata_filename_region_size,
        )
        .context("failed to map metadata filename dictionary")?;
        let filename_ring = MetadataRingAllocator::new(
            pmu_file.layout().metadata_filename_region_size,
            pmu_file.header().metadata_filename_write_pos,
        );
        let metadata_dict = MetadataDict::new(metadata_filename_region, filename_ring);

        let systop_writer_args = TaskThreadArgs {
            stats: Arc::clone(&systop_writer_stats),
            shutdown_efd: shared.shutdown_efd.clone(),
            header_stats: Arc::clone(&shared.header_stats),
            task_yield_budget: config.task_yield_budget,
            snapshot_done: Some(snapshot_done),
            metadata_dict,
            metadata_stats,
            // Reader → Systop Writer wake channel: Readers notify this
            // fd when they push `PreparedTaskEvent`s. Monitored by
            // this thread's `WriterWaker`.
            task_writer_wakeup_efd: shared
                .task_writer_wakeup
                .clone()
                .expect("task_writer_wakeup eventfd must be set before spawn_task_writer"),
            prepared_queue: Arc::clone(&shared.prepared_queue),
            mmap_aux_queue: Arc::clone(&shared.mmap_aux_queue),
            task_event_index,
        };

        let node0_cpus: Vec<u32> = topology
            .nodes
            .first()
            .map(|n| n.cpus.clone())
            .unwrap_or_default();

        spawn_on_cpus(
            "pmu-task",
            &node0_cpus,
            topology.nodes.first().map(|n| n.node_id).unwrap_or(0),
            DEFAULT_STACK_SIZE,
            move || {
                if let Err(e) = task_thread_main(systop_writer_args) {
                    log::error!("Systop writer thread failed: {}", e);
                }
            },
        )
        .context("failed to spawn systop writer thread")
    }

    /// Spawn the Dict Writer thread.
    ///
    /// The Dict Writer consumes callchain `DictWriteRequest` messages
    /// from `task_channel` and persists them via `memcpy` into the
    /// in-`.pmu` callchain dict region.
    fn spawn_dict_writer(
        config: &PmuProfileConfig,
        topology: &NumaTopology,
        shared: &mut SharedResources,
        dict_region: super::super::allocator::TaskEventRegion,
        live_entries: u64,
        dict_shutdown_efd: Arc<super::super::eventfd::EventFd>,
        initial_write_pos: u64,
        dict_stats: Arc<super::callchain::DictThreadStats>,
    ) -> Result<(ThreadHandle<()>, Arc<super::callchain::DictThreadStats>)> {
        use super::super::allocator::CircularDictAllocator;
        use super::callchain::{DictThreadArgs, dict_thread_main};

        let region_size = dict_region.size() as u64;
        let dict_args = DictThreadArgs {
            task_channel: Arc::clone(&shared.task_channel),
            fp_bloom: Arc::clone(&shared.fp_bloom),
            dict_region,
            circular_alloc: CircularDictAllocator::new(region_size, initial_write_pos)
                .with_chunk_releaser(super::super::allocator::CALLCHAIN_DICT_DONTNEED_CHUNK_BYTES),
            wakeup_efd: shared
                .dict_writer_wakeup
                .clone()
                .expect("dict_writer_wakeup eventfd must be set before spawn_dict_writer"),
            shutdown_efd: Some(Arc::clone(&dict_shutdown_efd)),
            stats: Arc::clone(&dict_stats),
            header_stats: Arc::clone(&shared.header_stats),
            yield_budget: config.dict_yield_budget,
            live_entries,
        };

        let node0_cpus: Vec<u32> = topology
            .nodes
            .first()
            .map(|n| n.cpus.clone())
            .unwrap_or_default();

        let handle = spawn_on_cpus(
            "pmu-dict",
            &node0_cpus,
            topology.nodes.first().map(|n| n.node_id).unwrap_or(0),
            DEFAULT_STACK_SIZE,
            move || {
                if let Err(e) = dict_thread_main(dict_args) {
                    log::error!("Dict writer thread failed: {}", e);
                }
            },
        )
        .context("failed to spawn dict writer thread")?;
        Ok((handle, dict_stats))
    }

    /// Step 7a: Open perf events on all NUMA nodes WITHOUT starting any
    /// reader or writer threads. Returns the raw fds (for cleanup on drop)
    /// and per-node data needed to start pipelines later.
    fn open_events_only(
        config: &PmuProfileConfig,
        topology: &NumaTopology,
        use_attr: &PerfEventAttr,
    ) -> Result<(Vec<OwnedFd>, Vec<PerNodeOpenData>)> {
        let mut all_perf_fds: Vec<OwnedFd> = Vec::new();
        let timeline = false;
        let mut per_node: Vec<PerNodeOpenData> = Vec::new();

        // Force `disabled=1` for the sample-fd open path: the kernel
        // must NOT start emitting samples until every Reader thread has
        // been spawned and is blocked in `epoll_wait` ready to drain.
        //
        // Before this deferred-enable design, events came up live the
        // moment `open_perf_event` returned, and the ~hundreds-of-ms
        // window between "event enabled" and "reader spawned" was
        // enough — especially under load — to completely fill the
        // 1 MiB per-CPU perf ring buffer. Once a ring is full the
        // kernel silently stops writing *and* stops firing EPOLLIN
        // wakeups, stranding the per-CPU reader in `epoll_wait`
        // forever because "no new wakeup_events since the last tail
        // update" is the edge-triggered readable condition.
        //
        // The fix: open with `disabled=1`, then call
        // `enable_all_sample_events` from the main init path after the
        // reader pipelines are up. This mirrors `perf record`'s
        // `evlist__enable()` ordering.
        let mut attr_disabled = *use_attr;
        attr_disabled.set_disabled(1);

        for node in &topology.nodes {
            let node_cpus: Vec<u32> = node.cpus.clone();

            let (fds, ring_buffers, _tails) = Self::open_events_on_cpus(
                &attr_disabled,
                &node_cpus,
                config.mmap_pages,
                &config.target_pids,
            )?;

            let owned_fds: Vec<OwnedFd> = fds
                .iter()
                .map(|&fd| unsafe { OwnedFd::from_raw_fd(fd) })
                .collect();
            if timeline {
                anyhow::ensure!(
                    fds.len() == node_cpus.len(),
                    "timeline requires a sample reader on every CPU of NUMA {}",
                    node.node_id
                );
            }
            if fds.is_empty() {
                log::error!(
                    "No perf events opened on NUMA node {}, skipping",
                    node.node_id
                );
                continue;
            }

            log::info!(
                "NUMA node {}: opened {} perf events on {} CPUs (readers deferred)",
                node.node_id,
                fds.len(),
                node_cpus.len()
            );

            all_perf_fds.extend(owned_fds);
            let sched_inputs = node_cpus
                .iter()
                .map(|&cpu| {
                    if timeline {
                        crate::daemon::pmu::sched::SchedInput::open(cpu, config).map(Some)
                    } else {
                        Ok(None)
                    }
                })
                .collect::<Result<Vec<_>>>()?;

            per_node.push(PerNodeOpenData {
                node_id: node.node_id,
                cpus: node_cpus,
                fds,
                ring_buffers,
                sched_inputs,
            });
        }

        if per_node.is_empty() {
            anyhow::bail!("Failed to open perf events on any NUMA node");
        }

        Ok((all_perf_fds, per_node))
    }

    /// Step 7e: Enable every sample perf fd after all Reader threads
    /// have been spawned.
    ///
    /// Matches `perf record`'s `evlist__enable()` semantics: events stay
    /// `disabled` from `perf_event_open` through mmap, reader spawn, and
    /// pipeline wiring, then are flipped live in one batch so the first
    /// sample can't possibly arrive before its reader is parked in
    /// `epoll_wait`. Prevents the "ring fills during startup window,
    /// kernel stops emitting, reader blocked forever" deadlock observed
    /// under high-sample-rate loads (stress-ng at period=100000).
    ///
    /// Uses `PERF_EVENT_IOC_ENABLE` (no group-leader flag) because every
    /// sample fd in systop is its own independent event \u2014 there is no
    /// event group to enable atomically.
    ///
    /// Errors are logged but not propagated: a single failed ioctl
    /// leaves one CPU unsampled, which is preferable to tearing down
    /// the entire pipeline during startup.
    fn enable_all_sample_events(perf_fds: &[RawFd]) -> usize {
        let mut ok = 0usize;
        let mut failed = 0usize;
        for &fd in perf_fds {
            // SAFETY: `fd` was obtained from `perf_event_open` in
            // `open_events_on_cpus` and is still owned by the profiler
            // (closed only on shutdown via the stored handles).
            let rc = unsafe { perf_event_open_sys::ioctls::ENABLE(fd, 0) };
            if rc == 0 {
                ok += 1;
            } else {
                failed += 1;
                log::error!(
                    "PERF_EVENT_IOC_ENABLE failed for fd {}: {}",
                    fd,
                    std::io::Error::last_os_error()
                );
            }
        }
        log::info!(
            "Enabled {} sample perf events ({} failed); kernel sampling is now live",
            ok,
            failed,
        );
        failed
    }

    /// Step 7c: Start per-NUMA pipelines (reader + data-writer threads)
    /// using the perf fds and ring buffers opened in Step 7a.
    fn start_pipelines(
        config: &PmuProfileConfig,
        _: &NumaTopology,
        per_node_data: Vec<PerNodeOpenData>,
        pmu_file: &PmuFile,
        shared: &mut SharedResources,
        timeline_stats: Arc<crate::daemon::pmu::sched::TimelineStats>,
    ) -> Result<Vec<NumaPipeline>> {
        let mut pipelines: Vec<NumaPipeline> = Vec::new();

        // Drain the Reader-owned per-CPU task rings up-front so the
        // inner loop can `take()` each slot without holding a mutable
        // borrow on the full `SharedResources`.
        let mut shared_task_rings: std::collections::HashMap<u32, TaskRingCpu> =
            std::mem::take(&mut shared.task_ring_per_cpu)
                .into_iter()
                .flatten()
                .map(|ring| (ring.cpu, ring))
                .collect();

        for data in per_node_data {
            let task_ring_slice: Vec<TaskRingCpu> = data
                .cpus
                .iter()
                .take(data.ring_buffers.len())
                .map(|cpu| {
                    shared_task_rings
                        .remove(cpu)
                        .expect("task ring missing for reader CPU")
                })
                .collect();

            let pipeline = NumaPipeline::start(
                data.node_id,
                data.cpus,
                data.ring_buffers,
                data.fds,
                config,
                pmu_file,
                Arc::clone(&shared.task_channel),
                Arc::clone(&shared.fp_bloom),
                shared.task_writer_wakeup.clone(),
                shared.dict_writer_wakeup.clone(),
                Arc::clone(&shared.header_stats),
                Arc::clone(
                    shared
                        .task_event_index
                        .as_ref()
                        .expect("task_event_index must be initialized before pipelines start"),
                ),
                Arc::clone(&shared.prepared_queue),
                Arc::clone(&shared.mmap_aux_queue),
                Arc::clone(&shared.task_prepared_pushed),
                Arc::clone(&shared.task_prepared_dropped),
                task_ring_slice,
                data.sched_inputs,
                Arc::clone(&timeline_stats),
                config
                    .pmu_config
                    .as_ref()
                    .map(|p| p.ring_reader_threads)
                    .unwrap_or_default(),
            )
            .inspect_err(|_e| {
                for pipeline in &pipelines {
                    if let Some(efd) = &pipeline.shutdown_efd {
                        efd.notify();
                    }
                }
            })?;

            pipelines.push(pipeline);
        }

        if pipelines.is_empty() {
            anyhow::bail!("Failed to create any NUMA pipeline");
        }

        Ok(pipelines)
    }

    /// Build a software fallback perf_event_attr (cpu-clock) when hardware PMU is unavailable.
    /// Applies DWARF and exclude_idle flags as appropriate.
    fn build_sw_fallback_attr(
        config: &PmuProfileConfig,
        use_freq: bool,
        sample_freq: u64,
        sample_period: u64,
    ) -> PerfEventAttr {
        log::warn!("Hardware PMU not available, falling back to software cpu-clock");
        let mut sw_attr = if use_freq {
            new_sw_freq_attr(PERF_COUNT_SW_CPU_CLOCK, sample_freq, config.sample_type)
        } else {
            new_sw_period_attr(PERF_COUNT_SW_CPU_CLOCK, sample_period, config.sample_type)
        };
        // Apply DWARF fields to software fallback attr too
        if config.live_dwarf_unwind {
            sw_attr.sample_regs_user = DWARF_REGS_MASK;
            sw_attr.sample_stack_user = config.dwarf_stack_size;
        }
        // Apply exclude_idle to software fallback attr too
        if config.exclude_idle {
            sw_attr.set_exclude_idle(1);
        }
        // Apply exclude_guest to software fallback attr too
        if config.exclude_guest {
            sw_attr.set_exclude_guest(1);
        }
        if config.exclude_user {
            sw_attr.set_exclude_user(1);
        }
        if config.exclude_kernel {
            sw_attr.set_exclude_kernel(1);
        }
        if config.exclude_hv {
            sw_attr.set_exclude_hv(1);
        }
        if config.exclude_host {
            sw_attr.set_exclude_host(1);
        }
        sw_attr
    }

    /// Open perf events on all specified CPUs, returning fds and ring buffers
    /// for CPUs where events were successfully opened.
    ///
    /// When `target_pids` is non-empty, opens one event per (pid, cpu) pair.
    /// When `target_pids` is empty, opens one event per CPU for all processes (pid=-1).
    pub(crate) fn open_events_on_cpus(
        attr: &PerfEventAttr,
        cpus: &[u32],
        mmap_pages: u32,
        target_pids: &[i32],
    ) -> Result<(Vec<RawFd>, Vec<MmapRingBuffer>, Vec<u64>)> {
        let mut perf_fds = Vec::with_capacity(cpus.len());
        let mut ring_buffers = Vec::with_capacity(cpus.len());
        let mut tails = Vec::with_capacity(cpus.len());

        if target_pids.is_empty() {
            // System-wide: one event per CPU, all processes
            for &cpu in cpus {
                match open_perf_event(attr, -1, cpu as i32) {
                    Ok(fd) => match MmapRingBuffer::new(fd, mmap_pages) {
                        Ok(rb) => {
                            perf_fds.push(fd);
                            ring_buffers.push(rb);
                            tails.push(0);
                        }
                        Err(e) => {
                            log::error!("Failed to mmap ring buffer for CPU {}: {}", cpu, e);
                            unsafe {
                                libc::close(fd);
                            }
                        }
                    },
                    Err(e) => {
                        log::error!("Failed to open perf event on CPU {}: {}", cpu, e);
                    }
                }
            }
        } else {
            // Per-PID mode: one event per (pid, cpu) pair
            for &cpu in cpus {
                for &pid in target_pids {
                    match open_perf_event(attr, pid, cpu as i32) {
                        Ok(fd) => {
                            match MmapRingBuffer::new(fd, mmap_pages) {
                                Ok(rb) => {
                                    // See the system-wide branch: ENABLE
                                    // is deferred to
                                    // `enable_all_sample_events`.
                                    perf_fds.push(fd);
                                    ring_buffers.push(rb);
                                    tails.push(0);
                                }
                                Err(e) => {
                                    log::error!(
                                        "Failed to mmap ring buffer for PID {} CPU {}: {}",
                                        pid,
                                        cpu,
                                        e
                                    );
                                    unsafe {
                                        libc::close(fd);
                                    }
                                }
                            }
                        }
                        Err(e) => {
                            log::error!(
                                "Failed to open perf event for PID {} on CPU {}: {}",
                                pid,
                                cpu,
                                e
                            );
                        }
                    }
                }
            }
        }

        Ok((perf_fds, ring_buffers, tails))
    }

    /// Drain is a no-op — reader/writer threads handle everything.
    /// Kept for compatibility with CollectTask::collect().
    pub fn drain_and_write(&mut self) -> Result<u64> {
        // Pipeline mode: reader threads handle drain automatically
        Ok(0)
    }

    /// Write initial COMM and MMAP records — handled by writer threads.
    pub fn write_process_metadata(&mut self) -> Result<()> {
        // Pipeline mode: writer threads handle process metadata at startup
        Ok(())
    }

    /// Get profiling statistics
    pub fn stats(&self) -> &PmuStats {
        &self.stats
    }

    /// Get total samples processed from the mmap'd header (real-time, zero-cost).
    /// Sums per-NUMA counters atomically.
    pub fn total_samples_read(&self) -> u64 {
        let num_nodes = self.state.topology.num_nodes();
        let mut total = 0u64;
        for i in 0..num_nodes {
            total += self.state.header_stats.load_samples_per_numa(i);
        }
        total
    }

    // NOTE: maybe_rotate_by_time, generate_pmu_file_path, cleanup_expired_pmu_files
    // are removed — the new architecture uses a single fixed-size file with
    // ring-buffer overwrite, no rotation needed.

    /// Wake both the task writer and dict writer threads so they pick up
    /// the convert clone request flags.
    pub fn wake_for_convert_clone(&self) {
        self.state.task_writer_wakeup_efd.notify();
        self.state.dict_writer_wakeup_efd.notify();
    }
}

impl Drop for PmuProfiler {
    fn drop(&mut self) {
        let ProfilerState {
            pipelines,
            topology,
            task_writer_handle,
            task_shutdown_efd,
            dict_writer_handle,
            dict_writer_shutdown_efd,
            header_stats,
            ..
        } = &mut self.state;

        // 1. Wake up reader threads blocked on epoll via shutdown eventfd.
        for pipeline in pipelines.iter() {
            if let Some(ref efd) = pipeline.shutdown_efd {
                efd.notify();
            }
        }

        // 2. Wait a bit for readers to flush final batches to channel
        std::thread::sleep(std::time::Duration::from_millis(10));

        // 3. Join reader handles first (they produce data)
        for pipeline in pipelines.iter_mut() {
            for handle in pipeline.ring_handles.drain(..) {
                let _ = handle.join();
            }
        }

        // 4. (Removed) Data Writer threads no longer exist after the
        // Reader-writes-ring refactor \u2014 Readers commit samples directly
        // to the mmap ring, and Step 3 above already joined them.

        // 4b. Join Dict Writer (must drain task_channel before Systop Writer exits)
        if let Some(efd) = dict_writer_shutdown_efd {
            efd.notify();
        }
        if let Some(handle) = dict_writer_handle.take() {
            let _ = handle.join();
        }

        // 4c. Join global Systop Writer (after Dict Writer has drained the channel)
        if let Some(efd) = task_shutdown_efd {
            efd.notify();
        }
        if let Some(handle) = task_writer_handle.take() {
            let _ = handle.join();
        }

        // 6. Close perf event fds (not owned by pipeline threads)
        for fd in &self.perf_fds {
            unsafe {
                perf_event_open_sys::ioctls::DISABLE(fd.as_raw_fd(), 0);
            }
        }
        self.perf_fds.clear();

        // 7. Log aggregate stats from mmap'd header
        let total_processed: u64 = (0..topology.num_nodes())
            .map(|i| header_stats.load_samples_per_numa(i))
            .sum();
        let total_dropped = unsafe {
            header_stats.atomic_load(std::mem::offset_of!(
                super::pmu_file::PmuFileHeader,
                stats_dropped
            ))
        };
        log::info!(
            "PMU profiler stopped ({} nodes): total_processed={}, total_dropped={}",
            topology.num_nodes(),
            total_processed,
            total_dropped
        );
    }
}

// ---- Helper functions ----

/// Convert event name string to perf hardware event config value
pub fn event_name_to_config(name: &str) -> u64 {
    match name.to_lowercase().as_str() {
        "cycles" | "cpu-cycles" => PERF_COUNT_HW_CPU_CYCLES,
        "instructions" => PERF_COUNT_HW_INSTRUCTIONS,
        "cache-misses" => PERF_COUNT_HW_CACHE_MISSES,
        "branch-misses" => PERF_COUNT_HW_BRANCH_MISSES,
        _ => {
            log::warn!("Unknown event '{}', defaulting to cycles", name);
            PERF_COUNT_HW_CPU_CYCLES
        }
    }
}

/// Open a perf event on a specific CPU for a specific PID.
///
/// - `pid = -1`: all processes (system-wide)
/// - `pid >= 0`: specific process
/// - `cpu >= 0`: specific CPU
/// - `cpu = -1`: all CPUs (only valid when pid >= 0)
fn open_perf_event(attr: &PerfEventAttr, pid: i32, cpu: i32) -> Result<RawFd> {
    use perf_event_open_sys as sys;

    let fd = unsafe {
        sys::perf_event_open(
            attr as *const PerfEventAttr as *mut PerfEventAttr,
            pid,   // pid: -1 = all processes, >=0 = specific PID
            cpu,   // cpu: -1 = all CPUs, >=0 = specific CPU
            -1i32, // group_fd
            0,     // flags
        )
    };

    if fd < 0 {
        if pid >= 0 {
            bail!(
                "perf_event_open failed for PID {} on CPU {}: {}",
                pid,
                cpu,
                std::io::Error::last_os_error()
            );
        } else {
            bail!(
                "perf_event_open failed on CPU {}: {}",
                cpu,
                std::io::Error::last_os_error()
            );
        }
    }

    Ok(fd as RawFd)
}

// ============================================================================
// Task-event tracking ring (V2 architecture)
// ============================================================================

/// Ring buffer size (in 4 KiB pages) for **each** per-CPU task-tracking fd.
///
/// 64 pages × 4 KiB = **256 KiB per CPU**. Task events are tiny (32-96 bytes
/// each); at 256 KiB each ring holds ~3-4 K events — large enough that the
/// Systop Writer can accumulate a meaningful watermark before being woken
/// (see `wakeup_watermark` in `new_task_tracking_attr`) without any risk of
/// dropping records even during startup-time MMAP storms or kernel module
/// loads.
///
/// Must be a power of two (perf ABI).
///
/// ## Why 256 KiB?
///
/// - 64 KiB (previous default) was the "minimum-loss" sweet spot at 4 KiB
///   watermark = ~60 events per wake. With the new watermark-driven
///   architecture we want far fewer wakes (to make the Writer's idle CPU
///   essentially zero) so the ring needs more headroom per wake.
/// - 256 KiB gives the kernel room to buffer an entire `exec` MMAP
///   storm (50+ shared libraries × ~100 bytes ≈ 5 KiB) plus concurrent
///   fork/exit traffic from every other CPU for the wake interval.
/// - Larger (e.g. 1 MiB): wastes memory on idle cores. Kernel 5.x does
///   NOT allow sharing a single ring across fds with different `cpu`
///   values (`PERF_EVENT_IOC_SET_OUTPUT` returns EINVAL, and `perf record
///   -a` itself opens N per-CPU rings for the same reason), so per-CPU
///   ring size is the only knob.
///
/// Total memory cost scales linearly with online CPU count:
///   2 CPUs → 512 KiB, 16 CPUs → 4 MiB, 208 CPUs → 52 MiB.
///
/// Overflow safety: the `task_events_lost` counter reports any
/// `PERF_RECORD_LOST` records the kernel had to emit due to ring overflow.
/// Non-zero values in production should be the signal to raise this
/// constant (or to lower `wakeup_watermark` so the Writer wakes sooner).
pub(crate) const TASK_RING_MMAP_PAGES: u32 = 64;

/// A single per-CPU task-event fd + its own mmap ring buffer.
pub(crate) struct TaskRingCpu {
    cpu: u32,
    fd: RawFd,
    ring: MmapRingBuffer,
}

impl Drop for TaskRingCpu {
    fn drop(&mut self) {
        if self.fd >= 0 {
            unsafe {
                libc::close(self.fd);
            }
        }
    }
}

/// The collection of per-CPU task-event fds + ring buffers.
///
/// Opened **once** in `PmuProfiler::init()` before the /proc snapshot so that
/// the kernel starts accumulating FORK/EXIT/COMM/MMAP events before
/// any sample fd is created. Ownership is transferred to the Systop Writer
/// thread, which drains every ring buffer on each wake cycle.
///
/// ## Architecture: per-CPU DUMMY fds, per-CPU rings
///
/// The kernel rejects `perf_event_open(pid=-1, cpu=-1)` with EINVAL, and
/// `PERF_EVENT_IOC_SET_OUTPUT` across CPUs has proven unreliable in
/// practice (rejects many attr combinations with EINVAL). We therefore use
/// the simplest robust design: one fd + one ring buffer per CPU, giving
/// the Systop Writer a uniform drain loop. Memory cost is bounded and
/// controlled by `TASK_RING_MMAP_PAGES`.
pub(crate) struct TaskRing {
    rings: Vec<TaskRingCpu>,
}

impl TaskRing {
    /// Consume the `TaskRing` and surrender its per-CPU fds as a flat
    /// vector, so `PmuProfiler::init()` can hand each `TaskRingCpu` out
    /// to the matching Reader thread (task 8 of the Reader-preprocessing
    /// refactor). Order matches the `cpus` slice passed to
    /// [`open_task_ring`].
    #[inline]
    pub(crate) fn into_per_cpu(self) -> Vec<TaskRingCpu> {
        self.rings
    }
}

impl TaskRingCpu {
    #[inline]
    pub(crate) fn ring_mut(&mut self) -> &mut MmapRingBuffer {
        &mut self.ring
    }

    /// Raw fd of this CPU's task-tracking perf_event. Used by the
    /// Reader thread to register the fd on its own epoll, so a
    /// `wakeup_watermark` crossing on this ring wakes the Reader
    /// directly (task 8 wiring).
    #[inline]
    pub(crate) fn fd(&self) -> RawFd {
        self.fd
    }
}

/// Open a dedicated task-tracking fd + ring on every online CPU.
///
/// Uses `PERF_COUNT_SW_DUMMY` so the kernel never fires PERF_RECORD_SAMPLE
/// on these fds — only side-band events (FORK/EXIT/COMM/MMAP) enter
/// the rings. The combination of flags is exactly what `perf record`'s
/// `-e dummy` uses (see kernel's `tools/perf/util/evsel.c`).
///
/// On permission failure (EACCES / EPERM / EINVAL — the common cause is
/// `kernel.perf_event_paranoid > 1` combined with no `CAP_PERFMON`), the
/// function returns a clearly-worded error so the daemon can abort at
/// startup rather than entering a half-functional state.
pub(crate) fn open_task_ring(cpus: &[u32], mmap_events: bool) -> Result<TaskRing> {
    if cpus.is_empty() {
        bail!("open_task_ring: no online CPUs supplied");
    }

    let attr = new_task_tracking_attr(mmap_events);
    let mut rings: Vec<TaskRingCpu> = Vec::with_capacity(cpus.len());

    for &cpu in cpus {
        let fd = match open_perf_event(&attr, -1, cpu as i32) {
            Ok(f) => f,
            Err(e) => {
                // Cleanup on partial failure: close everything opened so far.
                // TaskRingCpu's Drop handles its own fd; drop the vec to unmap.
                drop(rings);
                return Err(anyhow::anyhow!(
                    "failed to open task-event fd on CPU {} (PERF_COUNT_SW_DUMMY): {}. \
                     Likely cause: insufficient permissions — set \
                     `kernel.perf_event_paranoid <= 1` (via `sysctl -w`), or grant \
                     the daemon `CAP_PERFMON` (or run as root). systop v2 \
                     architecture requires this fd for FORK/COMM tracking and \
                     cannot start without it.",
                    cpu,
                    e
                ));
            }
        };

        let ring = match MmapRingBuffer::new(fd, TASK_RING_MMAP_PAGES) {
            Ok(r) => r,
            Err(e) => {
                unsafe {
                    libc::close(fd);
                }
                drop(rings);
                bail!(
                    "failed to mmap task-event ring buffer for CPU {} ({} pages = {} KiB): {}",
                    cpu,
                    TASK_RING_MMAP_PAGES,
                    TASK_RING_MMAP_PAGES * 4,
                    e
                );
            }
        };

        rings.push(TaskRingCpu { cpu, fd, ring });
    }

    log::info!(
        "Task-event tracking rings opened: {} CPUs × {} KiB = {} KiB total \
         (PERF_COUNT_SW_DUMMY per-CPU)",
        cpus.len(),
        TASK_RING_MMAP_PAGES * 4,
        cpus.len() as u32 * TASK_RING_MMAP_PAGES * 4,
    );
    Ok(TaskRing { rings })
}

/// Read the kernel-enforced maximum sample rate from procfs.
/// Returns 0 if the file cannot be read or parsed (caller should use a fallback).
fn read_max_sample_rate() -> u64 {
    match std::fs::read_to_string("/proc/sys/kernel/perf_event_max_sample_rate") {
        Ok(s) => s.trim().parse::<u64>().unwrap_or(0),
        Err(_) => 0,
    }
}

/// Get list of online CPU IDs
fn get_online_cpus() -> Result<Vec<u32>> {
    let content = std::fs::read_to_string("/sys/devices/system/cpu/online")
        .context("failed to read online CPUs")?;
    parse_cpu_list(content.trim())
}

// Note: snapshot_existing_processes and ProcInfoSource have been moved to
// map_writer.rs (Systop Writer). The Systop Writer thread now owns all process table mutations,
// including the initial /proc snapshot at startup.
