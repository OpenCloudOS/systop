// Process-level perf profiler for hotspot analysis
//
// Provides per-process CPU hotspot sampling via perf_event_open,
// with symbol resolution from /proc/kallsyms and /proc/{pid}/maps.
// Used by the process detail view in homepage.

use std::collections::{HashMap, HashSet};
use std::os::unix::io::RawFd;
use std::ptr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use perf_event_open_sys as sys;

use crate::collector::msr::{
    PERF_COUNT_HW_CPU_CYCLES, PERF_FORMAT_TOTAL_TIME_ENABLED, PERF_FORMAT_TOTAL_TIME_RUNNING,
    PERF_TYPE_HARDWARE, PerfEventAttr,
};

// ============================================================================
// Constants
// ============================================================================

/// 128 system data pages = 512 KiB with 4 KiB pages, 8 MiB with 64 KiB pages.
/// With callchain enabled, each sample can be ~(8 + 8*depth) bytes larger.
/// At 999Hz with avg callchain depth 16: ~(24+128)=152B/sample, ~3.3K samples.
/// Sufficient for 3s tick interval.
const MMAP_PAGES: u32 = 128;
const SAMPLE_FREQ: u64 = 999;
/// Decay factor applied to historical sample counts each tick
const DECAY_FACTOR: f64 = 0.9;
/// Maximum number of hotspot entries to keep
const MAX_HOTSPOT_ENTRIES: usize = 512;
/// Maximum callchain depth to capture per sample
const MAX_CALLCHAIN_DEPTH: usize = 32;

// PERF_SAMPLE type bits
const PERF_SAMPLE_IP: u64 = sys::bindings::PERF_SAMPLE_IP as u64;
const PERF_SAMPLE_TID: u64 = sys::bindings::PERF_SAMPLE_TID as u64;
const PERF_SAMPLE_CALLCHAIN: u64 = sys::bindings::PERF_SAMPLE_CALLCHAIN as u64;
// PERF_RECORD types
const PERF_RECORD_SAMPLE: u32 = 9;
// Software event for fallback
const PERF_TYPE_SOFTWARE: u32 = sys::bindings::PERF_TYPE_SOFTWARE;
const PERF_COUNT_SW_CPU_CLOCK: u64 = sys::bindings::PERF_COUNT_SW_CPU_CLOCK as u64;

/// Sentinel values in callchain to mark context boundaries
/// These are used by the kernel to separate kernel/user/guest/etc callchains
/// Only PERF_CONTEXT_GUEST_USER is used directly in is_context_marker();
/// the rest document the kernel's context boundary values for reference.
#[allow(dead_code)]
const PERF_CONTEXT_HV: u64 = u64::MAX - 31; // 0xFFFF...E0
#[allow(dead_code)]
const PERF_CONTEXT_KERNEL: u64 = u64::MAX - 127; // 0xFFFF...80
#[allow(dead_code)]
const PERF_CONTEXT_USER: u64 = u64::MAX - 511; // 0xFFFF..E00
#[allow(dead_code)]
const PERF_CONTEXT_GUEST: u64 = u64::MAX - 2047;
#[allow(dead_code)]
const PERF_CONTEXT_GUEST_KERNEL: u64 = u64::MAX - 2175;
const PERF_CONTEXT_GUEST_USER: u64 = u64::MAX - 2303;

/// Check if an address is a PERF_CONTEXT marker (not a real IP)
#[inline]
fn is_context_marker(addr: u64) -> bool {
    addr >= PERF_CONTEXT_GUEST_USER
}

// ============================================================================
// Hotspot entry (public data for rendering)
// ============================================================================

/// A single hotspot function entry (with optional callchain children)
#[derive(Debug, Clone)]
pub struct HotspotEntry {
    /// Percentage of total samples (self overhead)
    pub overhead_pct: f64,
    /// Resolved symbol name (or hex address if unresolved)
    pub symbol: String,
    /// Module name ([kernel], libfoo.so, binary name)
    pub module: String,
    /// Accumulated weighted sample count
    #[allow(dead_code)] // Reserved: populated for external consumers
    pub count: f64,
    /// Children in the callchain tree (callers of this function)
    /// Ordered by count descending. Only populated when callchain mode is active.
    pub children: Vec<HotspotEntry>,
}

/// The perf event that was actually opened and is feeding samples.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PerfEventKind {
    HardwareCycles,
    SoftwareCpuClock,
}

impl PerfEventKind {
    fn label(self) -> &'static str {
        match self {
            PerfEventKind::HardwareCycles => "cycles",
            PerfEventKind::SoftwareCpuClock => "cpu-clock",
        }
    }

    fn is_hardware(self) -> bool {
        matches!(self, PerfEventKind::HardwareCycles)
    }
}

/// Profiler event source description (for perf-top-style header)
#[derive(Debug, Clone)]
pub struct ProfilerStatus {
    /// Name of the event that was actually opened ("cycles" or "cpu-clock")
    pub event_name: String,
    /// Sampling frequency in Hz
    pub sample_freq: u64,
    /// Total weighted samples (with decay)
    pub total_samples: f64,
    /// New samples collected in the last drain
    pub last_drain_samples: u64,
    /// Whether profiling is hardware PMU or software fallback
    pub is_hardware: bool,
}

// ============================================================================
// ProcessProfiler
// ============================================================================

/// Per-process perf profiler for CPU hotspot analysis.
/// Binds perf_event_open to a specific PID and collects IP samples
/// via mmap ring buffer. Resolves addresses to symbols.
pub struct ProcessProfiler {
    /// Target PID (or TID for thread-level profiling)
    target_pid: u32,
    /// perf_event file descriptor (None if unavailable)
    perf_fd: Option<RawFd>,
    /// mmap ring buffer for zero-copy sample reading
    ring_buffer: Option<MmapRingBuffer>,
    /// Ring buffer tail position
    tail: u64,
    /// Accumulated address → weighted sample count (flat profile)
    addr_counts: HashMap<u64, f64>,
    /// Callchain tree: IP → { caller_IP → weighted count }
    /// For each leaf IP, stores which callers appear in its callchains
    callchain_tree: CallchainTree,
    /// Total weighted samples
    total_samples: f64,
    /// New samples from last drain call
    last_drain_samples: u64,
    /// Address → symbol resolver
    symbolizer: ProcessSymbolizer,
    /// Whether profiling is available (permissions check)
    pub available: bool,
    /// Error message if profiling is unavailable
    pub error_msg: String,
    /// Whether the target process has exited
    pub process_exited: bool,
    /// Event backing the ring buffer; `None` until one opens successfully.
    event_kind: Option<PerfEventKind>,
}

