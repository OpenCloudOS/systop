use super::*;
use crate::daemon::pmu::core::pmu_file::{FileLayoutConfig, PmuFile, PmuFileHeader};
use crate::daemon::pmu::symbol::Symbolizer;
use crate::daemon::timeline::taskstate::file::{
    FLAG_USER_ERROR, Header, IDENTITY_UNCERTAIN, Identity, LossCounts, ObservedIdentity, Pairing,
    Reader, Record, SOURCE_CURRENT, SOURCE_LIFECYCLE, SOURCE_PROC, STATE_RUNNABLE, STATE_SLEEP,
    StoredRecord, Writer,
};

fn fixture() -> (
    tempfile::TempDir,
    std::path::PathBuf,
    std::path::PathBuf,
    Header,
) {
    let root = tempfile::tempdir().unwrap();
    let pmu_path = root.path().join("input.pmu");
    let taskstate_path = root.path().join("input.taskstate");
    let config = FileLayoutConfig {
        ring_buffer_size_mb: 1,
        task_index_max_records: 32,
        task_index_generation_depth: 2,
        task_index_max_mmap: 0,
        callchain_dict_region_mb: 0,
        metadata_filename_ring_mb: 0,
        ..FileLayoutConfig::default()
    };
    let pmu = PmuFile::create(&pmu_path, &config, &PmuFileHeader::default()).unwrap();
    let identity = Identity {
        boot_id: [0; 16],
        pairing: Pairing::from_pmu(pmu.header(), pmu.layout().total_size),
    };
    let mut writer = Writer::create_or_open(&taskstate_path, 1024 * 1024, identity).unwrap();
    writer.begin_session(1000, 1000, 100).unwrap();
    let header = *writer.header();
    drop(writer);
    drop(pmu);
    (root, pmu_path, taskstate_path, header)
}

fn wait(start: u64, end: u64) -> Record {
    let mut record = Record {
        start_ns: start,
        end_ns: end,
        task_start_ns: 1_000_000_000,
        tgid: 10,
        tid: 10,
        state: STATE_SLEEP,
        kernel_result: 8,
        user_result: 8,
        ..Record::default()
    };
    record.kernel_stack[0] = 0xffff00001234;
    record.user_stack[0] = 0x401234;
    record
}

fn stored(record: Record) -> StoredRecord {
    StoredRecord {
        sequence: 1,
        offset_ns: 0,
        clock_ticks: 100,
        session_start_wallclock_ns: 1,
        record,
        observed: None,
    }
}

fn observed(mut record: Record, generation: u64, confirmed_ns: u64, source: u32) -> StoredRecord {
    record.task_start_ns = 0;
    record.process_start_ns = 0;
    record.kernel_result = 0;
    record.user_result = 5000;
    StoredRecord {
        observed: Some(ObservedIdentity {
            thread_generation: generation,
            process_generation: 7,
            start_ticks: if source == SOURCE_PROC { 100 } else { 0 },
            confirmed_ns,
            source,
            flags: 0,
        }),
        ..stored(record)
    }
}

