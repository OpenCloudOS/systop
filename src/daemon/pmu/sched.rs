// Per-CPU sched tracepoint inputs and bounded timeline record decoding.

use std::ffi::CString;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use anyhow::{Context, Result, bail};

use super::core::pmu_file::RingSampleSlot;
use super::perf::{
    PERF_SAMPLE_CPU, PERF_SAMPLE_RAW, PERF_SAMPLE_TID, PERF_SAMPLE_TIME, PerfEventAttr,
    new_sampling_attr,
};
use perf_event_open_sys as sys;

/// Slot `_reserved` encoding for typed records.
///
/// Low three bits carry the kind; bits 3..15 carry state, bit 15 marks Unknown.
/// Typed records require the file's timeline flag.
pub mod kind {
    pub const PMU: u16 = 0;
    pub const SWITCH_OUT: u16 = 1;
    pub const SWITCH_IN: u16 = 2;
    pub const WAKEUP: u16 = 3;
    pub const WAKEUP_NEW: u16 = 4;
    pub const GAP: u16 = 5;
}

const KIND_MASK: u16 = 0x7;
const STATE_SHIFT: u32 = 3;
pub const STATE_UNKNOWN: u16 = 1 << 15;
pub const STATE_MAX: u64 = 0xfff;
pub const GAP_END: u64 = 1 << 8;

pub fn gap_slots(start: u64, end: u64, cpu: u32, reason: u64) -> [RingSampleSlot; 2] {
    [
        encode_sched_slot(kind::GAP, 0, 0, start.min(end), cpu, Some(reason)),
        encode_sched_slot(kind::GAP, 0, 0, end, cpu, Some(reason | GAP_END)),
    ]
}

/// Kind of a slot, or `None` when the value is not a known record type.
#[cfg(test)]
pub fn slot_kind(slot: &RingSampleSlot) -> Option<u16> {
    match slot._reserved & KIND_MASK {
        k @ (kind::PMU
        | kind::SWITCH_OUT
        | kind::SWITCH_IN
        | kind::WAKEUP
        | kind::WAKEUP_NEW
        | kind::GAP) => Some(k),
        _ => None,
    }
}

/// True when the slot carries a sched state record.
#[cfg(test)]
pub fn is_sched_slot(slot: &RingSampleSlot) -> bool {
    matches!(
        slot_kind(slot),
        Some(kind::SWITCH_OUT | kind::SWITCH_IN | kind::WAKEUP | kind::WAKEUP_NEW)
    )
}

/// Encode a state record into the existing 32-byte slot layout.
///
/// `pid` is the TGID resolved through the lifecycle index; `0` means the
/// thread's process could not be verified, which the report must show as
/// unknown rather than attributing the record to a guessed process.
pub fn encode_sched_slot(
    kind_value: u16,
    pid: u32,
    tid: u32,
    time: u64,
    cpu: u32,
    state: Option<u64>,
) -> RingSampleSlot {
    let state_bits = match state {
        Some(value) if value <= STATE_MAX => (value as u16) << STATE_SHIFT,
        Some(_) => STATE_UNKNOWN,
        None if kind_value == kind::SWITCH_OUT => STATE_UNKNOWN,
        None => 0,
    };
    RingSampleSlot {
        time,
        fingerprint: 0,
        pid,
        tid,
        cpu,
        callchain_len: 0,
        _reserved: (kind_value & KIND_MASK) | state_bits,
    }
}

/// Decode the state value carried by a switch-out slot.
#[cfg(test)]
pub fn slot_state(slot: &RingSampleSlot) -> u64 {
    ((slot._reserved >> STATE_SHIFT) & STATE_MAX as u16) as u64
}

#[cfg(test)]
pub fn state_is_unknown(slot: &RingSampleSlot) -> bool {
    slot._reserved & STATE_UNKNOWN != 0
}

/// A single tracepoint field location inside the RAW payload.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RawField {
    pub offset: usize,
    pub size: usize,
}

impl RawField {
    /// Read an unsigned value, mirroring the field's declared size.
    pub fn read(self, raw: &[u8]) -> Result<u64> {
        let end = self
            .offset
            .checked_add(self.size)
            .context("RAW field offset overflow")?;
        let bytes = raw
            .get(self.offset..end)
            .context("RAW field outside payload")?;
        match self.size {
            1 => Ok(bytes[0] as u64),
            2 => Ok(u16::from_ne_bytes(bytes.try_into()?) as u64),
            4 => Ok(u32::from_ne_bytes(bytes.try_into()?) as u64),
            8 => Ok(u64::from_ne_bytes(bytes.try_into()?)),
            _ => bail!("unsupported RAW field size {}", self.size),
        }
    }
}

/// Parsed field locations for one sched tracepoint.
#[derive(Debug, Clone, Copy)]
pub struct SchedFormat {
    /// `prev_pid` for sched_switch; the woken task for sched_wakeup.
    pub target: RawField,
    /// `next_pid` for sched_switch; absent for wakeup events.
    pub next: Option<RawField>,
    /// `prev_state` for sched_switch; absent for wakeup events.
    pub state: Option<RawField>,
}

