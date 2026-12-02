use super::*;

fn slot(time: u64, kind: u16, state: u16) -> RingSampleSlot {
    let mut slot = RingSampleSlot::new(10, 10, time, 2, 0, 0);
    slot._reserved = kind | (state << 3);
    slot
}

#[test]
fn gaps_remain_unknown_until_reliable_event() {
    let slots = [
        slot(10, 2, 0),
        slot(10, 5, 1),
        slot(20, 5, 0x101),
        slot(30, 1, 1),
        slot(40, 3, 0),
        slot(50, 2, 0),
    ];
    let mut task = TaskRecord::ZERO;
    task.id = 10;
    task.tgid = 10;
    let data = build(10, 0, 60, &slots, vec![task], &HashMap::new());
    let states: Vec<_> = data.lanes[0].spans.iter().map(|span| span.state).collect();
    assert_eq!(
        states,
        [
            State::Unknown,
            State::Sleep,
            State::Runnable,
            State::Running
        ]
    );
}

#[test]
fn wakeup_after_gap_restores_runnable() {
    let slots = [
        slot(10, 2, 0),
        slot(12, 5, 1),
        slot(20, 5, 0x101),
        slot(30, 3, 0),
        slot(40, 2, 0),
    ];
    let data = build(10, 0, 50, &slots, Vec::new(), &HashMap::new());
    let lane = &data.lanes[0];
    assert!(
        lane.spans
            .iter()
            .any(|span| span.start == 30 && span.end == 40 && span.state == State::Runnable)
    );
    assert!(
        lane.spans
            .iter()
            .any(|span| span.start == 12 && span.end == 30 && span.state == State::Unknown)
    );
}

#[test]
fn gap_covering_entire_window_suppresses_observed_states() {
    let slots = [
        slot(5, 5, 1),
        slot(30, 2, 0),
        slot(40, 0, 0),
        slot(95, 5, 0x101),
    ];
    let data = build(10, 20, 80, &slots, Vec::new(), &HashMap::new());
    assert!(
        data.lanes[0]
            .spans
            .iter()
            .all(|span| span.state == State::Unknown)
    );
    assert_eq!(data.events.len(), 2);
}

#[test]
fn overwritten_old_generation_keeps_unknown_identity_observations() {
    let mut record = TaskRecord::ZERO;
    record.id = 10;
    record.tgid = 10;
    record.fork_time_ns = 30;
    let data = build(
        10,
        0,
        60,
        &[slot(10, 2, 0), slot(20, 0, 0), slot(40, 2, 0)],
        vec![record],
        &HashMap::new(),
    );
    assert_eq!(data.events.len(), 3);
    assert_eq!(data.lanes.len(), 2);
    let unknown = data
        .lanes
        .iter()
        .position(|lane| lane.comm == "[no-task-meta]")
        .unwrap();
    assert_eq!(
        data.events
            .iter()
            .filter(|event| event.lane == unknown)
            .count(),
        2
    );
    assert!(data.lanes[unknown].end < 30);
}

#[test]
fn task_generations_do_not_share_state() {
    let mut older = TaskRecord::ZERO;
    older.id = 10;
    older.tgid = 10;
    older.fork_time_ns = 5;
    older.exit_time_ns = 25;
    let mut newer = older;
    newer.fork_time_ns = 30;
    newer.exit_time_ns = 0;
    newer.creation_order = 1;
    let data = build(
        10,
        0,
        60,
        &[slot(10, 2, 0), slot(40, 1, 0)],
        vec![older, newer],
        &HashMap::new(),
    );
    assert_eq!(data.lanes.len(), 2);
    assert_eq!(data.lanes[0].spans.last().unwrap().end, 25);
    assert_eq!(data.lanes[1].spans[0].state, State::Unknown);
    assert_eq!(data.lanes[1].spans[0].start, 30);
}

#[test]
fn missing_lifecycle_preserves_observed_state_with_unknown_identity() {
    let data = build(
        10,
        0,
        60,
        &[slot(10, 2, 0), slot(20, 1, 1)],
        Vec::new(),
        &HashMap::new(),
    );
    assert_eq!(data.lanes[0].comm, "[no-task-meta]");
    assert_eq!(
        data.lanes[0]
            .spans
            .iter()
            .map(|span| span.state)
            .collect::<Vec<_>>(),
        [State::Unknown, State::Running, State::Sleep]
    );
    assert_eq!(data.events.len(), 2);
}

