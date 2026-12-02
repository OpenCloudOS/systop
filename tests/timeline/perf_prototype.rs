use std::collections::{BTreeMap, HashMap};
use std::ffi::CString;
use std::io::{BufRead, BufReader, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail, ensure};
use perf_event_open_sys as sys;
use serde::Serialize;

use super::callchain::CallchainFingerprint;
use super::profiler::MmapRingBuffer;
use crate::collector::msr::perf_event_open;
use crate::daemon::pmu::perf::{
    DWARF_REGS_MASK, DwarfSampleData, MAX_CALLCHAIN_DEPTH, PERF_COUNT_SW_CPU_CLOCK,
    PERF_SAMPLE_CALLCHAIN, PERF_SAMPLE_CPU, PERF_SAMPLE_REGS_USER, PERF_SAMPLE_STACK_USER,
    PERF_SAMPLE_TID, PERF_SAMPLE_TIME, PERF_TYPE_SOFTWARE, new_sampling_attr,
};
use crate::daemon::pmu::unwinder::DwarfUnwinder;

const RAW: u64 = sys::bindings::PERF_SAMPLE_RAW as u64;
const KERNEL: u64 = (-128i64) as u64;
const USER: u64 = (-512i64) as u64;
const BASE: u64 = PERF_SAMPLE_TID | PERF_SAMPLE_TIME | PERF_SAMPLE_CPU;
const STACK: u64 = PERF_SAMPLE_CALLCHAIN | PERF_SAMPLE_REGS_USER | PERF_SAMPLE_STACK_USER;

#[derive(Clone)]
struct Field {
    offset: usize,
    size: usize,
}

impl Field {
    fn value(&self, raw: &[u8]) -> Result<u64> {
        let bytes = raw
            .get(
                self.offset
                    ..self
                        .offset
                        .checked_add(self.size)
                        .context("field overflow")?,
            )
            .context("RAW field outside record")?;
        Ok(match bytes.len() {
            1 => bytes[0] as u64,
            2 => u16::from_ne_bytes(bytes.try_into()?) as u64,
            4 => u32::from_ne_bytes(bytes.try_into()?) as u64,
            8 => u64::from_ne_bytes(bytes.try_into()?),
            _ => bail!("unsupported RAW field size"),
        })
    }
}

fn field(format: &str, name: &str) -> Result<Field> {
    for line in format.lines() {
        let Some(declaration) = line.trim().strip_prefix("field:") else {
            continue;
        };
        let parts: Vec<_> = declaration.split(';').collect();
        if parts[0].split_whitespace().last() != Some(name) {
            continue;
        }
        let number = |key: &str| -> Result<usize> {
            parts
                .iter()
                .find_map(|part| part.trim().strip_prefix(key))
                .context("missing field attribute")?
                .parse()
                .context("invalid field attribute")
        };
        return Ok(Field {
            offset: number("offset:")?,
            size: number("size:")?,
        });
    }
    bail!("missing tracepoint field {name}")
}

struct Decoded<'a> {
    pid: u32,
    tid: u32,
    time: u64,
    cpu: u32,
    raw: &'a [u8],
    chain: [u64; MAX_CALLCHAIN_DEPTH],
    depth: usize,
    abi: u64,
    regs: [u64; 3],
    stack: &'a [u8],
    requested_stack: usize,
    chain_truncated: bool,
}