/// Check that a hardware cycles event can actually run on this machine.
///
/// Some kernels accept `perf_event_open(PERF_TYPE_HARDWARE, CPU_CYCLES)` but
/// never schedule the counter (for example in guests without a usable PMU).
/// Probe on the calling thread, which is running by definition, and require a
/// non-zero `time_running`.
fn hardware_cycles_running(base_attr: &PerfEventAttr) -> bool {
    let mut attr = *base_attr;
    attr.type_ = PERF_TYPE_HARDWARE;
    attr.config = PERF_COUNT_HW_CPU_CYCLES;
    attr.size = std::mem::size_of::<PerfEventAttr>() as u32;
    attr.sample_type = 0;
    attr.sample_period = 0;
    attr.sample_freq = 0;
    attr.set_freq(0);
    attr.set_disabled(1);
    attr.read_format = PERF_FORMAT_TOTAL_TIME_ENABLED | PERF_FORMAT_TOTAL_TIME_RUNNING;

    let fd = unsafe {
        sys::perf_event_open(
            &attr as *const PerfEventAttr as *mut PerfEventAttr,
            0,
            -1,
            -1,
            0,
        )
    };
    if fd < 0 {
        return false;
    }
    let fd = fd as RawFd;

    let reset_rc = unsafe { sys::ioctls::RESET(fd, 0) };
    let enable_rc = unsafe { sys::ioctls::ENABLE(fd, 0) };
    if reset_rc < 0 || enable_rc < 0 {
        unsafe {
            sys::ioctls::DISABLE(fd, 0);
            libc::close(fd);
        }
        return false;
    }

    let deadline = Instant::now() + Duration::from_millis(2);
    let mut spinner = 0u64;
    while Instant::now() < deadline {
        spinner = std::hint::black_box(spinner.wrapping_add(1));
    }

    let mut values = [0u64; 3];
    let read_size = std::mem::size_of_val(&values);
    let read = unsafe { libc::read(fd, values.as_mut_ptr().cast(), read_size) };
    unsafe {
        sys::ioctls::DISABLE(fd, 0);
        libc::close(fd);
    }
    read == read_size as isize && values[2] > 0
}

impl ProcessProfiler {
    /// Create a new profiler bound to the given PID.
    /// Opens perf_event and mmap ring buffer.
    /// If permissions are insufficient, sets available=false with error message.
    pub fn new(pid: u32) -> Self {
        let symbolizer = ProcessSymbolizer::new(pid);

        let mut profiler = Self {
            target_pid: pid,
            perf_fd: None,
            ring_buffer: None,
            tail: 0,
            addr_counts: HashMap::with_capacity(256),
            callchain_tree: CallchainTree::new(),
            total_samples: 0.0,
            last_drain_samples: 0,
            symbolizer,
            available: false,
            error_msg: String::new(),
            process_exited: false,
            event_kind: None,
        };

        // Check if process exists
        if !std::path::Path::new(&format!("/proc/{}", pid)).exists() {
            profiler.error_msg = format!("Process {} does not exist", pid);
            profiler.process_exited = true;
            return profiler;
        }

        // Try to open perf event
        match profiler.open_perf_event() {
            Ok(()) => {
                profiler.available = true;
            }
            Err(e) => {
                profiler.error_msg = e;
            }
        }

        profiler
    }

    /// Open perf_event_open bound to target PID.
    /// Tries hardware cycles first, falls back to software cpu-clock.
    fn open_perf_event(&mut self) -> Result<(), String> {
        // Check perf_event_paranoid
        let paranoid = crate::collector::msr::perf_event_paranoid();
        let is_root = unsafe { libc::geteuid() } == 0;

        if !is_root && paranoid > 1 {
            return Err(format!(
                "perf profiling unavailable (perf_event_paranoid={}, try: sudo sysctl -w kernel.perf_event_paranoid=1)",
                paranoid
            ));
        }

        // Try hardware PMU first
        let sample_type = PERF_SAMPLE_IP | PERF_SAMPLE_TID | PERF_SAMPLE_CALLCHAIN;

        let mut attr = PerfEventAttr::default();
        attr.type_ = PERF_TYPE_HARDWARE;
        attr.size = std::mem::size_of::<PerfEventAttr>() as u32;
        attr.config = PERF_COUNT_HW_CPU_CYCLES;
        attr.sample_freq = SAMPLE_FREQ;
        attr.sample_type = sample_type;
        attr.set_freq(1);
        // NOTE: inherit must be 0 when using mmap ring buffer.
        // Linux kernel rejects mmap on perf_event fd with inherit=1 (EINVAL).
        // For process-level profiling, samples come from the target PID/TID only.
        // To profile all threads, enter detail view per-thread from thread view.
        attr.set_disabled(0);
        // Exclude guest (VM) samples — only profile host context
        attr.set_exclude_guest(1);

        // Check if kernel symbols are restricted
        if !is_root {
            let kptr = std::fs::read_to_string("/proc/sys/kernel/kptr_restrict")
                .ok()
                .and_then(|s| s.trim().parse::<u32>().ok())
                .unwrap_or(0);
            if kptr >= 1 {
                attr.set_exclude_kernel(1);
                attr.set_exclude_hv(1);
            }
        }

        // Hardware cycles is not exposed by every PMU/guest. Validate that it
        // can actually run on this machine before binding it to the target;
        // perf_event_open can succeed while the event never becomes active.
        if hardware_cycles_running(&attr) && self.try_open_event(&attr).is_ok() {
            self.event_kind = Some(PerfEventKind::HardwareCycles);
            return Ok(());
        }

        // Fall back to software cpu-clock.
        attr.type_ = PERF_TYPE_SOFTWARE;
        attr.config = PERF_COUNT_SW_CPU_CLOCK;
        match self.try_open_event(&attr) {
            Ok(()) => {
                self.event_kind = Some(PerfEventKind::SoftwareCpuClock);
                Ok(())
            }
            Err(e) => {
                self.cleanup_perf();
                Err(format!("perf_event_open failed: {}", e))
            }
        }
    }

    fn try_open_event(&mut self, attr: &PerfEventAttr) -> Result<(), String> {
        let raw_page_size = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
        let (data_offset, data_size, mmap_size) = perf_ring_layout(raw_page_size)?;
        let fd = unsafe {
            sys::perf_event_open(
                attr as *const PerfEventAttr as *mut PerfEventAttr,
                self.target_pid as i32, // bind to target process
                -1i32,                  // any CPU
                -1i32,                  // no group
                0,                      // no flags
            )
        };

        if fd < 0 {
            return Err(format!(
                "perf_event_open(pid={}): {}",
                self.target_pid,
                std::io::Error::last_os_error()
            ));
        }

        let fd = fd as RawFd;

        // mmap ring buffer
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
            unsafe {
                libc::close(fd);
            }
            return Err(format!("mmap failed: {}", std::io::Error::last_os_error()));
        }

        // Enable the event via ioctl (some kernels require explicit enable
        // even when disabled=0 in attr)
        unsafe {
            sys::ioctls::ENABLE(fd, 0);
        }

        self.perf_fd = Some(fd);
        self.ring_buffer = Some(MmapRingBuffer {
            base: base as *mut u8,
            mmap_size,
            data_size,
            data_offset,
        });
        self.tail = 0;

