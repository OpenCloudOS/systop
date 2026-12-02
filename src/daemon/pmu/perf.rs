// perf.data format writer
//
// Generates binary files compatible with `perf report` and `perf script`.
// Implements the perf.data file format including headers, attrs,
// MMAP2/COMM/SAMPLE records, and feature sections.

use std::fs::File;
use std::io::{BufWriter, Seek, SeekFrom, Write};
use std::path::Path;

use anyhow::{Context, Result};

use perf_event_open_sys as sys;

// Re-export perf_event_attr type for public API
pub use sys::bindings::perf_event_attr as PerfEventAttr;

/// perf.data file magic
const PERF_MAGIC: &[u8; 8] = b"PERFILE2";

// Perf record types
pub const PERF_RECORD_MMAP: u32 = 1;
pub const PERF_RECORD_LOST: u32 = 2;
pub const PERF_RECORD_COMM: u32 = 3;
pub const PERF_RECORD_EXIT: u32 = 4;
pub const PERF_RECORD_FORK: u32 = 7;
pub const PERF_RECORD_SAMPLE: u32 = 9;
pub const PERF_RECORD_MMAP2: u32 = 10;
/// User-space record type emitted between batches of SAMPLE records to tell
/// `perf` it may flush its time-ordering buffer. Records may appear out of
/// time order across rounds, but each round is internally ordered.
pub const PERF_RECORD_FINISHED_ROUND: u32 = 68;

// PERF_RECORD_MISC flags (from kernel include/uapi/linux/perf_event.h)
pub(crate) const PERF_RECORD_MISC_KERNEL: u16 = 1;
pub(crate) const PERF_RECORD_MISC_USER: u16 = 2;
const PERF_RECORD_MISC_HYPERVISOR: u16 = 3;
pub(crate) const PERF_RECORD_MISC_MMAP_DATA: u16 = 1 << 13;

/// Determine CPUMODE misc bits from IP address.
/// Kernel addresses have high bits set (0xffff... on x86_64, 0xffff... on aarch64).
pub(crate) fn cpumode_from_ip(ip: u64) -> u16 {
    // Kernel virtual addresses: top bits set
    // x86_64: kernel addresses >= 0xffff_8000_0000_0000
    // aarch64: kernel addresses >= 0xffff_0000_0000_0000
    if ip >= 0xffff_0000_0000_0000 {
        PERF_RECORD_MISC_KERNEL
    } else {
        PERF_RECORD_MISC_USER
    }
}

// Perf sample type bits (re-exported as u64 for sample_type field)
pub const PERF_SAMPLE_IP: u64 = sys::bindings::PERF_SAMPLE_IP as u64;
pub const PERF_SAMPLE_TID: u64 = sys::bindings::PERF_SAMPLE_TID as u64;
pub const PERF_SAMPLE_TIME: u64 = sys::bindings::PERF_SAMPLE_TIME as u64;
pub const PERF_SAMPLE_CPU: u64 = sys::bindings::PERF_SAMPLE_CPU as u64;
pub const PERF_SAMPLE_CALLCHAIN: u64 = sys::bindings::PERF_SAMPLE_CALLCHAIN as u64;
pub const PERF_SAMPLE_REGS_USER: u64 = sys::bindings::PERF_SAMPLE_REGS_USER as u64;
pub const PERF_SAMPLE_STACK_USER: u64 = sys::bindings::PERF_SAMPLE_STACK_USER as u64;
/// Tracepoint RAW payload: `u32 size` followed by the payload bytes.
pub const PERF_SAMPLE_RAW: u64 = sys::bindings::PERF_SAMPLE_RAW as u64;

/// x86_64 register indices for PERF_SAMPLE_REGS_USER.
/// These correspond to the PERF_REG_X86_* enum values from the kernel.
/// We request RIP (instruction pointer), RSP (stack pointer), and RBP (frame pointer)
/// which are the minimum registers needed for DWARF unwind.
pub const PERF_REG_X86_IP: u64 = 8;
pub const PERF_REG_X86_SP: u64 = 7;
pub const PERF_REG_X86_BP: u64 = 6;

/// Register mask for DWARF unwind: RBP | RSP | RIP
/// Each bit corresponds to a register index in the PERF_REG_X86_* enum.
pub const DWARF_REGS_MASK: u64 =
    (1 << PERF_REG_X86_BP) | (1 << PERF_REG_X86_SP) | (1 << PERF_REG_X86_IP);

/// Number of registers in DWARF_REGS_MASK (used for parsing PERF_SAMPLE_REGS_USER).
pub const DWARF_REGS_COUNT: usize = 3; // RBP, RSP, RIP

// Perf type
pub const PERF_TYPE_HARDWARE: u32 = sys::bindings::PERF_TYPE_HARDWARE;
pub const PERF_TYPE_SOFTWARE: u32 = sys::bindings::PERF_TYPE_SOFTWARE;

// Software events (as u64 for config field)
pub const PERF_COUNT_SW_CPU_CLOCK: u64 = sys::bindings::PERF_COUNT_SW_CPU_CLOCK as u64;
/// Dummy software event — does not actually count anything and never fires
/// PERF_RECORD_SAMPLE. Used to create a "track-only" perf fd that only
/// receives side-band events (FORK/EXIT/COMM/MMAP/MMAP2) via attr.task/comm/mmap.
///
/// This mirrors how `perf record` separates sample and task-event collection:
/// the sample fd owns cycles/instructions, while the dummy fd owns lifecycle
/// events, preventing high-volume sample traffic from evicting rare FORK/COMM
/// records when they share a single ring buffer.
pub const PERF_COUNT_SW_DUMMY: u64 = sys::bindings::PERF_COUNT_SW_DUMMY as u64;

// Hardware events (as u64 for config field)
pub const PERF_COUNT_HW_CPU_CYCLES: u64 = sys::bindings::PERF_COUNT_HW_CPU_CYCLES as u64;
pub const PERF_COUNT_HW_INSTRUCTIONS: u64 = sys::bindings::PERF_COUNT_HW_INSTRUCTIONS as u64;
pub const PERF_COUNT_HW_CACHE_MISSES: u64 = sys::bindings::PERF_COUNT_HW_CACHE_MISSES as u64;
pub const PERF_COUNT_HW_BRANCH_MISSES: u64 = sys::bindings::PERF_COUNT_HW_BRANCH_MISSES as u64;

