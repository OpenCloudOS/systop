use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::Path;

use anyhow::{Context, Result, bail};
use serde::Serialize;

use super::{MAX_LANES, MAX_SLOTS, TIME_EXACT_LIMIT_NS};
use crate::daemon::pmu::core::pmu_file::{
    EmbeddedDictReader, PMU_FLAG_TIMELINE, PmuFileReader, RingSampleSlot,
};
use crate::daemon::pmu::task_event_index::TaskRecord;

#[derive(Clone, Copy, PartialEq, Eq, Serialize, Debug)]
pub(super) enum State {
    Running,
    Runnable,
    Sleep,
    Uninterruptible,
    Unknown,
}

#[derive(Serialize)]
pub(super) struct Span {
    pub start: u64,
    pub end: u64,
    pub state: State,
    pub cpu: Option<u32>,
    pub stack: Option<usize>,
}

#[derive(Serialize)]
pub(super) struct Lane {
    pub tid: u32,
    pub comm: String,
    pub generation: u32,
    pub start: u64,
    pub end: u64,
    pub spans: Vec<Span>,
}

#[derive(Serialize)]
pub(super) struct Event {
    pub lane: usize,
    pub time: u64,
    pub cpu: u32,
    pub kind: u16,
    pub stack: Option<usize>,
}

#[derive(Serialize)]
pub(super) struct Timeline {
    pub pid: u32,
    pub from: u64,
    pub to: u64,
    pub lanes: Vec<Lane>,
    pub events: Vec<Event>,
    #[serde(skip)]
    pub stacks: Vec<Vec<String>>,
    #[serde(skip)]
    pub stack_keys: Vec<Vec<String>>,
    #[serde(skip)]
    pub stack_details: Vec<Vec<String>>,
    pub frames: Vec<Vec<crate::daemon::pmu::symbol::Frame>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sparse: Option<Sparse>,
}

#[derive(Serialize)]
pub(super) struct Sparse {
    pub origin_ns: String,
    pub waits: Vec<Vec<Wait>>,
    pub samples: Vec<Vec<Sample>>,
    pub status: Vec<String>,
}

#[derive(Serialize)]
pub(super) struct Wait {
    pub start_ns: String,
    pub end_ns: String,
    pub entry_ns: String,
    pub task_start_ns: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub observed: Option<WaitIdentity>,
    pub stack_helper_mode: &'static str,
    pub kernel_depth: usize,
    pub user_depth: usize,
    pub entry_cpu: Option<u32>,
    pub wake_cpu: Option<u32>,
    pub run_cpu: Option<u32>,
    pub kernel_result: i32,
    pub user_result: i32,
    pub flags: u32,
    pub clipped_start: bool,
    pub clipped_end: bool,
}

#[derive(Serialize)]
pub(super) struct WaitIdentity {
    pub thread_generation: String,
    pub process_generation: String,
    pub start_ticks: String,
    pub confirmed_ns: String,
    pub source: &'static str,
    pub flags: u32,
    pub confirmed_after_entry: bool,
}

#[derive(Serialize)]
pub(super) struct Sample {
    pub time: u64,
    pub cpu: u32,
    pub stack: Option<usize>,
}

pub(super) fn load(
    path: &Path,
    pid: u32,
    tid: Option<u32>,
    from: Option<u64>,
    to: Option<u64>,
) -> Result<Timeline> {
    if from.zip(to).is_some_and(|(a, b)| a >= b) {
        bail!("timeline requires --from earlier than --to");
    }
    let reader = PmuFileReader::open(path)?;
    if reader.header().flags & PMU_FLAG_TIMELINE == 0 {
        bail!("this .pmu file has no timeline recording; enable [pmu].timeline");
    }
    let (mut slots, _) = reader.scan_window_slots(None, to)?;
    slots.retain(|slot| {
        slot.time != 0
            && to.is_none_or(|end| slot.time < end)
            && (kind(slot) == 5
                || (kind(slot) < 5
                    && (slot.pid == pid || slot.pid == 0)
                    && from.is_none_or(|begin| slot.time >= begin)
                    && tid.is_none_or(|id| id == slot.tid)))
    });
    let mut tids = slots
        .iter()
        .filter(|slot| kind(slot) != 5)
        .map(|slot| slot.tid)
        .collect::<BTreeSet<_>>();
    tids.insert(pid);
    let records = task_records(&reader, &tids)?;
    for slot in &mut slots {
        if slot.pid == 0 && kind(slot) != 5 {
            slot.pid = records
                .iter()
                .filter(|record| {
                    record.id == slot.tid
                        && record.fork_time_ns <= slot.time
                        && (record.exit_time_ns == 0 || slot.time <= record.exit_time_ns)
                })
                .max_by_key(|record| (record.fork_time_ns, record.creation_order))
                .map(|record| record.tgid)
                .unwrap_or(0);
        }
    }
    slots.retain(|slot| kind(slot) == 5 || slot.pid == pid);
    slots.sort_by_key(|slot| (slot.time, kind(slot)));
    let first = slots
        .iter()
        .find(|slot| kind(slot) != 5)
        .context("no timeline records for this task in the window")?
        .time;
    let last = slots
        .iter()
        .rev()
        .find(|slot| kind(slot) != 5)
        .unwrap()
        .time;
    let from = from.unwrap_or(first);
    let to = to.unwrap_or(last.saturating_add(1));
    let wanted: HashSet<u64> = slots
        .iter()
        .filter(|slot| slot.fingerprint != 0 && kind(slot) != 5)
        .map(|slot| slot.fingerprint)
        .collect();
    let dictionary = match EmbeddedDictReader::open_callchain(reader.pmu_file())? {
        Some(reader) => reader.read_callchain_dict_filtered(&wanted)?,
        None => HashMap::new(),
    };
    anyhow::ensure!(
        slots.len() <= MAX_SLOTS,
        "timeline report too large; narrow the time window or select --tid"
    );
    let symbols = crate::daemon::pmu::symbol::Symbolizer::load(&reader, pid, to, &records)?;
    Ok(build_symbolized(
        pid,
        from,
        to,
        &slots,
        records,
        &dictionary,
        Some(symbols),
    ))
}