        Ok(())
    }

    /// Drain samples from ring buffer and update hotspot counts.
    /// Called once per tick.
    pub fn drain_samples(&mut self) {
        // Check if process still exists
        if !std::path::Path::new(&format!("/proc/{}", self.target_pid)).exists() {
            self.process_exited = true;
            self.cleanup_perf();
            return;
        }

        if !self.available {
            return;
        }

        let rb = match &self.ring_buffer {
            Some(rb) => rb,
            None => return,
        };

        // Apply decay to all existing counts
        for count in self.addr_counts.values_mut() {
            *count *= DECAY_FACTOR;
        }
        self.total_samples *= DECAY_FACTOR;
        self.callchain_tree.decay(DECAY_FACTOR);

        // Read new samples from ring buffer
        let mut new_samples = 0u64;
        let data_base = rb.data_base();

        loop {
            let head = rb.data_head();
            if self.tail >= head {
                break;
            }

            let offset = (self.tail as usize) % rb.data_size;

            // Read perf_event_header
            let header = rb.read_header_wrapped(offset, data_base);

            if header.size == 0 || header.size < 8 || header.size as usize > rb.data_size {
                // Corrupt or impossible header, reset tail to head
                self.tail = head;
                break;
            }

            if header.type_ == PERF_RECORD_SAMPLE {
                let mut pos = offset + std::mem::size_of::<PerfEventHeader>();

                // Parse IP (PERF_SAMPLE_IP)
                let ip = rb.read_u64_wrapped(pos, data_base);
                pos += 8;

                // Skip TID (PERF_SAMPLE_TID: pid u32 + tid u32)
                pos += 8;

                // Parse callchain (PERF_SAMPLE_CALLCHAIN)
                let nr = rb.read_u64_wrapped(pos, data_base) as usize;
                pos += 8;
                let depth = nr.min(MAX_CALLCHAIN_DEPTH);
                let mut chain = Vec::with_capacity(depth);
                for _ in 0..depth {
                    let addr = rb.read_u64_wrapped(pos, data_base);
                    pos += 8;
                    // Skip context markers and zero addresses
                    if addr != 0 && !is_context_marker(addr) {
                        chain.push(addr);
                    }
                }
                // Skip remaining callchain entries beyond MAX_CALLCHAIN_DEPTH
                // (already handled by header.size advancing tail)

                if ip != 0 {
                    *self.addr_counts.entry(ip).or_insert(0.0) += 1.0;
                    self.total_samples += 1.0;
                    new_samples += 1;

                    // Feed callchain into tree
                    // chain[0] is usually the IP itself, chain[1..] are callers
                    if !chain.is_empty() {
                        self.callchain_tree.add_chain(&chain, 1.0);
                    }
                }
            }

            self.tail += header.size as u64;

            // Limit per-tick to avoid spending too much time here
            if new_samples >= 50000 {
                break;
            }
        }

        // Update tail in mmap page
        rb.set_data_tail(self.tail);

        self.last_drain_samples = new_samples;

        // Prune entries with very low counts
        if self.addr_counts.len() > MAX_HOTSPOT_ENTRIES * 2 {
            self.addr_counts.retain(|_, count| *count > 0.1);
        }
    }

    /// Get sorted hotspot entries with callchain children (perf top -g style)
    pub fn get_hotspots_with_callchain(
        &self,
        max_entries: usize,
        max_children: usize,
    ) -> Vec<HotspotEntry> {
        if self.total_samples < 1.0 {
            return Vec::new();
        }

        let mut entries: Vec<(u64, f64)> = self
            .addr_counts
            .iter()
            .filter(|(_, count)| **count > 0.1)
            .map(|(&addr, &count)| (addr, count))
            .collect();

        entries.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap_or(std::cmp::Ordering::Equal));
        entries.truncate(max_entries);

        let total = self.total_samples;

        entries
            .into_iter()
            .map(|(addr, count)| {
                let (symbol, module) = self.symbolizer.resolve(addr);

                // Build children from callchain tree
                let children =
                    self.callchain_tree
                        .get_children(addr, total, max_children, &self.symbolizer);

                HotspotEntry {
                    overhead_pct: count / total * 100.0,
                    symbol,
                    module,
                    count,
                    children,
                }
            })
            .collect()
    }

    /// Get profiler status for perf-top-style header display
    pub fn status(&self) -> ProfilerStatus {
        let (event_name, is_hardware) = self
            .event_kind
            .map(|kind| (kind.label().to_string(), kind.is_hardware()))
            .unwrap_or_default();
        ProfilerStatus {
            event_name,
            sample_freq: SAMPLE_FREQ,
            total_samples: self.total_samples,
            last_drain_samples: self.last_drain_samples,
            is_hardware,
        }
    }

    /// Reset all accumulated sample data
    pub fn reset_samples(&mut self) {
        self.addr_counts.clear();
        self.callchain_tree.clear();
        self.total_samples = 0.0;
        self.last_drain_samples = 0;
    }

    /// Refresh symbolizer (re-read /proc/{pid}/maps)
    pub fn refresh_maps(&mut self) {
        if !self.process_exited {
            self.symbolizer = ProcessSymbolizer::new(self.target_pid);
        }
    }

    fn cleanup_perf(&mut self) {
        if let Some(ref rb) = self.ring_buffer {
            unsafe {
                libc::munmap(rb.base as *mut libc::c_void, rb.mmap_size);
            }
        }
        self.ring_buffer = None;

        if let Some(fd) = self.perf_fd.take() {
            unsafe {
                sys::ioctls::DISABLE(fd, 0);
                libc::close(fd);
            }
        }
    }
}

impl Drop for ProcessProfiler {
    fn drop(&mut self) {
        self.cleanup_perf();
    }
}

// SAFETY: ProcessProfiler is only accessed from the main TUI thread
unsafe impl Send for ProcessProfiler {}

// ============================================================================
// MmapRingBuffer (simplified for single-process use)
// ============================================================================

/// perf_event_mmap_page layout (partial)
#[repr(C)]
struct PerfMmapPage {
    _version: u32,
    _compat_version: u32,
    _lock: u32,
    _index: u32,
    _offset: i64,
    _time_enabled: u64,
    _time_running: u64,
    _capabilities: u64,
    _pmc_width: u16,
    _time_shift: u16,
    _time_mult: u32,
    _time_offset: u64,
    _time_zero: u64,
    _size: u32,
    _reserved1: u32,
    _time_cycles: u64,
    _time_mask: u64,
    _reserved2: [u8; 928],
    data_head: u64,
    data_tail: u64,
}

/// perf_event_header
#[repr(C)]
#[derive(Debug, Clone, Copy)]
struct PerfEventHeader {
    type_: u32,
    misc: u16,
    size: u16,
}

/// Return the data offset, data size, and full mapping size before opening perf.
fn perf_ring_layout(raw_page_size: libc::c_long) -> Result<(usize, usize, usize), String> {
    let page_size = usize::try_from(raw_page_size)
        .map_err(|_| format!("invalid system page size: {}", raw_page_size))?;
    if !page_size.is_power_of_two() || page_size < std::mem::size_of::<PerfMmapPage>() {
        return Err(format!("invalid system page size: {}", raw_page_size));
    }
    let data_size = (MMAP_PAGES as usize)
        .checked_mul(page_size)
        .ok_or_else(|| "perf ring data size overflow".to_string())?;
    let mmap_size = data_size
        .checked_add(page_size)
        .ok_or_else(|| "perf ring mapping size overflow".to_string())?;
    if mmap_size > isize::MAX as usize {
        return Err("perf ring mapping exceeds the addressable object size".to_string());
    }
    Ok((page_size, data_size, mmap_size))
}