/// Root directory of the sched tracepoints on this host.
pub fn sched_trace_root() -> Result<PathBuf> {
    for root in [
        "/sys/kernel/tracing/events/sched",
        "/sys/kernel/debug/tracing/events/sched",
    ] {
        if Path::new(root).join("sched_switch/id").is_file() {
            return Ok(PathBuf::from(root));
        }
    }
    bail!("sched tracefs is not readable; not mounting or changing permissions automatically")
}

fn read_format(root: &Path, event: &str) -> Result<String> {
    std::fs::read_to_string(root.join(event).join("format")).with_context(|| {
        format!("cannot read format for {event}; read-only diagnosis needs tracefs access")
    })
}

fn field(format: &str, name: &str) -> Result<RawField> {
    // Lines look like:
    //   field:pid_t prev_pid;\toffset:24;\tsize:4;\tsigned:1;
    for line in format.lines() {
        let Some(declaration) = line.trim().strip_prefix("field:") else {
            continue;
        };
        let parts: Vec<&str> = declaration.split(';').collect();
        let declared = parts
            .first()
            .and_then(|part| part.split_whitespace().last())
            .unwrap_or_default();
        if declared != name {
            continue;
        }
        let attr = |key: &str| -> Result<usize> {
            parts
                .iter()
                .find_map(|part| part.trim().strip_prefix(key))
                .with_context(|| format!("missing {key} for {name}"))?
                .trim()
                .parse()
                .with_context(|| format!("invalid {key} for {name}"))
        };
        return Ok(RawField {
            offset: attr("offset:")?,
            size: attr("size:")?,
        });
    }
    bail!("missing tracepoint field {name}")
}

/// Locate the fields used by the timeline state ledger.
///
/// The S/D report encoding is verified before use: a kernel that does not
/// report `S` or `D` in its `print fmt` is rejected instead of being
/// guessed from numeric state values.
pub fn sched_switch_format(root: &Path) -> Result<SchedFormat> {
    let format = read_format(root, "sched_switch")?;
    ensure_reports_sleep_states(&format)?;
    Ok(SchedFormat {
        target: field(&format, "prev_pid")?,
        next: Some(field(&format, "next_pid")?),
        state: Some(field(&format, "prev_state")?),
    })
}

/// Locate the woken-task field of a wakeup tracepoint.
pub fn sched_wakeup_format(root: &Path, event: &str) -> Result<SchedFormat> {
    let format = read_format(root, event)?;
    Ok(SchedFormat {
        target: field(&format, "pid")?,
        next: None,
        state: None,
    })
}

fn ensure_reports_sleep_states(format: &str) -> Result<()> {
    if !format.contains("\"S\"") || !format.contains("\"D\"") {
        bail!("sched_switch print fmt does not report S/D states; refusing to guess encoding");
    }
    Ok(())
}

/// Tracepoint id as required by `perf_event_attr.config`.
pub fn tracepoint_id(root: &Path, event: &str) -> Result<u64> {
    let raw = std::fs::read_to_string(root.join(event).join("id"))
        .with_context(|| format!("cannot read id for {event}"))?;
    raw.trim()
        .parse()
        .with_context(|| format!("invalid tracepoint id for {event}: {}", raw.trim()))
}

/// Build a period-1 tracepoint attr carrying only the timeline fields.
pub fn new_sched_attr(id: u64) -> PerfEventAttr {
    let mut attr = new_sampling_attr(
        sys::bindings::PERF_TYPE_TRACEPOINT,
        id,
        1,
        PERF_SAMPLE_TID | PERF_SAMPLE_TIME | PERF_SAMPLE_CPU | PERF_SAMPLE_RAW,
        true,
    );
    attr.set_disabled(1);
    attr.set_exclude_guest(1);
    attr.set_watermark(1);
    attr.__bindgen_anon_2.wakeup_watermark = 64 * 1024;
    attr
}

/// One decoded sched sample: the payload needed for thread state records.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SchedSample<'a> {
    /// TGID reported by the perf sample id.
    pub pid: u32,
    /// Thread reported by the perf sample id (the task running at capture).
    pub tid: u32,
    pub time: u64,
    pub cpu: u32,
    /// Tracepoint RAW payload.
    pub raw: &'a [u8],
}

/// Thread-level state records produced from raw sched events.
///
/// `SWITCH_OUT` and `SWITCH_IN` come from the same `sched_switch`: the
/// tracepoint fires while the outgoing task is still current, so only the
/// outgoing record can own a captured stack. The incoming record marks the
/// start of Running and never carries the other task's stack.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SchedRecord {
    SwitchOut {
        tid: u32,
        time: u64,
        cpu: u32,
        state: u64,
    },
    SwitchIn {
        tid: u32,
        time: u64,
        cpu: u32,
    },
    Wakeup {
        tid: u32,
        time: u64,
        cpu: u32,
    },
}