// Feature bits for header flags (from kernel tools/perf/util/header.h enum)
const HEADER_BUILD_ID: u32 = 2;
const HEADER_HOSTNAME: u32 = 3;
const HEADER_OSRELEASE: u32 = 4;
const HEADER_ARCH: u32 = 6;
const HEADER_NRCPUS: u32 = 7;
const HEADER_CMDLINE: u32 = 11;

/// perf_file_header structure (104 bytes)
#[derive(Debug, Clone, Copy, Default)]
#[repr(C)]
struct PerfFileHeader {
    magic: [u8; 8],
    size: u64,      // header size
    attr_size: u64, // size of a single perf_event_attr + id section
    attrs_offset: u64,
    attrs_size: u64,
    data_offset: u64,
    data_size: u64,
    event_types_offset: u64,
    event_types_size: u64,
    flags: [u64; 4], // 256-bit feature bitmap
}

impl PerfFileHeader {
    fn new() -> Self {
        let mut h = Self::default();
        h.magic = *PERF_MAGIC;
        h.size = std::mem::size_of::<Self>() as u64;
        h
    }

    fn set_feature(&mut self, bit: u32) {
        let idx = bit as usize / 64;
        let shift = bit as usize % 64;
        if idx < 4 {
            self.flags[idx] |= 1u64 << shift;
        }
    }

    fn to_bytes(&self) -> &[u8] {
        unsafe {
            std::slice::from_raw_parts(
                self as *const Self as *const u8,
                std::mem::size_of::<Self>(),
            )
        }
    }
}

/// Default size of perf_event_attr to write to perf.data file.
/// Use PERF_ATTR_SIZE_VER3 (96 bytes) for broad compatibility with
/// perf tools compiled against Linux 3.7+ headers. The 3.10-era perf
/// shipped on TLinux/CentOS-7 derivatives is built against 3.10
/// kernel headers (sizeof(perf_event_attr) == 96) and rejects files
/// whose attr.size exceeds that with "unsupported ABI (N bytes extra)".
/// VER3 covers every field systop actually reads back via
/// `perf report` — clockid (VER4) and aux_watermark/sample_max_stack
/// (VER5) are pure metadata and can be omitted from the file without
/// loss of functionality. The kernel's perf_event_open syscall is
/// invoked with the full in-memory size and is unaffected.
const DEFAULT_PERF_ATTR_FILE_SIZE: usize = sys::bindings::PERF_ATTR_SIZE_VER3 as usize;

/// Return the perf_event_attr size used in generated perf.data files.
///
/// Fixed at VER3 (96 bytes) for maximum compatibility: the local `perf`
/// tool may be compiled against older headers than the running kernel, so
/// probing it or inferring the size from `uname -r` is unreliable.
pub fn detect_perf_attr_file_size() -> usize {
    log::info!(
        "Using perf attr_size = {} bytes (VER3, broadest compatibility)",
        DEFAULT_PERF_ATTR_FILE_SIZE
    );
    DEFAULT_PERF_ATTR_FILE_SIZE
}

/// Create a perf_event_attr for sampling with configurable event type and sampling mode.
///
/// This is the core builder shared by all `new_{hw,sw}_{freq,period}_attr` helpers.
/// - `type_`: `PERF_TYPE_HARDWARE` or `PERF_TYPE_SOFTWARE`
/// - `config`: hardware/software event selector (e.g. `PERF_COUNT_HW_CPU_CYCLES`)
/// - `freq_or_period`: sample frequency (Hz) when `is_period=false`, or fixed period when `is_period=true`
/// - `sample_type`: bitmask of `PERF_SAMPLE_*` flags
/// - `is_period`: `true` for fixed-period mode, `false` for frequency mode
pub fn new_sampling_attr(
    type_: u32,
    config: u64,
    freq_or_period: u64,
    sample_type: u64,
    is_period: bool,
) -> PerfEventAttr {
    let mut attr = PerfEventAttr::default();
    attr.type_ = type_;
    attr.size = std::mem::size_of::<PerfEventAttr>() as u32;
    attr.config = config;
    attr.sample_type = sample_type;

    if is_period {
        attr.__bindgen_anon_1.sample_period = freq_or_period;
        attr.set_freq(0);
    } else {
        attr.sample_freq = freq_or_period;
        attr.set_freq(1);
    }

    // Explicitly use CLOCK_MONOTONIC for sample timestamps. Without
    // this, the kernel falls back to `local_clock()` (per-CPU
    // `sched_clock`), whose values are NOT comparable across CPUs
    // on virtualised kernels — on the 208-CPU VM reference host the
    // per-CPU drift reaches multiple seconds, which makes wall-clock
    // filtering in `pmu convert --from/--to` miss the samples the
    // operator actually captured. `realtime_offset_ns` (stored in
    // the .pmu header at daemon startup) is specifically
    // `CLOCK_REALTIME - CLOCK_MONOTONIC`, so this is the clock it
    // must be paired with.
    attr.set_use_clockid(1);
    attr.clockid = libc::CLOCK_MONOTONIC;

    // NOTE: task/comm/mmap side-band events are NOT enabled on sampling
    // fds. In the V2 architecture they live on a dedicated `PERF_COUNT_SW_DUMMY`
    // fd owned by the Systop Writer (`new_task_tracking_attr()`), so that
    // high-volume sample traffic can never evict rare FORK/COMM records from
    // a shared ring buffer. Do not re-enable these bits here.
    attr
}

/// Hardware event + frequency mode.
#[inline]
pub fn new_hw_freq_attr(config: u64, freq: u64, sample_type: u64) -> PerfEventAttr {
    new_sampling_attr(PERF_TYPE_HARDWARE, config, freq, sample_type, false)
}

/// Software event + frequency mode (fallback for VMs/containers).
#[inline]
pub fn new_sw_freq_attr(config: u64, freq: u64, sample_type: u64) -> PerfEventAttr {
    new_sampling_attr(PERF_TYPE_SOFTWARE, config, freq, sample_type, false)
}

/// Hardware event + fixed period mode.
/// Unlike freq mode, the kernel does NOT create an hrtimer, so CPUs can remain
/// in nohz tickless mode — eliminating the extra timer interrupts.
#[inline]
pub fn new_hw_period_attr(config: u64, period: u64, sample_type: u64) -> PerfEventAttr {
    new_sampling_attr(PERF_TYPE_HARDWARE, config, period, sample_type, true)
}

