// Unit + integration tests for the `.pmu → perf.data` converter.
//
// Flattened from the original `#[cfg(test)] mod tests { ... }` block in
// `convert.rs` — now lives as the dedicated `convert::tests` submodule,
// declared in `convert/mod.rs` via `#[cfg(test)] mod tests;`.

use std::collections::HashSet;

use super::super::core::pmu_file::{
    FileLayoutConfig, PMU_FORMAT_VERSION, PMU_MAGIC, PMU_MIN_SUPPORTED_FORMAT_VERSION, PmuFile,
    PmuFileHeader, RingBufferWriter, RingSampleSlot,
};
use super::core::is_valid_pmu_format;
// Re-export the public convert API + the crate-internal items the
// tests touch. Each internal symbol is kept `pub(super)` at its
// definition site; the imports below make them visible to this
// flattened sibling `tests` module.
use super::{SliceConvertOptions, convert_pmu_to_perf_data, convert_pmu_with_filter};

/// Older files written before a version bump must still convert.
#[test]
fn convert_accepts_every_supported_format_version() {
    let dir = tempfile::tempdir().unwrap();
    let write = |version: u32| -> std::path::PathBuf {
        let path = dir.path().join(format!("v{version}.pmu"));
        let mut bytes = Vec::new();
        bytes.extend_from_slice(PMU_MAGIC);
        bytes.extend_from_slice(&version.to_ne_bytes());
        bytes.extend_from_slice(&[0u8; 4]);
        std::fs::write(&path, bytes).unwrap();
        path
    };
    assert!(is_valid_pmu_format(&write(
        PMU_MIN_SUPPORTED_FORMAT_VERSION
    )));
    assert!(is_valid_pmu_format(&write(PMU_FORMAT_VERSION)));
    assert!(!is_valid_pmu_format(&write(
        PMU_MIN_SUPPORTED_FORMAT_VERSION - 1
    )));
    assert!(!is_valid_pmu_format(&write(PMU_FORMAT_VERSION + 1)));
    assert!(!is_valid_pmu_format(&dir.path().join("missing.pmu")));
}

/// Helper: create a `.pmu` file with embedded dict regions.
fn create_test_pmu(
    input_path: &std::path::Path,
    config: &FileLayoutConfig,
    pmu_header: &PmuFileHeader,
) -> PmuFile {
    use super::super::allocator::FILENAME_MAGIC;

    let pmu_file = PmuFile::create(input_path, config, pmu_header).unwrap();
    for offset in [
        pmu_file.layout().callchain_dict_region_offset,
        pmu_file.layout().metadata_filename_region_offset,
    ] {
        let ret = unsafe {
            libc::pwrite(
                pmu_file.raw_fd(),
                FILENAME_MAGIC.to_ne_bytes().as_ptr() as *const libc::c_void,
                4,
                offset as libc::off_t,
            )
        };
        assert_eq!(ret, 4, "pwrite embedded dict marker");
    }
    pmu_file
}

/// Helper: create a test .pmu file with samples from multiple PIDs/CPUs.
///
/// Returns the input path and sample times.
fn create_test_pmu_file(
    dir: &std::path::Path,
    name: &str,
    samples: &[(u64, u32, u32)], // (time, pid, cpu)
) -> std::path::PathBuf {
    let input_path = dir.join(name);
    let config = FileLayoutConfig {
        ring_buffer_size_mb: 1,
        num_numa_nodes: 1,
        ..Default::default()
    };

    let mut pmu_file = create_test_pmu(&input_path, &config, &PmuFileHeader::default());

    // Unique-PID walk is retained only for its side effects on
    // `seen_pids`; the task index is writer-owned and not used here.
    let mut seen_pids = HashSet::new();
    for &(_, pid, _) in samples {
        if seen_pids.insert(pid) {
            let mut comm = [0u8; 16];
            let name = format!("proc_{}", pid);
            let copy_len = name.len().min(15);
            comm[..copy_len].copy_from_slice(&name.as_bytes()[..copy_len]);
        }
    }

    let mut writer = RingBufferWriter::new(&pmu_file, 0).unwrap();

    for &(time, pid, cpu) in samples {
        // Current slot format: no `ip` field; callchain_len=0 marks "no
        // callchain" which keeps these test samples equivalent to the
        // equivalent to the historical `ip=0x1000, fingerprint=0` construction.
        let slot = RingSampleSlot::new(pid, pid, time, cpu, 0u64, 0u16);
        writer.write_sample(&slot).unwrap();
    }

    let write_pos = writer.write_pos();
    drop(writer);
    pmu_file.header_mut().ring_head[0] = write_pos;
    pmu_file.flush_header().unwrap();

    input_path
}