/// Build the two thread records for one `sched_switch`.
///
/// `sample.tid` must be the outgoing task; it is verified against the RAW
/// `prev_pid` so a mismatched kernel layout fails loudly instead of
/// attributing a stack to the wrong thread.
pub fn switch_records(sample: &SchedSample, format: &SchedFormat) -> Result<[SchedRecord; 2]> {
    let prev = format.target.read(sample.raw)? as u32;
    let state = format
        .state
        .context("sched_switch format has no prev_state")?
        .read(sample.raw)?;
    let next = format
        .next
        .context("sched_switch format has no next_pid")?
        .read(sample.raw)? as u32;
    if sample.tid != prev && sample.tid != u32::MAX {
        bail!(
            "sched_switch sample tid {} does not match RAW prev_pid {}",
            sample.tid,
            prev
        );
    }
    Ok([
        SchedRecord::SwitchOut {
            tid: prev,
            time: sample.time,
            cpu: sample.cpu,
            state,
        },
        SchedRecord::SwitchIn {
            tid: next,
            time: sample.time,
            cpu: sample.cpu,
        },
    ])
}

/// Build the record for a wakeup tracepoint.
///
/// The RAW target is the woken thread; the perf sample's own `tid` is the
/// task that ran at capture and must not be used as the woken identity.
pub fn wakeup_record(sample: &SchedSample, format: &SchedFormat) -> Result<SchedRecord> {
    let target = format.target.read(sample.raw)? as u32;
    if target == 0 {
        bail!("wakeup event has no target thread");
    }
    Ok(SchedRecord::Wakeup {
        tid: target,
        time: sample.time,
        cpu: sample.cpu,
    })
}

/// Decode a tracepoint sample body with the fixed timeline layout.
///
/// Layout: TID(u32 pid,u32 tid) TIME(u64) CPU(u32,u32) RAW(u32 size, bytes).
/// Returns an error instead of silently misreading when the record is
/// truncated or a field runs past the end.
#[cfg(test)]
pub fn decode_sched_sample(body: &[u8]) -> Result<SchedSample<'_>> {
    let mut position = 0usize;
    let mut take = |n: usize| -> Result<&[u8]> {
        let end = position.checked_add(n).context("sample length overflow")?;
        let slice = body.get(position..end).context("truncated sched sample")?;
        position = end;
        Ok(slice)
    };
    let identity = take(8)?;
    let pid = u32::from_ne_bytes(identity[..4].try_into()?);
    let tid = u32::from_ne_bytes(identity[4..].try_into()?);
    let time = u64::from_ne_bytes(take(8)?.try_into()?);
    let cpu = u32::from_ne_bytes(take(8)?[..4].try_into()?);
    let raw_len = u32::from_ne_bytes(take(4)?.try_into()?) as usize;
    let raw = take(raw_len)?;
    if position != body.len() {
        bail!("unexpected trailing bytes in sched sample");
    }
    if raw_len == 0 {
        bail!("sched sample carries no RAW payload");
    }
    Ok(SchedSample {
        pid,
        tid,
        time,
        cpu,
        raw,
    })
}

#[derive(Debug, Default, Clone, Copy)]
pub struct TimelineCounters {
    pub switch_events: u64,
    pub wakeup_events: u64,
    pub wakeup_new_events: u64,
    pub slots: u64,
    pub lost: u64,
    pub throttle: u64,
    pub decode_errors: u64,
    pub unknown_state: u64,
}

#[derive(Default)]
pub struct TimelineStats {
    pub switch_events: AtomicU64,
    pub wakeup_events: AtomicU64,
    pub wakeup_new_events: AtomicU64,
    pub slots: AtomicU64,
    pub lost: AtomicU64,
    pub throttle: AtomicU64,
    pub decode_errors: AtomicU64,
    pub unknown_state: AtomicU64,
}

impl TimelineStats {
    pub fn snapshot(&self) -> TimelineCounters {
        TimelineCounters {
            switch_events: self.switch_events.load(Ordering::Relaxed),
            wakeup_events: self.wakeup_events.load(Ordering::Relaxed),
            wakeup_new_events: self.wakeup_new_events.load(Ordering::Relaxed),
            slots: self.slots.load(Ordering::Relaxed),
            lost: self.lost.load(Ordering::Relaxed),
            throttle: self.throttle.load(Ordering::Relaxed),
            decode_errors: self.decode_errors.load(Ordering::Relaxed),
            unknown_state: self.unknown_state.load(Ordering::Relaxed),
        }
    }
}

pub(crate) struct SchedStream {
    pub ring: super::core::profiler::MmapRingBuffer,
    fd: OwnedFd,
    pub kind: u16,
    pub sample_type: u64,
    pub format: SchedFormat,
    pub with_stack: bool,
    pub last_time: u64,
}

/// Watched task ids above this count make the filter expression too large, so
/// capture falls back to every task instead of silently watching a subset.
pub(crate) const MAX_FILTER_IDS: usize = 512;