/// Software event + fixed period mode (fallback for VMs/containers).
#[inline]
pub fn new_sw_period_attr(config: u64, period: u64, sample_type: u64) -> PerfEventAttr {
    new_sampling_attr(PERF_TYPE_SOFTWARE, config, period, sample_type, true)
}

/// Create a **track-only** `perf_event_attr` that never fires
/// `PERF_RECORD_SAMPLE` but delivers every side-band event
/// (`FORK`/`EXIT`/`COMM`/`MMAP`/`MMAP2`) into its ring buffer.
///
/// Intended for use with `perf_event_open(attr, pid=-1, cpu=-1)` to create
/// a single system-wide fd owned by the Systop Writer. Unlike sampling fds,
/// this fd's ring buffer is not shared with high-volume sample events, so
/// FORK/COMM records cannot be overwritten by sample pressure.
///
/// Fields set:
/// - `type_        = PERF_TYPE_SOFTWARE`
/// - `config       = PERF_COUNT_SW_DUMMY` (never counts, never samples)
/// - `sample_period = 0`, `sample_freq = 0`, `sample_type = 0`
/// - `task / comm` enabled; `mmap` follows `mmap_events`
/// - `disabled = 0`  — attr is enabled on creation, no ioctl(ENABLE) required
/// - `wakeup_events = 1` — wake readers on every task event for minimum
///   latency; the event rate is naturally low (hundreds/s system-wide).
pub fn new_task_tracking_attr(mmap_events: bool) -> PerfEventAttr {
    let mut attr = PerfEventAttr::default();
    attr.type_ = PERF_TYPE_SOFTWARE;
    attr.size = std::mem::size_of::<PerfEventAttr>() as u32;
    attr.config = PERF_COUNT_SW_DUMMY;
    // No sampling: sample_period = 0 (via the bindgen union), sample_freq = 0,
    // freq bit = 0 make the kernel emit zero SAMPLE records.
    attr.__bindgen_anon_1.sample_period = 0;
    attr.set_freq(0);

    // ── sample_id_all: attach a sample_id struct to every non-SAMPLE
    //    record (FORK/EXIT/COMM/MMAP/MMAP2). This is what gives these
    //    side-band records a real CLOCK_MONOTONIC timestamp, a cpu id
    //    and a consistent (pid, tid) pair — otherwise perf script/report
    //    sees `time = 0` and cannot filter side-band records by time
    //    window the way `pmu convert` expects.
    //
    //    The sample_type bits listed here select the trailing fields;
    //    they do NOT cause the kernel to emit SAMPLE records (sample_period
    //    is still 0). Layout written by the kernel after every record
    //    header+body:
    //        struct sample_id {
    //            u32 pid, tid;    // PERF_SAMPLE_TID       (+8)
    //            u64 time;        // PERF_SAMPLE_TIME      (+8)
    //            u32 cpu, res;    // PERF_SAMPLE_CPU       (+8)
    //        };
    //    Total overhead = 24 bytes per side-band record. Because slot
    //    allocation rounds up to the next power of two, a 32-byte FORK
    //    now occupies a 64-byte slot. That is the price of having a
    //    queryable time axis on task events.
    attr.sample_type = PERF_SAMPLE_TID | PERF_SAMPLE_TIME | PERF_SAMPLE_CPU;
    attr.set_sample_id_all(1);

    // Pin the timestamp source to `CLOCK_MONOTONIC`. The comment above
    // promises "a real CLOCK_MONOTONIC timestamp" for every side-band
    // record; without `use_clockid` the kernel actually uses
    // `local_clock()` (per-CPU `sched_clock`), which on virtualised
    // kernels drifts by seconds between CPUs and breaks
    // `pmu convert --from/--to` wall-clock filtering. `realtime_offset_ns`
    // stored in the .pmu header is specifically `CLOCK_REALTIME -
    // CLOCK_MONOTONIC`, so both sample and task fds must be on
    // `CLOCK_MONOTONIC` for convert's offset arithmetic to hold.
    attr.set_use_clockid(1);
    attr.clockid = libc::CLOCK_MONOTONIC;

    // Side-band events we care about.
    // We deliberately subscribe only to PERF_RECORD_MMAP (type=1), not
    // MMAP2 (type=10): the extra MMAP2 fields (maj/min/ino/prot/flags)
    // are never written to perf.data (we target perf 3.10 wire format)
    // and the executable bit is already encoded in `header.misc &
    // PERF_RECORD_MISC_MMAP_DATA`.
    let mmap_bit = if mmap_events { 1 } else { 0 };
    attr.set_task(1); // PERF_RECORD_FORK + PERF_RECORD_EXIT
    attr.set_comm(1); // PERF_RECORD_COMM
    attr.set_mmap(mmap_bit); // PERF_RECORD_MMAP (runtime mmap events)
    attr.set_inherit(1); // deliver FORK/EXIT for children too (per-CPU mode)

    // Enable on creation so Systop Writer does not need ioctl(ENABLE) later.
    attr.set_disabled(0);
    attr.set_watermark(1);
    attr.__bindgen_anon_2.wakeup_watermark = 8 * 1024;

    attr
}

/// Serialize a PerfEventAttr to bytes for writing to perf.data file.
/// Truncates to `file_size` bytes for compatibility with the target perf tool.
/// The attr.size field inside the written bytes is patched to match.
fn attr_to_file_bytes(attr: &PerfEventAttr, file_size: usize) -> Vec<u8> {
    let full = unsafe {
        std::slice::from_raw_parts(
            attr as *const PerfEventAttr as *const u8,
            std::mem::size_of::<PerfEventAttr>(),
        )
    };
    // Allocate exactly file_size bytes: copy what we have, zero-pad the rest.
    // This handles the case where the target perf expects a larger attr than
    // what we compiled against (e.g., target perf has 128-byte attr, we have 112).
    let mut buf = vec![0u8; file_size];
    let copy_len = file_size.min(full.len());
    buf[..copy_len].copy_from_slice(&full[..copy_len]);
    // Patch the attr.size field (offset 4, u32) to match the written size
    let size_bytes = (file_size as u32).to_ne_bytes();
    buf[4..8].copy_from_slice(&size_bytes);
    buf
}

/// Maximum callchain depth for stack-allocated samples.
/// 32 is sufficient for typical call stacks (most are ≤ 16 deep).
/// Reducing from 128 shrinks StackSample from 1040B to 280B,
/// eliminating ~75% of memcpy overhead in the hot path.
pub const MAX_CALLCHAIN_DEPTH: usize = 128;