fn decode(body: &[u8], sample_type: u64) -> Result<Decoded<'_>> {
    let supported = BASE | RAW | PERF_SAMPLE_CALLCHAIN | STACK;
    ensure!(
        sample_type & !supported == 0 && sample_type & BASE == BASE,
        "unsupported prototype sample layout"
    );
    let mut position = 0usize;
    let mut take = |n: usize| -> Result<&[u8]> {
        let end = position.checked_add(n).context("sample length overflow")?;
        let result = body.get(position..end).context("truncated sample")?;
        position = end;
        Ok(result)
    };
    let identity = take(8)?;
    let pid = u32::from_ne_bytes(identity[..4].try_into()?);
    let tid = u32::from_ne_bytes(identity[4..].try_into()?);
    let time = u64::from_ne_bytes(take(8)?.try_into()?);
    let cpu = u32::from_ne_bytes(take(8)?[..4].try_into()?);
    let mut chain = [0; MAX_CALLCHAIN_DEPTH];
    let mut depth = 0;
    let mut chain_truncated = false;
    if sample_type & PERF_SAMPLE_CALLCHAIN != 0 {
        let n = usize::try_from(u64::from_ne_bytes(take(8)?.try_into()?))?;
        let bytes = take(n.checked_mul(8).context("callchain overflow")?)?;
        depth = n.min(MAX_CALLCHAIN_DEPTH);
        chain_truncated = n >= MAX_CALLCHAIN_DEPTH;
        for (out, ip) in chain[..depth].iter_mut().zip(bytes.chunks_exact(8)) {
            *out = u64::from_ne_bytes(ip.try_into()?);
        }
    }
    let raw = if sample_type & RAW != 0 {
        let n = u32::from_ne_bytes(take(4)?.try_into()?) as usize;
        take(n)?
    } else {
        &[]
    };
    let mut abi = 0;
    let mut regs = [0; 3];
    if sample_type & PERF_SAMPLE_REGS_USER != 0 {
        abi = u64::from_ne_bytes(take(8)?.try_into()?);
        if abi != 0 {
            ensure!(abi == 2, "prototype requires x86_64 user registers");
            for reg in &mut regs {
                *reg = u64::from_ne_bytes(take(8)?.try_into()?);
            }
        }
    }
    let mut stack = &[][..];
    let mut requested_stack = 0;
    if sample_type & PERF_SAMPLE_STACK_USER != 0 {
        requested_stack = usize::try_from(u64::from_ne_bytes(take(8)?.try_into()?))?;
        if requested_stack != 0 {
            let bytes = take(requested_stack)?;
            let dynamic = usize::try_from(u64::from_ne_bytes(take(8)?.try_into()?))?;
            stack = bytes
                .get(..dynamic)
                .context("dynamic stack exceeds snapshot")?;
        }
    }
    ensure!(position == body.len(), "unexpected trailing sample fields");
    Ok(Decoded {
        pid,
        tid,
        time,
        cpu,
        raw,
        chain,
        depth,
        abi,
        regs,
        stack,
        requested_stack,
        chain_truncated,
    })
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Switch,
    Wakeup,
    NewWakeup,
    EntryStack,
    Cpu,
}

struct Stream {
    ring: MmapRingBuffer,
    fd: OwnedFd,
    cpu: u32,
    kind: Kind,
    sample_type: u64,
    target: Option<Field>,
    next: Option<Field>,
    state: Option<Field>,
}

fn trace_root() -> Result<PathBuf> {
    for root in [
        "/sys/kernel/tracing/events/sched",
        "/sys/kernel/debug/tracing/events/sched",
    ] {
        if Path::new(root).join("sched_switch/id").is_file() {
            return Ok(root.into());
        }
    }
    bail!("sched tracefs is not readable; do not mount or change permissions automatically")
}