/// Default switch filters, used when every task is captured. The two switch
/// streams stay mutually exclusive so each switch is captured exactly once.
const DEFAULT_STACK_FILTER: &str = "prev_pid > 0 && (prev_state == 1 || prev_state == 2)";
const DEFAULT_PLAIN_FILTER: &str = "prev_pid == 0 || (prev_state != 1 && prev_state != 2)";

/// Expand configured process ids to the task ids the kernel reports.
///
/// A configured pid is kept as-is (its main thread shares the id) and every
/// current thread under `/proc/<pid>/task` is added. Processes that are not
/// running yet still yield their own id so a later refresh can pick them up.
pub(crate) fn resolve_timeline_ids(pids: &[u32]) -> Vec<u32> {
    let mut ids = Vec::new();
    for pid in pids {
        ids.push(*pid);
        if let Ok(entries) = std::fs::read_dir(format!("/proc/{pid}/task")) {
            for entry in entries.flatten() {
                if let Ok(tid) = entry.file_name().to_string_lossy().parse::<u32>() {
                    ids.push(tid);
                }
            }
        }
    }
    ids.sort_unstable();
    ids.dedup();
    ids
}

/// Kernel filter for one stream.
///
/// `ids` empty means every task. `all_tasks` builds a tautology for the
/// identity clause, which is the fallback when the watched set outgrows
/// [`MAX_FILTER_IDS`]. Wakeup streams carry no filter while watching all tasks.
pub(crate) fn stream_filter(
    kind: u16,
    with_stack: bool,
    ids: &[u32],
    all_tasks: bool,
) -> Option<String> {
    let clause = |field: &str| {
        if ids.is_empty() || all_tasks {
            format!("{field} >= 0")
        } else {
            ids.iter()
                .map(|id| format!("{field} == {id}"))
                .collect::<Vec<_>>()
                .join(" || ")
        }
    };
    if kind == kind::SWITCH_OUT {
        if ids.is_empty() && !all_tasks {
            return Some(if with_stack {
                DEFAULT_STACK_FILTER.to_string()
            } else {
                DEFAULT_PLAIN_FILTER.to_string()
            });
        }
        let identity = if with_stack {
            clause("prev_pid")
        } else {
            format!("{} || {}", clause("prev_pid"), clause("next_pid"))
        };
        let states = if with_stack {
            "(prev_state == 1 || prev_state == 2)"
        } else {
            "(prev_state != 1 && prev_state != 2)"
        };
        return Some(format!("({identity}) && {states}"));
    }
    if ids.is_empty() && !all_tasks {
        return None;
    }
    Some(format!("({})", clause("pid")))
}

pub(crate) struct SchedInput {
    pub streams: Vec<SchedStream>,
    pub next_stream: usize,
    pub started: bool,
    timeline_pids: Vec<u32>,
    current_ids: Option<Vec<u32>>,
    last_refresh: Option<std::time::Instant>,
}

impl SchedInput {
    pub fn open(cpu: u32, config: &super::core::profiler::PmuProfileConfig) -> Result<Self> {
        let root = sched_trace_root()?;
        let mut streams = Vec::with_capacity(4);
        let timeline_pids = config.timeline_pids.clone();
        let ids = resolve_timeline_ids(&timeline_pids);
        let all_tasks = ids.len() > MAX_FILTER_IDS;
        let current_ids = if timeline_pids.is_empty() {
            None
        } else if all_tasks {
            log::warn!(
                "timeline: {} watched task ids exceed {MAX_FILTER_IDS}; capturing every task",
                ids.len()
            );
            None
        } else {
            Some(ids)
        };
        for (name, kind, with_stack) in [
            ("sched_switch", kind::SWITCH_OUT, true),
            ("sched_switch", kind::SWITCH_OUT, false),
            ("sched_wakeup", kind::WAKEUP, false),
            ("sched_wakeup_new", kind::WAKEUP_NEW, false),
        ] {
            let format = if kind == kind::SWITCH_OUT {
                sched_switch_format(&root)?
            } else {
                sched_wakeup_format(&root, name)?
            };
            let mut attr = new_sched_attr(tracepoint_id(&root, name)?);
            if with_stack {
                attr.sample_type |= super::perf::PERF_SAMPLE_CALLCHAIN;
                attr.set_exclude_callchain_user(1);
                if config.live_dwarf_unwind {
                    attr.sample_type |=
                        super::perf::PERF_SAMPLE_REGS_USER | super::perf::PERF_SAMPLE_STACK_USER;
                    attr.sample_regs_user = super::perf::DWARF_REGS_MASK;
                    attr.sample_stack_user = config.dwarf_stack_size;
                }
            }
            let raw_fd = crate::collector::msr::perf_event_open(
                &attr,
                -1,
                cpu as i32,
                -1,
                sys::bindings::PERF_FLAG_FD_CLOEXEC as u64,
            )
            .with_context(|| format!("timeline: open {name} on CPU {cpu}"))?;
            let fd = unsafe { OwnedFd::from_raw_fd(raw_fd) };
            let expression = stream_filter(
                kind,
                with_stack,
                current_ids.as_deref().unwrap_or_default(),
                all_tasks,
            );
            if let Some(expression) = expression {
                let filter = CString::new(expression)?;
                anyhow::ensure!(
                    unsafe { sys::ioctls::SET_FILTER(fd.as_raw_fd(), filter.as_ptr().cast_mut()) }
                        == 0,
                    "timeline: filter {name} on CPU {cpu}: {}",
                    std::io::Error::last_os_error()
                );
            }
            let ring = super::core::profiler::MmapRingBuffer::new(fd.as_raw_fd(), 256)?;
            streams.push(SchedStream {
                ring,
                fd,
                kind,
                sample_type: attr.sample_type,
                format,
                with_stack,
                last_time: 0,
            });
        }
        Ok(Self {
            streams,
            next_stream: 0,
            started: false,
            timeline_pids,
            current_ids,
            last_refresh: Some(std::time::Instant::now()),
        })
    }