#[test]
fn timeline_events_are_not_converted_as_cpu_samples() {
    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("mixed.pmu");
    let output = dir.path().join("cpu.perf.data");
    let config = FileLayoutConfig {
        ring_buffer_size_mb: 1,
        num_numa_nodes: 1,
        ..Default::default()
    };
    let mut file = create_test_pmu(&input, &config, &PmuFileHeader::default());
    let mut writer = RingBufferWriter::new(&file, 0).unwrap();
    for kind in 0..=5 {
        let mut slot = RingSampleSlot::new(42, 42, 1000 + kind as u64, 0, 0, 0);
        slot._reserved = kind;
        writer.write_sample(&slot).unwrap();
    }
    file.header_mut().ring_head[0] = 6;
    file.header_mut().stats_samples_per_numa[0] = 1;
    file.header_mut().stats_timeline_slots = 5;
    file.flush_header().unwrap();
    drop(writer);
    drop(file);
    let stats = convert_pmu_with_filter(&input, &output, &SliceConvertOptions::default()).unwrap();
    assert_eq!(stats.samples_written, 1);
    let reader = super::super::core::pmu_file::PmuFileReader::open(&input).unwrap();
    assert_eq!(
        reader
            .scan_pid_stats(None, None, None)
            .unwrap()
            .total_samples,
        1
    );
}

#[test]
fn test_convert_with_time_filter() {
    let dir = tempfile::tempdir().unwrap();
    // 10 samples at times 1000..10000, all pid=42, cpu=0
    let samples: Vec<(u64, u32, u32)> = (1..=10).map(|i| (i * 1000, 42, 0)).collect();
    let input_path = create_test_pmu_file(dir.path(), "time_filter.pmu", &samples);
    let output_path = dir.path().join("time_filter.perf.data");

    let options = SliceConvertOptions {
        from_ns: Some(3000),
        to_ns: Some(7000),
        cpu_filter: None,
        exclude_pids: None,
    };

    let stats = convert_pmu_with_filter(&input_path, &output_path, &options).unwrap();
    assert_eq!(stats.total_samples, 10);
    assert_eq!(
        stats.samples_written, 5,
        "Expected 5 samples in [3000, 7000]"
    );
    assert!(stats.output_size > 0);
}

#[test]
fn test_convert_with_cpu_filter() {
    let dir = tempfile::tempdir().unwrap();
    // 10 samples: alternating cpu 0 and cpu 1
    let samples: Vec<(u64, u32, u32)> = (1..=10).map(|i| (i * 1000, 42, (i % 2) as u32)).collect();
    let input_path = create_test_pmu_file(dir.path(), "cpu_filter.pmu", &samples);
    let output_path = dir.path().join("cpu_filter.perf.data");

    let mut cpu_set = HashSet::new();
    cpu_set.insert(0u32);

    let options = SliceConvertOptions {
        from_ns: None,
        to_ns: None,
        cpu_filter: Some(cpu_set),
        exclude_pids: None,
    };

    let stats = convert_pmu_with_filter(&input_path, &output_path, &options).unwrap();
    assert_eq!(stats.total_samples, 10);
    // Samples with cpu=0: i=2,4,6,8,10 (even i → i%2==0)
    assert_eq!(stats.samples_written, 5, "Expected 5 samples on CPU 0");
}