/// Stack-allocated sample for zero-alloc channel transfer.
/// This is the primary sample type used in the async writer architecture.
#[derive(Clone, Copy)]
pub struct StackSample {
    pub ip: u64,
    pub pid: u32,
    pub tid: u32,
    pub time: u64,
    pub cpu: u32,
    pub callchain_len: u32,
    pub callchain: [u64; MAX_CALLCHAIN_DEPTH],
}

/// DWARF unwind data extracted from PERF_SAMPLE_REGS_USER + PERF_SAMPLE_STACK_USER.
/// This is stored separately from StackSample because it is only used by the
/// reader thread for DWARF unwind and is never passed to the writer thread.
/// The stack data is stored as an offset+size into the ring buffer to avoid copying.
pub struct DwarfSampleData {
    /// User-space register ABI (0 = not available, e.g. kernel-only sample)
    pub regs_abi: u64,
    /// Registers: [RBP, RSP, RIP] (ordered by PERF_REG_X86_* index)
    pub regs: [u64; DWARF_REGS_COUNT],
    /// Stack data copied from ring buffer (up to dwarf_stack_size bytes).
    /// We must copy because the ring buffer may be overwritten before
    /// DWARF unwind completes.
    pub stack_data: Vec<u8>,
    /// Actual dynamic stack size (may be less than requested size)
    pub stack_dyn_size: u64,
}

impl DwarfSampleData {
    #[inline(always)]
    pub fn reset(&mut self) {
        self.regs_abi = 0;
        self.regs = [0; DWARF_REGS_COUNT];
        self.stack_data.clear();
        self.stack_dyn_size = 0;
    }
}

impl Default for StackSample {
    #[inline(always)]
    fn default() -> Self {
        // SAFETY: StackSample is #[repr(C)] and contains only integer types.
        // All-zeros is a valid bit pattern for u64, u32, and [u64; N].
        // Using zeroed() here generates a single memset(0) which the
        // compiler can often optimize away when fields are immediately
        // overwritten (e.g. in read_sample hot path).
        unsafe { std::mem::zeroed() }
    }
}

/// perf_event_header
#[repr(C)]
struct PerfEventHeader {
    type_: u32,
    misc: u16,
    size: u16,
}

/// Raw event bytes copied from the kernel ring buffer.
/// Contains the complete perf_event_header + body, exactly as the kernel wrote it.
/// Used for zero-loss storage of non-sample events in the .pmu file.
#[derive(Clone, Debug)]
pub struct RawEventBytes(pub Vec<u8>);

impl RawEventBytes {
    /// Create from a byte vector.
    #[inline]
    pub fn new(bytes: Vec<u8>) -> Self {
        Self(bytes)
    }

    /// Get the raw bytes as a slice.
    #[inline]
    pub fn as_bytes(&self) -> &[u8] {
        &self.0
    }

    /// Get the length of the raw bytes.
    #[inline]
    pub fn len(&self) -> usize {
        self.0.len()
    }

    /// Consume self and return the inner Vec<u8>.
    #[inline]
    pub fn into_inner(self) -> Vec<u8> {
        self.0
    }
}

/// Perf event parsed from ring buffer.
/// Returned by `MmapRingBuffer::read_event()` / `read_event_with_dwarf()`.
pub enum PerfEvent {
    /// No event available (unknown type or empty buffer)
    None,
    /// PERF_RECORD_SAMPLE — stack sample.
    /// Data is written directly into the caller's `&mut StackSample` buffer;
    /// this variant carries no payload to avoid copying 1056 bytes.
    Sample,
    /// PERF_RECORD_FORK — new process/thread created
    Fork {
        pid: u32,
        ppid: u32,
        time: u64,
        /// Raw event bytes from kernel ring buffer (perf_event_header + body)
        raw_bytes: Option<RawEventBytes>,
    },
    /// PERF_RECORD_EXIT — process/thread exited
    Exit {
        pid: u32,
        tid: u32,
        /// Raw event bytes from kernel ring buffer (perf_event_header + body)
        raw_bytes: Option<RawEventBytes>,
    },
    /// PERF_RECORD_COMM — process comm name changed (exec)
    Comm {
        pid: u32,
        /// Raw event bytes from kernel ring buffer (perf_event_header + body)
        raw_bytes: Option<RawEventBytes>,
    },
    /// PERF_RECORD_MMAP — kernel memory mapping (type=1)
    Mmap {
        /// Raw event bytes from kernel ring buffer (perf_event_header + body)
        raw_bytes: Option<RawEventBytes>,
    },
    /// PERF_RECORD_LOST — ring buffer overflow, events were lost
    Lost { id: u64, lost: u64 },
}

/// Memory mapping info for PERF_RECORD_MMAP records.
///
/// Mirrors the perf 3.10 wire-format MMAP body (addr/len/pgoff/filename)
/// plus a derived `is_exec` flag. `is_exec` is sourced from
/// `header.misc & PERF_RECORD_MISC_MMAP_DATA` for kernel-native events
/// and from `r-xp` of `/proc/<pid>/maps` for snapshot scans; it drives
/// CPUMODE vs MMAP_DATA classification when the daemon writes the
/// record back out.
#[derive(Debug, Clone)]
pub struct MemMapping {
    pub addr: u64,
    pub len: u64,
    pub pgoff: u64,
    pub is_exec: bool,
    pub filename: String,
}

/// Build-ID entry for feature section
pub struct BuildIdEntry {
    pub pid: i32,
    pub build_id: [u8; 20],
    pub filename: String,
}

/// Writer for perf.data format file
pub struct PerfDataWriter {
    /// Buffered file writer (minimize syscalls)
    writer: BufWriter<File>,
    /// File header (updated on finalize)
    header: PerfFileHeader,
    /// perf_event_attr
    attr: PerfEventAttr,
    /// Data section start offset
    data_offset: u64,
    /// Running data section size
    data_size: u64,
    /// Collected build-ids for feature section
    build_ids: Vec<BuildIdEntry>,
    /// Event ID for this attr
    event_id: u64,
    /// Whether finalized
    finalized: bool,
}

impl PerfDataWriter {
    /// Create file and write placeholder header + attrs section.
    /// Uses the default attr_file_size (VER5 = 112 bytes).
    /// For automatic detection, call `detect_perf_attr_file_size()` first
    /// and use `create_with_attr_size()` instead.
    pub fn create(path: &Path, attr: PerfEventAttr) -> Result<Self> {
        Self::create_with_attr_size(path, attr, DEFAULT_PERF_ATTR_FILE_SIZE)
    }