struct MmapRingBuffer {
    base: *mut u8,
    mmap_size: usize,
    data_size: usize,
    data_offset: usize,
}

impl MmapRingBuffer {
    fn data_base(&self) -> *const u8 {
        unsafe { self.base.add(self.data_offset) }
    }

    fn data_head(&self) -> u64 {
        let page = self.base as *const PerfMmapPage;
        unsafe {
            let head_ptr = &(*page).data_head as *const u64;
            (head_ptr as *const AtomicU64)
                .as_ref()
                .unwrap()
                .load(Ordering::Acquire)
        }
    }

    fn set_data_tail(&self, tail: u64) {
        let page = self.base as *mut PerfMmapPage;
        unsafe {
            let tail_ptr = &mut (*page).data_tail as *mut u64;
            (tail_ptr as *mut AtomicU64)
                .as_ref()
                .unwrap()
                .store(tail, Ordering::Release);
        }
    }

    /// Read a u64 from data area, handling wrap-around
    fn read_u64_wrapped(&self, offset: usize, data_base: *const u8) -> u64 {
        let wrapped = offset % self.data_size;
        // Check if the read crosses the wrap boundary
        if wrapped + 8 <= self.data_size {
            unsafe {
                let ptr = data_base.add(wrapped) as *const u64;
                ptr::read_unaligned(ptr)
            }
        } else {
            // Handle wrap: read byte by byte
            let mut bytes = [0u8; 8];
            for i in 0..8 {
                let idx = (wrapped + i) % self.data_size;
                bytes[i] = unsafe { *data_base.add(idx) };
            }
            u64::from_ne_bytes(bytes)
        }
    }