fn open_stream(
    root: &Path,
    cpu: u32,
    kind: Kind,
    snapshot: u32,
    partitioned: bool,
    live_unwind: bool,
) -> Result<Stream> {
    let (name, with_stack) = match kind {
        Kind::Switch => ("sched_switch", false),
        Kind::EntryStack => ("sched_switch", true),
        Kind::Wakeup => ("sched_wakeup", false),
        Kind::NewWakeup => ("sched_wakeup_new", false),
        Kind::Cpu => ("", true),
    };
    let (event_type, config, format) = if kind == Kind::Cpu {
        (PERF_TYPE_SOFTWARE, PERF_COUNT_SW_CPU_CLOCK, String::new())
    } else {
        let directory = root.join(name);
        (
            sys::bindings::PERF_TYPE_TRACEPOINT,
            std::fs::read_to_string(directory.join("id"))?
                .trim()
                .parse()?,
            std::fs::read_to_string(directory.join("format"))?,
        )
    };
    let stack_fields = if with_stack && live_unwind {
        STACK
    } else if with_stack {
        PERF_SAMPLE_CALLCHAIN
    } else {
        0
    };
    let sample_type = BASE | if kind == Kind::Cpu { 0 } else { RAW } | stack_fields;
    let mut attr = new_sampling_attr(
        event_type,
        config,
        if kind == Kind::Cpu { 99 } else { 1 },
        sample_type,
        kind != Kind::Cpu,
    );
    attr.set_disabled(1);
    attr.set_exclude_guest(1);
    attr.set_watermark(1);
    attr.wakeup_watermark = 64 * 1024;
    if with_stack && live_unwind {
        attr.sample_regs_user = DWARF_REGS_MASK;
        attr.sample_stack_user = snapshot;
        attr.set_exclude_callchain_user(1);
    }
    let fd = perf_event_open(
        &attr,
        -1,
        cpu as i32,
        -1,
        sys::bindings::PERF_FLAG_FD_CLOEXEC as u64,
    )?;
    let fd = unsafe { OwnedFd::from_raw_fd(fd) };
    if kind == Kind::EntryStack || (partitioned && kind == Kind::Switch) {
        ensure!(
            format.contains("\"S\"") && format.contains("\"D\""),
            "unverified S/D report state encoding"
        );
        let expression = if kind == Kind::EntryStack {
            "prev_pid > 0 && (prev_state == 1 || prev_state == 2)"
        } else {
            "prev_pid == 0 || (prev_state != 1 && prev_state != 2)"
        };
        let filter = CString::new(expression)?;
        let rc = unsafe { sys::ioctls::SET_FILTER(fd.as_raw_fd(), filter.as_ptr().cast_mut()) };
        ensure!(
            rc == 0,
            "tracepoint filter failed: {}",
            std::io::Error::last_os_error()
        );
    }
    let ring = MmapRingBuffer::new(fd.as_raw_fd(), 256)?;
    let (target, next, state) = match kind {
        Kind::Switch | Kind::EntryStack => (
            Some(field(&format, "prev_pid")?),
            Some(field(&format, "next_pid")?),
            Some(field(&format, "prev_state")?),
        ),
        Kind::Wakeup | Kind::NewWakeup => (Some(field(&format, "pid")?), None, None),
        Kind::Cpu => (None, None, None),
    };
    Ok(Stream {
        ring,
        fd,
        cpu,
        kind,
        sample_type,
        target,
        next,
        state,
    })
}

#[derive(Default, Serialize)]
struct Stats {
    switch_events: u64,
    switch_thread_records: u64,
    wakeup_events: u64,
    new_wakeup_events: u64,
    entry_stack_events: u64,
    cpu_samples: u64,
    input_bytes: u64,
    user_snapshot_bytes: u64,
    lost: u64,
    lost_by_stream: BTreeMap<String, u64>,
    throttle: u64,
    unavailable_sample_tids: u64,
    identity_mismatches: u64,
    wakeup_target_not_current: u64,
    missing_user_snapshot: u64,
    unwind_failures: u64,
    kernel_and_user_stacks: u64,
    user_stack_one_frame: u64,
    callchain_at_depth_limit: u64,
    target_entry_samples: u64,
    target_kernel_and_user: u64,
    target_missing_user_snapshot: u64,
    target_unwind_failures: u64,
    target_cpu_samples: u64,
    target_entry_kernel_only: u64,
    target_kernel_only_with_user_frames: u64,
    target_kernel_only_user_depth_counts: BTreeMap<usize, u64>,
    outside_workload_window: u64,
    matched_entry_records: u64,
    entry_raw_sequence_mismatches: u64,
    unmatched_entry_records: u64,
    entry_timestamp_difference_max_ns: u64,
    workload_start_ns: u64,
    workload_finish_ns: u64,
    target_state_counts: BTreeMap<u64, u64>,
    target_user_depth_counts: BTreeMap<usize, u64>,
    stack_fingerprint_checksum: u64,
    decode_ns: u64,
    unwind_ns: u64,
    collector_thread_cpu_ns: u64,
    elapsed_ns: u64,
    max_rss_kb: i64,
}

struct ChildGuard(std::process::Child);
impl Drop for ChildGuard {
    fn drop(&mut self) {
        if self.0.try_wait().ok().flatten().is_none() {
            let _ = self.0.kill();
        }
        let _ = self.0.wait();
    }
}

fn thread_cpu_ns() -> u64 {
    let mut ts = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    assert_eq!(
        unsafe { libc::clock_gettime(libc::CLOCK_THREAD_CPUTIME_ID, &mut ts) },
        0
    );
    ts.tv_sec as u64 * 1_000_000_000 + ts.tv_nsec as u64
}