pub(super) fn load_sparse(
    pmu_path: &Path,
    taskstate_path: &Path,
    pid: u32,
    tid: Option<u32>,
    from: u64,
    to: u64,
) -> Result<Timeline> {
    use crate::daemon::timeline::taskstate::file::{MAX_WINDOW_RECORDS, Reader};
    anyhow::ensure!(
        from < to && to - from <= TIME_EXACT_LIMIT_NS,
        "invalid timeline time window"
    );
    let pmu = PmuFileReader::open(pmu_path)?;
    let taskstate = Reader::open(taskstate_path)?;
    taskstate.validate_pmu(pmu.header(), pmu.pmu_file().layout().total_size)?;
    let waits = taskstate.read_wallclock_window(from, to, Some(pid), tid, MAX_WINDOW_RECORDS)?;
    let (mut slots, _) =
        pmu.scan_window_slots_bounded(Some(from), Some(to), 100_000, Some((pid, tid)))?;
    slots.retain(|slot| {
        kind(slot) == 0
            && slot.pid == pid
            && slot.time < to
            && tid.is_none_or(|tid| slot.tid == tid)
    });
    slots.sort_by_key(|slot| slot.time);
    let mut tids: BTreeSet<_> = waits
        .iter()
        .map(|stored| stored.record.tid)
        .chain(slots.iter().map(|slot| slot.tid))
        .collect();
    tids.insert(pid);
    let mut records = task_records(&pmu, &tids)?;
    crate::daemon::pmu::metadata::bound_task_lifetimes(&mut records);
    let symbols = crate::daemon::pmu::symbol::Symbolizer::load(&pmu, pid, to, &records)?;
    let wanted = slots
        .iter()
        .filter(|slot| slot.fingerprint != 0)
        .map(|slot| slot.fingerprint)
        .collect();
    let dictionary = match EmbeddedDictReader::open_callchain(pmu.pmu_file())? {
        Some(reader) => reader.read_callchain_dict_filtered(&wanted)?,
        None => HashMap::new(),
    };
    let mut timeline = build_sparse(
        pid,
        tid,
        from,
        to,
        &waits,
        &slots,
        &records,
        &dictionary,
        taskstate.header(),
        symbols,
    )?;
    timeline.sparse.as_mut().unwrap().status.push(format!(
        "PMU reported dropped={} task metadata lost={}; creation={}; samples outside retained ring are unavailable, overwrite range unknown",
        pmu.header().stats_dropped, pmu.header().stats_task_events_lost, pmu.header().creation_timestamp_ns));
    Ok(timeline)
}

fn boot_text(boot: &[u8; 16]) -> String {
    let hex: String = boot.iter().map(|byte| format!("{byte:02x}")).collect();
    format!(
        "{}-{}-{}-{}-{}",
        &hex[..8],
        &hex[8..12],
        &hex[12..16],
        &hex[16..20],
        &hex[20..]
    )
}

fn recorded_identity(boot: &str, start_ns: u64, ticks: u64) -> Option<u64> {
    if start_ns == 0 || ticks == 0 {
        return None;
    }
    let start_ticks = u64::try_from(start_ns as u128 * ticks as u128 / 1_000_000_000).ok()?;
    Some(crate::daemon::pmu::task_event_index::task_snapshot_identity(boot, start_ticks))
}