#[test]
fn test_convert_with_time_and_cpu_filter_intersection() {
    let dir = tempfile::tempdir().unwrap();
    // 10 samples: alternating cpu 0 and cpu 1, times 1000..10000
    let samples: Vec<(u64, u32, u32)> = (1..=10).map(|i| (i * 1000, 42, (i % 2) as u32)).collect();
    let input_path = create_test_pmu_file(dir.path(), "intersection.pmu", &samples);
    let output_path = dir.path().join("intersection.perf.data");

    let mut cpu_set = HashSet::new();
    cpu_set.insert(0u32);

    let options = SliceConvertOptions {
        from_ns: Some(3000),
        to_ns: Some(8000),
        cpu_filter: Some(cpu_set),
        exclude_pids: None,
    };

    let stats = convert_pmu_with_filter(&input_path, &output_path, &options).unwrap();
    assert_eq!(stats.total_samples, 10);
    // Time range [3000, 8000]: samples at 3000,4000,5000,6000,7000,8000
    // CPU 0 (i%2==0): i=4(4000), i=6(6000), i=8(8000) → 3 samples
    assert_eq!(
        stats.samples_written, 3,
        "Expected 3 samples (time+cpu intersection)"
    );
}

#[test]
fn test_convert_no_filter_matches_full_convert() {
    let dir = tempfile::tempdir().unwrap();
    let samples: Vec<(u64, u32, u32)> = (1..=5).map(|i| (i * 1000, 42, 0)).collect();
    let input_path = create_test_pmu_file(dir.path(), "no_filter.pmu", &samples);

    let output_full = dir.path().join("full.perf.data");
    let output_filtered = dir.path().join("filtered.perf.data");

    // Full convert (no filter)
    let stats_full = convert_pmu_to_perf_data(&input_path, &output_full).unwrap();

    // Convert with empty filter options (should be identical)
    let stats_filtered = convert_pmu_with_filter(
        &input_path,
        &output_filtered,
        &SliceConvertOptions::default(),
    )
    .unwrap();

    assert_eq!(stats_full.samples_written, stats_filtered.samples_written);
    assert_eq!(stats_full.procs_written, stats_filtered.procs_written);
    assert_eq!(stats_full.maps_written, stats_filtered.maps_written);
    // Note: output_size comparison is skipped because read_kernel_text_range()
    // may return slightly different results between two calls if /proc/kallsyms
    // changes, leading to different kernel MMAP record sizes.
}

#[test]
fn test_convert_filter_trims_by_time() {
    let dir = tempfile::tempdir().unwrap();
    // Samples from 3 different PIDs, but only pid=42 and pid=100 in time range
    let samples = vec![
        (1000u64, 42u32, 0u32),
        (2000, 100, 0),
        (3000, 42, 0),
        (4000, 200, 0), // pid=200 only at time 4000
        (5000, 100, 0),
    ];
    let input_path = create_test_pmu_file(dir.path(), "trim_procs.pmu", &samples);
    let output_path = dir.path().join("trim_procs.perf.data");

    // Filter to [1000, 3000] — only 3 samples should be written
    let options = SliceConvertOptions {
        from_ns: Some(1000),
        to_ns: Some(3000),
        cpu_filter: None,
        exclude_pids: None,
    };

    let stats = convert_pmu_with_filter(&input_path, &output_path, &options).unwrap();
    assert_eq!(stats.total_samples, 5);
    assert_eq!(
        stats.samples_written, 3,
        "Expected 3 samples in [1000, 3000]"
    );
    // No process table reconstruction; procs_written is always 0
    assert_eq!(stats.procs_written, 0);
}

#[test]
fn test_convert_filter_zero_samples_warning() {
    let dir = tempfile::tempdir().unwrap();
    let samples: Vec<(u64, u32, u32)> = (1..=5).map(|i| (i * 1000, 42, 0)).collect();
    let input_path = create_test_pmu_file(dir.path(), "zero_samples.pmu", &samples);
    let output_path = dir.path().join("zero_samples.perf.data");

    // Filter to a time range with no samples
    let options = SliceConvertOptions {
        from_ns: Some(99000),
        to_ns: Some(100000),
        cpu_filter: None,
        exclude_pids: None,
    };

    let stats = convert_pmu_with_filter(&input_path, &output_path, &options).unwrap();
    assert_eq!(stats.total_samples, 5);
    assert_eq!(stats.samples_written, 0, "Expected 0 samples");
    assert_eq!(
        stats.procs_written, 0,
        "Expected 0 processes when no samples match"
    );
}