fn run_trial(
    workload: &Path,
    mode: &str,
    seconds: f64,
    cpu: u32,
    scenario: &str,
    snapshot: u32,
    root: &Path,
) -> Result<serde_json::Value> {
    let parts: Vec<&str> = scenario.split('-').collect();
    let base = *parts.last().context("empty scenario")?;
    ensure!(
        matches!(base, "baseline" | "state" | "capture" | "full"),
        "invalid scenario base"
    );
    let with_stack = matches!(base, "capture" | "full");
    let with_unwind = matches!(base, "full");
    let partitioned = parts.contains(&"partition");
    let live_unwind = !parts.contains(&"nodwarf");
    let mut streams = Vec::new();
    if scenario != "baseline" {
        for kind in [Kind::Switch, Kind::Wakeup, Kind::NewWakeup] {
            streams.push(open_stream(
                root,
                cpu,
                kind,
                snapshot,
                partitioned,
                live_unwind,
            )?);
        }
    }
    if with_stack {
        streams.push(open_stream(
            root,
            cpu,
            Kind::EntryStack,
            snapshot,
            partitioned,
            live_unwind,
        )?);
        streams.push(open_stream(
            root,
            cpu,
            Kind::Cpu,
            snapshot,
            partitioned,
            live_unwind,
        )?);
    }
    let mut child = ChildGuard(
        Command::new(workload)
            .arg(mode)
            .arg(seconds.to_string())
            .arg("gated")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()?,
    );
    let target_pid = child.0.id();
    let mut affinity: libc::cpu_set_t = unsafe { std::mem::zeroed() };
    ensure!(
        (cpu as usize) < libc::CPU_SETSIZE as usize,
        "CPU outside affinity mask"
    );
    unsafe {
        libc::CPU_SET(cpu as usize, &mut affinity);
    }
    ensure!(
        unsafe {
            libc::sched_setaffinity(
                target_pid as i32,
                std::mem::size_of_val(&affinity),
                &affinity,
            )
        } == 0,
        "workload affinity failed"
    );
    let mut stdout = BufReader::new(child.0.stdout.take().context("missing workload output")?);
    let mut ready = String::new();
    stdout.read_line(&mut ready)?;
    ensure!(
        ready.trim() == format!("READY pid={target_pid}"),
        "workload readiness failed"
    );
    let mut polls: Vec<_> = streams
        .iter()
        .map(|stream| libc::pollfd {
            fd: stream.fd.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        })
        .collect();
    let mut bytes = vec![0; u16::MAX as usize];
    let mut dwarf = DwarfSampleData {
        regs_abi: 0,
        regs: [0; 3],
        stack_data: Vec::with_capacity(snapshot as usize),
        stack_dyn_size: 0,
    };
    let mut unwinder = DwarfUnwinder::new();
    let mut stats = Stats::default();
    let mut switch_entries = Vec::new();
    let mut stack_entries = Vec::new();
    let mut target_maps = HashMap::new();
    let mut record_times = Vec::new();
    let mut first_stream = 0;
    for stream in &streams {
        ensure!(
            unsafe { sys::ioctls::ENABLE(stream.fd.as_raw_fd(), 0) } == 0,
            "enable perf stream failed"
        );
    }
    let started = Instant::now();
    let cpu_started = thread_cpu_ns();
    child
        .0
        .stdin
        .take()
        .context("missing child input")?
        .write_all(b"x")?;
    let mut finished = None;
    let mut disabled = false;
    loop {
        ensure!(
            started.elapsed().as_secs_f64() < seconds + 10.0,
            "collector timeout"
        );
        let mut read_any = false;
        for index in 0..streams.len() {
            let stream_index = (first_stream + index) % streams.len();
            let stream = &mut streams[stream_index];
            let batch_start = Instant::now();
            for _ in 0..128 {
                if batch_start.elapsed() >= Duration::from_micros(250) {
                    break;
                }
                let Some(header) = stream.ring.peek_raw_event_header() else {
                    break;
                };
                let size = header.size as usize;
                ensure!(
                    size >= 8
                        && stream.ring.data_head().saturating_sub(stream.ring.tail())
                            >= size as u64,
                    "incomplete perf record"
                );
                let read = stream.ring.consume_raw_event_into(&mut bytes[..size]);
                ensure!(read == size, "inconsistent perf record size");
                stats.input_bytes += read as u64;
                read_any = true;
                let body = &bytes[8..size];
                if header.type_ == 2 {
                    let lost = u64::from_ne_bytes(
                        body.get(8..16).context("short lost record")?.try_into()?,
                    );
                    stats.lost += lost;
                    let name = match stream.kind {
                        Kind::Switch => "switch",
                        Kind::Wakeup => "wakeup",
                        Kind::NewWakeup => "wakeup_new",
                        Kind::EntryStack => "entry_stack",
                        Kind::Cpu => "cpu",
                    };
                    *stats.lost_by_stream.entry(name.into()).or_default() += lost;
                    continue;
                }
                if header.type_ == 5 {
                    stats.throttle += 1;
                    continue;
                }
                if header.type_ != 9 {
                    continue;
                }
                let decode_start = Instant::now();
                let sample = decode(body, stream.sample_type)?;
                stats.decode_ns += decode_start.elapsed().as_nanos() as u64;
                ensure!(sample.cpu == stream.cpu, "unexpected sample CPU");
                let target = stream
                    .target
                    .as_ref()
                    .map(|field| field.value(sample.raw))
                    .transpose()?
                    .unwrap_or(sample.tid as u64) as u32;
                let state = stream
                    .state
                    .as_ref()
                    .map(|field| field.value(sample.raw))
                    .transpose()?
                    .unwrap_or(0);
                ensure!(
                    record_times.len() < 2_000_000,
                    "prototype event budget exceeded; shorten trial"
                );
                record_times.push(sample.time);
                let identity_valid = sample.tid != u32::MAX
                    && (!matches!(stream.kind, Kind::Switch | Kind::EntryStack)
                        || sample.tid == target);
                let is_target = identity_valid && sample.pid == target_pid;
                if matches!(stream.kind, Kind::Switch | Kind::EntryStack) {
                    if sample.tid == u32::MAX {
                        stats.unavailable_sample_tids += 1;
                    } else if sample.tid != target {
                        stats.identity_mismatches += 1;
                    }
                }
                match stream.kind {
                    Kind::Switch => {
                        stats.switch_events += 1;
                        stats.switch_thread_records += 2;
                        if is_target {
                            *stats.target_state_counts.entry(state).or_default() += 1;
                        }
                        if matches!(state, 1 | 2) && target != 0 {
                            let next = stream
                                .next
                                .as_ref()
                                .context("missing next field")?
                                .value(sample.raw)? as u32;
                            switch_entries.push((sample.time, (target, next, state)));
                        }
                    }
                    Kind::Wakeup | Kind::NewWakeup => {
                        if stream.kind == Kind::Wakeup {
                            stats.wakeup_events += 1;
                        } else {
                            stats.new_wakeup_events += 1;
                        }
                        stats.wakeup_target_not_current += u64::from(sample.tid != target);
                    }
                    Kind::EntryStack | Kind::Cpu => {
                        if stream.kind == Kind::EntryStack {
                            stats.entry_stack_events += 1;
                            ensure!(
                                matches!(state, 1 | 2) && target != 0,
                                "entry filter selected non-S/D event"
                            );
                            let next = stream
                                .next
                                .as_ref()
                                .context("missing next field")?
                                .value(sample.raw)? as u32;
                            stack_entries.push((sample.time, (target, next, state)));
                            if partitioned {
                                stats.switch_events += 1;
                                stats.switch_thread_records += 2;
                                if is_target {
                                    *stats.target_state_counts.entry(state).or_default() += 1;
                                }
                            }
                            if is_target {
                                stats.target_entry_samples += 1;
                            }
                        } else {
                            stats.cpu_samples += 1;
                            stats.target_cpu_samples += u64::from(is_target);
                        }
                        stats.user_snapshot_bytes += sample.requested_stack as u64;
                        stats.callchain_at_depth_limit += u64::from(sample.chain_truncated);
                        if stream.kind == Kind::EntryStack && is_target && !live_unwind {
                            stats.target_entry_kernel_only += 1;
                            let kernel_only_depth = sample.chain[..sample.depth]
                                .iter()
                                .position(|&ip| ip == USER)
                                .map_or(0, |i| sample.depth - i - 1);
                            stats.target_kernel_only_with_user_frames +=
                                u64::from(kernel_only_depth > 0);
                            *stats
                                .target_kernel_only_user_depth_counts
                                .entry(kernel_only_depth)
                                .or_default() += 1;
                            target_maps.entry(target).or_insert_with(|| {
                                sample.chain[..sample.depth]
                                    .iter()
                                    .skip_while(|&&ip| ip != USER)
                                    .skip(1)
                                    .copied()
                                    .collect()
                            });
                        }
                        if sample.abi == 0 || sample.stack.is_empty() {
                            stats.missing_user_snapshot += 1;
                            stats.target_missing_user_snapshot += u64::from(is_target);
                            continue;
                        }
                        if !with_unwind || !is_target {
                            continue;
                        }
                        dwarf.regs_abi = sample.abi;
                        dwarf.regs = sample.regs;
                        dwarf.stack_data.clear();
                        dwarf.stack_data.extend_from_slice(sample.stack);
                        dwarf.stack_dyn_size = sample.stack.len() as u64;
                        let unwind_start = Instant::now();
                        let result =
                            unwinder.unwind(sample.pid, &dwarf, &sample.chain, sample.depth as u32);
                        stats.unwind_ns += unwind_start.elapsed().as_nanos() as u64;
                        match result {
                            Ok(chain) => {
                                let user_start = chain.iter().position(|&ip| ip == USER);
                                let user_depth = user_start.map_or(0, |i| chain.len() - i - 1);
                                let has_kernel =
                                    chain.iter().position(|&ip| ip == KERNEL).is_some_and(|i| {
                                        chain.get(i + 1).is_some_and(|&ip| ip != USER)
                                    });
                                stats.user_stack_one_frame += u64::from(user_depth <= 1);
                                stats.kernel_and_user_stacks +=
                                    u64::from(has_kernel && user_depth > 1);
                                if stream.kind == Kind::EntryStack && sample.pid == target_pid {
                                    *stats
                                        .target_user_depth_counts
                                        .entry(user_depth)
                                        .or_default() += 1;
                                    stats.target_kernel_and_user +=
                                        u64::from(has_kernel && user_depth > 1);
                                    if let Some(i) = user_start {
                                        target_maps
                                            .entry(target)
                                            .or_insert_with(|| chain[i + 1..].to_vec());
                                    }
                                }
                                stats.stack_fingerprint_checksum ^=
                                    CallchainFingerprint::from_raw_ips(&chain).as_u64();
                            }
                            Err(_) => {
                                stats.unwind_failures += 1;
                                stats.target_unwind_failures += 1;
                            }
                        }
                    }
                }
            }
            stream.ring.set_data_tail();
        }
        if !streams.is_empty() {
            first_stream = (first_stream + 1) % streams.len();
        }
        if finished.is_none() {
            finished = child.0.try_wait()?;
        }
        if finished.is_some() && !disabled {
            for stream in &streams {
                ensure!(
                    unsafe { sys::ioctls::DISABLE(stream.fd.as_raw_fd(), 0) } == 0,
                    "disable perf stream failed"
                );
            }
            disabled = true;
        } else if disabled && !read_any {
            break;
        }
        if !read_any {
            let rc = unsafe { libc::poll(polls.as_mut_ptr(), polls.len() as libc::nfds_t, 1) };
            if rc < 0 && std::io::Error::last_os_error().kind() != std::io::ErrorKind::Interrupted {
                bail!("poll failed: {}", std::io::Error::last_os_error());
            }
        }
    }
    stats.elapsed_ns = started.elapsed().as_nanos() as u64;
    stats.collector_thread_cpu_ns = thread_cpu_ns() - cpu_started;
    let mut usage: libc::rusage = unsafe { std::mem::zeroed() };
    ensure!(
        unsafe { libc::getrusage(libc::RUSAGE_SELF, &mut usage) } == 0,
        "getrusage failed"
    );
    stats.max_rss_kb = usage.ru_maxrss;
    ensure!(
        finished.context("workload not finished")?.success(),
        "workload failed"
    );
    let line = stdout
        .lines()
        .collect::<std::io::Result<Vec<_>>>()?
        .join("\n");
    let value = |key: &str| -> Result<u64> {
        line.split_whitespace()
            .find_map(|word| word.strip_prefix(key))
            .context("missing workload timestamp")?
            .parse()
            .context("invalid workload timestamp")
    };
    stats.workload_start_ns = value("start_ns=")?;
    stats.workload_finish_ns = value("finish_ns=")?;
    let in_window = |time: u64| time >= stats.workload_start_ns && time < stats.workload_finish_ns;
    stats.outside_workload_window = record_times
        .iter()
        .filter(|&&time| !in_window(time))
        .count() as u64;
    switch_entries.retain(|&(time, _)| in_window(time));
    stack_entries.retain(|&(time, _)| in_window(time));
    if with_stack && !partitioned {
        stats.unmatched_entry_records = switch_entries.len().abs_diff(stack_entries.len()) as u64;
    }
    for ((switch_time, switch_raw), (stack_time, stack_raw)) in
        switch_entries.iter().zip(&stack_entries)
    {
        if switch_raw != stack_raw {
            stats.entry_raw_sequence_mismatches += 1;
        } else {
            stats.matched_entry_records += 1;
            stats.entry_timestamp_difference_max_ns = stats
                .entry_timestamp_difference_max_ns
                .max(switch_time.abs_diff(*stack_time));
        }
    }
    let trial_valid = stats.lost == 0
        && stats.throttle == 0
        && stats.identity_mismatches == 0
        && (!with_stack || stats.entry_stack_events > 0)
        && (!with_stack
            || partitioned
            || (stats.entry_raw_sequence_mismatches == 0 && stats.unmatched_entry_records == 0));
    Ok(
        serde_json::json!({"scenario": scenario, "workload": mode, "snapshot_bytes": snapshot,
        "cpu": cpu, "all_system_capture_on_selected_cpu": true, "workload_result": line,
        "trial_valid": trial_valid, "partitioned_switch_capture": partitioned,
        "live_dwarf_unwind": live_unwind,
        "stats": stats,
        "first_target_user_ips": if live_unwind { target_maps.clone() }
            else { HashMap::new() },
        "first_kernel_only_user_ips": if live_unwind { HashMap::new() } else { target_maps },
        "limitations": ["test-only prototype, no .pmu persistence or lifecycle sideband",
            "entry correlation validates ordered RAW tuples; perf timestamps need not be equal",
            "only correlation is workload-window filtered; counters include reported outside-window events",
            "full scenario unwinds controlled workload only; other system stacks counted but not opened",
            "collector thread CPU excludes event-path CPU charged to workload and other threads",
            "RSS is process cumulative high-water mark, not independent trial RSS",
            "user depth is observed frames, not proof of complete unwind"]}),
    )
}

