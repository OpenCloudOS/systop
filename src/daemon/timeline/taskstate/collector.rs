use std::{
    collections::HashMap,
    os::fd::AsRawFd,
    path::Path,
    sync::Arc,
    thread::{self, JoinHandle},
};

use anyhow::{Context, Result, ensure};
use aya::{
    EbpfLoader,
    maps::{
        Array, HashMap as BpfHashMap, MapData, PerCpuArray, PerfEventArray, StackTraceMap,
        perf::{PerfEvent, PerfEventArrayBuffer},
    },
    programs::TracePoint,
};

use super::{
    config::TaskstateConfig,
    file::{self, ObservedIdentity, Record},
    format::Settings,
    identity::{Known, Targets},
};
use crate::daemon::pmu::{
    eventfd::{EpollWaker, EventFd},
    metadata::RawTaskRecords,
};

#[repr(C, align(8))]
struct AlignedObject([u8; include_bytes!("../../../../bpf/taskstate.bpf.o").len()]);
static BPF_OBJECT: AlignedObject =
    AlignedObject(*include_bytes!("../../../../bpf/taskstate.bpf.o"));

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
struct Event {
    start_ns: u64,
    end_ns: u64,
    thread_generation: u64,
    process_generation: u64,
    tgid: u32,
    tid: u32,
    state: u32,
    flags: u32,
    entry_cpu: u32,
    wake_cpu: u32,
    run_cpu: u32,
    kernel_id: i32,
    user_id: i32,
    pad: u32,
    comm: [u8; 16],
}
#[repr(C)]
#[derive(Clone, Copy, Default)]
struct TaskContext {
    event: Event,
    phase: u32,
    version: u32,
}
#[repr(C)]
#[derive(Clone, Copy, Default)]
struct Wake {
    generation: u64,
    wake_ns: u64,
    cpu: u32,
    pad: u32,
}
#[repr(C)]
#[derive(Clone, Copy)]
struct Candidate {
    fork_ns: u64,
    wake_ns: u64,
    first_in_ns: u64,
    parent_tgid: u32,
    pad: u32,
}
unsafe impl aya::Pod for Candidate {}
unsafe impl aya::Pod for Event {}
unsafe impl aya::Pod for TaskContext {}
unsafe impl aya::Pod for Wake {}

pub(crate) fn boot_id() -> Result<[u8; 16]> {
    parse_boot_id(&std::fs::read_to_string("/proc/sys/kernel/random/boot_id")?)
}
fn parse_boot_id(text: &str) -> Result<[u8; 16]> {
    let hex: String = text.trim().chars().filter(|&c| c != '-').collect();
    ensure!(hex.len() == 32 && hex.is_ascii(), "invalid boot identity");
    let mut result = [0; 16];
    for (index, byte) in result.iter_mut().enumerate() {
        *byte = u8::from_str_radix(&hex[index * 2..index * 2 + 2], 16)?;
    }
    Ok(result)
}
pub(crate) fn clock_ns(clock: libc::clockid_t) -> Result<u64> {
    let mut time: libc::timespec = unsafe { std::mem::zeroed() };
    ensure!(
        unsafe { libc::clock_gettime(clock, &mut time) } == 0,
        "clock_gettime: {}",
        std::io::Error::last_os_error()
    );
    ensure!(
        time.tv_sec >= 0 && (0..1_000_000_000).contains(&time.tv_nsec),
        "invalid clock value"
    );
    (time.tv_sec as u64)
        .checked_mul(1_000_000_000)
        .and_then(|value| value.checked_add(time.tv_nsec as u64))
        .context("clock overflow")
}
pub(super) fn preflight(config: &TaskstateConfig) -> Result<Targets> {
    super::format::load()?;
    let targets = Targets::open(&config.target_pids, clock_ns(libc::CLOCK_MONOTONIC)?)?;
    for (target, _) in targets.processes.values() {
        target.validate()?;
    }
    let _ = boot_id()?;
    Ok(targets)
}