    /// Re-apply the kernel filters when the watched threads changed.
    ///
    /// Threads created after startup would otherwise never enter the filter, so
    /// the set is re-resolved at most once per second from the reader thread.
    pub fn refresh_filters(&mut self, cpu: u32) {
        if self.timeline_pids.is_empty() {
            return;
        }
        let Some(last) = self.last_refresh else {
            self.last_refresh = Some(std::time::Instant::now());
            return;
        };
        if last.elapsed() < std::time::Duration::from_secs(1) {
            return;
        }
        self.last_refresh = Some(std::time::Instant::now());
        let ids = resolve_timeline_ids(&self.timeline_pids);
        let all_tasks = ids.len() > MAX_FILTER_IDS;
        let next = if all_tasks { None } else { Some(ids) };
        if next == self.current_ids {
            return;
        }
        if all_tasks {
            log::warn!(
                "timeline: CPU {cpu} watched task ids now exceed {MAX_FILTER_IDS}; capturing every task"
            );
        }
        for stream in &self.streams {
            let Some(expression) = stream_filter(
                stream.kind,
                stream.with_stack,
                next.as_deref().unwrap_or_default(),
                all_tasks,
            ) else {
                continue;
            };
            let Ok(filter) = CString::new(expression) else {
                continue;
            };
            if unsafe { sys::ioctls::SET_FILTER(stream.fd.as_raw_fd(), filter.as_ptr().cast_mut()) }
                != 0
            {
                log::warn!(
                    "timeline: refresh filter on CPU {cpu} failed: {}",
                    std::io::Error::last_os_error()
                );
                return;
            }
        }
        self.current_ids = next;
    }

    pub fn fds(&self) -> impl Iterator<Item = i32> + '_ {
        self.streams.iter().map(|s| s.fd.as_raw_fd())
    }

    pub fn has_data(&self) -> bool {
        self.streams
            .iter()
            .any(|s| s.ring.data_head() > s.ring.tail())
    }

    pub fn disable(&self) {
        for fd in self.fds() {
            unsafe {
                sys::ioctls::DISABLE(fd, 0);
            }
        }
    }
}

pub(crate) struct DecodedSched<'a> {
    pub sample: SchedSample<'a>,
    pub chain: [u64; super::perf::MAX_CALLCHAIN_DEPTH],
    pub depth: usize,
    pub abi: u64,
    pub regs: [u64; super::perf::DWARF_REGS_COUNT],
    pub stack: &'a [u8],
}