#[test]
#[ignore = "requires tracefs access and perf privileges; bounded live capture"]
#[cfg(target_arch = "x86_64")]
fn perf_prototype_live() -> Result<()> {
    let workload =
        PathBuf::from(std::env::var("TIMELINE_WORKLOAD").context("set TIMELINE_WORKLOAD")?);
    ensure!(
        workload.is_absolute() && workload.is_file(),
        "workload must be an existing absolute path"
    );
    let metadata = std::fs::metadata(&workload)?;
    ensure!(
        metadata.mode() & 0o022 == 0,
        "workload must not be group/world writable"
    );
    let cpu: u32 = std::env::var("TIMELINE_CPU")
        .unwrap_or_else(|_| "31".into())
        .parse()?;
    let seconds: f64 = std::env::var("TIMELINE_SECONDS")
        .unwrap_or_else(|_| "1".into())
        .parse()?;
    ensure!(
        seconds.is_finite() && (0.1..=10.0).contains(&seconds),
        "seconds must be 0.1..10"
    );
    let snapshot: u32 = std::env::var("TIMELINE_STACK_BYTES")
        .unwrap_or_else(|_| "8192".into())
        .parse()?;
    ensure!(
        (512..=16384).contains(&snapshot) && snapshot % 8 == 0,
        "invalid snapshot budget"
    );
    let mode = std::env::var("TIMELINE_MODE").unwrap_or_else(|_| "sleep".into());
    ensure!(
        matches!(mode.as_str(), "sleep" | "yield" | "pingpong"),
        "invalid workload mode"
    );
    let scenario = std::env::var("TIMELINE_SCENARIO").unwrap_or_else(|_| "full".into());
    ensure!(
        matches!(
            scenario.as_str(),
            "baseline"
                | "state"
                | "capture"
                | "full"
                | "partition-capture"
                | "partition-full"
                | "nodwarf-capture"
                | "nodwarf-full"
        ),
        "invalid scenario"
    );
    let root = trace_root()?;
    let result = run_trial(&workload, &mode, seconds, cpu, &scenario, snapshot, &root)?;
    println!("TIMELINE_PROTOTYPE {result}");
    ensure!(
        result["trial_valid"] == true,
        "capture trial invalid: inspect lost and correlation counters"
    );
    Ok(())
}