#[test]
fn later_fork_bounds_old_generation_without_exit() {
    let mut older = TaskRecord::ZERO;
    older.id = 10;
    older.tgid = 10;
    older.fork_time_ns = 5;
    let mut newer = older;
    newer.fork_time_ns = 30;
    newer.creation_order = 1;
    let data = build(
        10,
        0,
        60,
        &[slot(10, 2, 0), slot(40, 2, 0)],
        vec![older, newer],
        &HashMap::new(),
    );
    assert_eq!(data.lanes[0].end, 30);
    assert_eq!(data.lanes[1].spans[0].state, State::Unknown);
}

#[test]
fn cross_tgid_tid_reuse_bounds_old_lifecycle() {
    let mut older = TaskRecord::ZERO;
    older.id = 10;
    older.tgid = 10;
    older.fork_time_ns = 5;
    let mut newer = older;
    newer.tgid = 20;
    newer.fork_time_ns = 30;
    newer.creation_order = 1;
    let data = build(
        10,
        0,
        60,
        &[slot(10, 2, 0)],
        vec![older, newer],
        &HashMap::new(),
    );
    assert_eq!(data.lanes.len(), 1);
    assert_eq!(data.lanes[0].end, 30);
    assert_eq!(data.lanes[0].spans.last().unwrap().end, 30);
}

#[test]
fn reads_mixed_file_and_exports_one_svg() {
    use crate::daemon::pmu::core::pmu_file::{
        FileLayoutConfig, PmuFile, PmuFileHeader, RingBufferWriter,
    };
    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("mixed.pmu");
    let output = dir.path().join("timeline.svg");
    let config = FileLayoutConfig {
        ring_buffer_size_mb: 1,
        task_index_max_records: 64,
        task_index_generation_depth: 2,
        task_index_max_mmap: 0,
        callchain_dict_region_mb: 0,
        metadata_filename_ring_mb: 0,
        ..FileLayoutConfig::default()
    };
    let header = PmuFileHeader {
        flags: PMU_FLAG_TIMELINE,
        ..PmuFileHeader::default()
    };
    let mut file = PmuFile::create(&input, &config, &header).unwrap();
    let mut record = TaskRecord::ZERO;
    record.id = 10;
    record.tgid = 10;
    let region = file
        .mmap_region(
            file.header().task_pid_record_offset,
            file.header().task_pid_record_max as u64 * 64,
        )
        .unwrap();
    unsafe {
        std::ptr::write_unaligned(
            region.as_mut_ptr().add(20 * 64).cast::<TaskRecord>(),
            record,
        )
    };
    drop(region);
    let mut writer = RingBufferWriter::new(&file, 0).unwrap();
    for sample in [
        slot(10, 2, 0),
        slot(15, 0, 0),
        slot(20, 1, 1),
        slot(30, 3, 0),
    ] {
        writer.write_sample(&sample).unwrap();
    }
    file.header_mut().ring_head[0] = writer.write_pos();
    drop(writer);
    file.flush_header().unwrap();
    drop(file);
    let data = load(&input, 10, None, Some(5), Some(40)).unwrap();
    assert_eq!(
        data.events.iter().filter(|event| event.kind == 0).count(),
        1
    );
    assert!(
        data.lanes[0]
            .spans
            .iter()
            .any(|span| span.state == State::Sleep)
    );
    super::super::export(&input, 10, None, Some(5), Some(40), &output).unwrap();
    let svg = std::fs::read_to_string(&output).unwrap();
    assert_eq!(svg.matches("<svg ").count(), 1);
    assert!(svg.contains("PMU samples only"));
    use std::os::unix::fs::PermissionsExt;
    assert_eq!(
        std::fs::metadata(&output).unwrap().permissions().mode() & 0o777,
        0o600
    );
    assert!(super::super::export(&input, 10, None, Some(5), Some(40), &input).is_err());
    assert!(super::super::export(&input, 10, None, Some(5), Some(40), &output).is_err());
    let link = dir.path().join("link.svg");
    std::os::unix::fs::symlink(&output, &link).unwrap();
    assert!(super::super::export(&input, 10, None, Some(5), Some(40), &link).is_err());
}

#[test]
fn distinguishes_s_d_and_unknown_out_state() {
    assert_eq!(
        after_event(&slot(10, 1, 1), State::Running),
        Some(State::Sleep)
    );
    assert_eq!(
        after_event(&slot(10, 1, 2), State::Running),
        Some(State::Uninterruptible)
    );
    assert_eq!(
        after_event(&slot(10, 1, 4), State::Running),
        Some(State::Unknown)
    );
}

#[test]
fn preempt_marker_is_runnable_not_unknown_sleep() {
    assert_eq!(
        after_event(&slot(10, 1, 256), State::Running),
        Some(State::Runnable)
    );
    assert_eq!(
        after_event(&slot(10, 1, 257), State::Running),
        Some(State::Sleep)
    );
}