pub(crate) fn decode_sample(body: &[u8], sample_type: u64) -> Result<DecodedSched<'_>> {
    use super::perf::{PERF_SAMPLE_CALLCHAIN, PERF_SAMPLE_REGS_USER, PERF_SAMPLE_STACK_USER};
    let base = PERF_SAMPLE_TID | PERF_SAMPLE_TIME | PERF_SAMPLE_CPU | PERF_SAMPLE_RAW;
    anyhow::ensure!(
        sample_type & base == base
            && sample_type
                & !(base | PERF_SAMPLE_CALLCHAIN | PERF_SAMPLE_REGS_USER | PERF_SAMPLE_STACK_USER)
                == 0,
        "unsupported sched layout"
    );
    let mut position = 0usize;
    let mut take = |n: usize| -> Result<&[u8]> {
        let end = position.checked_add(n).context("sched field overflow")?;
        let bytes = body.get(position..end).context("truncated sched sample")?;
        position = end;
        Ok(bytes)
    };
    let identity = take(8)?;
    let pid = u32::from_ne_bytes(identity[..4].try_into()?);
    let tid = u32::from_ne_bytes(identity[4..].try_into()?);
    let time = u64::from_ne_bytes(take(8)?.try_into()?);
    let cpu = u32::from_ne_bytes(take(8)?[..4].try_into()?);
    let mut chain = [0; super::perf::MAX_CALLCHAIN_DEPTH];
    let mut depth = 0;
    if sample_type & PERF_SAMPLE_CALLCHAIN != 0 {
        let n = usize::try_from(u64::from_ne_bytes(take(8)?.try_into()?))?;
        let bytes = take(n.checked_mul(8).context("sched callchain overflow")?)?;
        depth = n.min(chain.len());
        for (out, ip) in chain[..depth].iter_mut().zip(bytes.chunks_exact(8)) {
            *out = u64::from_ne_bytes(ip.try_into()?);
        }
    }
    let n = u32::from_ne_bytes(take(4)?.try_into()?) as usize;
    let raw = take(n)?;
    anyhow::ensure!(!raw.is_empty(), "missing sched RAW payload");
    let mut abi = 0;
    let mut regs = [0; super::perf::DWARF_REGS_COUNT];
    if sample_type & PERF_SAMPLE_REGS_USER != 0 {
        abi = u64::from_ne_bytes(take(8)?.try_into()?);
        if abi != 0 {
            anyhow::ensure!(abi == 2, "unsupported sched register ABI");
            for reg in &mut regs {
                *reg = u64::from_ne_bytes(take(8)?.try_into()?);
            }
        }
    }
    let mut stack = &[][..];
    if sample_type & PERF_SAMPLE_STACK_USER != 0 {
        let n = usize::try_from(u64::from_ne_bytes(take(8)?.try_into()?))?;
        if n != 0 {
            let bytes = take(n)?;
            let dynamic = usize::try_from(u64::from_ne_bytes(take(8)?.try_into()?))?;
            stack = bytes
                .get(..dynamic)
                .context("sched dynamic stack exceeds snapshot")?;
        }
    }
    anyhow::ensure!(position == body.len(), "unexpected trailing sched fields");
    Ok(DecodedSched {
        sample: SchedSample {
            pid,
            tid,
            time,
            cpu,
            raw,
        },
        chain,
        depth,
        abi,
        regs,
        stack,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn overflow_state_is_unknown_not_clamped() {
        let slot = encode_sched_slot(kind::SWITCH_OUT, 1, 2, 3, 0, Some(STATE_MAX + 1));
        assert!(state_is_unknown(&slot));
        assert_eq!(slot_state(&slot), 0);
        assert_eq!(slot_kind(&slot), Some(kind::SWITCH_OUT));
        assert!(state_is_unknown(&encode_sched_slot(
            kind::SWITCH_OUT,
            1,
            2,
            3,
            0,
            None
        )));
        assert!(!state_is_unknown(&encode_sched_slot(
            kind::SWITCH_OUT,
            1,
            2,
            3,
            0,
            Some(2)
        )));
    }

    #[test]
    fn system_wide_filters_stay_unchanged() {
        assert_eq!(
            stream_filter(kind::SWITCH_OUT, true, &[], false).as_deref(),
            Some(DEFAULT_STACK_FILTER)
        );
        assert_eq!(
            stream_filter(kind::SWITCH_OUT, false, &[], false).as_deref(),
            Some(DEFAULT_PLAIN_FILTER)
        );
        assert_eq!(stream_filter(kind::WAKEUP, false, &[], false), None);
    }

    #[test]
    fn watched_ids_appear_on_both_switch_sides_and_wakeups() {
        let ids = [7, 9];
        assert_eq!(
            stream_filter(kind::SWITCH_OUT, true, &ids, false).as_deref(),
            Some("(prev_pid == 7 || prev_pid == 9) && (prev_state == 1 || prev_state == 2)")
        );
        assert_eq!(
            stream_filter(kind::SWITCH_OUT, false, &ids, false).as_deref(),
            Some(
                "(prev_pid == 7 || prev_pid == 9 || next_pid == 7 || next_pid == 9) \
                 && (prev_state != 1 && prev_state != 2)"
            )
        );
        assert_eq!(
            stream_filter(kind::WAKEUP, false, &ids, false).as_deref(),
            Some("(pid == 7 || pid == 9)")
        );
    }

    #[test]
    fn oversized_watched_set_falls_back_to_every_task() {
        let ids: Vec<u32> = (1..=600).collect();
        let stack = stream_filter(kind::SWITCH_OUT, true, &ids, true).unwrap();
        assert!(stack.contains("prev_pid >= 0"));
        assert!(!stack.contains("prev_pid == "));
        let wakeup = stream_filter(kind::WAKEUP, false, &ids, true).unwrap();
        assert_eq!(wakeup, "(pid >= 0)");
    }

    #[test]
    fn resolve_timeline_ids_expands_threads_of_a_running_process() {
        assert!(resolve_timeline_ids(&[]).is_empty());
        let pid = std::process::id();
        let ids = resolve_timeline_ids(&[pid]);
        assert!(ids.contains(&pid));
        assert_eq!(ids, {
            let mut sorted = ids.clone();
            sorted.sort_unstable();
            sorted
        });
    }

    #[test]
    fn bounded_decode_stack_and_reject_bad_lengths() {
        use super::super::perf::{
            PERF_SAMPLE_CALLCHAIN, PERF_SAMPLE_REGS_USER, PERF_SAMPLE_STACK_USER,
        };
        let mut body = Vec::new();
        body.extend_from_slice(&4u32.to_ne_bytes());
        body.extend_from_slice(&5u32.to_ne_bytes());
        body.extend_from_slice(&10u64.to_ne_bytes());
        body.extend_from_slice(&2u64.to_ne_bytes());
        body.extend_from_slice(&2u64.to_ne_bytes());
        body.extend_from_slice(&((-128i64) as u64).to_ne_bytes());
        body.extend_from_slice(&0xffff_ffff_8100_0000u64.to_ne_bytes());
        body.extend_from_slice(&4u32.to_ne_bytes());
        body.extend_from_slice(&6u32.to_ne_bytes());
        body.extend_from_slice(&2u64.to_ne_bytes());
        for value in [7u64, 8, 9] {
            body.extend_from_slice(&value.to_ne_bytes());
        }
        body.extend_from_slice(&8u64.to_ne_bytes());
        body.extend_from_slice(&[1; 8]);
        body.extend_from_slice(&4u64.to_ne_bytes());
        let sample_type = PERF_SAMPLE_TID
            | PERF_SAMPLE_TIME
            | PERF_SAMPLE_CPU
            | PERF_SAMPLE_RAW
            | PERF_SAMPLE_CALLCHAIN
            | PERF_SAMPLE_REGS_USER
            | PERF_SAMPLE_STACK_USER;
        let decoded = decode_sample(&body, sample_type).unwrap();
        assert_eq!(decoded.regs, [7, 8, 9]);
        assert_eq!(decoded.stack, &[1; 4]);
        assert_eq!(decoded.depth, 2);
        let dynamic = body.len() - 8;
        body[dynamic..].copy_from_slice(&9u64.to_ne_bytes());
        assert!(decode_sample(&body, sample_type).is_err());
        assert!(decode_sample(&body[..dynamic], sample_type).is_err());
        body[dynamic..].copy_from_slice(&4u64.to_ne_bytes());
        body[24..32].copy_from_slice(&u64::MAX.to_ne_bytes());
        assert!(decode_sample(&body, sample_type).is_err());
    }

    const SWITCH_FORMAT: &str = "\tfield:unsigned short common_type;\toffset:0;\tsize:2;\tsigned:0;\n\
\tfield:char prev_comm[16];\toffset:8;\tsize:16;\tsigned:1;\n\
\tfield:pid_t prev_pid;\toffset:24;\tsize:4;\tsigned:1;\n\
\tfield:int prev_prio;\toffset:28;\tsize:4;\tsigned:1;\n\
\tfield:long prev_state;\toffset:32;\tsize:8;\tsigned:1;\n\
\tfield:char next_comm[16];\toffset:40;\tsize:16;\tsigned:1;\n\
\tfield:pid_t next_pid;\toffset:56;\tsize:4;\tsigned:1;\n\
\nprint fmt: \"prev_state=%s\", REC->prev_state, { 0x0001, \"S\" }, { 0x0002, \"D\" }";

    #[test]
    fn locates_switch_fields_and_requires_sd_encoding() {
        let format = SchedFormat {
            target: field(SWITCH_FORMAT, "prev_pid").unwrap(),
            next: Some(field(SWITCH_FORMAT, "next_pid").unwrap()),
            state: Some(field(SWITCH_FORMAT, "prev_state").unwrap()),
        };
        assert_eq!(
            format.target,
            RawField {
                offset: 24,
                size: 4
            }
        );
        assert_eq!(
            format.next.unwrap(),
            RawField {
                offset: 56,
                size: 4
            }
        );
        assert_eq!(
            format.state.unwrap(),
            RawField {
                offset: 32,
                size: 8
            }
        );
        assert!(ensure_reports_sleep_states(SWITCH_FORMAT).is_ok());
        assert!(ensure_reports_sleep_states("print fmt: \"x\"").is_err());
        assert!(field(SWITCH_FORMAT, "absent").is_err());
    }

    #[test]
    fn reads_raw_values_with_bounds() {
        let mut raw = vec![0u8; 64];
        raw[24..28].copy_from_slice(&7u32.to_ne_bytes());
        raw[32..40].copy_from_slice(&2u64.to_ne_bytes());
        raw[56..60].copy_from_slice(&9u32.to_ne_bytes());
        let format = SchedFormat {
            target: field(SWITCH_FORMAT, "prev_pid").unwrap(),
            next: Some(field(SWITCH_FORMAT, "next_pid").unwrap()),
            state: Some(field(SWITCH_FORMAT, "prev_state").unwrap()),
        };
        assert_eq!(format.target.read(&raw).unwrap(), 7);
        assert_eq!(format.state.unwrap().read(&raw).unwrap(), 2);
        assert_eq!(format.next.unwrap().read(&raw).unwrap(), 9);
        assert!(format.state.unwrap().read(&raw[..39]).is_err());
    }

    #[test]
    fn decodes_sample_and_rejects_truncation() {
        let mut body = Vec::new();
        body.extend_from_slice(&4u32.to_ne_bytes());
        body.extend_from_slice(&5u32.to_ne_bytes());
        body.extend_from_slice(&10u64.to_ne_bytes());
        body.extend_from_slice(&2u32.to_ne_bytes());
        body.extend_from_slice(&0u32.to_ne_bytes());
        body.extend_from_slice(&4u32.to_ne_bytes());
        body.extend_from_slice(&6u32.to_ne_bytes());
        let sample = decode_sched_sample(&body).unwrap();
        assert_eq!(
            (sample.pid, sample.tid, sample.time, sample.cpu),
            (4, 5, 10, 2)
        );
        assert_eq!(sample.raw, &6u32.to_ne_bytes());
        assert!(decode_sched_sample(&body[..body.len() - 1]).is_err());
        assert!(decode_sched_sample(&body[..8]).is_err());
    }

    fn switch_format() -> SchedFormat {
        SchedFormat {
            target: field(SWITCH_FORMAT, "prev_pid").unwrap(),
            next: Some(field(SWITCH_FORMAT, "next_pid").unwrap()),
            state: Some(field(SWITCH_FORMAT, "prev_state").unwrap()),
        }
    }

    fn switch_sample(tid: u32, raw: &[u8]) -> SchedSample<'_> {
        SchedSample {
            pid: tid,
            tid,
            time: 42,
            cpu: 3,
            raw,
        }
    }

    #[test]
    fn switch_produces_one_record_per_thread() {
        let mut raw = vec![0u8; 64];
        raw[24..28].copy_from_slice(&11u32.to_ne_bytes());
        raw[32..40].copy_from_slice(&2u64.to_ne_bytes());
        raw[56..60].copy_from_slice(&12u32.to_ne_bytes());
        let records = switch_records(&switch_sample(11, &raw), &switch_format()).unwrap();
        assert_eq!(
            records[0],
            SchedRecord::SwitchOut {
                tid: 11,
                time: 42,
                cpu: 3,
                state: 2
            }
        );
        assert_eq!(
            records[1],
            SchedRecord::SwitchIn {
                tid: 12,
                time: 42,
                cpu: 3
            }
        );
    }

    #[test]
    fn switch_rejects_sample_identity_mismatch() {
        let mut raw = vec![0u8; 64];
        raw[24..28].copy_from_slice(&11u32.to_ne_bytes());
        raw[32..40].copy_from_slice(&1u64.to_ne_bytes());
        raw[56..60].copy_from_slice(&12u32.to_ne_bytes());
        assert!(switch_records(&switch_sample(99, &raw), &switch_format()).is_err());
    }

    #[test]
    fn sched_slots_round_trip_and_stay_distinguishable() {
        let out = encode_sched_slot(kind::SWITCH_OUT, 4, 5, 42, 3, Some(2));
        let inbound = encode_sched_slot(kind::SWITCH_IN, 4, 6, 42, 3, None);
        let wake = encode_sched_slot(kind::WAKEUP, 4, 5, 43, 3, None);
        assert!(is_sched_slot(&out));
        assert!(is_sched_slot(&inbound));
        assert!(is_sched_slot(&wake));
        assert_eq!(slot_kind(&out), Some(kind::SWITCH_OUT));
        assert_eq!(slot_kind(&inbound), Some(kind::SWITCH_IN));
        assert_eq!(slot_state(&out), 2);
        assert_eq!(slot_state(&inbound), 0);
        assert!(!state_is_unknown(&out));
        let unknown = encode_sched_slot(kind::SWITCH_OUT, 4, 5, 42, 3, Some(STATE_MAX + 1));
        assert!(state_is_unknown(&unknown));
        let mut cpu = RingSampleSlot::new(4, 5, 42, 3, 7, 4);
        assert_eq!(slot_kind(&cpu), Some(kind::PMU));
        assert!(!is_sched_slot(&cpu));
        cpu._reserved = 0xf;
        assert_eq!(slot_kind(&cpu), None);
    }

    #[test]
    fn wakeup_uses_raw_target_not_captured_thread() {
        let mut raw = vec![0u8; 64];
        raw[24..28].copy_from_slice(&77u32.to_ne_bytes());
        let format = SchedFormat {
            target: field(SWITCH_FORMAT, "prev_pid").unwrap(),
            next: None,
            state: None,
        };
        let sample = SchedSample {
            pid: 5,
            tid: 5,
            time: 9,
            cpu: 1,
            raw: &raw,
        };
        assert_eq!(
            wakeup_record(&sample, &format).unwrap(),
            SchedRecord::Wakeup {
                tid: 77,
                time: 9,
                cpu: 1
            }
        );
        let mut no_target = raw.clone();
        no_target[24..28].copy_from_slice(&0u32.to_ne_bytes());
        let nameless = SchedSample {
            pid: 5,
            tid: 5,
            time: 9,
            cpu: 1,
            raw: &no_target,
        };
        assert!(wakeup_record(&nameless, &format).is_err());
    }
}