    /// Create file with explicit control over attr_file_size.
    /// `attr_file_size` is the number of bytes of perf_event_attr to write.
    /// Use `detect_perf_attr_file_size()` to auto-detect the appropriate size.
    pub fn create_with_attr_size(
        path: &Path,
        attr: PerfEventAttr,
        attr_file_size: usize,
    ) -> Result<Self> {
        let file = File::create(path)
            .with_context(|| format!("failed to create perf.data file: {:?}", path))?;
        let mut writer = BufWriter::with_capacity(128 * 1024, file);

        let mut header = PerfFileHeader::new();

        // ---- perf-3.10 wire-format compatibility ----
        // The convert output is consumed by `perf report` on hosts whose
        // distro perf was compiled against pre-3.12 kernel headers (e.g.
        // TLinux2/CentOS-7's perf 3.10.107). To keep that downstream happy
        // without sacrificing analysis fidelity, the writer:
        //   1. advertises attr_size = VER3 (96 B), see `perf_event_attr`
        //      construction below;
        //   2. emits memory mappings as PERF_RECORD_MMAP (type=1) instead
        //      of PERF_RECORD_MMAP2 (type=10, kernel 3.12+); the executable
        //      bit is preserved via `header.misc` (CPUMODE/MMAP_DATA), and
        //      the dropped maj/min/ino/prot/flags are non-essential build-id
        //      fallbacks that `perf report` rarely surfaces;
        //   3. does NOT emit HEADER_CMDLINE — perf 3.10's `process_cmdline`
        //      is fragile against the byte layout produced here and leaves
        //      `ph->env.cmdline = NULL` while still setting `nr_cmdline`,
        //      causing `print_cmdline` to call `strlen(NULL)` and SEGV.
        //      cmdline is a banner-only field; omitting it has no functional
        //      impact on samples / call chains / symbol resolution.
        header.set_feature(HEADER_HOSTNAME);
        header.set_feature(HEADER_OSRELEASE);
        header.set_feature(HEADER_ARCH);
        header.set_feature(HEADER_NRCPUS);

        let header_size = std::mem::size_of::<PerfFileHeader>() as u64;

        // Write placeholder header (will be updated on finalize)
        writer
            .write_all(header.to_bytes())
            .context("failed to write perf file header")?;

        let mut current_pos = header_size;

        // Write ID array FIRST (stored separately from attrs section).
        // perf tools expect perf_file_section in attrs to point to this.
        let event_id: u64 = 1;
        let id_array_offset = current_pos;
        writer.write_all(&event_id.to_ne_bytes())?;
        current_pos += 8;
        let id_array_size: u64 = 8; // single ID

        // Write attrs section: [perf_event_attr] [perf_file_section{ids}]
        let attrs_offset = current_pos;
        let attr_bytes = attr_to_file_bytes(&attr, attr_file_size);
        writer
            .write_all(&attr_bytes)
            .context("failed to write perf_event_attr")?;
        current_pos += attr_bytes.len() as u64;

        // Write perf_file_section pointing to the ID array above
        writer.write_all(&id_array_offset.to_ne_bytes())?;
        writer.write_all(&id_array_size.to_ne_bytes())?;
        current_pos += 16;

        // attr_size = per-entry size = sizeof(attr_as_written) + sizeof(perf_file_section)
        let attr_size_per_entry = (attr_bytes.len() + 16) as u64;
        let attrs_size = attr_size_per_entry; // single attr

        // Data section starts after everything above
        let data_offset = current_pos;

        // Update header with correct info
        header.attrs_offset = attrs_offset;
        header.attrs_size = attrs_size;
        header.attr_size = attr_size_per_entry;
        header.data_offset = data_offset;

        Ok(Self {
            writer,
            header,
            attr,
            data_offset,
            data_size: 0,
            build_ids: Vec::new(),
            event_id,
            finalized: false,
        })
    }

    /// Write PERF_RECORD_COMM for a process
    pub fn write_comm_record(&mut self, pid: u32, tid: u32, comm: &str) -> Result<()> {
        let comm_bytes = comm.as_bytes();
        // Pad comm to 8-byte aligned length
        let aligned_len = (comm_bytes.len() + 1 + 7) & !7; // +1 for null terminator
        let sample_id_len = self.sample_id_tail_size();
        let total_size = 8 + 8 + aligned_len + sample_id_len; // header + pid/tid + comm + sample_id

        let header = PerfEventHeader {
            type_: PERF_RECORD_COMM,
            misc: 0,
            size: total_size as u16,
        };

        self.write_event_header(&header)?;
        self.writer.write_all(&pid.to_ne_bytes())?;
        self.writer.write_all(&tid.to_ne_bytes())?;
        self.writer.write_all(comm_bytes)?;
        // Null terminator + padding
        let padding = aligned_len - comm_bytes.len();
        let zeros = vec![0u8; padding];
        self.writer.write_all(&zeros)?;
        // Trailing sample_id (time=0, cpu=0 — unknown for synthesized COMM)
        self.write_sample_id_tail(pid, tid, 0, 0)?;

        self.data_size += total_size as u64;
        Ok(())
    }