#[test]
fn retains_kernel_user_context_on_address_stacks() {
    let mut event = slot(10, 0, 0);
    event.fingerprint = 7;
    event.callchain_len = 4;
    let dictionary = HashMap::from([(
        7,
        (4, vec![(-128i64) as u64, 0x123, (-512i64) as u64, 0x456]),
    )]);
    let data = build(10, 0, 20, &[event], Vec::new(), &dictionary);
    assert_eq!(data.stacks[0], ["[user] 0x456", "[kernel] 0x123"]);
}

#[test]
fn resolves_stacks_and_keeps_guest_addresses() {
    let mut event = slot(10, 1, 1);
    event.fingerprint = 7;
    event.callchain_len = 8;
    let dictionary = HashMap::from([(
        7,
        (
            8,
            vec![
                (-128i64) as u64,
                0xffff00001234,
                (-512i64) as u64,
                0x401234,
                (-2176i64) as u64,
                0xffff00001234,
                (-2560i64) as u64,
                0x401234,
            ],
        ),
    )]);
    let data = build_symbolized(
        10,
        0,
        20,
        &[event],
        Vec::new(),
        &dictionary,
        Some(crate::daemon::pmu::symbol::Symbolizer::synthetic()),
    );
    assert_eq!(
        data.stacks[0],
        [
            "[guest-user] 0x401234",
            "[guest-kernel] 0xffff00001234",
            "[user] worker_tick (worker)",
            "[kernel] schedule_timeout",
        ]
    );
    assert_eq!(data.lanes[0].spans.last().unwrap().stack, Some(0));
    let svg = super::super::svg::render(&data).unwrap();
    assert!(svg.contains("worker_tick"));
}

#[test]
fn stack_cache_does_not_cross_leader_lifetimes_with_missing_thread_metadata() {
    let mut symbols = crate::daemon::pmu::symbol::Symbolizer::synthetic();
    symbols.replace_test_lifetimes();
    let mut earlier = slot(10, 0, 0);
    earlier.tid = 11;
    earlier.fingerprint = 7;
    earlier.callchain_len = 2;
    let later = RingSampleSlot {
        time: 35,
        ..earlier
    };
    let dictionary = HashMap::from([(7, (2, vec![(-512i64) as u64, 0x401234]))]);
    let data = build_symbolized(
        10,
        0,
        40,
        &[earlier, later],
        Vec::new(),
        &dictionary,
        Some(symbols),
    );
    assert_eq!(data.lanes.len(), 1);
    assert_eq!(
        data.stacks[data.events[0].stack.unwrap()][0],
        "[user] worker_tick (worker)"
    );
    assert_eq!(
        data.stacks[data.events[1].stack.unwrap()][0],
        "[user] 0x401234"
    );
}

#[test]
fn stack_cache_cannot_bypass_snapshot_conflict() {
    use crate::daemon::pmu::symbol::Symbolizer;
    use crate::daemon::pmu::task_event_index::MmapSlot;
    let record = Symbolizer::snapshot_record(100);
    let (symbols, ip) = Symbolizer::snapshot_fixture(&[record], 400, |map, ip| {
        vec![
            MmapSlot {
                time_ns: 100,
                ..map
            },
            MmapSlot {
                addr: ip,
                len: 1,
                filename_fp: 99,
                ..map
            },
        ]
    });
    let mut event = slot(50, 0, 0);
    event.fingerprint = 7;
    event.callchain_len = 2;
    let slots: Vec<_> = [50, 150, 300]
        .into_iter()
        .map(|time| RingSampleSlot { time, ..event })
        .collect();
    let dictionary = HashMap::from([(7, (2, vec![(-512i64) as u64, ip]))]);
    let data = build_symbolized(10, 0, 400, &slots, vec![record], &dictionary, Some(symbols));
    assert_eq!(data.events.len(), 3);
    assert_ne!(data.events[0].stack, data.events[1].stack);
    assert_eq!(
        data.events[1].stack, data.events[2].stack,
        "same epoch still reuses a stack"
    );
    for event in &data.events {
        let frame = &data.frames[event.stack.unwrap()][0];
        assert_eq!(frame.name, None);
        assert_eq!(frame.ip, format!("0x{ip:x}"));
        assert_eq!(
            frame.reason.as_deref(),
            Some("zero-time snapshot conflicts with historical mapping")
        );
    }
}