fn matching_task(
    records: &[TaskRecord],
    id: u32,
    pid: u32,
    time: u64,
    identity: Option<u64>,
) -> Option<&TaskRecord> {
    let identity = identity?;
    let mut matching = records.iter().filter(|record| {
        record.id == id
            && record.tgid == pid
            && record.fork_time_ns <= time
            && (record.exit_time_ns == 0 || time < record.exit_time_ns)
            && record.snapshot_identity().is_some_and(|other| {
                crate::daemon::pmu::task_event_index::same_snapshot_identity(identity, other)
            })
    });
    let record = matching.next()?;
    matching.next().is_none().then_some(record)
}

fn matching_observed_task<'a>(
    records: &'a [TaskRecord],
    stored: &crate::daemon::timeline::taskstate::file::StoredRecord,
    boot: &str,
    entry: u64,
    end: u64,
) -> std::result::Result<&'a TaskRecord, &'static str> {
    use crate::daemon::timeline::taskstate::file::{
        IDENTITY_UNCERTAIN, SOURCE_CURRENT, SOURCE_LIFECYCLE, SOURCE_PROC,
    };
    let observed = stored
        .observed
        .as_ref()
        .ok_or("observed task identity missing")?;
    if observed.flags & IDENTITY_UNCERTAIN != 0
        || observed.thread_generation == 0
        || observed.process_generation == 0
    {
        return Err("observed task identity uncertain");
    }
    if ![SOURCE_PROC, SOURCE_CURRENT, SOURCE_LIFECYCLE].contains(&observed.source) {
        return Err("observed task identity source unknown");
    }
    let confirmed = observed.confirmed_ns;
    if confirmed == 0 {
        return Err("observed task confirmation missing");
    }
    let record = &stored.record;
    let mut matching = records.iter().filter(|task| {
        task.id == record.tid
            && task.tgid == record.tgid
            && task.fork_time_ns <= confirmed
            && (task.exit_time_ns == 0 || confirmed < task.exit_time_ns)
    });
    let task = matching
        .next()
        .ok_or("no PMU task lifetime at observed confirmation")?;
    if matching.next().is_some() {
        return Err("ambiguous PMU task generations at observed confirmation");
    }
    if task.fork_time_ns > entry || (task.exit_time_ns != 0 && end > task.exit_time_ns) {
        return Err("observed confirmation and wait cross PMU task lifetimes");
    }
    if records.iter().any(|other| {
        other.id == record.tid
            && other.tgid == record.tgid
            && !std::ptr::eq(other, task)
            && other.fork_time_ns < end
            && (other.exit_time_ns == 0 || other.exit_time_ns > entry)
    }) {
        return Err("ambiguous PMU task generations during wait");
    }
    if confirmed > entry && task.fork_time_ns == 0 {
        return Err("observed confirmation is after entry without independent lifecycle evidence");
    }
    if observed.source == SOURCE_PROC {
        let identity = crate::daemon::pmu::task_event_index::task_snapshot_identity(
            boot,
            observed.start_ticks,
        );
        if observed.start_ticks == 0
            || task.snapshot_identity().is_some_and(|other| {
                !crate::daemon::pmu::task_event_index::same_snapshot_identity(identity, other)
            })
        {
            return Err("observed proc start ticks disagree with PMU task identity");
        }
    }
    Ok(task)
}