    /// Write a user-space memory mapping as PERF_RECORD_MMAP (type=1).
    ///
    /// We target the perf 3.10 wire format (`type=1`) directly so that perf
    /// tools compiled against pre-3.12 headers (TLinux/CentOS-7 derivatives)
    /// can parse the file. The executable bit travels in `header.misc`
    /// (CPUMODE for exec, MMAP_DATA for non-exec) — every perf version
    /// consults that bit to classify samples.
    ///
    /// `time_ns` is written into the trailing sample_id `time` field. It is
    /// already CLOCK_REALTIME ns — the same domain as the SAMPLE/FORK/COMM
    /// records the caller emits (convert advertises `CLOCK_REALTIME`). A `0`
    /// here marks the mapping as "before all real events" (used for /proc
    /// snapshot mappings whose time is unknown).
    pub fn write_mmap_record(
        &mut self,
        pid: u32,
        tid: u32,
        time_ns: u64,
        mapping: &MemMapping,
    ) -> Result<()> {
        let filename_bytes = mapping.filename.as_bytes();
        let aligned_fn_len = (filename_bytes.len() + 1 + 7) & !7;
        let sample_id_len = self.sample_id_tail_size();
        // header(8) + pid/tid(8) + addr(8) + len(8) + pgoff(8) + filename + sample_id
        let total_size = 8 + 8 + 8 + 8 + 8 + aligned_fn_len + sample_id_len;

        // Determine misc flags: executable mappings get CPUMODE, non-exec get MMAP_DATA
        let misc = if mapping.is_exec {
            cpumode_from_ip(mapping.addr)
        } else {
            PERF_RECORD_MISC_MMAP_DATA
        };

        let header = PerfEventHeader {
            type_: PERF_RECORD_MMAP,
            misc,
            size: total_size as u16,
        };

        self.write_event_header(&header)?;
        self.writer.write_all(&pid.to_ne_bytes())?;
        self.writer.write_all(&tid.to_ne_bytes())?;
        self.writer.write_all(&mapping.addr.to_ne_bytes())?;
        self.writer.write_all(&mapping.len.to_ne_bytes())?;
        self.writer.write_all(&mapping.pgoff.to_ne_bytes())?;
        self.writer.write_all(filename_bytes)?;
        let padding = aligned_fn_len - filename_bytes.len();
        let zeros = vec![0u8; padding];
        self.writer.write_all(&zeros)?;
        // Trailing sample_id: time is critical for perf to order this MMAP
        // against the owning thread's FORK on the timeline. cpu=0 (unknown).
        self.write_sample_id_tail(pid, tid, time_ns, 0)?;

        self.data_size += total_size as u64;
        Ok(())
    }

    /// Write PERF_RECORD_MMAP for kernel mapping.
    ///
    /// perf uses PERF_RECORD_MMAP (type=1) for kernel mappings, not MMAP2.
    /// Format: header(8) + pid(4) + tid(4) + addr(8) + len(8) + pgoff(8) + filename(aligned)
    pub fn write_kernel_mmap_record(
        &mut self,
        addr: u64,
        len: u64,
        pgoff: u64,
        filename: &str,
    ) -> Result<()> {
        let filename_bytes = filename.as_bytes();
        let aligned_fn_len = (filename_bytes.len() + 1 + 7) & !7;
        let sample_id_len = self.sample_id_tail_size();
        // header(8) + pid/tid(8) + addr(8) + len(8) + pgoff(8) + filename + sample_id
        let total_size = 8 + 8 + 8 + 8 + 8 + aligned_fn_len + sample_id_len;

        let header = PerfEventHeader {
            type_: PERF_RECORD_MMAP,
            misc: PERF_RECORD_MISC_KERNEL,
            size: total_size as u16,
        };

        let pid: u32 = u32::MAX; // -1 for kernel
        let tid: u32 = 0;

        self.write_event_header(&header)?;
        self.writer.write_all(&pid.to_ne_bytes())?;
        self.writer.write_all(&tid.to_ne_bytes())?;
        self.writer.write_all(&addr.to_ne_bytes())?;
        self.writer.write_all(&len.to_ne_bytes())?;
        self.writer.write_all(&pgoff.to_ne_bytes())?;
        self.writer.write_all(filename_bytes)?;
        let padding = aligned_fn_len - filename_bytes.len();
        let zeros = vec![0u8; padding];
        self.writer.write_all(&zeros)?;
        // Trailing sample_id: pid/tid are (u32::MAX, 0) per the kernel's
        // convention for kernel-side records.
        self.write_sample_id_tail(pid, tid, 0, 0)?;

        self.data_size += total_size as u64;
        Ok(())
    }

    /// Write a raw perf event record directly to the data section.
    ///
    /// The `raw_bytes` must contain a complete perf event record starting with
    /// a valid `perf_event_header` (type_, misc, size). The bytes are written
    /// as-is without any transformation, preserving exact binary compatibility
    /// with the kernel's perf ring buffer format.
    ///
    /// This is used by `pmu convert` to directly copy raw events from the
    /// .pmu file's task event region into perf.data, avoiding lossy reconstruction.
    pub fn write_raw_record(&mut self, raw_bytes: &[u8]) -> Result<()> {
        if raw_bytes.len() < 8 {
            anyhow::bail!(
                "raw record too small: {} bytes (minimum 8)",
                raw_bytes.len()
            );
        }
        self.writer.write_all(raw_bytes)?;
        self.data_size += raw_bytes.len() as u64;
        Ok(())
    }

    /// Borrowed-callchain entry point: same wire format as
    /// `write_stack_sample` but the caller passes the callchain as a slice
    /// rather than embedding a 1 KB `[u64; 128]` array in `StackSample`.
    /// Used by the streaming convert pipeline to write each sample directly
    /// from the fingerprint dict's `Vec<u64>` without copying.
    pub fn write_stack_sample_borrowed(
        &mut self,
        pid: u32,
        tid: u32,
        time: u64,
        cpu: u32,
        ip: u64,
        callchain: &[u64],
    ) -> Result<()> {
        let st = self.attr.sample_type;

        // Callchain length must fit in MAX_CALLCHAIN_DEPTH; longer chains are
        // truncated by the caller, but defensive-clamp here too.
        let chain_len = callchain.len().min(MAX_CALLCHAIN_DEPTH);

        // Calculate body size. IP, TID and TIME are fixed in systop output.
        let mut body_size: usize = 8 + 8 + 8; // IP + TID + TIME
        if st & PERF_SAMPLE_CPU != 0 {
            body_size += 8;
        } // cpu + reserved = 4+4
        if st & PERF_SAMPLE_CALLCHAIN != 0 {
            body_size += 8 + chain_len * 8;
        }

        let total_size = 8 + body_size;

        // Stack buffer: header(8) + ip(8) + tid(8) + time(8)
        //   + cpu(8) + nr(8) + callchain(MAX*8)
        const BUF_CAP: usize = 8 + 8 + 8 + 8 + 8 + 8 + MAX_CALLCHAIN_DEPTH * 8;
        let mut buf = [0u8; BUF_CAP];
        let mut pos = 0usize;

        // Write header with correct CPUMODE based on IP address
        let header = PerfEventHeader {
            type_: PERF_RECORD_SAMPLE,
            misc: cpumode_from_ip(ip),
            size: total_size as u16,
        };
        let hdr_bytes = unsafe {
            std::slice::from_raw_parts(
                &header as *const PerfEventHeader as *const u8,
                std::mem::size_of::<PerfEventHeader>(),
            )
        };
        buf[pos..pos + 8].copy_from_slice(hdr_bytes);
        pos += 8;

        buf[pos..pos + 8].copy_from_slice(&ip.to_ne_bytes());
        pos += 8;
        buf[pos..pos + 4].copy_from_slice(&pid.to_ne_bytes());
        buf[pos + 4..pos + 8].copy_from_slice(&tid.to_ne_bytes());
        pos += 8;
        buf[pos..pos + 8].copy_from_slice(&time.to_ne_bytes());
        pos += 8;
        if st & PERF_SAMPLE_CPU != 0 {
            buf[pos..pos + 4].copy_from_slice(&cpu.to_ne_bytes());
            buf[pos + 4..pos + 8].copy_from_slice(&0u32.to_ne_bytes()); // reserved
            pos += 8;
        }
        if st & PERF_SAMPLE_CALLCHAIN != 0 {
            let nr = chain_len as u64;
            buf[pos..pos + 8].copy_from_slice(&nr.to_ne_bytes());
            pos += 8;
            for i in 0..chain_len {
                buf[pos..pos + 8].copy_from_slice(&callchain[i].to_ne_bytes());
                pos += 8;
            }
        }

        // Single write_all call for the entire record
        self.writer.write_all(&buf[..pos])?;
        self.data_size += total_size as u64;
        Ok(())
    }