#[test]
fn stack_cache_isolates_snapshot_conflict_across_pid_reuse() {
    use crate::daemon::pmu::symbol::Symbolizer;
    use crate::daemon::pmu::task_event_index::MmapSlot;
    let mut old = Symbolizer::snapshot_record(100);
    old.exit_time_ns = 200;
    let mut current = Symbolizer::snapshot_record(200);
    current.fork_time_ns = 200;
    let (symbols, ip) = Symbolizer::snapshot_fixture(&[old, current], 400, |map, _| {
        vec![
            MmapSlot {
                time_ns: 100,
                ..map
            },
            MmapSlot {
                filename_fp: 99,
                ..map
            },
            MmapSlot {
                time_ns: 250,
                _reserved: [200, 0],
                ..map
            },
        ]
    });
    let mut event = slot(150, 0, 0);
    event.fingerprint = 7;
    event.callchain_len = 2;
    event.tid = 11;
    let dictionary = HashMap::from([(7, (2, vec![(-512i64) as u64, ip]))]);
    let data = build_symbolized(
        10,
        0,
        400,
        &[event, RingSampleSlot { time: 300, ..event }],
        vec![old, current],
        &dictionary,
        Some(symbols),
    );
    assert_eq!(data.events.len(), 2);
    assert_ne!(data.events[0].stack, data.events[1].stack);
    assert_eq!(data.frames[data.events[0].stack.unwrap()][0].name, None);
    assert!(data.frames[data.events[1].stack.unwrap()][0].name.is_some());
}

#[test]
fn resolves_user_symbols_from_embedded_metadata_for_a_selected_thread() {
    use crate::daemon::pmu::allocator::{DICT_ENTRY_MAGIC, FILENAME_MAGIC};
    use crate::daemon::pmu::core::pmu_file::{
        FileLayoutConfig, PmuFile, PmuFileHeader, RingBufferWriter,
    };
    use crate::daemon::pmu::task_event_index::MmapSlot;
    use object::{Object, ObjectSegment, ObjectSymbol, SymbolKind};
    use std::os::unix::ffi::OsStrExt;

    let executable = std::env::current_exe().unwrap();
    let bytes = std::fs::read(&executable).unwrap();
    let elf = object::File::parse(bytes.as_slice()).unwrap();
    let symbol = elf
        .symbols()
        .find(|symbol| {
            symbol.is_definition()
                && symbol.kind() == SymbolKind::Text
                && symbol.size() > 0
                && !symbol.name().unwrap_or("").is_empty()
        })
        .unwrap();
    let segment = elf
        .segments()
        .find(|segment| {
            symbol.address() >= segment.address()
                && symbol.address() - segment.address() < segment.file_range().1
        })
        .unwrap();
    let (pgoff, len) = segment.file_range();
    let ip = 0x10000000 + symbol.address() - segment.address();
    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("symbols.pmu");
    let config = FileLayoutConfig {
        ring_buffer_size_mb: 1,
        task_index_max_records: 32,
        task_index_generation_depth: 2,
        task_index_max_mmap: 4,
        callchain_dict_region_mb: 2,
        metadata_filename_ring_mb: 1,
        ..FileLayoutConfig::default()
    };
    let mut file = PmuFile::create(
        &input,
        &config,
        &PmuFileHeader {
            flags: PMU_FLAG_TIMELINE,
            ..PmuFileHeader::default()
        },
    )
    .unwrap();
    let records = file
        .mmap_region(
            file.header().task_pid_record_offset,
            file.header().task_pid_record_max as u64 * 64,
        )
        .unwrap();
    for tid in [10, 11] {
        let record = TaskRecord {
            id: tid,
            tgid: 10,
            ..TaskRecord::ZERO
        };
        unsafe {
            std::ptr::write_unaligned(
                records
                    .as_mut_ptr()
                    .add(tid as usize * 2 * 64)
                    .cast::<TaskRecord>(),
                record,
            );
        }
    }
    drop(records);
    let region = file
        .mmap_region(
            file.header().task_mmap_pool_offset,
            file.header().task_mmap_pool_max as u64 * 64,
        )
        .unwrap();
    let mapping = MmapSlot {
        pid: 10,
        addr: 0x10000000,
        len,
        pgoff,
        filename_fp: 9,
        time_ns: 1,
        is_exec: 1,
        ..MmapSlot::ZERO
    };
    unsafe {
        std::ptr::write_unaligned(region.as_mut_ptr().cast::<MmapSlot>(), mapping);
    }
    drop(region);
    file.header_mut().task_mmap_write_pos = 1;
    let mut filename = executable.as_os_str().as_bytes().to_vec();
    filename.push(0);
    let mut entry = Vec::new();
    entry.extend_from_slice(&FILENAME_MAGIC.to_ne_bytes());
    entry.extend_from_slice(&(filename.len() as u32).to_ne_bytes());
    entry.extend_from_slice(&9u64.to_ne_bytes());
    entry.extend_from_slice(&filename);
    let region = file.mmap_metadata_filename_region().unwrap().unwrap();
    unsafe {
        std::ptr::copy_nonoverlapping(entry.as_ptr(), region.as_mut_ptr(), entry.len());
    }
    drop(region);
    let mut entry = Vec::new();
    entry.extend_from_slice(&DICT_ENTRY_MAGIC.to_ne_bytes());
    entry.extend_from_slice(&2u32.to_ne_bytes());
    entry.extend_from_slice(&7u64.to_ne_bytes());
    entry.extend_from_slice(&((-512i64) as u64).to_ne_bytes());
    entry.extend_from_slice(&ip.to_ne_bytes());
    let region = file.mmap_callchain_dict_region().unwrap().unwrap();
    unsafe {
        std::ptr::copy_nonoverlapping(entry.as_ptr(), region.as_mut_ptr(), entry.len());
    }
    drop(region);
    let mut writer = RingBufferWriter::new(&file, 0).unwrap();
    for (time, kind) in [(10, 2), (15, 0), (20, 1)] {
        let mut sample = RingSampleSlot::new(10, 11, time, 0, 7, 2);
        sample._reserved = kind | if kind == 1 { 8 } else { 0 };
        writer.write_sample(&sample).unwrap();
    }
    file.header_mut().ring_head[0] = writer.write_pos();
    drop(writer);
    file.flush_header().unwrap();
    drop(file);
    let data = load(&input, 10, Some(11), Some(5), Some(30)).unwrap();
    assert_eq!(data.lanes.len(), 1);
    assert_eq!(data.lanes[0].tid, 11);
    assert!(data.stacks[0][0].starts_with("[user] "));
    assert!(!data.stacks[0][0].starts_with("[user] 0x"));
    assert_eq!(
        data.frames[0][0].address,
        Some(format!("0x{:x}", symbol.address()))
    );
    assert_eq!(data.frames[0][0].offset.as_deref(), Some("0x0"));
    assert_eq!(data.frames[0][0].reason, None);
    assert_eq!(
        data.lanes[0].spans.last().unwrap().stack,
        data.events.last().unwrap().stack
    );
}