fn build_sparse(
    pid: u32,
    tid: Option<u32>,
    from: u64,
    to: u64,
    waits: &[crate::daemon::timeline::taskstate::file::StoredRecord],
    slots: &[RingSampleSlot],
    records: &[TaskRecord],
    dictionary: &HashMap<u64, (u32, Vec<u64>)>,
    header: &crate::daemon::timeline::taskstate::file::Header,
    symbols: crate::daemon::pmu::symbol::Symbolizer,
) -> Result<Timeline> {
    use crate::daemon::pmu::symbol::{Frame, StackRequest};
    use crate::daemon::timeline::taskstate::file::{
        STATE_DISK_SLEEP, STATE_RUNNABLE, STATE_SLEEP, UNKNOWN_CPU,
    };
    let boot = boot_text(&header.identity.boot_id);
    let current_boot = std::fs::read_to_string("/proc/sys/kernel/random/boot_id").ok();
    let same_boot = current_boot
        .as_deref()
        .is_some_and(|current| current.trim() == boot);
    let mut status = vec![
        "Sparse long waits only; blank regions are unobserved, not Running".into(),
        "CPU semantics: entry=stack capture CPU; wake=waker CPU (not destination); run=next execution CPU".into(),
        format!("Taskstate loss: {:?}; overwritten={}; retained={}",
            if header.version == 2 { format!("{:?}", header.loss).replace("ringbuf_lost:", "perfLOST:") }
                else { format!("{:?}", header.loss) }, header.overwritten, header.retained()),
        format!("Latest recording session: {} — {} (0 = active or unfinished); historical records can precede this session; query {} — {}",
            header.session_start_wallclock_ns, header.session_end_wallclock_ns, from, to),
        format!("Retained taskstate waits overlapping query: start {:?} — end {:?}; PMU samples in query: {:?} — {:?}; full-file coverage not inferred",
            waits.iter().filter_map(|stored| stored.record.wallclock_ns(stored.offset_ns).map(|range| range.0)).min(),
            waits.iter().filter_map(|stored| stored.record.wallclock_ns(stored.offset_ns).map(|range| range.1)).max(),
            slots.iter().map(|slot| slot.time).min(), slots.iter().map(|slot| slot.time).max()),
    ];
    if header.unclean_sessions > 0 {
        status.push(format!("WARNING: {} previous recording session(s) stopped without finish; unknown losses and time range", header.unclean_sessions));
    }
    if !same_boot {
        status.push("Kernel addresses left raw: recording boot differs from current boot or cannot be verified".into());
    }
    let mut timeline = Timeline {
        pid,
        from,
        to,
        lanes: Vec::new(),
        events: Vec::new(),
        stacks: Vec::new(),
        stack_keys: Vec::new(),
        stack_details: Vec::new(),
        frames: Vec::new(),
        sparse: Some(Sparse {
            origin_ns: from.to_string(),
            waits: Vec::new(),
            samples: Vec::new(),
            status,
        }),
    };
    let generation =
        |task: &TaskRecord| (task.creation_order, task.fork_time_ns, task.exit_time_ns);
    let mut identities: Vec<(u32, Option<u64>, u64, Option<u64>, Option<(u32, u64, u64)>)> =
        Vec::new();
    let mut lane_tasks = Vec::new();
    let mut requests: Vec<StackRequest> = Vec::new();
    let mut fallback: Vec<Vec<Option<Frame>>> = Vec::new();
    let mut frame_count = 0usize;
    let mut entry_stacks = HashMap::new();
    let cpu = |cpu| (cpu != UNKNOWN_CPU).then_some(cpu);
    let file_identity_reason = (header.version == 2 && (header.loss.ringbuf_lost != 0
        || header.loss.transition_missed != 0 || header.loss.decode_errors != 0
        || header.loss.write_errors != 0 || header.loss.identity_mismatch != 0
        || header.loss.core_read_failed != 0 || header.loss.wake_map_full != 0 || header.unclean_sessions != 0))
        .then_some("taskstate file has lifecycle-relevant losses or unclean sessions; observed user identity cannot be verified");
    for stored in waits {
        let record = &stored.record;
        if record.tgid != pid || tid.is_some_and(|tid| tid != record.tid) {
            continue;
        }
        let (start, end) = record
            .wallclock_ns(stored.offset_ns)
            .context("taskstate wallclock overflow")?;
        if end <= from || start >= to || start == end {
            continue;
        }
        let entry = start;
        let v2 = header.version == 2;
        let identity = (!v2)
            .then(|| recorded_identity(&boot, record.task_start_ns, stored.clock_ticks))
            .flatten();
        let verified = if v2 {
            matching_observed_task(records, stored, &boot, entry, end)
        } else {
            matching_task(records, record.tid, pid, entry, identity)
                .ok_or("task identity not verified against PMU historical metadata")
        };
        let task = verified.as_ref().ok().copied();
        let observed_generation = v2
            .then(|| {
                stored
                    .observed
                    .as_ref()
                    .map(|observed| observed.thread_generation)
            })
            .flatten();
        let key = (
            record.tid,
            identity,
            if v2 { 0 } else { record.task_start_ns },
            observed_generation,
            if v2 { None } else { task.map(generation) },
        );
        let lane = match identities.iter().position(|other| *other == key) {
            Some(lane) => {
                if lane_tasks[lane] != task.map(generation) {
                    lane_tasks[lane] = None;
                }
                lane
            }
            None => {
                anyhow::ensure!(
                    timeline.lanes.len() < MAX_LANES,
                    "too many timeline task generations"
                );
                let lane = timeline.lanes.len();
                let length = record.comm.iter().position(|&byte| byte == 0).unwrap_or(16);
                timeline.lanes.push(Lane {
                    tid: record.tid,
                    comm: String::from_utf8_lossy(&record.comm[..length]).into_owned(),
                    generation: task.map(|task| task.creation_order).unwrap_or(0),
                    start: from,
                    end: to,
                    spans: Vec::new(),
                });
                identities.push(key);
                lane_tasks.push(task.map(generation));
                let sparse = timeline.sparse.as_mut().unwrap();
                sparse.waits.push(Vec::new());
                sparse.samples.push(Vec::new());
                lane
            }
        };
        let mut frames = Vec::new();
        let mut depths = [0; 2];
        for (index, (context, result, stack)) in [
            ("user", record.user_result, &record.user_stack),
            ("kernel", record.kernel_result, &record.kernel_stack),
        ]
        .into_iter()
        .enumerate()
        {
            if result < 0 || (!v2 && result == 0) {
                continue;
            }
            let length = if v2 {
                stack.len()
            } else {
                (result as usize / 8).min(stack.len())
            };
            depths[index] = stack[..length].iter().filter(|&&ip| ip != 0).count();
            frames.extend(
                stack[..length]
                    .iter()
                    .rev()
                    .filter(|&&ip| ip != 0)
                    .map(|&ip| (context, ip)),
            );
        }
        let reason = file_identity_reason.or(verified.err());
        let key = (
            lane,
            symbols.cache_epoch(entry),
            reason,
            same_boot,
            frames.clone(),
        );
        let stack = if let Some(&stack) = entry_stacks.get(&key) {
            stack
        } else {
            let stack = add_sparse_stack(
                &mut requests,
                &mut fallback,
                &mut frame_count,
                entry,
                frames,
                reason,
                (!same_boot)
                    .then_some("recording boot differs from current boot or cannot be verified"),
            )?;
            entry_stacks.insert(key, stack);
            stack
        };
        let state = match record.state {
            STATE_SLEEP => State::Sleep,
            STATE_DISK_SLEEP => State::Uninterruptible,
            STATE_RUNNABLE => State::Runnable,
            _ => bail!("unsupported taskstate wait state"),
        };
        timeline.lanes[lane].spans.push(Span {
            start: start.max(from),
            end: end.min(to),
            state,
            cpu: cpu(record.entry_cpu),
            stack,
        });
        timeline.sparse.as_mut().unwrap().waits[lane].push(Wait {
            start_ns: start.to_string(),
            end_ns: end.to_string(),
            entry_ns: entry.to_string(),
            task_start_ns: record.task_start_ns.to_string(),
            observed: stored.observed.as_ref().map(|observed| WaitIdentity {
                thread_generation: observed.thread_generation.to_string(),
                process_generation: observed.process_generation.to_string(),
                start_ticks: observed.start_ticks.to_string(),
                confirmed_ns: observed.confirmed_ns.to_string(),
                source: match observed.source {
                    1 => "PROC",
                    2 => "CURRENT",
                    3 => "LIFECYCLE",
                    _ => "UNKNOWN",
                },
                flags: observed.flags,
                confirmed_after_entry: observed.confirmed_ns > entry,
            }),
            stack_helper_mode: if v2 { "stack_id" } else { "byte_count" },
            kernel_depth: depths[1],
            user_depth: depths[0],
            entry_cpu: cpu(record.entry_cpu),
            wake_cpu: cpu(record.wake_cpu),
            run_cpu: cpu(record.run_cpu),
            kernel_result: record.kernel_result,
            user_result: record.user_result,
            flags: record.flags,
            clipped_start: start < from,
            clipped_end: end > to,
        });
    }
    let mut sample_stacks = HashMap::new();
    for slot in slots {
        let mut matching = records.iter().filter(|record| {
            record.id == slot.tid
                && record.tgid == pid
                && record.fork_time_ns <= slot.time
                && (record.exit_time_ns == 0 || slot.time < record.exit_time_ns)
        });
        let task = matching.next().filter(|_| matching.next().is_none());
        let identity = task.and_then(TaskRecord::snapshot_identity);
        let task_generation = task.map(generation);
        let mut candidates = identities.iter().enumerate().filter(|(lane, key)| {
            key.0 == slot.tid
                && task_generation.is_some()
                && lane_tasks[*lane] == task_generation
                && (key.3.is_some()
                    || (key.4 == task_generation
                        && identity.is_some_and(|identity| {
                            key.1.is_some_and(|other| {
                                crate::daemon::pmu::task_event_index::same_snapshot_identity(
                                    identity, other,
                                )
                            })
                        })))
        });
        let lane = candidates
            .next()
            .filter(|_| candidates.next().is_none())
            .map(|(lane, _)| lane);
        let lane = match lane {
            Some(lane) => lane,
            None => {
                let key = (slot.tid, identity, 0, None, task_generation);
                if let Some(lane) = identities.iter().position(|other| *other == key) {
                    lane
                } else {
                    anyhow::ensure!(
                        timeline.lanes.len() < MAX_LANES,
                        "too many timeline task generations"
                    );
                    let lane = timeline.lanes.len();
                    let comm = task
                        .map(|task| {
                            let length = task.comm.iter().position(|&byte| byte == 0).unwrap_or(16);
                            String::from_utf8_lossy(&task.comm[..length]).into_owned()
                        })
                        .unwrap_or_else(|| "[no-task-meta]".into());
                    timeline.lanes.push(Lane {
                        tid: slot.tid,
                        comm,
                        generation: task.map(|task| task.creation_order).unwrap_or(0),
                        start: from,
                        end: to,
                        spans: Vec::new(),
                    });
                    identities.push(key);
                    lane_tasks.push(task_generation);
                    let sparse = timeline.sparse.as_mut().unwrap();
                    sparse.waits.push(Vec::new());
                    sparse.samples.push(Vec::new());
                    lane
                }
            }
        };
        let key = (
            slot.fingerprint,
            slot.callchain_len,
            lane,
            symbols.cache_epoch(slot.time),
        );
        let stack = if slot.fingerprint == 0 {
            None
        } else if let Some(&stack) = sample_stacks.get(&key) {
            stack
        } else {
            let frames = dictionary
                .get(&slot.fingerprint)
                .map(|(count, ips)| {
                    let len = (*count as usize)
                        .min(slot.callchain_len as usize)
                        .min(ips.len());
                    crate::daemon::pmu::symbol::decode(&ips[..len])
                })
                .unwrap_or_default();
            let stack = add_sparse_stack(
                &mut requests,
                &mut fallback,
                &mut frame_count,
                slot.time,
                frames,
                None,
                (!same_boot)
                    .then_some("recording boot differs from current boot or cannot be verified"),
            )?;
            sample_stacks.insert(key, stack);
            stack
        };
        timeline.sparse.as_mut().unwrap().samples[lane].push(Sample {
            time: slot.time,
            cpu: slot.cpu,
            stack,
        });
    }
    timeline.frames = symbols.resolve(&requests);
    for (frames, fallback) in timeline.frames.iter_mut().zip(fallback) {
        for (frame, raw) in frames.iter_mut().zip(fallback) {
            if let Some(raw) = raw {
                *frame = raw;
            }
        }
    }
    let sparse = timeline.sparse.as_mut().unwrap();
    for (lane, details) in timeline.lanes.iter_mut().zip(&mut sparse.waits) {
        let mut order: Vec<_> = (0..lane.spans.len()).collect();
        order.sort_by_key(|&id| lane.spans[id].start);
        let spans = std::mem::take(&mut lane.spans);
        let waits = std::mem::take(details);
        let mut spans: Vec<_> = spans.into_iter().map(Some).collect();
        let mut waits: Vec<_> = waits.into_iter().map(Some).collect();
        for id in order {
            lane.spans.push(spans[id].take().unwrap());
            details.push(waits[id].take().unwrap());
        }
    }
    for samples in &mut sparse.samples {
        samples.sort_by_key(|sample| sample.time);
    }
    Ok(timeline)
}