#[test]
fn test_convert_from_only() {
    let dir = tempfile::tempdir().unwrap();
    let samples: Vec<(u64, u32, u32)> = (1..=10).map(|i| (i * 1000, 42, 0)).collect();
    let input_path = create_test_pmu_file(dir.path(), "from_only.pmu", &samples);
    let output_path = dir.path().join("from_only.perf.data");

    // Only --from, no --to → from 7000 to end
    let options = SliceConvertOptions {
        from_ns: Some(7000),
        to_ns: None,
        cpu_filter: None,
        exclude_pids: None,
    };

    let stats = convert_pmu_with_filter(&input_path, &output_path, &options).unwrap();
    assert_eq!(
        stats.samples_written, 4,
        "Expected 4 samples from 7000 to 10000"
    );
}

#[test]
fn test_convert_to_only() {
    let dir = tempfile::tempdir().unwrap();
    let samples: Vec<(u64, u32, u32)> = (1..=10).map(|i| (i * 1000, 42, 0)).collect();
    let input_path = create_test_pmu_file(dir.path(), "to_only.pmu", &samples);
    let output_path = dir.path().join("to_only.perf.data");

    // Only --to, no --from → from start to 4000
    let options = SliceConvertOptions {
        from_ns: None,
        to_ns: Some(4000),
        cpu_filter: None,
        exclude_pids: None,
    };

    let stats = convert_pmu_with_filter(&input_path, &output_path, &options).unwrap();
    assert_eq!(
        stats.samples_written, 4,
        "Expected 4 samples from 1000 to 4000"
    );
}