#[test]
#[ignore]
fn write_synthetic_preview() {
    let mut task = TaskRecord::ZERO;
    task.id = 10;
    task.tgid = 10;
    task.comm[..7].copy_from_slice(b"preview");
    let mut slots = vec![
        slot(10, 2, 0),
        slot(35, 1, 1),
        slot(55, 3, 0),
        slot(65, 2, 0),
        slot(80, 1, 2),
        slot(95, 3, 0),
        slot(105, 2, 0),
    ];
    for time in [15, 20, 25, 30, 70, 75, 110, 115] {
        let mut sample = slot(time, 0, 0);
        sample.fingerprint = 7;
        sample.callchain_len = 4;
        slots.push(sample);
    }
    let mut worker = task;
    worker.id = 11;
    worker.comm[..7].copy_from_slice(b"worker ");
    for time in [12, 18, 24, 30, 70] {
        let mut event = slot(time, if time == 12 { 2 } else { 0 }, 0);
        event.tid = 11;
        event.fingerprint = 7;
        event.callchain_len = 4;
        slots.push(event);
    }
    for event in &mut slots {
        event.time *= 1_000_000;
        if kind(event) == 1 {
            event.fingerprint = 7;
            event.callchain_len = 4;
        }
    }
    slots.sort_by_key(|event| event.time);
    let dictionary = HashMap::from([(
        7,
        (
            4,
            vec![(-128i64) as u64, 0xffff00001234, (-512i64) as u64, 0x401234],
        ),
    )]);
    let data = build_symbolized(
        10,
        0,
        120_000_000,
        &slots,
        vec![task, worker],
        &dictionary,
        Some(crate::daemon::pmu::symbol::Symbolizer::synthetic()),
    );
    let svg = super::super::svg::render(&data).unwrap().replacen(
        "PID 10 · scheduler timeline",
        "PID 10 · 模拟数据 · scheduler timeline",
        1,
    );
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("tools/timeline-preview.svg");
    std::fs::write(&path, svg).unwrap();
    println!("synthetic preview: {}", path.display());
}

#[test]
fn out_state_overflow_is_unknown() {
    let mut out = slot(20, 1, 1);
    out._reserved |= 0x8000;
    assert_eq!(after_event(&out, State::Running), Some(State::Unknown));
}