pub(crate) struct Worker {
    wake: Arc<EventFd>,
    handle: JoinHandle<Result<file::LossCounts>>,
}
impl Worker {
    pub(crate) fn start(
        config: &TaskstateConfig,
        mut targets: Targets,
        session: super::PmuSession,
    ) -> Result<Self> {
        let mut settings = super::format::load()?;
        settings.thresholds = [
            config.sleep_threshold_us,
            config.dstate_threshold_us,
            config.runnable_threshold_us,
        ]
        .map(|value| value * 1000);
        let offset = i64::try_from(session.offset_ns).context("PMU time offset exceeds i64")?;
        let ticks = unsafe { libc::sysconf(libc::_SC_CLK_TCK) };
        ensure!(ticks > 0, "invalid process clock ticks");
        let pairing = file::Pairing::from_pmu(&session.header, session.file_size);
        let pmu_path = session.path;
        let reader = crate::daemon::pmu::core::pmu_file::PmuFileReader::open(&pmu_path)?;
        let metadata = RawTaskRecords::open(&reader)?;
        let mut bpf = EbpfLoader::new().btf(None).load(&BPF_OBJECT.0)
            .context("taskstate BPF load failed; check permissions, tracepoint helpers, perf event array and dual stack-trace map support")?;
        let mut control =
            Array::<_, Settings>::try_from(bpf.take_map("settings").context("missing settings")?)?;
        let mut processes = BpfHashMap::<_, u32, u64>::try_from(
            bpf.take_map("target_tgids")
                .context("missing process filter")?,
        )?;
        let mut known = BpfHashMap::<_, u32, Known>::try_from(
            bpf.take_map("known").context("missing thread identities")?,
        )?;
        let contexts = BpfHashMap::<_, u32, TaskContext>::try_from(
            bpf.take_map("contexts").context("missing contexts")?,
        )?;
        let mut candidates = BpfHashMap::<_, u32, Candidate>::try_from(
            bpf.take_map("candidates")
                .context("missing candidate observations")?,
        )?;
        let wakes = BpfHashMap::<_, u32, Wake>::try_from(
            bpf.take_map("wakes").context("missing wake records")?,
        )?;
        let counts =
            PerCpuArray::<_, u64>::try_from(bpf.take_map("counts").context("missing counters")?)?;
        let stacks =
            StackTraceMap::try_from(bpf.take_map("stacks").context("missing entry stacks")?)?;
        let mut probe = Array::<_, [i64; 2]>::try_from(
            bpf.take_map("probe")
                .context("missing stack capability probe")?,
        )?;
        probe.set(0, [i64::MIN; 2], 0)?;
        let mut events =
            PerfEventArray::try_from(bpf.take_map("events").context("missing perf outputs")?)?;
        let stop = Arc::new(EventFd::new()?);
        let mut buffers = HashMap::new();
        let online = aya::util::online_cpus().map_err(|(_, error)| error)?;
        for cpu in &online {
            buffers.insert(*cpu, events.open(*cpu, Some(16))?);
        }
        let fds: Vec<_> = buffers.values().map(AsRawFd::as_raw_fd).collect();
        let mut poller = EpollWaker::new(&fds, stop.as_raw_fd())?;
        let mut links = Vec::new();
        for (name, event) in [
            ("taskstate_wakeup", "sched_wakeup"),
            ("taskstate_wakeup_new", "sched_wakeup_new"),
            ("taskstate_fork", "sched_process_fork"),
            ("taskstate_exit", "sched_process_exit"),
            ("taskstate_switch", "sched_switch"),
        ] {
            let program: &mut TracePoint = bpf
                .program_mut(name)
                .with_context(|| format!("missing {name}"))?
                .try_into()?;
            program.load().with_context(|| {
                format!("{name}: verifier rejected required taskstate helpers or instruction set")
            })?;
            let link = program
                .attach("sched", event)
                .with_context(|| format!("cannot attach {event}"))?;
            links.push(program.take_link(link)?);
        }
        settings.enabled = 1;
        settings.pad = std::process::id();
        control.set(0, settings, 0)?;
        thread::spawn(|| thread::sleep(std::time::Duration::from_millis(50)))
            .join()
            .map_err(|_| anyhow::anyhow!("stack probe thread panicked"))?;
        settings.enabled = 0;
        settings.pad = 0;
        control.set(0, settings, 0)?;
        let probe_result = probe.get(&0, 0)?;
        ensure!(
            probe_result[0] >= 0 && probe_result[1] >= 0,
            "taskstate S/D entry stack self-test did not succeed (kernel={}, user={}, counters={:?}); unobserved sentinels mean the probe did not run, not proven missing stack support",
            probe_result[0],
            probe_result[1],
            counters(&counts)?
        );
        for (name, id) in ["kernel", "user"].into_iter().zip(probe_result) {
            let stack = stacks
                .get(&u32::try_from(id)?, 0)
                .with_context(|| format!("cannot decode {name} stack self-test"))?;
            ensure!(
                stack.frames().iter().any(|frame| frame.ip != 0),
                "{name} stack self-test returned no addresses"
            );
        }
        for (&pid, (pinned, generation)) in &targets.processes {
            pinned.validate()?;
            processes.insert(pid, *generation, 0)?;
        }
        settings.enabled = 2;
        control.set(0, settings, 0)?;
        for (&tid, (pinned, value)) in &targets.threads {
            if pinned.validate().is_ok() {
                known.insert(tid, *value, 1)?;
                if pinned.validate().is_err()
                    && known
                        .get(&tid, 0)
                        .is_ok_and(|current| current.generation == value.generation)
                {
                    let _ = known.remove(&tid);
                }
            }
        }
        let size = config.capacity_mb * 1024 * 1024;
        let identity = file::Identity {
            boot_id: boot_id()?,
            pairing,
        };
        // A reused ring can become incompatible after a reboot (boot_id), a
        // PMU rebuild (--clean changes the pairing) or a capacity_mb change.
        // Only that specific error is auto-healed by dropping the old ring;
        // v1 read-only, unpublished-overwrite and permission/header errors
        // must keep failing loudly instead of silently discarding history.
        let mut writer = match file::Writer::create_v2(&config.output, size, identity) {
            Ok(writer) => writer,
            Err(error) if super::lifecycle::is_incompatible_reuse_error(&error) => {
                let (writer, discarded) =
                    super::lifecycle::rebuild_incompatible(&config.output, size, identity)?;
                log::warn!(
                    "timeline: discarded {} retained record(s) from incompatible ring; collection continues with a fresh ring",
                    discarded.unwrap_or(0)
                );
                writer
            }
            Err(error) => return Err(error.into()),
        };
        let start = clock_ns(libc::CLOCK_MONOTONIC)?;
        let wall = wallclock(start, offset).context("taskstate start time overflow")?;
        writer.begin_session(offset, wall, ticks as u64)?;
        let wake = stop.clone();
        let thresholds = settings.thresholds;
        let (ready_tx, ready_rx) = std::sync::mpsc::sync_channel(1);
        let handle = thread::Builder::new().name("taskstate".into()).spawn(move || -> Result<file::LossCounts> {
            let _bpf = bpf;
            let _reader = reader;
            let mut user_loss = file::LossCounts::default();
            let mut cache: HashMap<(u32, u64), Known> = targets.threads.iter().map(|(&tid, (_, value))| ((tid, value.generation), *value)).collect();
            let result = (|| -> Result<()> {
                settings.enabled = 1;
                control.set(0, settings, 0)?;
                ready_tx.send(()).context("startup waiter disconnected")?;
                let mut maintenance = start;
                while poller.wait(1000) {
                    let end = clock_ns(libc::CLOCK_MONOTONIC)?;
                    for buffer in buffers.values_mut() { drain(buffer, &known, &stacks, &metadata, &mut targets, &mut cache, &mut writer, &mut user_loss, offset, None)?; }
                    if end.saturating_sub(maintenance) < 1_000_000_000 { continue; }
                    maintenance = end;
                    let expired: Vec<_> = candidates.iter().take(4096).filter_map(|entry| entry.ok())
                        .filter(|(_, candidate)| end.saturating_sub(candidate.fork_ns) >= 5_000_000_000).map(|(tid, _)| tid).collect();
                    for tid in expired { if candidates.remove(&tid).is_ok() { user_loss.transition_missed = user_loss.transition_missed.saturating_add(1); } }
                    let online = aya::util::online_cpus().map_err(|(_, error)| error)?;
                    let mut changed = false;
                    for cpu in online { if let std::collections::hash_map::Entry::Vacant(entry) = buffers.entry(cpu) {
                        let buffer = events.open(cpu, Some(16)).context("CPU came online without a taskstate buffer")?;
                        entry.insert(buffer);
                        changed = true;
                        user_loss.transition_missed = user_loss.transition_missed.saturating_add(1);
                        log::warn!("taskstate CPU {cpu} came online; events before its buffer was installed are unknown");
                    } }
                    if changed { let fds: Vec<_> = buffers.values().map(AsRawFd::as_raw_fd).collect(); poller = EpollWaker::new(&fds, stop.as_raw_fd())?; }
                    for (&pid, (pin, _)) in &targets.processes { if pin.validate().is_err() { let _ = processes.remove(&pid); } }
                    let loss = combined(counters(&counts)?, user_loss);
                    writer.checkpoint(loss)?;
                    let _ = end;
                }
                Ok(())
            })();
            let cutoff = clock_ns(libc::CLOCK_MONOTONIC)?;
            settings.enabled = 0;
            let disabled = control.set(0, settings, 0).map_err(anyhow::Error::from);
            drop(links);
            for buffer in buffers.values_mut() { drain(buffer, &known, &stacks, &metadata, &mut targets, &mut cache, &mut writer, &mut user_loss, offset, Some((cutoff, thresholds)))?; }
            for entry in contexts.iter() {
                let (tid, context) = entry?;
                if context.phase != 0 && context.version % 2 == 0 {
                    let wake = wakes.get(&tid, 0).ok();
                    for event in unfinished(context, wake, cutoff) {
                        if event.end_ns.saturating_sub(event.start_ns) >= thresholds[event.state as usize - 1] {
                            save(event, &known, &stacks, &metadata, &mut targets, &mut cache, &mut writer, &mut user_loss, offset)?;
                        }
                    }
                }
            }
            let loss = combined(counters(&counts)?, user_loss);
            writer.finish_at(loss, cutoff)?;
            result.and(disabled)?;
            Ok(loss)
        })?;
        if ready_rx.recv().is_err() {
            handle
                .join()
                .map_err(|_| anyhow::anyhow!("taskstate startup panicked"))??;
            anyhow::bail!("taskstate stopped before enabling");
        }
        log::info!(
            "taskstate started: tracepoint/perf transport, observed identities, kernel/user stack self-test passed, output={}",
            config.output.display()
        );
        Ok(Self { wake, handle })
    }
    pub(crate) fn stop(self) -> Result<file::LossCounts> {
        self.wake.notify();
        self.handle
            .join()
            .map_err(|_| anyhow::anyhow!("taskstate worker panicked"))?
    }
}
fn wallclock(time: u64, offset: i64) -> Option<u64> {
    u64::try_from(time as i128 + offset as i128).ok()
}
fn combined(mut kernel: file::LossCounts, user: file::LossCounts) -> file::LossCounts {
    kernel.ringbuf_lost = kernel.ringbuf_lost.saturating_add(user.ringbuf_lost);
    kernel.identity_mismatch = kernel
        .identity_mismatch
        .saturating_add(user.identity_mismatch);
    kernel.transition_missed = kernel
        .transition_missed
        .saturating_add(user.transition_missed);
    kernel.decode_errors = kernel.decode_errors.saturating_add(user.decode_errors);
    kernel.write_errors = kernel.write_errors.saturating_add(user.write_errors);
    kernel
}
fn counters(counts: &PerCpuArray<MapData, u64>) -> Result<file::LossCounts> {
    let mut values = [0u64; 9];
    for (index, value) in values.iter_mut().enumerate() {
        *value = counts
            .get(&(index as u32), 0)?
            .iter()
            .fold(0u64, |sum, count| sum.saturating_add(*count));
    }
    Ok(file::LossCounts::from_counters(values))
}
#[allow(clippy::too_many_arguments)]
fn drain(
    buffer: &mut PerfEventArrayBuffer<MapData>,
    known: &BpfHashMap<MapData, u32, Known>,
    stacks: &StackTraceMap<MapData>,
    metadata: &RawTaskRecords,
    targets: &mut Targets,
    cache: &mut HashMap<(u32, u64), Known>,
    writer: &mut file::Writer,
    loss: &mut file::LossCounts,
    offset: i64,
    cutoff: Option<(u64, [u64; 3])>,
) -> Result<()> {
    buffer
        .try_fold((), |(), event| {
            let result = match event {
                PerfEvent::Lost { count } => {
                    loss.ringbuf_lost = loss.ringbuf_lost.saturating_add(count);
                    cache.clear();
                    Ok(())
                }
                PerfEvent::Sample { head, tail } => {
                    if let Some(value) = decode_event(head, tail) {
                        if let Some((end, thresholds)) = cutoff {
                            match clipped(value, end, thresholds) {
                                Some(value) => save(
                                    value, known, stacks, metadata, targets, cache, writer, loss,
                                    offset,
                                ),
                                None => Ok(()),
                            }
                        } else {
                            save(
                                value, known, stacks, metadata, targets, cache, writer, loss,
                                offset,
                            )
                        }
                    } else {
                        loss.decode_errors = loss.decode_errors.saturating_add(1);
                        Ok(())
                    }
                }
            };
            match result {
                Ok(()) => std::ops::ControlFlow::Continue(()),
                Err(error) => std::ops::ControlFlow::Break(error),
            }
        })
        .break_value()
        .map_or(Ok(()), Err)
}
#[allow(clippy::too_many_arguments)]
fn save(
    event: Event,
    known: &BpfHashMap<MapData, u32, Known>,
    stacks: &StackTraceMap<MapData>,
    metadata: &RawTaskRecords,
    targets: &mut Targets,
    cache: &mut HashMap<(u32, u64), Known>,
    writer: &mut file::Writer,
    loss: &mut file::LossCounts,
    offset: i64,
) -> Result<()> {
    if event.state == 0 {
        targets.exited(event.tid, event.thread_generation);
        return Ok(());
    }
    let key = (event.tid, event.thread_generation);
    let matches = |value: &Known| {
        value.generation == event.thread_generation
            && value.tgid == event.tgid
            && value.process_generation == event.process_generation
    };
    let identity = cache.get(&key).copied().filter(matches).or_else(|| {
        known
            .get(&event.tid, 0)
            .ok()
            .filter(matches)
            .and_then(|value| {
                targets
                    .confirm(
                        event.tid,
                        value,
                        clock_ns(libc::CLOCK_MONOTONIC).ok()?,
                        || Ok(known.get(&event.tid, 0)?),
                    )
                    .ok()
            })
    });
    let identity = identity.or_else(|| {
        (event.state == 4
            && event.start_ns != 0
            && event.start_ns == event.end_ns
            && event.thread_generation != 0
            && targets
                .processes
                .get(&event.tgid)
                .is_some_and(|(pin, generation)| {
                    *generation == event.process_generation && pin.validate().is_ok()
                }))
        .then_some(Known {
            tgid: event.tgid,
            source: file::SOURCE_CURRENT,
            generation: event.thread_generation,
            process_generation: event.process_generation,
            start_ticks: 0,
            confirmed_ns: event.start_ns,
        })
    });
    let Some(identity) = identity else {
        loss.identity_mismatch = loss.identity_mismatch.saturating_add(1);
        return Ok(());
    };
    if cache.len() >= 32_768 && !cache.contains_key(&key) {
        if let Some(oldest) = cache
            .iter()
            .min_by_key(|(_, value)| value.confirmed_ns)
            .map(|(&key, _)| key)
        {
            cache.remove(&oldest);
        }
        loss.identity_mismatch = loss.identity_mismatch.saturating_add(1);
    }
    cache.insert(key, identity);
    if event.state == 4 {
        return Ok(());
    }
    if !(1..=3).contains(&event.state)
        || event.start_ns == 0
        || event.end_ns <= event.start_ns
        || event.pad != 0
    {
        loss.decode_errors = loss.decode_errors.saturating_add(1);
        return Ok(());
    }
    let entry = wallclock(event.start_ns, offset).context("event time overflow")?;
    let end = wallclock(event.end_ns, offset).context("event time overflow")?;
    let records = metadata.records_for_id(event.tid);
    let mut matching = records.iter().filter(|task| {
        task.id == event.tid
            && task.tgid == event.tgid
            && task.fork_time_ns <= entry
            && (task.exit_time_ns == 0 || end <= task.exit_time_ns)
    });
    let selected = matching.next();
    // The old implementation read a MAP_PRIVATE snapshot twice, so both
    // lookups always saw the same bytes. With pread, two independent reads
    // could observe a concurrent write between them and spuriously flip
    // `confirmed`. Reusing the single read preserves the original semantics
    // and avoids a second syscall on this per-event BPF path.
    let confirmed = selected.is_some()
        && matching.next().is_none()
        && selected.is_some_and(|selected| {
            let fresh = &records;
            let mut matching = fresh.iter().filter(|task| {
                task.id == event.tid
                    && task.tgid == event.tgid
                    && task.fork_time_ns <= entry
                    && (task.exit_time_ns == 0 || end <= task.exit_time_ns)
            });
            matching.next().is_some_and(|task| {
                task.creation_order == selected.creation_order
                    && task.fork_time_ns == selected.fork_time_ns
                    && task.exit_time_ns == selected.exit_time_ns
            }) && matching.next().is_none()
        });
    let observed = ObservedIdentity {
        thread_generation: event.thread_generation,
        process_generation: event.process_generation,
        start_ticks: identity.start_ticks,
        confirmed_ns: wallclock(identity.confirmed_ns, offset).context("identity time overflow")?,
        source: identity.source,
        flags: u32::from(!confirmed || loss.ringbuf_lost > 0 || loss.transition_missed > 0),
    };
    let mut record = Record {
        start_ns: event.start_ns,
        end_ns: event.end_ns,
        tgid: event.tgid,
        tid: event.tid,
        state: event.state,
        flags: event.flags,
        entry_cpu: event.entry_cpu,
        wake_cpu: event.wake_cpu,
        run_cpu: event.run_cpu,
        kernel_result: event.kernel_id,
        user_result: event.user_id,
        comm: event.comm,
        ..Record::default()
    };
    if event.state != file::STATE_RUNNABLE {
        for (id, addresses, flag) in [
            (
                event.kernel_id,
                &mut record.kernel_stack,
                file::FLAG_KERNEL_ERROR,
            ),
            (event.user_id, &mut record.user_stack, file::FLAG_USER_ERROR),
        ] {
            if id < 0 {
                record.flags |= flag;
                continue;
            }
            match stacks.get(&(id as u32), 0) {
                Ok(stack) => {
                    for (address, frame) in addresses.iter_mut().zip(stack.frames()) {
                        *address = frame.ip;
                    }
                    if stack.frames().len() == file::MAX_STACK {
                        record.flags |= if flag == file::FLAG_KERNEL_ERROR {
                            file::FLAG_KERNEL_TRUNCATED
                        } else {
                            file::FLAG_USER_TRUNCATED
                        };
                    }
                }
                Err(_) => {
                    record.flags |= flag;
                    loss.decode_errors = loss.decode_errors.saturating_add(1);
                }
            }
        }
    }
    if let Err(error) = writer.append_observed(&record, observed) {
        loss.write_errors = loss.write_errors.saturating_add(1);
        return Err(error.into());
    }
    Ok(())
}
fn clipped(mut event: Event, end: u64, thresholds: [u64; 3]) -> Option<Event> {
    if !(1..=3).contains(&event.state) {
        return (event.end_ns <= end).then_some(event);
    }
    if event.end_ns > end {
        event.end_ns = end;
        event.flags |= file::FLAG_INCOMPLETE;
    }
    (event.start_ns < event.end_ns
        && event.end_ns - event.start_ns >= thresholds[event.state as usize - 1])
        .then_some(event)
}
fn unfinished(context: TaskContext, wake: Option<Wake>, end: u64) -> Vec<Event> {
    let mut event = context.event;
    if !context.version.is_multiple_of(2)
        || !(1..=3).contains(&context.phase)
        || event.start_ns == 0
        || event.start_ns >= end
    {
        return Vec::new();
    }
    if context.phase != 3
        && let Some(wake) = wake.filter(|wake| {
            wake.generation == event.thread_generation
                && wake.wake_ns >= event.start_ns
                && wake.wake_ns <= end
        })
    {
        event.end_ns = wake.wake_ns;
        event.wake_cpu = wake.cpu;
        let runnable = Event {
            start_ns: wake.wake_ns,
            end_ns: end,
            state: 3,
            flags: file::FLAG_INCOMPLETE,
            wake_cpu: wake.cpu,
            kernel_id: -1,
            user_id: -1,
            entry_cpu: file::UNKNOWN_CPU,
            run_cpu: file::UNKNOWN_CPU,
            thread_generation: event.thread_generation,
            process_generation: event.process_generation,
            tgid: event.tgid,
            tid: event.tid,
            comm: event.comm,
            ..Event::default()
        };
        return vec![event, runnable];
    }
    event.end_ns = end;
    event.flags |= file::FLAG_INCOMPLETE;
    vec![event]
}
fn decode_event(head: &[u8], tail: &[u8]) -> Option<Event> {
    const SIZE: usize = std::mem::size_of::<Event>();
    let length = head.len().checked_add(tail.len())?;
    if length != SIZE && length != (SIZE + 4).div_ceil(8) * 8 - 4 {
        return None;
    }
    let mut bytes = [0u8; SIZE];
    let first = head.len().min(SIZE);
    bytes[..first].copy_from_slice(&head[..first]);
    bytes[first..].copy_from_slice(&tail[..SIZE - first]);
    Some(unsafe { std::ptr::read_unaligned(bytes.as_ptr().cast::<Event>()) })
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn portable_abi_and_stop_boundaries() {
        assert_eq!(std::mem::size_of::<Event>(), 88);
        assert_eq!(std::mem::size_of::<TaskContext>(), 96);
        assert_eq!(std::mem::size_of::<Wake>(), 24);
        let mut context = TaskContext {
            event: Event {
                start_ns: 100,
                thread_generation: 5,
                ..Event::default()
            },
            phase: 1,
            version: 2,
        };
        let wake = Wake {
            generation: 5,
            wake_ns: 180,
            cpu: 3,
            pad: 0,
        };
        let split = unfinished(context, Some(wake), 200);
        assert_eq!(split.len(), 2);
        assert_eq!(split[0].end_ns, 180);
        assert_eq!(split[1].start_ns, 180);
        assert_eq!(unfinished(context, Some(wake), 150).len(), 1);
        context.phase = 0;
        assert!(unfinished(context, Some(wake), 200).is_empty());
        context.phase = 1;
        context.version = 3;
        assert!(unfinished(context, Some(wake), 200).is_empty());
        let completed = Event {
            start_ns: 100,
            end_ns: 220,
            state: 1,
            ..Event::default()
        };
        assert!(clipped(completed, 150, [60; 3]).is_none());
        let clipped = clipped(completed, 160, [60; 3]).unwrap();
        assert_eq!(clipped.end_ns, 160);
        assert_ne!(clipped.flags & file::FLAG_INCOMPLETE, 0);
        let mut raw = [0u8; 92];
        raw[..8].copy_from_slice(&100u64.to_ne_bytes());
        for split in 0..=raw.len() {
            assert_eq!(
                decode_event(&raw[..split], &raw[split..]).unwrap().start_ns,
                100
            );
        }
        assert!(decode_event(&raw[..88], &[]).is_some());
        assert!(decode_event(&raw[..87], &[]).is_none());
        assert!(decode_event(&raw[..89], &[]).is_none());
    }
    #[test]
    fn stopped_context_and_late_completion_share_cutoff_and_thresholds() {
        let thresholds = [40, 70, 20];
        let event = Event {
            start_ns: 100,
            end_ns: 220,
            state: 1,
            thread_generation: 5,
            kernel_id: 0,
            user_id: 3,
            ..Event::default()
        };
        let context = TaskContext {
            event,
            phase: 1,
            version: 2,
        };
        let complete = clipped(event, 160, thresholds).unwrap();
        let pending = clipped(unfinished(context, None, 160)[0], 160, thresholds).unwrap();
        assert_eq!(
            (pending.start_ns, pending.end_ns, pending.flags),
            (complete.start_ns, complete.end_ns, complete.flags)
        );
        assert!(clipped(Event { state: 2, ..event }, 160, thresholds).is_none());
        assert!(
            clipped(
                Event {
                    start_ns: 160,
                    ..event
                },
                160,
                thresholds
            )
            .is_none()
        );

        let wake = Wake {
            generation: 5,
            wake_ns: 140,
            cpu: 3,
            pad: 0,
        };
        let split = unfinished(context, Some(wake), 160);
        assert_eq!(split.len(), 2);
        assert!(
            split
                .iter()
                .copied()
                .all(|event| clipped(event, 160, thresholds).is_some())
        );
        assert_eq!(
            (split[0].start_ns, split[0].end_ns, split[0].state),
            (100, 140, 1)
        );
        assert_eq!(
            (split[1].start_ns, split[1].end_ns, split[1].state),
            (140, 160, 3)
        );
        assert_eq!((split[1].kernel_id, split[1].user_id), (-1, -1));
        for wake in [
            Wake {
                wake_ns: 180,
                ..wake
            },
            Wake {
                generation: 6,
                ..wake
            },
        ] {
            let pending = unfinished(context, Some(wake), 160);
            assert_eq!(pending.len(), 1);
            assert_eq!(pending[0].state, 1);
            assert_eq!(pending[0].end_ns, 160);
        }
    }
    #[test]
    fn boot_text_is_checked() {
        assert_eq!(
            parse_boot_id("12121212-1212-1212-1212-121212121212").unwrap(),
            [0x12; 16]
        );
        assert!(parse_boot_id("zz121212-1212-1212-1212-121212121212").is_err());
    }
    #[test]
    #[ignore = "requires readable tracefs formats; no BPF load or attachment"]
    fn host_format_preflight() {
        super::super::format::load().unwrap();
    }
}