    /// Finalize: write feature sections + update header offsets
    pub fn finalize(mut self) -> Result<()> {
        self.finalize_inner()
    }

    fn finalize_inner(&mut self) -> Result<()> {
        if self.finalized {
            return Ok(());
        }
        self.finalized = true;

        // Update data_size in header
        self.header.data_size = self.data_size;

        // === Feature section layout ===
        // perf.data feature layout (after data section):
        //   1. Feature section INDEX: array of perf_file_section, one per set feature bit
        //      (ordered by ascending feature bit number)
        //   2. Feature DATA: the actual feature content, referenced by the index
        //
        // perf tools read the index first (at data_offset + data_size),
        // then use the index entries to seek to actual feature data.

        // Enumerate set feature bits in ascending order
        let feature_bits: Vec<u32> = {
            let mut bits = Vec::new();
            for word_idx in 0..4 {
                let word = self.header.flags[word_idx];
                for bit in 0..64 {
                    if word & (1u64 << bit) != 0 {
                        bits.push((word_idx * 64 + bit) as u32);
                    }
                }
            }
            bits
        };
        let index_size = (feature_bits.len() * 16) as u64; // 16 bytes per perf_file_section

        // Prepare feature data in memory first so we know offsets
        let mut feature_data_entries: Vec<Vec<u8>> = Vec::new();

        for &bit in &feature_bits {
            let data = match bit {
                HEADER_HOSTNAME => write_string_feature(&get_hostname()),
                HEADER_OSRELEASE => write_string_feature(&get_osrelease()),
                HEADER_ARCH => write_string_feature(&get_arch()),
                HEADER_NRCPUS => {
                    let (online, possible) = get_nrcpus();
                    nrcpus_to_bytes(online, possible)
                }
                _ => Vec::new(),
            };
            feature_data_entries.push(data);
        }

        // Feature index starts right after data section
        let index_offset = self.data_offset + self.data_size;
        // Feature data starts after the index
        let data_start = index_offset + index_size;

        // Calculate each feature data entry's file offset
        let mut feature_sections: Vec<(u64, u64)> = Vec::new();
        let mut off = data_start;
        for entry in &feature_data_entries {
            feature_sections.push((off, entry.len() as u64));
            off += entry.len() as u64;
        }

        // Write the feature section INDEX (array of perf_file_section)
        for &(offset, size) in &feature_sections {
            self.writer.write_all(&offset.to_ne_bytes())?;
            self.writer.write_all(&size.to_ne_bytes())?;
        }

        // Write the feature DATA
        for entry in &feature_data_entries {
            self.writer.write_all(entry)?;
        }

        // Seek back to beginning and update header
        self.writer.flush()?;
        let file = self.writer.get_mut();
        file.seek(SeekFrom::Start(0))?;
        file.write_all(self.header.to_bytes())?;
        file.flush()?;

        log::info!(
            "Finalized perf.data: data_size={} bytes, {} feature sections",
            self.data_size,
            feature_sections.len()
        );

        Ok(())
    }

    fn write_event_header(&mut self, header: &PerfEventHeader) -> Result<()> {
        let bytes = unsafe {
            std::slice::from_raw_parts(
                header as *const PerfEventHeader as *const u8,
                std::mem::size_of::<PerfEventHeader>(),
            )
        };
        self.writer.write_all(bytes)?;
        Ok(())
    }

    /// Size in bytes of the trailing `sample_id` struct that the kernel
    /// appends to every non-SAMPLE record when `sample_id_all = 1`.
    ///
    /// The tail is fixed to TID + TIME + CPU in our implementation.
    ///
    /// Returns 0 when `sample_id_all` is not set, regardless of
    /// `sample_type`.
    #[inline]
    fn sample_id_tail_size(&self) -> usize {
        if self.attr.sample_id_all() == 0 {
            return 0;
        }
        24
    }

    /// Write the trailing `sample_id` struct for a non-SAMPLE record.
    ///
    /// The field order must match exactly the kernel's layout (see
    /// `perf_event.h :: perf_event_header` comment on sample_id_all):
    /// `TID` (which is `pid:u32, tid:u32`), `TIME`, `CPU`
    /// (`cpu:u32, reserved:u32`). This is also the order the kernel uses
    /// in `perf_event__output_id_sample`.
    ///
    /// Synthesized records emitted by `pmu convert` for events that
    /// predate daemon start or follow shutdown pass `time = 0` and
    /// `cpu = 0`; perf places these before all real events on the
    /// timeline when sorting.
    #[inline]
    fn write_sample_id_tail(&mut self, pid: u32, tid: u32, time: u64, cpu: u32) -> Result<()> {
        if self.attr.sample_id_all() == 0 {
            return Ok(());
        }

        self.writer.write_all(&pid.to_ne_bytes())?;
        self.writer.write_all(&tid.to_ne_bytes())?;
        self.writer.write_all(&time.to_ne_bytes())?;
        self.writer.write_all(&cpu.to_ne_bytes())?;
        self.writer.write_all(&0u32.to_ne_bytes())?; // reserved
        Ok(())
    }
}

impl Drop for PerfDataWriter {
    fn drop(&mut self) {
        if !self.finalized {
            let _ = self.finalize_inner();
        }
    }
}