fn add_sparse_stack(
    requests: &mut Vec<crate::daemon::pmu::symbol::StackRequest>,
    fallback: &mut Vec<Vec<Option<crate::daemon::pmu::symbol::Frame>>>,
    frame_count: &mut usize,
    time: u64,
    frames: Vec<(&'static str, u64)>,
    user_reason: Option<&str>,
    kernel_reason: Option<&str>,
) -> Result<Option<usize>> {
    use crate::daemon::pmu::symbol::{Frame, StackRequest};
    if frames.is_empty() {
        return Ok(None);
    }
    anyhow::ensure!(
        frames.len() <= 256 && frame_count.saturating_add(frames.len()) <= 100_000,
        "timeline frame budget exceeded; narrow the time window or select --tid"
    );
    *frame_count += frames.len();
    let mut raw = Vec::with_capacity(frames.len());
    let frames = frames
        .into_iter()
        .map(|(context, ip)| {
            let reason = match context {
                "user" => user_reason,
                "kernel" => kernel_reason,
                _ => None,
            };
            raw.push(reason.map(|reason| Frame::unknown(context, ip, reason)));
            (
                if reason.is_some() {
                    "unverified"
                } else {
                    context
                },
                ip,
            )
        })
        .collect();
    let id = requests.len();
    requests.push(StackRequest { time, frames });
    fallback.push(raw);
    Ok(Some(id))
}

#[cfg(test)]
mod sparse_tests;

fn task_records(reader: &PmuFileReader, tids: &BTreeSet<u32>) -> Result<Vec<TaskRecord>> {
    let reader = crate::daemon::pmu::metadata::RawTaskRecords::open(reader)?;
    Ok(tids
        .iter()
        .flat_map(|&tid| reader.records_for_id(tid))
        .collect())
}

fn kind(slot: &RingSampleSlot) -> u16 {
    slot._reserved & 7
}

fn after_event(slot: &RingSampleSlot, current: State) -> Option<State> {
    let state = ((slot._reserved >> 3) & 0xfff) & !0x100;
    match kind(slot) {
        1 if slot._reserved & 0x8000 != 0 => Some(State::Unknown),
        1 if state == 0 => Some(State::Runnable),
        1 if state & 2 != 0 => Some(State::Uninterruptible),
        1 if state & 1 != 0 => Some(State::Sleep),
        1 => Some(State::Unknown),
        2 => Some(State::Running),
        3 | 4 if current != State::Running => Some(State::Runnable),
        _ => None,
    }
}

#[cfg(test)]
fn build(
    pid: u32,
    from: u64,
    to: u64,
    slots: &[RingSampleSlot],
    records: Vec<TaskRecord>,
    dictionary: &HashMap<u64, (u32, Vec<u64>)>,
) -> Timeline {
    build_symbolized(pid, from, to, slots, records, dictionary, None)
}

fn build_symbolized(
    pid: u32,
    from: u64,
    to: u64,
    slots: &[RingSampleSlot],
    mut records: Vec<TaskRecord>,
    dictionary: &HashMap<u64, (u32, Vec<u64>)>,
    symbols: Option<crate::daemon::pmu::symbol::Symbolizer>,
) -> Timeline {
    crate::daemon::pmu::metadata::bound_task_lifetimes(&mut records);
    records.retain(|record| {
        record.tgid == pid
            && record.fork_time_ns < to
            && (record.exit_time_ns == 0 || record.exit_time_ns > from)
    });
    let mut timeline = Timeline {
        pid,
        from,
        to,
        lanes: Vec::new(),
        events: Vec::new(),
        stacks: Vec::new(),
        stack_keys: Vec::new(),
        stack_details: Vec::new(),
        frames: Vec::new(),
        sparse: None,
    };
    let mut requests = Vec::new();
    let tids: BTreeSet<u32> = slots
        .iter()
        .filter(|slot| kind(slot) != 5)
        .map(|slot| slot.tid)
        .collect();
    let mut identities = Vec::new();
    for &tid in &tids {
        let matching: Vec<_> = records.iter().filter(|record| record.id == tid).collect();
        if matching.is_empty() {
            timeline.lanes.push(Lane {
                tid,
                comm: "[no-task-meta]".into(),
                generation: 0,
                start: from,
                end: to,
                spans: Vec::new(),
            });
            identities.push((tid, 0, u64::MAX, 0));
        } else {
            for record in matching {
                let end = if record.exit_time_ns == 0 {
                    to
                } else {
                    record.exit_time_ns.min(to)
                };
                let start = record.fork_time_ns.max(from);
                let comm_end = record.comm.iter().position(|&byte| byte == 0).unwrap_or(16);
                timeline.lanes.push(Lane {
                    tid,
                    comm: String::from_utf8_lossy(&record.comm[..comm_end]).into_owned(),
                    generation: record.creation_order,
                    start,
                    end,
                    spans: Vec::new(),
                });
                identities.push((
                    tid,
                    record.fork_time_ns,
                    if record.exit_time_ns == 0 {
                        u64::MAX
                    } else {
                        record.exit_time_ns
                    },
                    record.creation_order,
                ));
            }
        }
    }
    for &tid in &tids {
        let observations: Vec<_> = slots
            .iter()
            .filter(|slot| {
                kind(slot) != 5 && slot.tid == tid && slot.time >= from && slot.time < to
            })
            .collect();
        for slot in observations {
            if identities.iter().any(|identity| {
                identity.0 == tid && slot.time >= identity.1 && slot.time <= identity.2
            }) {
                continue;
            }
            let lower = records
                .iter()
                .filter(|record| {
                    record.id == tid && record.exit_time_ns != 0 && record.exit_time_ns < slot.time
                })
                .map(|record| record.exit_time_ns.saturating_add(1))
                .max()
                .unwrap_or(from);
            let upper = records
                .iter()
                .filter(|record| record.id == tid && record.fork_time_ns > slot.time)
                .map(|record| record.fork_time_ns.saturating_sub(1))
                .min()
                .unwrap_or(to);
            timeline.lanes.push(Lane {
                tid,
                comm: "[no-task-meta]".into(),
                generation: 0,
                start: lower.max(from),
                end: upper.min(to),
                spans: Vec::new(),
            });
            identities.push((tid, lower, upper, 0));
        }
    }
    let mut pending: Vec<_> = timeline
        .lanes
        .iter()
        .map(|lane| (lane.start, State::Unknown, None, None))
        .collect();
    let mut starts = HashMap::new();
    let mut gaps = Vec::new();
    for slot in slots.iter().filter(|slot| kind(slot) == 5) {
        let payload = (slot._reserved >> 3) & 0xfff;
        let key = (slot.cpu, payload & 0xff);
        if payload & 0x100 == 0 {
            starts.entry(key).or_insert(slot.time.max(from));
        } else if slot.time >= from {
            gaps.push((
                slot.cpu,
                starts.remove(&key).unwrap_or(from),
                slot.time.min(to),
            ));
        } else {
            starts.remove(&key);
        }
    }
    gaps.extend(starts.into_iter().map(|((cpu, _), start)| (cpu, start, to)));
    let mut stack_ids = HashMap::new();
    for slot in slots {
        if slot.time < from || slot.time >= to {
            continue;
        }
        if kind(slot) == 5 {
            continue;
        }
        let lane_id = identities
            .iter()
            .enumerate()
            .filter(|(_, identity)| {
                identity.0 == slot.tid && slot.time >= identity.1 && slot.time <= identity.2
            })
            .max_by_key(|(_, identity)| (identity.1, identity.3))
            .map(|(index, _)| index);
        let Some(lane_id) = lane_id else { continue };
        let stack = if slot.fingerprint == 0 {
            None
        } else {
            Some(
                *stack_ids
                    .entry((
                        slot.fingerprint,
                        slot.callchain_len,
                        lane_id,
                        symbols
                            .as_ref()
                            .map(|symbols| symbols.cache_epoch(slot.time))
                            .unwrap_or((0, 0)),
                    ))
                    .or_insert_with(|| {
                        let frames = dictionary
                            .get(&slot.fingerprint)
                            .map(|(nr, ips)| {
                                let len = (*nr as usize)
                                    .min(slot.callchain_len as usize)
                                    .min(ips.len());
                                crate::daemon::pmu::symbol::decode(&ips[..len])
                            })
                            .unwrap_or_default();
                        let index = requests.len();
                        requests.push(crate::daemon::pmu::symbol::StackRequest {
                            time: slot.time,
                            frames,
                        });
                        index
                    }),
            )
        };
        timeline.events.push(Event {
            lane: lane_id,
            time: slot.time,
            cpu: slot.cpu,
            kind: kind(slot),
            stack,
        });
        for &(cpu, begin, end) in &gaps {
            if pending[lane_id].2 == Some(cpu) && pending[lane_id].0 < end && slot.time >= begin {
                let boundary = begin.max(pending[lane_id].0);
                transition(
                    &mut timeline.lanes[lane_id],
                    &mut pending[lane_id],
                    boundary,
                    State::Unknown,
                    Some(cpu),
                    None,
                );
            }
        }
        let captured_in_gap = gaps
            .iter()
            .any(|&(cpu, begin, end)| cpu == slot.cpu && begin <= slot.time && slot.time < end);
        if !captured_in_gap && let Some(next) = after_event(slot, pending[lane_id].1) {
            transition(
                &mut timeline.lanes[lane_id],
                &mut pending[lane_id],
                slot.time,
                next,
                Some(slot.cpu),
                stack,
            );
        }
    }
    for (lane, state) in timeline.lanes.iter_mut().zip(pending.iter_mut()) {
        let end = lane.end;
        transition(lane, state, end, State::Unknown, None, None);
    }
    for (cpu, start, end) in gaps {
        for lane in &mut timeline.lanes {
            let mut affected = false;
            let mut spans = Vec::new();
            for mut span in lane.spans.drain(..) {
                if span.start >= end {
                    affected = false;
                }
                if span.cpu == Some(cpu) && span.start < end && span.end > start {
                    if span.start < start {
                        spans.push(Span {
                            start: span.start,
                            end: start,
                            state: span.state,
                            cpu: span.cpu,
                            stack: span.stack,
                        });
                        span.start = start;
                    }
                    affected = true;
                }
                if affected {
                    span.state = State::Unknown;
                    span.stack = None;
                }
                spans.push(span);
            }
            lane.spans = spans;
        }
    }
    timeline.frames = match symbols {
        Some(symbols) => symbols.resolve(&requests),
        None => requests
            .iter()
            .map(|request| {
                request
                    .frames
                    .iter()
                    .map(|&(context, ip)| {
                        crate::daemon::pmu::symbol::Frame::unknown(
                            context,
                            ip,
                            "symbolization not requested",
                        )
                    })
                    .collect()
            })
            .collect(),
    };
    for frames in &timeline.frames {
        if frames.is_empty() {
            timeline.stacks.push(vec!["[stack unavailable]".into()]);
            timeline.stack_keys.push(vec!["[stack unavailable]".into()]);
            timeline
                .stack_details
                .push(vec!["[stack unavailable]".into()]);
        } else {
            timeline
                .stacks
                .push(frames.iter().map(|frame| frame.label()).collect());
            timeline
                .stack_keys
                .push(frames.iter().map(|frame| frame.key()).collect());
            timeline
                .stack_details
                .push(frames.iter().map(|frame| frame.detail()).collect());
        }
    }
    timeline
}

fn transition(
    lane: &mut Lane,
    pending: &mut (u64, State, Option<u32>, Option<usize>),
    time: u64,
    next: State,
    cpu: Option<u32>,
    stack: Option<usize>,
) {
    let end = time.min(lane.end);
    if end > pending.0 {
        lane.spans.push(Span {
            start: pending.0,
            end,
            state: pending.1,
            cpu: pending.2,
            stack: pending.3,
        });
    }
    *pending = (end, next, cpu, stack);
}

#[cfg(test)]
mod tests;