#[test]
fn test_slot_stream_with_callchain() {
    use super::super::allocator::{DICT_ENTRY_MAGIC, ExactDictFreeList, TaskEventRegion};
    use super::super::perf::{
        PERF_RECORD_SAMPLE, PERF_SAMPLE_CALLCHAIN, PERF_SAMPLE_CPU, PERF_SAMPLE_IP,
        PERF_SAMPLE_TID, PERF_SAMPLE_TIME,
    };

    let dir = tempfile::tempdir().unwrap();
    let input_path = dir.path().join("callchain.pmu");
    let output_path = dir.path().join("callchain.perf.data");

    let config = FileLayoutConfig {
        ring_buffer_size_mb: 1,
        num_numa_nodes: 1,
        ..Default::default()
    };
    let mut header = PmuFileHeader::default();
    header.sample_type = PERF_SAMPLE_IP
        | PERF_SAMPLE_TID
        | PERF_SAMPLE_TIME
        | PERF_SAMPLE_CPU
        | PERF_SAMPLE_CALLCHAIN;
    let mut pmu_file = create_test_pmu(&input_path, &config, &header);

    // Write callchain dict entry: fp=0xDEAD, nr=3, ips=[ctx_marker, 0x7F00, 0x4000]
    let fp: u64 = 0xDEAD_BEEF;
    let nr: u32 = 3;
    let ctx_marker: u64 = 0xFFFF_FFFF_FFFF_F802; // PERF_CONTEXT_USER
    let ips = [ctx_marker, 0x7F00_0000u64, 0x4000_0000u64];
    {
        let mut region = TaskEventRegion::new_fixed(
            pmu_file.raw_fd(),
            pmu_file.layout().callchain_dict_region_offset,
            pmu_file.layout().callchain_dict_region_size,
        )
        .unwrap();
        let mut free_list = ExactDictFreeList::new();
        let entry_size = 16 + nr as usize * 8;
        let mut buf = vec![0u8; entry_size];
        buf[0..4].copy_from_slice(&DICT_ENTRY_MAGIC.to_ne_bytes());
        buf[4..8].copy_from_slice(&nr.to_ne_bytes());
        buf[8..16].copy_from_slice(&fp.to_ne_bytes());
        for (i, &ip) in ips.iter().enumerate() {
            let off = 16 + i * 8;
            buf[off..off + 8].copy_from_slice(&ip.to_ne_bytes());
        }
        let slot = free_list.alloc(entry_size);
        region.write_event(&slot, &buf);
        region.sync().unwrap();
    }

    // Write 5 samples with fingerprint pointing to the dict entry
    let mut writer = RingBufferWriter::new(&pmu_file, 0).unwrap();
    for i in 1..=5u64 {
        let slot = RingSampleSlot::new(42, 42, i * 1000, 0, fp, 3);
        writer.write_sample(&slot).unwrap();
    }
    let write_pos = writer.write_pos();
    drop(writer);
    pmu_file.header_mut().ring_head[0] = write_pos;
    pmu_file.flush_header().unwrap();
    drop(pmu_file);

    let stats = convert_pmu_to_perf_data(&input_path, &output_path).unwrap();
    assert_eq!(stats.samples_written, 5, "all 5 samples must be written");

    // Parse output perf.data and verify callchain content
    let data = std::fs::read(&output_path).unwrap();
    let data_offset = u64::from_ne_bytes(data[40..48].try_into().unwrap()) as usize;
    let data_size = u64::from_ne_bytes(data[48..56].try_into().unwrap()) as usize;
    let section = &data[data_offset..data_offset + data_size];

    let mut sample_count = 0u32;
    let mut pos = 0usize;
    while pos + 8 <= section.len() {
        let type_ = u32::from_ne_bytes(section[pos..pos + 4].try_into().unwrap());
        let size = u16::from_ne_bytes(section[pos + 6..pos + 8].try_into().unwrap()) as usize;
        if size == 0 || pos + size > section.len() {
            break;
        }
        if type_ == PERF_RECORD_SAMPLE {
            sample_count += 1;
            // IP field: header(8) + ip(8)
            let ip = u64::from_ne_bytes(section[pos + 8..pos + 16].try_into().unwrap());
            assert_eq!(ip, 0x7F00_0000, "ip must be first non-context-marker IP");
        }
        pos += size;
    }
    assert_eq!(sample_count, 5, "perf.data must contain 5 SAMPLE records");
}

// ---------------------------------------------------------------------------
// --exclude <pids>
// ---------------------------------------------------------------------------

#[test]
fn test_convert_with_exclude_pids() {
    let dir = tempfile::tempdir().unwrap();
    // 9 samples across pids 100, 200, 300 (three each).
    let samples: Vec<(u64, u32, u32)> = (1..=9)
        .map(|i| (i * 1000, 100 * (1 + (i - 1) % 3) as u32, 0u32))
        .collect();
    let input_path = create_test_pmu_file(dir.path(), "exclude.pmu", &samples);
    let output_path = dir.path().join("exclude.perf.data");

    let options = SliceConvertOptions {
        from_ns: None,
        to_ns: None,
        cpu_filter: None,
        exclude_pids: Some(HashSet::from([200u32])),
    };

    let stats = convert_pmu_with_filter(&input_path, &output_path, &options).unwrap();
    assert_eq!(stats.total_samples, 9);
    assert_eq!(
        stats.samples_written, 6,
        "pid 200's three samples must be dropped"
    );
}

#[test]
fn test_convert_exclude_multiple_pids() {
    let dir = tempfile::tempdir().unwrap();
    let samples: Vec<(u64, u32, u32)> = (1..=9)
        .map(|i| (i * 1000, 100 * (1 + (i - 1) % 3) as u32, 0u32))
        .collect();
    let input_path = create_test_pmu_file(dir.path(), "exclude_multi.pmu", &samples);
    let output_path = dir.path().join("exclude_multi.perf.data");

    let options = SliceConvertOptions {
        from_ns: None,
        to_ns: None,
        cpu_filter: None,
        exclude_pids: Some(HashSet::from([100u32, 300u32])),
    };

    let stats = convert_pmu_with_filter(&input_path, &output_path, &options).unwrap();
    assert_eq!(stats.samples_written, 3, "only pid 200 survives");
}