#[test]
fn sparse_real_reader_clipping_errors_all_threads_aliases_and_empty_svg() {
    let (root, pmu, taskstate, header) = fixture();
    let mut writer = Writer::create_or_open(&taskstate, 1024 * 1024, header.identity).unwrap();
    writer.begin_session(1000, 1000, 100).unwrap();
    let mut sleep = wait(10, 40);
    sleep.user_result = -14;
    sleep.flags = FLAG_USER_ERROR;
    writer.append(&sleep).unwrap();
    let runnable = Record {
        tid: 11,
        start_ns: 50,
        end_ns: 90,
        state: STATE_RUNNABLE,
        kernel_result: 0,
        user_result: 0,
        ..wait(50, 90)
    };
    writer.append(&runnable).unwrap();
    writer.finish(LossCounts::default()).unwrap();
    drop(writer);
    let data = load_sparse(&pmu, &taskstate, 10, None, 1020, 1080).unwrap();
    assert_eq!(data.lanes.len(), 2);
    let sparse = data.sparse.as_ref().unwrap();
    assert_eq!(sparse.waits[0][0].entry_ns, "1010");
    assert!(sparse.waits[0][0].clipped_start);
    assert_eq!(sparse.waits[0][0].user_result, -14);
    assert!(sparse.waits[1][0].clipped_end);
    assert_eq!(data.lanes[1].spans[0].state, State::Runnable);
    let frame = &data.frames[data.lanes[0].spans[0].stack.unwrap()][0];
    assert_eq!(frame.name, None);
    assert!(frame.reason.as_ref().unwrap().contains("boot differs"));
    assert_eq!(
        load_sparse(&pmu, &taskstate, 10, Some(11), 1020, 1080)
            .unwrap()
            .lanes
            .len(),
        1
    );
    assert!(load_sparse(&pmu, &taskstate, 10, None, 200, 100).is_err());
    assert!(super::super::export_pair(&pmu, &taskstate, 10, None, 1020, 1080, &pmu).is_err());
    assert!(super::super::export_pair(&pmu, &taskstate, 10, None, 1020, 1080, &taskstate).is_err());
    let link = root.path().join("input-link.svg");
    std::fs::hard_link(&taskstate, &link).unwrap();
    assert!(super::super::export_pair(&pmu, &taskstate, 10, None, 1020, 1080, &link).is_err());
    std::fs::remove_file(&link).unwrap();
    let wrong = PmuFileHeader {
        creation_timestamp_ns: header.identity.pairing.pmu_creation_ns + 1,
        ..PmuFileHeader::default()
    };
    assert!(
        Reader::open(&taskstate)
            .unwrap()
            .validate_pmu(&wrong, 0)
            .is_err()
    );
    for (name, from, to) in [("sparse.svg", 1020, 1080), ("empty.svg", 2000, 2100)] {
        let output = root.path().join(name);
        super::super::export_pair(&pmu, &taskstate, 10, None, from, to, &output).unwrap();
        let status = std::process::Command::new("node")
            .arg(Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/timeline/svg_check.js"))
            .arg(&output)
            .status()
            .unwrap();
        assert!(status.success(), "sparse SVG JavaScript check failed");
    }
}

#[test]
fn sparse_v2_synthetic_records_real_reader_export_and_node() {
    let (root, pmu, _, header) = fixture();
    let taskstate = root.path().join("input-v2.taskstate");
    let mut writer = Writer::create_v2(&taskstate, 1024 * 1024, header.identity).unwrap();
    writer.begin_session(1000, 1000, 100).unwrap();
    let generation = TIME_EXACT_LIMIT_NS + 1;
    let mut first = observed(wait(10, 30), generation, 1015, SOURCE_CURRENT);
    first.record.kernel_result = 327;
    first.record.user_result = 0;
    first.record.kernel_stack[2] = 0xffff00005678;
    let mut second = observed(wait(35, 39), generation, 1035, SOURCE_CURRENT);
    second.record.kernel_result = 5000;
    second.record.user_result = -14;
    second.record.flags = FLAG_USER_ERROR;
    writer
        .append_observed(&first.record, first.observed.unwrap())
        .unwrap();
    writer
        .append_observed(&second.record, second.observed.unwrap())
        .unwrap();
    writer
        .finish(LossCounts {
            ringbuf_lost: 2,
            ..LossCounts::default()
        })
        .unwrap();
    drop(writer);
    let reader = Reader::open(&taskstate).unwrap();
    assert_eq!(reader.header().version, 2);
    let records = reader
        .read_wallclock_window(1000, 1050, Some(10), None, 10)
        .unwrap();
    assert_eq!(records.len(), 2);
    assert_eq!((records[0].sequence, records[1].sequence), (1, 2));
    assert_eq!(records[0].record, first.record);
    assert_eq!(records[1].record, second.record);
    assert_eq!(records[0].observed, first.observed);
    assert_eq!(records[0].offset_ns, 1000);
    let data = load_sparse(&pmu, &taskstate, 10, None, 1020, 1040).unwrap();
    assert_eq!(data.lanes.len(), 1);
    assert_eq!(data.lanes[0].spans.len(), 2);
    let sparse = data.sparse.as_ref().unwrap();
    let detail = &sparse.waits[0][0];
    assert_eq!(detail.entry_ns, "1010");
    assert!(detail.clipped_start);
    assert_eq!((detail.kernel_result, detail.user_result), (327, 0));
    assert_eq!((detail.kernel_depth, detail.user_depth), (2, 1));
    assert_eq!(detail.stack_helper_mode, "stack_id");
    assert_eq!(detail.observed.as_ref().unwrap().confirmed_ns, "1015");
    assert_eq!(
        detail.observed.as_ref().unwrap().thread_generation,
        generation.to_string()
    );
    assert_eq!(sparse.waits[0][1].user_result, -14);
    assert_eq!(sparse.waits[0][1].flags, FLAG_USER_ERROR);
    assert!(sparse.samples[0].is_empty());
    let frames = &data.frames[data.lanes[0].spans[0].stack.unwrap()];
    assert_eq!(frames.len(), 3);
    assert!(
        frames
            .iter()
            .all(|frame| frame.name.is_none() && frame.reason.is_some())
    );
    assert!(
        sparse
            .status
            .iter()
            .any(|status| status.contains("perfLOST: 2"))
    );
    let output = root.path().join("synthetic-v2.svg");
    super::super::export_pair(&pmu, &taskstate, 10, None, 1020, 1040, &output).unwrap();
    let status = std::process::Command::new("node")
        .arg(Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/timeline/svg_check.js"))
        .arg(&output)
        .status()
        .unwrap();
    assert!(
        status.success(),
        "synthetic v2 reader SVG JavaScript check failed"
    );
}

#[test]
fn sparse_entry_before_window_keeps_historical_symbol_epoch() {
    let (_, _, _, header) = fixture();
    let identity =
        recorded_identity(&boot_text(&header.identity.boot_id), 1_000_000_000, 100).unwrap();
    let record = Symbolizer::snapshot_record(identity);
    let mut symbols = Symbolizer::synthetic();
    symbols.replace_test_lifetimes();
    let waits = [stored(wait(10, 29)), stored(wait(35, 39))];
    let data = build_sparse(
        10,
        None,
        25,
        40,
        &waits,
        &[],
        &[record],
        &HashMap::new(),
        &header,
        symbols,
    )
    .unwrap();
    assert_eq!(data.sparse.as_ref().unwrap().waits[0][0].entry_ns, "10");
    assert_eq!(data.lanes[0].spans[0].start, 25);
    let first = data.lanes[0].spans[0].stack.unwrap();
    let second = data.lanes[0].spans[1].stack.unwrap();
    assert_ne!(first, second);
    assert_eq!(data.frames[first][0].name.as_deref(), Some("worker_tick"));
    assert_eq!(data.frames[second][0].name, None);
}

#[test]
fn sparse_repeated_entry_stacks_deduplicate_before_frame_budget() {
    let (_, _, _, mut header) = fixture();
    header.unclean_sessions = 1;
    let mut record = wait(10, 11);
    record.kernel_result = 256;
    record.user_result = 256;
    record.kernel_stack.fill(0xffff00001234);
    record.user_stack.fill(0x401234);
    let waits: Vec<_> = (0..10_000)
        .map(|id| {
            let mut next = record;
            next.start_ns = 10 + id * 2;
            next.end_ns = 11 + id * 2;
            stored(next)
        })
        .collect();
    let data = build_sparse(
        10,
        None,
        1,
        20_020,
        &waits,
        &[],
        &[],
        &HashMap::new(),
        &header,
        Symbolizer::synthetic(),
    )
    .unwrap();
    assert_eq!(data.lanes[0].spans.len(), 10_000);
    assert_eq!(data.frames.len(), 1);
    assert_eq!(data.frames[0].len(), 64);
    assert!(
        data.frames[0][0]
            .reason
            .as_ref()
            .unwrap()
            .contains("identity not verified")
    );
    assert!(
        data.sparse
            .as_ref()
            .unwrap()
            .status
            .iter()
            .any(|status| status.contains("stopped without finish"))
    );
}

#[test]
fn sparse_samples_do_not_cross_reused_tid_generations() {
    let (_, _, _, header) = fixture();
    let boot = boot_text(&header.identity.boot_id);
    let mut older =
        Symbolizer::snapshot_record(recorded_identity(&boot, 1_000_000_000, 100).unwrap());
    older.fork_time_ns = 5;
    older.exit_time_ns = 25;
    older.creation_order = 1;
    let mut newer =
        Symbolizer::snapshot_record(recorded_identity(&boot, 1_010_000_000, 100).unwrap());
    newer.fork_time_ns = 30;
    newer.creation_order = 2;
    let mut next_wait = wait(35, 39);
    next_wait.task_start_ns = 1_010_000_000;
    let waits = [stored(wait(10, 19)), stored(next_wait)];
    let slots = [RingSampleSlot::new(10, 10, 40, 2, 0, 0)];
    let data = build_sparse(
        10,
        None,
        1,
        60,
        &waits,
        &slots,
        &[older, newer],
        &HashMap::new(),
        &header,
        Symbolizer::synthetic(),
    )
    .unwrap();
    assert_eq!(data.lanes.len(), 2);
    let sparse = data.sparse.as_ref().unwrap();
    assert!(sparse.samples[0].is_empty());
    assert_eq!(sparse.samples[1].len(), 1);
    assert_eq!(data.lanes[1].generation, 2);
}

#[test]
fn sparse_ambiguous_wait_lanes_do_not_claim_pmu_samples() {
    let (_, _, _, header) = fixture();
    let boot = boot_text(&header.identity.boot_id);
    let task = Symbolizer::snapshot_record(recorded_identity(&boot, 1_000_000_000, 100).unwrap());
    let mut next_wait = wait(30, 39);
    next_wait.task_start_ns += 1;
    let waits = [stored(wait(10, 19)), stored(next_wait)];
    let slots = [RingSampleSlot::new(10, 10, 40, 2, 0, 0)];
    let data = build_sparse(
        10,
        None,
        1,
        60,
        &waits,
        &slots,
        &[task],
        &HashMap::new(),
        &header,
        Symbolizer::synthetic(),
    )
    .unwrap();
    assert_eq!(data.lanes.len(), 3);
    let sparse = data.sparse.as_ref().unwrap();
    assert!(sparse.samples[0].is_empty());
    assert!(sparse.samples[1].is_empty());
    assert_eq!(sparse.samples[2].len(), 1);
    assert!(data.lanes[2].spans.is_empty());
}

#[test]
fn sparse_v2_confirmation_is_not_retroactive_without_lifecycle() {
    let (_, _, _, header) = fixture();
    let boot = boot_text(&header.identity.boot_id);
    let mut task =
        Symbolizer::snapshot_record(recorded_identity(&boot, 1_000_000_000, 100).unwrap());
    let wait = observed(wait(10, 20), 9, 15, SOURCE_PROC);
    assert!(
        matching_observed_task(&[task], &wait, &boot, 10, 20)
            .unwrap_err()
            .contains("independent lifecycle")
    );
    task.fork_time_ns = 5;
    assert!(matching_observed_task(&[task], &wait, &boot, 10, 20).is_ok());
    task.exit_time_ns = 19;
    assert!(
        matching_observed_task(&[task], &wait, &boot, 10, 20)
            .unwrap_err()
            .contains("cross PMU")
    );
    task.exit_time_ns = 20;
    assert!(matching_observed_task(&[task], &wait, &boot, 10, 20).is_ok());
    let later = observed(wait.record, 9, 20, SOURCE_PROC);
    assert!(matching_observed_task(&[task], &later, &boot, 10, 20).is_err());
}

#[test]
fn sparse_v2_proc_ticks_never_disambiguate_overlapping_generations() {
    let (_, _, _, header) = fixture();
    let boot = boot_text(&header.identity.boot_id);
    let older = Symbolizer::snapshot_record(recorded_identity(&boot, 1_000_000_000, 100).unwrap());
    let mut newer =
        Symbolizer::snapshot_record(recorded_identity(&boot, 1_010_000_000, 100).unwrap());
    newer.creation_order = older.creation_order + 1;
    let wait = observed(wait(10, 20), 9, 10, SOURCE_PROC);
    assert!(
        matching_observed_task(&[older, newer], &wait, &boot, 10, 20)
            .unwrap_err()
            .contains("ambiguous")
    );
    let mismatch =
        Symbolizer::snapshot_record(recorded_identity(&boot, 2_000_000_000, 100).unwrap());
    assert!(
        matching_observed_task(&[mismatch], &wait, &boot, 10, 20)
            .unwrap_err()
            .contains("ticks disagree")
    );
    let mut overlap = newer;
    overlap.exit_time_ns = 12;
    let later = observed(wait.record, 9, 15, SOURCE_PROC);
    assert!(
        matching_observed_task(&[older, overlap], &later, &boot, 10, 20)
            .unwrap_err()
            .contains("during wait")
    );
}

#[test]
fn sparse_v2_current_has_no_invented_birth_and_uncertain_stays_raw() {
    let (_, _, _, mut header) = fixture();
    header.version = 2;
    let task = TaskRecord {
        id: 10,
        tgid: 10,
        fork_time_ns: 5,
        creation_order: 1,
        ..TaskRecord::ZERO
    };
    let mut wait = observed(wait(10, 20), 9, 10, SOURCE_CURRENT);
    wait.offset_ns = 1000;
    let boot = boot_text(&header.identity.boot_id);
    assert!(matching_observed_task(&[task], &wait, &boot, 10, 20).is_ok());
    wait.offset_ns = 0;
    wait.observed.as_mut().unwrap().flags = IDENTITY_UNCERTAIN;
    let data = build_sparse(
        10,
        None,
        1,
        30,
        &[wait],
        &[],
        &[task],
        &HashMap::new(),
        &header,
        Symbolizer::synthetic(),
    )
    .unwrap();
    let stack = data.lanes[0].spans[0].stack.unwrap();
    assert!(
        data.frames[stack][0]
            .reason
            .as_ref()
            .unwrap()
            .contains("identity uncertain")
    );
    let detail = &data.sparse.as_ref().unwrap().waits[0][0];
    assert_eq!(detail.task_start_ns, "0");
    assert_eq!(detail.observed.as_ref().unwrap().start_ticks, "0");
    assert_eq!(detail.observed.as_ref().unwrap().source, "CURRENT");
}

#[test]
fn sparse_v2_exact_observed_generations_and_stack_id_zero() {
    let (_, _, _, mut header) = fixture();
    header.version = 2;
    let boot = boot_text(&header.identity.boot_id);
    let task = Symbolizer::snapshot_record(recorded_identity(&boot, 1_000_000_000, 100).unwrap());
    let generation = TIME_EXACT_LIMIT_NS + 1;
    let mut first = observed(wait(10, 20), generation, 10, SOURCE_PROC);
    first.record.user_stack[2] = 0x401235;
    let waits = [
        first,
        observed(wait(30, 39), generation, 30, SOURCE_PROC),
        observed(wait(40, 49), generation + 1, 40, SOURCE_PROC),
    ];
    let slots = [RingSampleSlot::new(10, 10, 50, 2, 0, 0)];
    let data = build_sparse(
        10,
        None,
        1,
        60,
        &waits,
        &slots,
        &[task],
        &HashMap::new(),
        &header,
        Symbolizer::synthetic(),
    )
    .unwrap();
    assert_eq!(data.lanes.len(), 3);
    assert_eq!(data.lanes[0].spans.len(), 2);
    let sparse = data.sparse.as_ref().unwrap();
    assert!(sparse.samples[0].is_empty() && sparse.samples[1].is_empty());
    assert_eq!(sparse.samples[2].len(), 1);
    let detail = &sparse.waits[0][0];
    assert_eq!(
        detail.observed.as_ref().unwrap().thread_generation,
        generation.to_string()
    );
    assert_eq!(detail.stack_helper_mode, "stack_id");
    assert_eq!(detail.kernel_result, 0);
    assert_eq!(detail.user_result, 5000);
    assert_eq!((detail.kernel_depth, detail.user_depth), (1, 2));
    assert_eq!(data.frames[data.lanes[0].spans[0].stack.unwrap()].len(), 3);
    assert!(
        sparse
            .status
            .iter()
            .any(|status| status.contains("perfLOST:") && !status.contains("ringbuf_lost:"))
    );
}

#[test]
fn sparse_v2_samples_follow_unique_lifecycle_without_ticks() {
    let (_, _, _, mut header) = fixture();
    header.version = 2;
    let older = TaskRecord {
        id: 10,
        tgid: 10,
        fork_time_ns: 5,
        exit_time_ns: 25,
        creation_order: 1,
        ..TaskRecord::ZERO
    };
    let newer = TaskRecord {
        fork_time_ns: 30,
        exit_time_ns: 0,
        creation_order: 2,
        ..older
    };
    let waits = [
        observed(wait(10, 19), 100, 10, SOURCE_CURRENT),
        observed(wait(35, 39), 101, 35, SOURCE_LIFECYCLE),
    ];
    let slots = [RingSampleSlot::new(10, 10, 40, 2, 0, 0)];
    let data = build_sparse(
        10,
        None,
        1,
        60,
        &waits,
        &slots,
        &[older, newer],
        &HashMap::new(),
        &header,
        Symbolizer::synthetic(),
    )
    .unwrap();
    assert_eq!(data.lanes.len(), 2);
    let sparse = data.sparse.as_ref().unwrap();
    assert!(sparse.samples[0].is_empty());
    assert_eq!(sparse.samples[1].len(), 1);
}

#[test]
fn sparse_v2_file_losses_keep_wait_users_raw_but_not_pmu_samples() {
    let (_, _, _, header) = fixture();
    let boot = boot_text(&header.identity.boot_id);
    let task = Symbolizer::snapshot_record(recorded_identity(&boot, 1_000_000_000, 100).unwrap());
    let waits = [
        observed(wait(10, 19), 9, 10, SOURCE_PROC),
        observed(wait(30, 39), 9, 30, SOURCE_PROC),
    ];
    let slots = [RingSampleSlot::new(10, 10, 20, 2, 7, 2)];
    let dictionary = HashMap::from([(7, (2, vec![(-512i64) as u64, 0x401234]))]);
    for loss_kind in 0..9 {
        let mut header = header;
        header.version = 2;
        match loss_kind {
            1 => header.loss.ringbuf_lost = 1,
            2 => header.loss.transition_missed = 1,
            3 => header.loss.decode_errors = 1,
            4 => header.loss.write_errors = 1,
            5 => header.unclean_sessions = 1,
            6 => header.loss.identity_mismatch = 1,
            7 => header.loss.core_read_failed = 1,
            8 => header.loss.wake_map_full = 1,
            _ => {}
        }
        let data = build_sparse(
            10,
            None,
            1,
            50,
            &waits,
            &slots,
            &[task],
            &dictionary,
            &header,
            Symbolizer::synthetic(),
        )
        .unwrap();
        assert_eq!(data.lanes.len(), 1);
        for span in &data.lanes[0].spans {
            let frame = &data.frames[span.stack.unwrap()][0];
            if loss_kind == 0 {
                assert_eq!(frame.name.as_deref(), Some("worker_tick"));
            } else {
                assert_eq!(frame.name, None);
                assert!(
                    frame
                        .reason
                        .as_ref()
                        .unwrap()
                        .contains("lifecycle-relevant losses or unclean sessions")
                );
            }
        }
        let samples = &data.sparse.as_ref().unwrap().samples[0];
        assert_eq!(samples.len(), 1);
        assert_eq!(
            data.frames[samples[0].stack.unwrap()][0].name.as_deref(),
            Some("worker_tick")
        );
    }
}