    /// Read a PerfEventHeader from data area, handling wrap-around
    fn read_header_wrapped(&self, offset: usize, data_base: *const u8) -> PerfEventHeader {
        let wrapped = offset % self.data_size;
        let header_size = std::mem::size_of::<PerfEventHeader>();
        if wrapped + header_size <= self.data_size {
            unsafe {
                let ptr = data_base.add(wrapped) as *const PerfEventHeader;
                ptr::read_unaligned(ptr)
            }
        } else {
            // Handle wrap: read byte by byte
            let mut bytes = [0u8; 8]; // PerfEventHeader is 8 bytes
            for i in 0..header_size {
                let idx = (wrapped + i) % self.data_size;
                bytes[i] = unsafe { *data_base.add(idx) };
            }
            unsafe { ptr::read_unaligned(bytes.as_ptr() as *const PerfEventHeader) }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_perf_ring_layout_4k_and_64k() {
        for page_size in [4096usize, 65536] {
            let (offset, data_size, mmap_size) =
                perf_ring_layout(page_size as libc::c_long).unwrap();
            assert_eq!(offset, page_size);
            assert_eq!(data_size, MMAP_PAGES as usize * page_size);
            assert_eq!(mmap_size, (MMAP_PAGES as usize + 1) * page_size);
            assert!(data_size.is_power_of_two());
        }
    }

    #[test]
    fn test_perf_ring_layout_rejects_invalid_and_overflow() {
        for raw_page_size in [-1, 0, 1, 3, 1024, 4095, 65535] {
            assert!(perf_ring_layout(raw_page_size).is_err());
        }
        let overflowing_page_size = libc::c_long::MAX / 2 + 1;
        assert!(perf_ring_layout(overflowing_page_size).is_err());
        let oversized_page_size =
            (isize::MAX as usize / (MMAP_PAGES as usize + 1) + 1).next_power_of_two();
        assert!(perf_ring_layout(oversized_page_size as libc::c_long).is_err());
    }

    #[test]
    fn test_perf_ring_layout_host_page_size() {
        let raw_page_size = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
        let (offset, data_size, mmap_size) = perf_ring_layout(raw_page_size).unwrap();
        assert_eq!(offset, raw_page_size as usize);
        assert_eq!(mmap_size - data_size, offset);
        assert_eq!(mmap_size % offset, 0);
    }

    #[test]
    fn test_perf_ring_data_offset_and_wrapped_reads() {
        for page_size in [4096usize, 65536] {
            let (data_offset, data_size, mmap_size) =
                perf_ring_layout(page_size as libc::c_long).unwrap();
            let mut memory = vec![0u8; mmap_size];
            memory[..data_offset].fill(0xA5);
            let rb = MmapRingBuffer {
                base: memory.as_mut_ptr(),
                mmap_size,
                data_size,
                data_offset,
            };
            let data_base = rb.data_base();
            assert_eq!(data_base as usize, memory.as_ptr() as usize + page_size);
            let value = 0x0123456789ABCDEFu64;
            memory[data_offset..data_offset + 8].copy_from_slice(&value.to_ne_bytes());
            assert_eq!(rb.read_u64_wrapped(0, data_base), value);
            for (index, byte) in value.to_ne_bytes().iter().enumerate() {
                memory[data_offset + (data_size - 3 + index) % data_size] = *byte;
            }
            assert_eq!(rb.read_u64_wrapped(data_size - 3, data_base), value);

            let mut header = [0u8; 8];
            header[..4].copy_from_slice(&PERF_RECORD_SAMPLE.to_ne_bytes());
            header[4..6].copy_from_slice(&2u16.to_ne_bytes());
            header[6..].copy_from_slice(&32u16.to_ne_bytes());
            for (index, byte) in header.iter().enumerate() {
                memory[data_offset + (data_size - 3 + index) % data_size] = *byte;
            }
            let actual = rb.read_header_wrapped(data_size - 3, data_base);
            assert_eq!(actual.type_, PERF_RECORD_SAMPLE);
            assert_eq!(actual.misc, 2);
            assert_eq!(actual.size, 32);
            assert!(memory[..data_offset].iter().all(|byte| *byte == 0xA5));
        }
    }
}

// ============================================================================
// CallchainTree — stores caller relationships for perf top -g display
// ============================================================================

/// Stores callchain relationships: for each IP, which IPs called it and how often.
///
/// The tree is structured as: leaf_ip → { caller_ip → count }.
/// This matches perf top -g "caller" mode: given a hot function, what called it?
///
/// For a callchain like [A, B, C, D] (A is leaf/sampled IP, D is root caller):
///   - node A gets callers [B] incremented
///   - node B gets callers [C] incremented
///   - node C gets callers [D] incremented
pub struct CallchainTree {
    /// For each IP: map of (caller_ip → weighted count)
    nodes: HashMap<u64, HashMap<u64, f64>>,
}

impl CallchainTree {
    fn new() -> Self {
        Self {
            nodes: HashMap::with_capacity(256),
        }
    }

    /// Add a callchain sample.
    /// `chain[0]` is the sampled IP (leaf), `chain[1..]` are callers going up.
    fn add_chain(&mut self, chain: &[u64], weight: f64) {
        // chain layout from perf: chain[0]=IP, chain[1]=caller of IP, chain[2]=caller of chain[1], ...
        for i in 0..chain.len().saturating_sub(1) {
            let callee = chain[i];
            let caller = chain[i + 1];
            *self
                .nodes
                .entry(callee)
                .or_insert_with(|| HashMap::with_capacity(4))
                .entry(caller)
                .or_insert(0.0) += weight;
        }
    }

    /// Apply decay factor to all counts
    fn decay(&mut self, factor: f64) {
        for callers in self.nodes.values_mut() {
            for count in callers.values_mut() {
                *count *= factor;
            }
            // Prune very small entries
            callers.retain(|_, count| *count > 0.05);
        }
        // Remove empty nodes
        self.nodes.retain(|_, callers| !callers.is_empty());
    }

    fn clear(&mut self) {
        self.nodes.clear();
    }

    /// Get the caller children of a given IP, resolved to symbols.
    /// Returns up to `max_children` entries sorted by count descending.
    /// Recursively builds children up to `max_depth` levels deep.
    fn get_children(
        &self,
        addr: u64,
        total_samples: f64,
        max_children: usize,
        symbolizer: &ProcessSymbolizer,
    ) -> Vec<HotspotEntry> {
        self.get_children_recursive(
            addr,
            total_samples,
            max_children,
            symbolizer,
            0,
            8,
            &mut HashSet::new(),
        )
    }

    /// Recursive helper to build callchain children with depth limit and cycle detection.
    fn get_children_recursive(
        &self,
        addr: u64,
        total_samples: f64,
        max_children: usize,
        symbolizer: &ProcessSymbolizer,
        depth: usize,
        max_depth: usize,
        visited_syms: &mut HashSet<String>,
    ) -> Vec<HotspotEntry> {
        if depth >= max_depth {
            return Vec::new();
        }

        let callers = match self.nodes.get(&addr) {
            Some(c) => c,
            None => return Vec::new(),
        };

        // Aggregate by resolved symbol name (different addrs in same function → merge)
        // Also collect representative addrs for recursive lookup
        let mut sym_map: HashMap<String, (f64, String, String, u64)> = HashMap::new();
        for (&caller_addr, &count) in callers.iter() {
            let (symbol, module) = symbolizer.resolve(caller_addr);
            let entry = sym_map
                .entry(symbol.clone())
                .or_insert((0.0, symbol, module, caller_addr));
            entry.0 += count;
        }

        let mut entries: Vec<(f64, String, String, u64)> = sym_map.into_values().collect();
        entries.sort_by(|a, b| b.0.partial_cmp(&a.0).unwrap_or(std::cmp::Ordering::Equal));
        entries.truncate(max_children);

        entries
            .into_iter()
            .map(|(count, symbol, module, repr_addr)| {
                // Use global total_samples for percentage, consistent with top-level entries
                let pct = if total_samples > 0.0 {
                    count / total_samples * 100.0
                } else {
                    0.0
                };

                // Recursively get children, with cycle detection by symbol name
                let children = if !visited_syms.contains(&symbol) {
                    visited_syms.insert(symbol.clone());
                    let c = self.get_children_recursive(
                        repr_addr,
                        total_samples,
                        max_children,
                        symbolizer,
                        depth + 1,
                        max_depth,
                        visited_syms,
                    );
                    visited_syms.remove(&symbol);
                    c
                } else {
                    Vec::new()
                };

                HotspotEntry {
                    overhead_pct: pct,
                    symbol,
                    module,
                    count,
                    children,
                }
            })
            .collect()
    }
}

// ============================================================================
// ProcessSymbolizer
// ============================================================================

/// VMA (Virtual Memory Area) entry from /proc/{pid}/maps
#[derive(Debug, Clone)]
struct VmaEntry {
    start: u64,
    end: u64,
    offset: u64,
    module_path: String,
    /// Short module name for display
    module_name: String,
}

/// Kernel symbol entry from /proc/kallsyms
#[derive(Debug, Clone)]
struct KernelSymbol {
    addr: u64,
    name: String,
}

/// Resolves instruction pointer addresses to symbol names
struct ProcessSymbolizer {
    /// VMA entries from /proc/{pid}/maps, sorted by start address
    vmas: Vec<VmaEntry>,
    /// Kernel symbols from /proc/kallsyms, sorted by address
    kallsyms: Vec<KernelSymbol>,
    /// Cache: addr → (symbol, module)
    cache: HashMap<u64, (String, String)>,
    /// ELF symbol tables per module: path → sorted symbols
    elf_symbols: HashMap<String, Vec<KernelSymbol>>,
}

impl ProcessSymbolizer {
    fn new(pid: u32) -> Self {
        let vmas = Self::parse_proc_maps(pid);
        let kallsyms = Self::load_kallsyms();

        // Pre-load ELF symbols for all mapped executables
        let mut elf_symbols: HashMap<String, Vec<KernelSymbol>> = HashMap::with_capacity(16);
        let mut seen_paths: std::collections::HashSet<String> = std::collections::HashSet::new();
        for vma in &vmas {
            if vma.module_path.starts_with('[') || vma.module_path.is_empty() {
                continue;
            }
            if seen_paths.contains(&vma.module_path) {
                continue;
            }
            seen_paths.insert(vma.module_path.clone());
            if let Some(syms) = Self::load_elf_symbols(&vma.module_path)
                && !syms.is_empty()
            {
                elf_symbols.insert(vma.module_path.clone(), syms);
            }
        }

        Self {
            vmas,
            kallsyms,
            cache: HashMap::with_capacity(512),
            elf_symbols,
        }
    }

    /// Resolve an IP address to (symbol_name, module_name)
    fn resolve(&self, addr: u64) -> (String, String) {
        // Check cache first
        if let Some(cached) = self.cache.get(&addr) {
            return cached.clone();
        }

        // Note: we don't insert into cache here because &self is immutable.
        // The cache is populated on mutable access paths.
        self.resolve_inner(addr)
    }

    fn resolve_inner(&self, addr: u64) -> (String, String) {
        // Check if it's a kernel address (above 0xFFFF_0000_0000_0000 on x86_64)
        if addr >= 0xFFFF_0000_0000_0000 {
            return self.resolve_kernel(addr);
        }

        // User-space: find VMA
        match self.find_vma(addr) {
            Some(vma) => {
                // Try to resolve from ELF symbols (best-effort)
                let file_offset = addr - vma.start + vma.offset;
                let symbol = self
                    .resolve_elf_symbol(&vma.module_path, file_offset)
                    .unwrap_or_else(|| format!("0x{:x}", addr));
                (symbol, vma.module_name.clone())
            }
            None => (format!("0x{:x}", addr), "[unknown]".to_string()),
        }
    }

    /// Find VMA containing the given address (binary search)
    fn find_vma(&self, addr: u64) -> Option<&VmaEntry> {
        // Binary search for the VMA where start <= addr
        let idx = self.vmas.partition_point(|v| v.start <= addr);
        if idx > 0 {
            let vma = &self.vmas[idx - 1];
            if addr < vma.end {
                return Some(vma);
            }
        }
        None
    }

    /// Resolve a kernel address from /proc/kallsyms
    fn resolve_kernel(&self, addr: u64) -> (String, String) {
        if self.kallsyms.is_empty() {
            return (format!("0x{:x}", addr), "[kernel]".to_string());
        }

        // Binary search for nearest symbol <= addr
        let idx = self.kallsyms.partition_point(|s| s.addr <= addr);
        if idx > 0 {
            let sym = &self.kallsyms[idx - 1];
            // Only match if within reasonable range (256KB)
            if addr - sym.addr < 256 * 1024 {
                return (sym.name.clone(), "[kernel]".to_string());
            }
        }

        (format!("0x{:x}", addr), "[kernel]".to_string())
    }

    /// Try to resolve a symbol from ELF file.
    /// For ELF shared objects (ET_DYN), symbols have virtual addresses relative to load base.
    /// The `vma_addr` is the address within the ELF virtual address space.
    fn resolve_elf_symbol(&self, path: &str, vma_addr: u64) -> Option<String> {
        // Check pre-loaded ELF symbols
        if let Some(syms) = self.elf_symbols.get(path) {
            let idx = syms.partition_point(|s| s.addr <= vma_addr);
            if idx > 0 {
                let sym = &syms[idx - 1];
                if vma_addr - sym.addr < 256 * 1024 {
                    return Some(demangle_symbol(&sym.name));
                }
            }
        }
        None
    }

    /// Load function symbols from an ELF file's .symtab and .dynsym sections.
    /// Returns symbol entries with virtual addresses suitable for matching against
    /// (runtime_addr - vma.start + vma.offset) for non-PIE, or direct virtual address for PIE/DSO.
    fn load_elf_symbols(path: &str) -> Option<Vec<KernelSymbol>> {
        let data = std::fs::read(path).ok()?;
        if data.len() < 64 {
            return None; // Too small for ELF header
        }

        // Verify ELF magic
        if &data[0..4] != b"\x7fELF" {
            return None;
        }

        // We only support 64-bit ELF (class 2)
        let ei_class = data[4];
        if ei_class != 2 {
            return None;
        }

        // Endianness: 1=little, 2=big
        let ei_data = data[5];
        if ei_data != 1 {
            return None; // Only little-endian for now
        }

        // Read ELF header fields (64-bit little-endian)
        let e_shoff = u64::from_le_bytes(data[40..48].try_into().ok()?) as usize;
        let e_shentsize = u16::from_le_bytes(data[58..60].try_into().ok()?) as usize;
        let e_shnum = u16::from_le_bytes(data[60..62].try_into().ok()?) as usize;
        let e_shstrndx = u16::from_le_bytes(data[62..64].try_into().ok()?) as usize;

        if e_shoff == 0 || e_shnum == 0 || e_shentsize < 64 {
            return None;
        }

        // Read section header string table
        let shstrtab_hdr_off = e_shoff + e_shstrndx * e_shentsize;
        if shstrtab_hdr_off + e_shentsize > data.len() {
            return None;
        }
        let shstrtab_offset = u64::from_le_bytes(
            data[shstrtab_hdr_off + 24..shstrtab_hdr_off + 32]
                .try_into()
                .ok()?,
        ) as usize;
        let shstrtab_size = u64::from_le_bytes(
            data[shstrtab_hdr_off + 32..shstrtab_hdr_off + 40]
                .try_into()
                .ok()?,
        ) as usize;

        if shstrtab_offset + shstrtab_size > data.len() {
            return None;
        }
        let shstrtab = &data[shstrtab_offset..shstrtab_offset + shstrtab_size];

        // Find .symtab, .dynsym, .strtab, .dynstr sections
        let mut symtab_info: Option<(usize, usize, u32)> = None; // (offset, size, link_idx)
        let mut dynsym_info: Option<(usize, usize, u32)> = None;
        let mut strtab_offsets: HashMap<usize, (usize, usize)> = HashMap::new(); // section_idx -> (offset, size)

        for i in 0..e_shnum {
            let sh_off = e_shoff + i * e_shentsize;
            if sh_off + e_shentsize > data.len() {
                break;
            }

            let sh_name_idx =
                u32::from_le_bytes(data[sh_off..sh_off + 4].try_into().ok()?) as usize;
            let sh_type = u32::from_le_bytes(data[sh_off + 4..sh_off + 8].try_into().ok()?);
            let sh_offset =
                u64::from_le_bytes(data[sh_off + 24..sh_off + 32].try_into().ok()?) as usize;
            let sh_size =
                u64::from_le_bytes(data[sh_off + 32..sh_off + 40].try_into().ok()?) as usize;
            let sh_link = u32::from_le_bytes(data[sh_off + 40..sh_off + 44].try_into().ok()?);

            // SHT_SYMTAB = 2, SHT_DYNSYM = 11, SHT_STRTAB = 3
            match sh_type {
                2 => {
                    // SHT_SYMTAB
                    symtab_info = Some((sh_offset, sh_size, sh_link));
                }
                11 => {
                    // SHT_DYNSYM
                    dynsym_info = Some((sh_offset, sh_size, sh_link));
                }
                3 => {
                    // SHT_STRTAB
                    // Also check section name to distinguish .strtab vs .dynstr
                    strtab_offsets.insert(i, (sh_offset, sh_size));
                }
                _ => {}
            }

            // Also store string table info by name
            let _section_name = Self::read_elf_string(shstrtab, sh_name_idx);
        }

        let mut syms = Vec::with_capacity(256);

        // Helper closure to parse a symbol table section
        let parse_symtab =
            |sym_off: usize, sym_size: usize, link: u32, syms: &mut Vec<KernelSymbol>| {
                let entry_size = 24usize; // sizeof(Elf64_Sym)
                let strtab = strtab_offsets.get(&(link as usize));
                let (str_off, str_size) = match strtab {
                    Some(&(o, s)) => (o, s),
                    None => return,
                };

                if str_off + str_size > data.len() || sym_off + sym_size > data.len() {
                    return;
                }
                let strtab_data = &data[str_off..str_off + str_size];

                let count = sym_size / entry_size;
                for j in 0..count {
                    let base = sym_off + j * entry_size;
                    if base + entry_size > data.len() {
                        break;
                    }

                    let st_name =
                        u32::from_le_bytes(data[base..base + 4].try_into().unwrap_or([0; 4]))
                            as usize;
                    let st_info = data[base + 4];
                    // let st_other = data[base + 5];
                    // let st_shndx = u16::from_le_bytes(data[base+6..base+8]);
                    let st_value =
                        u64::from_le_bytes(data[base + 8..base + 16].try_into().unwrap_or([0; 8]));
                    // let st_size = u64::from_le_bytes(data[base+16..base+24]);

                    // Keep function symbols: STT_FUNC(2), STT_GNU_IFUNC(10), and STT_NOTYPE(0) with nonzero value
                    let st_type = st_info & 0xf;
                    match st_type {
                        2 | 10 => {} // STT_FUNC, STT_GNU_IFUNC
                        0 => {
                            // STT_NOTYPE: only include if it has a name and nonzero value
                            // These are often assembly labels or PLT stubs
                            if st_value == 0 {
                                continue;
                            }
                        }
                        _ => continue,
                    }

                    // Skip undefined symbols (value == 0)
                    if st_value == 0 {
                        continue;
                    }

                    let name = Self::read_elf_string(strtab_data, st_name);
                    if name.is_empty() {
                        continue;
                    }

                    syms.push(KernelSymbol {
                        addr: st_value,
                        name,
                    });
                }
            };

        // Parse .symtab (if present — stripped binaries won't have it)
        if let Some((off, size, link)) = symtab_info {
            parse_symtab(off, size, link, &mut syms);
        }

        // Parse .dynsym (usually always present for shared libraries)
        if let Some((off, size, link)) = dynsym_info {
            parse_symtab(off, size, link, &mut syms);
        }

        // Also try to load from separate debuginfo file
        Self::try_load_debuginfo_symbols(&data, path, &mut syms);

        // Deduplicate by address (prefer longer/non-empty names)
        syms.sort_by_key(|s| s.addr);
        syms.dedup_by(|a, b| {
            if a.addr == b.addr {
                // Keep the one with longer name
                if a.name.len() > b.name.len() {
                    b.name = a.name.clone();
                }
                true
            } else {
                false
            }
        });

        Some(syms)
    }

    /// Try to load symbols from a separate debuginfo file.
    /// Searches via build-id (/usr/lib/debug/.build-id/xx/yyyy.debug)
    /// and via .gnu_debuglink section.
    fn try_load_debuginfo_symbols(
        elf_data: &[u8],
        original_path: &str,
        syms: &mut Vec<KernelSymbol>,
    ) {
        // Strategy 1: Look up by build-id in /usr/lib/debug/.build-id/
        if let Some(build_id) = Self::extract_build_id(elf_data)
            && build_id.len() >= 2
        {
            let hex: String = build_id.iter().map(|b| format!("{:02x}", b)).collect();
            let debug_path = format!("/usr/lib/debug/.build-id/{}/{}.debug", &hex[..2], &hex[2..]);
            if let Some(debug_syms) = Self::load_elf_symbols(&debug_path) {
                syms.extend(debug_syms);
                return;
            }
        }

        // Strategy 2: Look up via .gnu_debuglink
        if let Some(debuglink) = Self::extract_debuglink(elf_data) {
            // Search paths: same dir, /usr/lib/debug/<dir>, /usr/lib/debug/<full_path>
            let orig_dir = std::path::Path::new(original_path)
                .parent()
                .map(|p| p.to_string_lossy().to_string())
                .unwrap_or_default();

            let candidates = [
                format!("{}/{}", orig_dir, debuglink),
                format!("{}/.debug/{}", orig_dir, debuglink),
                format!("/usr/lib/debug{}/{}", orig_dir, debuglink),
            ];

            for candidate in &candidates {
                if let Some(debug_syms) = Self::load_elf_symbols(candidate) {
                    syms.extend(debug_syms);
                    return;
                }
            }
        }
    }

    /// Extract the build-id from an ELF file's .note.gnu.build-id section
    fn extract_build_id(data: &[u8]) -> Option<Vec<u8>> {
        if data.len() < 64 || &data[0..4] != b"\x7fELF" || data[4] != 2 {
            return None;
        }

        let e_phoff = u64::from_le_bytes(data[32..40].try_into().ok()?) as usize;
        let e_phentsize = u16::from_le_bytes(data[54..56].try_into().ok()?) as usize;
        let e_phnum = u16::from_le_bytes(data[56..58].try_into().ok()?) as usize;

        // PT_NOTE = 4
        for i in 0..e_phnum {
            let ph_off = e_phoff + i * e_phentsize;
            if ph_off + e_phentsize > data.len() {
                break;
            }
            let p_type = u32::from_le_bytes(data[ph_off..ph_off + 4].try_into().ok()?);
            if p_type != 4 {
                continue; // Not PT_NOTE
            }
            let p_offset =
                u64::from_le_bytes(data[ph_off + 8..ph_off + 16].try_into().ok()?) as usize;
            let p_filesz =
                u64::from_le_bytes(data[ph_off + 32..ph_off + 40].try_into().ok()?) as usize;

            // Parse note entries
            let mut pos = p_offset;
            let end = p_offset + p_filesz;
            while pos + 12 <= end && pos + 12 <= data.len() {
                let namesz = u32::from_le_bytes(data[pos..pos + 4].try_into().ok()?) as usize;
                let descsz = u32::from_le_bytes(data[pos + 4..pos + 8].try_into().ok()?) as usize;
                let note_type = u32::from_le_bytes(data[pos + 8..pos + 12].try_into().ok()?);
                pos += 12;

                let name_end = pos + namesz;
                let aligned_name = (name_end + 3) & !3;
                let desc_start = aligned_name;
                let desc_end = desc_start + descsz;
                let aligned_desc = (desc_end + 3) & !3;

                // NT_GNU_BUILD_ID = 3, name = "GNU\0"
                if note_type == 3
                    && namesz == 4
                    && name_end <= data.len()
                    && &data[pos..pos + 3] == b"GNU"
                    && desc_end <= data.len()
                {
                    return Some(data[desc_start..desc_end].to_vec());
                }

                pos = aligned_desc;
            }
        }
        None
    }

    /// Extract .gnu_debuglink filename from ELF section headers
    fn extract_debuglink(data: &[u8]) -> Option<String> {
        if data.len() < 64 || &data[0..4] != b"\x7fELF" || data[4] != 2 {
            return None;
        }

        let e_shoff = u64::from_le_bytes(data[40..48].try_into().ok()?) as usize;
        let e_shentsize = u16::from_le_bytes(data[58..60].try_into().ok()?) as usize;
        let e_shnum = u16::from_le_bytes(data[60..62].try_into().ok()?) as usize;
        let e_shstrndx = u16::from_le_bytes(data[62..64].try_into().ok()?) as usize;

        if e_shoff == 0 || e_shnum == 0 || e_shentsize < 64 {
            return None;
        }

        // Read section header string table
        let shstrtab_hdr_off = e_shoff + e_shstrndx * e_shentsize;
        if shstrtab_hdr_off + e_shentsize > data.len() {
            return None;
        }
        let shstrtab_offset = u64::from_le_bytes(
            data[shstrtab_hdr_off + 24..shstrtab_hdr_off + 32]
                .try_into()
                .ok()?,
        ) as usize;
        let shstrtab_size = u64::from_le_bytes(
            data[shstrtab_hdr_off + 32..shstrtab_hdr_off + 40]
                .try_into()
                .ok()?,
        ) as usize;
        if shstrtab_offset + shstrtab_size > data.len() {
            return None;
        }
        let shstrtab = &data[shstrtab_offset..shstrtab_offset + shstrtab_size];

        for i in 0..e_shnum {
            let sh_off = e_shoff + i * e_shentsize;
            if sh_off + e_shentsize > data.len() {
                break;
            }
            let sh_name_idx =
                u32::from_le_bytes(data[sh_off..sh_off + 4].try_into().ok()?) as usize;
            let section_name = Self::read_elf_string(shstrtab, sh_name_idx);
            if section_name == ".gnu_debuglink" {
                let sh_offset =
                    u64::from_le_bytes(data[sh_off + 24..sh_off + 32].try_into().ok()?) as usize;
                let sh_size =
                    u64::from_le_bytes(data[sh_off + 32..sh_off + 40].try_into().ok()?) as usize;
                if sh_offset + sh_size <= data.len() && sh_size > 4 {
                    // The section content is: filename\0 padding crc32
                    let debuglink = Self::read_elf_string(&data[sh_offset..sh_offset + sh_size], 0);
                    if !debuglink.is_empty() {
                        return Some(debuglink);
                    }
                }
            }
        }
        None
    }

    /// Read a null-terminated string from a string table at given index
    fn read_elf_string(strtab: &[u8], index: usize) -> String {
        if index >= strtab.len() {
            return String::new();
        }
        let end = strtab[index..]
            .iter()
            .position(|&b| b == 0)
            .map(|pos| index + pos)
            .unwrap_or(strtab.len());
        String::from_utf8_lossy(&strtab[index..end]).to_string()
    }

    /// Parse /proc/{pid}/maps
    fn parse_proc_maps(pid: u32) -> Vec<VmaEntry> {
        let path = format!("/proc/{}/maps", pid);
        let content = match std::fs::read_to_string(&path) {
            Ok(c) => c,
            Err(_) => return Vec::new(),
        };

        let mut vmas = Vec::with_capacity(64);
        for line in content.lines() {
            if let Some(vma) = Self::parse_maps_line(line) {
                vmas.push(vma);
            }
        }
        vmas.sort_by_key(|v| v.start);
        vmas
    }

    fn parse_maps_line(line: &str) -> Option<VmaEntry> {
        // Format: addr_start-addr_end perms offset dev inode  pathname
        let mut parts = line.split_whitespace();

        let addr_range = parts.next()?;
        let perms = parts.next()?;
        let offset_str = parts.next()?;
        let _dev = parts.next()?;
        let _inode = parts.next()?;
        let filename = parts.next().unwrap_or("").to_string();

        // Only care about executable mappings with a file path
        if !perms.contains('x') || filename.is_empty() {
            return None;
        }

        // Parse address range
        let dash = addr_range.find('-')?;
        let start = u64::from_str_radix(&addr_range[..dash], 16).ok()?;
        let end = u64::from_str_radix(&addr_range[dash + 1..], 16).ok()?;
        let offset = u64::from_str_radix(offset_str, 16).ok()?;

        // Extract short module name
        let module_name = if filename.starts_with('[') {
            filename.clone()
        } else {
            filename.rsplit('/').next().unwrap_or(&filename).to_string()
        };

        Some(VmaEntry {
            start,
            end,
            offset,
            module_path: filename,
            module_name,
        })
    }

    /// Load kernel symbols from /proc/kallsyms
    fn load_kallsyms() -> Vec<KernelSymbol> {
        let content = match std::fs::read_to_string("/proc/kallsyms") {
            Ok(c) => c,
            Err(_) => return Vec::new(),
        };

        let mut syms = Vec::with_capacity(8192);
        for line in content.lines() {
            let mut parts = line.split_whitespace();
            let addr_str = match parts.next() {
                Some(s) => s,
                None => continue,
            };
            let _type = match parts.next() {
                Some(s) => s,
                None => continue,
            };
            let name = match parts.next() {
                Some(s) => s,
                None => continue,
            };

            let addr = match u64::from_str_radix(addr_str, 16) {
                Ok(a) => a,
                Err(_) => continue,
            };

            // Skip zero addresses (kptr_restrict)
            if addr == 0 {
                continue;
            }

            // Only keep text/code symbols (T, t, W, w)
            let type_char = _type.chars().next().unwrap_or('?');
            if matches!(type_char, 'T' | 't' | 'W' | 'w') {
                syms.push(KernelSymbol {
                    addr,
                    name: name.to_string(),
                });
            }
        }

        syms.sort_by_key(|s| s.addr);
        syms
    }
}

// ============================================================================
// Symbol demangling utility
// ============================================================================

/// Demangle C++ and Rust symbols
fn demangle_symbol(name: &str) -> String {
    // Try Rust demangling first
    if name.starts_with("_ZN") || name.starts_with("_R") {
        // Basic Rust v0 demangling pattern
        if let Some(demangled) = try_rust_demangle(name) {
            return demangled;
        }
    }

    // Try C++ demangling (Itanium ABI)
    if name.starts_with("_Z")
        && let Some(demangled) = try_cpp_demangle(name)
    {
        return demangled;
    }

    name.to_string()
}

/// Basic Rust symbol demangling (without external crate)
fn try_rust_demangle(name: &str) -> Option<String> {
    // Very basic: strip hash suffix like "::h1234abcd"
    // For proper demangling, would need rustc-demangle crate
    if name.contains("::h") {
        let parts: Vec<&str> = name.rsplitn(2, "::h").collect();
        if parts.len() == 2 {
            // Validate hash part is hex
            let hash = parts[0];
            if hash.len() <= 16 && hash.chars().all(|c| c.is_ascii_hexdigit()) {
                return Some(parts[1].to_string());
            }
        }
    }
    None
}

/// Basic C++ symbol demangling using libc's __cxa_demangle (via dlopen)
fn try_cpp_demangle(name: &str) -> Option<String> {
    use std::ffi::{CStr, CString};

    // Load libstdc++.so dynamically to access __cxa_demangle
    let lib_name = CString::new("libstdc++.so.6").ok()?;
    let handle = unsafe { libc::dlopen(lib_name.as_ptr(), libc::RTLD_LAZY) };
    if handle.is_null() {
        return None;
    }

    let func_name = CString::new("__cxa_demangle").ok()?;
    let func_ptr = unsafe { libc::dlsym(handle, func_name.as_ptr()) };
    if func_ptr.is_null() {
        unsafe {
            libc::dlclose(handle);
        }
        return None;
    }

    type CxaDemangle = unsafe extern "C" fn(
        *const libc::c_char,
        *mut libc::c_char,
        *mut libc::size_t,
        *mut libc::c_int,
    ) -> *mut libc::c_char;

    let cxa_demangle: CxaDemangle = unsafe { std::mem::transmute(func_ptr) };
    let c_name = CString::new(name).ok()?;
    let mut status: libc::c_int = 0;

    let result = unsafe {
        cxa_demangle(
            c_name.as_ptr(),
            ptr::null_mut(),
            ptr::null_mut(),
            &mut status,
        )
    };

    unsafe {
        libc::dlclose(handle);
    }

    if status == 0 && !result.is_null() {
        let demangled = unsafe { CStr::from_ptr(result) }
            .to_string_lossy()
            .to_string();
        unsafe { libc::free(result as *mut libc::c_void) };
        Some(demangled)
    } else {
        None
    }
}

#[cfg(test)]
mod event_label_tests {
    use super::*;

    #[test]
    fn event_labels_match_what_was_actually_requested() {
        assert_eq!(PerfEventKind::HardwareCycles.label(), "cycles");
        assert_eq!(PerfEventKind::SoftwareCpuClock.label(), "cpu-clock");
        assert!(PerfEventKind::HardwareCycles.is_hardware());
        assert!(!PerfEventKind::SoftwareCpuClock.is_hardware());
        assert!(
            !PerfEventKind::HardwareCycles.label().contains("ppp"),
            "precise IP was never requested, so the label must not claim it"
        );
    }
}