#[test]
fn decode_state_and_reject_truncated_raw() -> Result<()> {
    let mut body = Vec::new();
    body.extend_from_slice(&4u32.to_ne_bytes());
    body.extend_from_slice(&5u32.to_ne_bytes());
    body.extend_from_slice(&10u64.to_ne_bytes());
    body.extend_from_slice(&2u32.to_ne_bytes());
    body.extend_from_slice(&0u32.to_ne_bytes());
    body.extend_from_slice(&4u32.to_ne_bytes());
    body.extend_from_slice(&6u32.to_ne_bytes());
    let decoded = decode(&body, BASE | RAW)?;
    assert_eq!(
        (decoded.pid, decoded.tid, decoded.time, decoded.cpu),
        (4, 5, 10, 2)
    );
    assert_eq!(decoded.raw, &6u32.to_ne_bytes());
    assert!(decode(&body[..body.len() - 1], BASE | RAW).is_err());
    assert!(decode(&body, BASE | RAW | (1 << 11)).is_err());
    Ok(())
}

#[test]
fn decode_stack_layout_and_invalid_dynamic_size() -> Result<()> {
    let mut body = Vec::new();
    body.extend_from_slice(&4u32.to_ne_bytes());
    body.extend_from_slice(&5u32.to_ne_bytes());
    body.extend_from_slice(&10u64.to_ne_bytes());
    body.extend_from_slice(&2u64.to_ne_bytes());
    body.extend_from_slice(&2u64.to_ne_bytes());
    body.extend_from_slice(&KERNEL.to_ne_bytes());
    body.extend_from_slice(&0xffff_ffff_8100_0000u64.to_ne_bytes());
    body.extend_from_slice(&4u32.to_ne_bytes());
    body.extend_from_slice(&6u32.to_ne_bytes());
    body.extend_from_slice(&2u64.to_ne_bytes());
    for reg in [7u64, 8, 9] {
        body.extend_from_slice(&reg.to_ne_bytes());
    }
    body.extend_from_slice(&8u64.to_ne_bytes());
    body.extend_from_slice(&[1; 8]);
    body.extend_from_slice(&4u64.to_ne_bytes());
    let decoded = decode(&body, BASE | RAW | STACK)?;
    assert_eq!(decoded.regs, [7, 8, 9]);
    assert_eq!(decoded.stack, &[1; 4]);
    assert_eq!(
        &decoded.chain[..decoded.depth],
        &[KERNEL, 0xffff_ffff_8100_0000]
    );
    let dynamic_offset = body.len() - 8;
    body[dynamic_offset..].copy_from_slice(&9u64.to_ne_bytes());
    assert!(decode(&body, BASE | RAW | STACK).is_err());
    assert!(decode(&body[..dynamic_offset], BASE | RAW | STACK).is_err());
    Ok(())
}

#[test]
fn format_field_checks_bounds() -> Result<()> {
    let format = "field:pid_t pid; offset:4; size:4; signed:1;\nfield:long state; offset:8; size:8; signed:1;";
    let pid = field(format, "pid")?;
    let state = field(format, "state")?;
    let mut raw = vec![0; 16];
    raw[4..8].copy_from_slice(&42u32.to_ne_bytes());
    raw[8..16].copy_from_slice(&256u64.to_ne_bytes());
    assert_eq!(pid.value(&raw)?, 42);
    assert_eq!(state.value(&raw)?, 256);
    assert!(state.value(&raw[..15]).is_err());
    assert!(field(format, "missing").is_err());
    Ok(())
}