#[test]
fn test_convert_exclude_all_pids_yields_empty_output() {
    let dir = tempfile::tempdir().unwrap();
    let samples: Vec<(u64, u32, u32)> = (1..=5).map(|i| (i * 1000, 42, 0u32)).collect();
    let input_path = create_test_pmu_file(dir.path(), "exclude_all.pmu", &samples);
    let output_path = dir.path().join("exclude_all.perf.data");

    let options = SliceConvertOptions {
        from_ns: None,
        to_ns: None,
        cpu_filter: None,
        exclude_pids: Some(HashSet::from([42u32])),
    };

    let stats = convert_pmu_with_filter(&input_path, &output_path, &options).unwrap();
    assert_eq!(stats.total_samples, 5);
    assert_eq!(stats.samples_written, 0);
    // A conversion that filters everything out must still produce a
    // well-formed (header-only) perf.data rather than a truncated file.
    assert!(output_path.exists());
}

#[test]
fn test_convert_exclude_unknown_pid_is_a_noop() {
    let dir = tempfile::tempdir().unwrap();
    let samples: Vec<(u64, u32, u32)> = (1..=5).map(|i| (i * 1000, 42, 0u32)).collect();
    let input_path = create_test_pmu_file(dir.path(), "exclude_noop.pmu", &samples);
    let output_path = dir.path().join("exclude_noop.perf.data");

    let options = SliceConvertOptions {
        from_ns: None,
        to_ns: None,
        cpu_filter: None,
        exclude_pids: Some(HashSet::from([9999u32])),
    };

    let stats = convert_pmu_with_filter(&input_path, &output_path, &options).unwrap();
    assert_eq!(stats.samples_written, 5);
}

#[test]
fn test_convert_exclude_intersects_with_time_and_cpu() {
    let dir = tempfile::tempdir().unwrap();
    // pid cycles 100/200, cpu cycles 0/1, times 1000..10000.
    let samples: Vec<(u64, u32, u32)> = (1..=10)
        .map(|i| (i * 1000, if i % 2 == 0 { 100 } else { 200 }, (i % 2) as u32))
        .collect();
    let input_path = create_test_pmu_file(dir.path(), "exclude_isect.pmu", &samples);
    let output_path = dir.path().join("exclude_isect.perf.data");

    let options = SliceConvertOptions {
        from_ns: Some(3000),
        to_ns: Some(8000),
        cpu_filter: Some(HashSet::from([0u32])),
        exclude_pids: Some(HashSet::from([100u32])),
    };

    let stats = convert_pmu_with_filter(&input_path, &output_path, &options).unwrap();
    // Window [3000,8000] ∩ cpu0 gives i=4,6,8 — all of which are pid 100
    // (even i), so excluding 100 leaves nothing.
    assert_eq!(stats.samples_written, 0);
}

#[test]
fn exclude_matches_both_tgid_and_tid() {
    use super::core::is_excluded_task;
    let exclude = HashSet::from([1234u32]);

    // Excluding the TGID drops the main thread and every child thread.
    assert!(is_excluded_task(&exclude, 1234, 1234));
    assert!(is_excluded_task(&exclude, 1234, 5678));
    // Excluding a TID drops just that thread.
    assert!(is_excluded_task(&exclude, 999, 1234));
    // Unrelated task survives.
    assert!(!is_excluded_task(&exclude, 999, 888));
}

#[test]
fn exclude_zero_only_matches_a_zero_tgid() {
    use super::core::is_excluded_task;
    // `tid == 0` encodes "unset", so `--exclude 0` must drop the swapper
    // (pid 0) without discarding every sample that carries no tid.
    let exclude = HashSet::from([0u32]);
    assert!(is_excluded_task(&exclude, 0, 0));
    assert!(!is_excluded_task(&exclude, 42, 0));
}