// Helper functions for feature sections

fn write_string_feature(s: &str) -> Vec<u8> {
    let mut buf = Vec::new();
    let len = s.len() as u32 + 1; // include null terminator
    buf.extend_from_slice(&len.to_ne_bytes());
    buf.extend_from_slice(s.as_bytes());
    buf.push(0); // null terminator
    // Pad to 8-byte alignment
    while buf.len() % 8 != 0 {
        buf.push(0);
    }
    buf
}

fn nrcpus_to_bytes(online: u32, available: u32) -> Vec<u8> {
    let mut buf = Vec::with_capacity(8);
    buf.extend_from_slice(&online.to_ne_bytes());
    buf.extend_from_slice(&available.to_ne_bytes());
    buf
}

fn get_hostname() -> String {
    std::fs::read_to_string("/proc/sys/kernel/hostname")
        .unwrap_or_else(|_| "unknown".to_string())
        .trim()
        .to_string()
}

fn get_osrelease() -> String {
    std::fs::read_to_string("/proc/sys/kernel/osrelease")
        .unwrap_or_else(|_| "unknown".to_string())
        .trim()
        .to_string()
}

fn get_arch() -> String {
    #[cfg(target_arch = "x86_64")]
    {
        "x86_64".to_string()
    }
    #[cfg(target_arch = "aarch64")]
    {
        "aarch64".to_string()
    }
    #[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
    {
        "unknown".to_string()
    }
}

fn get_nrcpus() -> (u32, u32) {
    let online = std::fs::read_to_string("/sys/devices/system/cpu/online")
        .ok()
        .and_then(|s| parse_cpu_range(&s))
        .unwrap_or(1);
    let possible = std::fs::read_to_string("/sys/devices/system/cpu/possible")
        .ok()
        .and_then(|s| parse_cpu_range(&s))
        .unwrap_or(online);
    (online, possible)
}

/// Parse CPU range string like "0-127" or "0-3,5-7" into count
fn parse_cpu_range(s: &str) -> Option<u32> {
    let s = s.trim();
    let mut count = 0u32;
    for part in s.split(',') {
        let part = part.trim();
        if let Some(dash) = part.find('-') {
            let start: u32 = part[..dash].parse().ok()?;
            let end: u32 = part[dash + 1..].parse().ok()?;
            count += end - start + 1;
        } else {
            let _: u32 = part.parse().ok()?;
            count += 1;
        }
    }
    Some(count)
}

// ============================================================================
// v8 compact record synthesizers / parsers
//
// Pure byte-level helpers shared by the /proc snapshot path (Systop Writer)
// and the runtime dispatch path (Reader + Systop Writer).  No channels, no
// shared state — every function is a deterministic function over input
// bytes and a `MemMapping`.
// ============================================================================

/// Synthesize a compact PERF_RECORD_FORK raw event for a process (tid = pid).
#[cfg(test)]
pub(crate) fn synthesize_fork_raw_event(pid: u32, ppid: u32) -> RawEventBytes {
    synthesize_fork_raw_event_full(pid, ppid, pid, ppid)
}

/// Synthesize a compact PERF_RECORD_FORK raw event with explicit tid/ptid.
///
/// v8 compact layout (32 B):
/// `[perf_header:8][pid:4][ppid:4][tid:4][ptid:4][time:8]`
///
/// The 24 B `sample_id` zero tail required by `sample_id_all=1` at kernel
/// level is **dropped on disk** (v8 F1); `convert` re-synthesizes it when
/// emitting `perf.data`.
#[cfg(test)]
pub(crate) fn synthesize_fork_raw_event_full(
    pid: u32,
    ppid: u32,
    tid: u32,
    ptid: u32,
) -> RawEventBytes {
    RawEventBytes(synthesize_fork_exit_compact(PERF_RECORD_FORK, pid, ppid, tid, ptid, 0).to_vec())
}

/// Emit a compact 32 B FORK **or** EXIT record as a byte array.
#[inline]
pub(crate) fn synthesize_fork_exit_compact(
    record_type: u32,
    pid: u32,
    ppid: u32,
    tid: u32,
    ptid: u32,
    time: u64,
) -> [u8; 32] {
    debug_assert!(record_type == PERF_RECORD_FORK || record_type == PERF_RECORD_EXIT);
    let mut buf = [0u8; 32];
    buf[0..4].copy_from_slice(&record_type.to_ne_bytes());
    buf[4..6].copy_from_slice(&0u16.to_ne_bytes());
    buf[6..8].copy_from_slice(&(32u16).to_ne_bytes());
    buf[8..12].copy_from_slice(&pid.to_ne_bytes());
    buf[12..16].copy_from_slice(&ppid.to_ne_bytes());
    buf[16..20].copy_from_slice(&tid.to_ne_bytes());
    buf[20..24].copy_from_slice(&ptid.to_ne_bytes());
    buf[24..32].copy_from_slice(&time.to_ne_bytes());
    buf
}

/// Parse a kernel-native `PERF_RECORD_MMAP` (type=1) record body into a
/// `MemMapping`.
///
/// `header_misc` is the 16-bit `header.misc` from the perf event header;
/// `is_exec` is derived as `(header_misc & PERF_RECORD_MISC_MMAP_DATA) == 0`.
pub(crate) fn parse_kernel_mmap_body(bytes: &[u8], header_misc: u16) -> Option<MemMapping> {
    const FIXED_PREFIX: usize = 8 + 4 + 4 + 8 + 8 + 8;
    if bytes.len() < FIXED_PREFIX {
        return None;
    }
    let addr = u64::from_ne_bytes(bytes[16..24].try_into().ok()?);
    let len = u64::from_ne_bytes(bytes[24..32].try_into().ok()?);
    let pgoff = u64::from_ne_bytes(bytes[32..40].try_into().ok()?);
    const SAMPLE_ID_LEN: usize = 24;
    let fname_end = bytes.len().saturating_sub(SAMPLE_ID_LEN).max(FIXED_PREFIX);
    let fname_region = &bytes[FIXED_PREFIX..fname_end];
    let name_end = fname_region
        .iter()
        .position(|&b| b == 0)
        .unwrap_or(fname_region.len());
    let filename = String::from_utf8_lossy(&fname_region[..name_end]).into_owned();
    Some(MemMapping {
        addr,
        len,
        pgoff,
        is_exec: (header_misc & PERF_RECORD_MISC_MMAP_DATA) == 0,
        filename,
    })
}
