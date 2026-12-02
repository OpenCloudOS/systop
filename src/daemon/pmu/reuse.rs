// Helpers for reusing an existing .pmu file across daemon restarts.
//
// This module is intentionally I/O-light: the only filesystem access is
// `read_dir` + `metadata` to locate the newest candidate. Header parsing
// and compatibility checks happen on already-loaded `PmuFileHeader` values
// so the logic stays unit-testable without touching real perf files.

use std::fs;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use anyhow::Context;

use crate::daemon::mapping::FileMapping;

use super::allocator::DICT_ENTRY_MAGIC;
use super::core::counting_bloom::CountingBloomFilter;
use super::core::pmu_file::{
    PMU_FLAG_PERIOD_MODE, PMU_FLAG_TIMELINE, PMU_FORMAT_VERSION, PmuFile, PmuFileHeader,
};

/// Located candidate for reuse.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PmuDictPair {
    pub pmu: PathBuf,
}

/// Find the best reuse candidate.
///
/// * If `explicit_output` is `Some` and the path itself exists on disk,
///   that path is returned verbatim — no scan is performed.
/// * If `explicit_output` is `Some` but the path does not exist, returns
///   `None` so the caller falls through to the new-file path.
/// * Otherwise scans `output_dir` for `pmu-*.pmu` files and picks the one
///   with the newest `mtime`.
pub fn find_latest_pmu_pair(
    output_dir: &Path,
    explicit_output: Option<&Path>,
) -> Option<PmuDictPair> {
    if let Some(path) = explicit_output {
        if path.exists() {
            return Some(PmuDictPair {
                pmu: path.to_path_buf(),
            });
        }
        return None;
    }

    let entries = fs::read_dir(output_dir).ok()?;
    let mut newest: Option<(PathBuf, SystemTime)> = None;
    for entry in entries.flatten() {
        let path = entry.path();
        let Some(name) = path.file_name().and_then(|s| s.to_str()) else {
            continue;
        };
        if !name.starts_with("pmu-") || !name.ends_with(".pmu") {
            continue;
        }
        let Ok(meta) = entry.metadata() else { continue };
        if !meta.is_file() {
            continue;
        }
        let Ok(mtime) = meta.modified() else { continue };
        match &newest {
            Some((_, best)) if *best >= mtime => {}
            _ => newest = Some((path, mtime)),
        }
    }
    let (pmu, _) = newest?;
    Some(PmuDictPair { pmu })
}

/// Runtime-side expected configuration that a reused `.pmu` header must
/// match field-for-field (see requirement 3.1).
#[derive(Debug, Clone, Copy)]
pub struct ReuseExpected {
    pub sample_type: u64,
    pub event_type: u32,
    pub event_config: u64,
    pub sample_freq: u64,
    pub period_mode: bool,
    pub ring_buffer_stride: u64,
    pub num_numa_nodes: u32,
    pub chunk_size_kb: u32,
    /// Bounded callchain dict data region size in bytes (from
    /// `[pmu].callchain_dict_region_mb`, after layout alignment).
    pub callchain_dict_region_size: u64,
    /// Bounded metadata filename ring size in bytes (from
    /// `[pmu].metadata_filename_ring_mb`, after layout alignment).
    pub metadata_filename_region_size: u64,
    /// MMAP slot pool capacity (from `[pmu].mmap_pool_mb`, after layout
    /// chunk alignment). Slots, not bytes.
    pub mmap_pool_max: u32,
    /// Task record array capacity (`pid_max × generation_depth`). A change in
    /// the system's `pid_max` (or `[pmu].task_pid_generation_depth`) changes
    /// this and must invalidate reuse.
    pub task_pid_record_max: u32,
}

/// A single field that did not match between the expected runtime config
/// and the on-disk header. The strings are already formatted for display.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MismatchField {
    pub name: &'static str,
    pub expected: String,
    pub file: String,
}

/// Report of every compat-check field that did not match. Empty means
/// the header is a valid reuse target.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ReuseCompatReport {
    pub mismatches: Vec<MismatchField>,
}

impl ReuseCompatReport {
    pub fn is_compatible(&self) -> bool {
        self.mismatches.is_empty()
    }

    /// Produce a one-line human summary, or `None` when compatible.
    pub fn summary(&self) -> Option<String> {
        if self.mismatches.is_empty() {
            return None;
        }
        let parts: Vec<String> = self
            .mismatches
            .iter()
            .map(|m| format!("{} (expected={}, file={})", m.name, m.expected, m.file))
            .collect();
        Some(parts.join("; "))
    }
}

/// Check whether a `PmuFileHeader` is compatible with the current
/// runtime configuration for reuse.
pub fn check_reuse_compat(header: &PmuFileHeader, expected: &ReuseExpected) -> ReuseCompatReport {
    let mut report = ReuseCompatReport::default();
    let file_period_mode = (header.flags & PMU_FLAG_PERIOD_MODE) != 0;
    if header.version != super::core::pmu_file::PMU_FORMAT_VERSION {
        report.mismatches.push(MismatchField {
            name: "version",
            expected: super::core::pmu_file::PMU_FORMAT_VERSION.to_string(),
            file: header.version.to_string(),
        });
    }

    let sample_type_matches = header.sample_type == expected.sample_type;
    if !sample_type_matches {
        report.mismatches.push(MismatchField {
            name: "sample_type",
            expected: format!("0x{:x}", expected.sample_type),
            file: format!("0x{:x}", header.sample_type),
        });
    }
    if header.event_type != expected.event_type {
        report.mismatches.push(MismatchField {
            name: "event_type",
            expected: expected.event_type.to_string(),
            file: header.event_type.to_string(),
        });
    }
    if header.event_config != expected.event_config {
        report.mismatches.push(MismatchField {
            name: "event_config",
            expected: expected.event_config.to_string(),
            file: header.event_config.to_string(),
        });
    }
    if header.sample_freq != expected.sample_freq {
        report.mismatches.push(MismatchField {
            name: "sample_freq",
            expected: expected.sample_freq.to_string(),
            file: header.sample_freq.to_string(),
        });
    }
    if file_period_mode != expected.period_mode {
        report.mismatches.push(MismatchField {
            name: "period_mode",
            expected: expected.period_mode.to_string(),
            file: file_period_mode.to_string(),
        });
    }
    if header.ring_buffer_stride != expected.ring_buffer_stride {
        report.mismatches.push(MismatchField {
            name: "ring_buffer_stride",
            expected: expected.ring_buffer_stride.to_string(),
            file: header.ring_buffer_stride.to_string(),
        });
    }
    if header.num_numa_nodes != expected.num_numa_nodes {
        report.mismatches.push(MismatchField {
            name: "num_numa_nodes",
            expected: expected.num_numa_nodes.to_string(),
            file: header.num_numa_nodes.to_string(),
        });
    }
    if header.chunk_size_kb != expected.chunk_size_kb {
        report.mismatches.push(MismatchField {
            name: "chunk_size_kb",
            expected: expected.chunk_size_kb.to_string(),
            file: header.chunk_size_kb.to_string(),
        });
    }
    if header.callchain_dict_region_size != expected.callchain_dict_region_size {
        report.mismatches.push(MismatchField {
            name: "callchain_dict_region_size",
            expected: expected.callchain_dict_region_size.to_string(),
            file: header.callchain_dict_region_size.to_string(),
        });
    }
    if header.metadata_filename_region_size != expected.metadata_filename_region_size {
        report.mismatches.push(MismatchField {
            name: "metadata_filename_region_size",
            expected: expected.metadata_filename_region_size.to_string(),
            file: header.metadata_filename_region_size.to_string(),
        });
    }
    if header.task_mmap_pool_max != expected.mmap_pool_max {
        report.mismatches.push(MismatchField {
            name: "mmap_pool_max",
            expected: expected.mmap_pool_max.to_string(),
            file: header.task_mmap_pool_max.to_string(),
        });
    }
    if header.task_pid_record_max != expected.task_pid_record_max {
        report.mismatches.push(MismatchField {
            name: "task_pid_record_max",
            expected: expected.task_pid_record_max.to_string(),
            file: header.task_pid_record_max.to_string(),
        });
    }
    report
}

/// Result of successfully opening a `.pmu` file for reuse.
pub struct ReuseHandles {
    pub pmu_file: PmuFile,
}

/// Open the `.pmu` file for reuse, validating magic/version.
pub fn open_reuse_pair(pair: &PmuDictPair) -> anyhow::Result<ReuseHandles> {
    let pmu_file = PmuFile::open(&pair.pmu)
        .with_context(|| format!("failed to open .pmu for reuse: {}", pair.pmu.display()))?;

    Ok(ReuseHandles { pmu_file })
}

/// Scan the in-`.pmu` callchain dict region during reuse.
///
/// Reads the persisted circular write cursor from
/// `header.callchain_dict_write_pos`; if it points outside the region
/// it is treated as corruption and the dict is reused starting at 0.
///
/// Walks every legal callchain entry in the region (sequential scan with
/// magic-driven recovery) to repopulate the shared counting Bloom filter,
/// which lives in volatile memory and MUST be rebuilt at every daemon
/// restart — the `write_pos` itself is the only thing actually recovered
/// from disk. Returns `(validated_write_pos, live_entry_count)`.
pub fn scan_callchain_dict_for_reuse(
    pmu_file: &PmuFile,
    fp_bloom: &CountingBloomFilter,
) -> anyhow::Result<(u64, u64)> {
    use super::perf::MAX_CALLCHAIN_DEPTH;

    let layout = pmu_file.layout();
    let region_size = usize::try_from(layout.callchain_dict_region_size)
        .context("callchain dict region size does not fit in memory")?;
    if region_size < 16 {
        anyhow::bail!(
            "callchain dict region too small to scan (size={} bytes, expected >= 16)",
            region_size
        );
    }

    let persisted_write_pos = pmu_file.callchain_dict_write_pos();
    let validated_write_pos = if persisted_write_pos > region_size as u64 {
        log::warn!(
            "callchain dict reuse: persisted write_pos={} exceeds region_size={}, \
             treating as corrupt and resetting to 0",
            persisted_write_pos,
            region_size,
        );
        0
    } else {
        persisted_write_pos
    };

    let fd = pmu_file.raw_fd();
    let base_offset = layout.callchain_dict_region_offset;
    let mapping = FileMapping::new(fd, base_offset, layout.callchain_dict_region_size, false)
        .with_context(|| {
            format!(
                "scan_callchain_dict_for_reuse: mmap failed (size={}, offset={})",
                region_size, base_offset
            )
        })?;
    let _ = mapping.advise_range(0, region_size, libc::MADV_SEQUENTIAL);
    let region = unsafe { std::slice::from_raw_parts(mapping.as_ptr(), mapping.len()) };

    let mut callchain_count: u64 = 0;
    let mut pos: usize = 0;
    while pos + 16 <= region_size {
        let first_u32 = u32::from_ne_bytes(region[pos..pos + 4].try_into().unwrap());
        if first_u32 != DICT_ENTRY_MAGIC {
            pos += 8;
            continue;
        }
        let nr = u32::from_ne_bytes(region[pos + 4..pos + 8].try_into().unwrap()) as usize;
        if nr == 0 || nr > MAX_CALLCHAIN_DEPTH {
            pos += 8;
            continue;
        }
        let entry_size = 16 + nr * 8;
        if pos + entry_size > region_size {
            break;
        }
        let fp = u64::from_ne_bytes(region[pos + 8..pos + 16].try_into().unwrap());
        // Increment once per physical entry (duplicates included): the
        // dict writer decrements once per physical entry it overwrites,
        // so per-entry counting keeps the bloom balanced.
        fp_bloom.increment(fp);
        callchain_count += 1;
        pos += entry_size;
    }

    let _ = mapping.advise_range(0, region_size, libc::MADV_DONTNEED);

    log::info!(
        "callchain dict reuse: rebuilt={} entries, write_pos={} (persisted={}, region_size={})",
        callchain_count,
        validated_write_pos,
        persisted_write_pos,
        region_size,
    );

    Ok((validated_write_pos, callchain_count))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs::File;
    use std::io::Write;
    use std::thread::sleep;
    use std::time::Duration;

    fn touch(dir: &Path, name: &str) -> PathBuf {
        let path = dir.join(name);
        let mut f = File::create(&path).unwrap();
        f.write_all(b"x").unwrap();
        path
    }

    #[test]
    fn empty_dir_returns_none() {
        let tmp = tempfile::tempdir().unwrap();
        assert!(find_latest_pmu_pair(tmp.path(), None).is_none());
    }

    #[test]
    fn explicit_existing_path_short_circuits_scan() {
        let tmp = tempfile::tempdir().unwrap();
        // A .pmu in the dir that would otherwise "win" the scan.
        touch(tmp.path(), "pmu-19700101-000000.pmu");
        let fixed = tmp.path().join("custom.pmu");
        File::create(&fixed).unwrap();

        let got = find_latest_pmu_pair(tmp.path(), Some(&fixed)).unwrap();
        assert_eq!(got.pmu, fixed);
    }

    #[test]
    fn explicit_missing_path_returns_none() {
        let tmp = tempfile::tempdir().unwrap();
        let missing = tmp.path().join("does-not-exist.pmu");
        assert!(find_latest_pmu_pair(tmp.path(), Some(&missing)).is_none());
    }

    #[test]
    fn scan_picks_newest_mtime() {
        let tmp = tempfile::tempdir().unwrap();
        let old = touch(tmp.path(), "pmu-20000101-000000.pmu");
        sleep(Duration::from_millis(10));
        let new = touch(tmp.path(), "pmu-20260101-000000.pmu");
        sleep(Duration::from_millis(10));
        // Non-matching name must be ignored even though it is newer.
        touch(tmp.path(), "unrelated.pmu");
        // Matching stem but wrong extension must be ignored.
        touch(tmp.path(), "pmu-99999999-999999.log");

        let got = find_latest_pmu_pair(tmp.path(), None).unwrap();
        assert_eq!(got.pmu, new);
        assert_ne!(got.pmu, old);
    }

    fn expected() -> ReuseExpected {
        ReuseExpected {
            sample_type: 0x1234,
            event_type: 0,
            event_config: 42,
            sample_freq: 999,
            period_mode: false,
            ring_buffer_stride: 64 * 1024 * 1024,
            num_numa_nodes: 2,
            chunk_size_kb: 1024,
            callchain_dict_region_size: 512 * 1024 * 1024,
            metadata_filename_region_size: 4 * 1024 * 1024,
            mmap_pool_max: 32768,
            task_pid_record_max: 524288,
        }
    }

    fn matching_header() -> PmuFileHeader {
        let mut h = PmuFileHeader::default();
        let e = expected();
        h.sample_type = e.sample_type;
        h.event_type = e.event_type;
        h.event_config = e.event_config;
        h.sample_freq = e.sample_freq;
        if e.period_mode {
            h.flags |= PMU_FLAG_PERIOD_MODE;
        }
        h.ring_buffer_stride = e.ring_buffer_stride;
        h.num_numa_nodes = e.num_numa_nodes;
        h.chunk_size_kb = e.chunk_size_kb;
        h.callchain_dict_region_size = e.callchain_dict_region_size;
        h.metadata_filename_region_size = e.metadata_filename_region_size;
        h.task_mmap_pool_max = e.mmap_pool_max;
        h.task_pid_record_max = e.task_pid_record_max;
        h
    }

    #[test]
    fn compat_passes_when_all_fields_match() {
        let report = check_reuse_compat(&matching_header(), &expected());
        assert!(report.is_compatible());
        assert!(report.summary().is_none());
    }

    #[test]
    fn compat_reports_each_mismatch() {
        let mut h = matching_header();
        h.sample_type ^= 1;
        h.event_type = 7;
        h.event_config = 99;
        h.sample_freq = 4000;
        h.flags |= PMU_FLAG_PERIOD_MODE;
        h.ring_buffer_stride = 1;
        h.num_numa_nodes = 99;
        h.chunk_size_kb = 4;
        h.callchain_dict_region_size = 1;
        h.metadata_filename_region_size = 1;
        h.task_mmap_pool_max = 1;
        h.task_pid_record_max = 1;

        let report = check_reuse_compat(&h, &expected());
        assert!(!report.is_compatible());
        let names: Vec<_> = report.mismatches.iter().map(|m| m.name).collect();
        assert_eq!(
            names,
            vec![
                "sample_type",
                "event_type",
                "event_config",
                "sample_freq",
                "period_mode",
                "ring_buffer_stride",
                "num_numa_nodes",
                "chunk_size_kb",
                "callchain_dict_region_size",
                "metadata_filename_region_size",
                "mmap_pool_max",
                "task_pid_record_max",
            ]
        );
        let summary = report.summary().unwrap();
        assert!(summary.contains("sample_freq"));
        assert!(summary.contains("expected=999"));
        assert!(summary.contains("file=4000"));
    }

    #[test]
    fn compat_period_mode_flag_flips() {
        let mut h = matching_header();
        h.flags |= PMU_FLAG_PERIOD_MODE;
        let mut e = expected();
        e.period_mode = false;
        let report = check_reuse_compat(&h, &e);
        assert_eq!(report.mismatches.len(), 1);
        assert_eq!(report.mismatches[0].name, "period_mode");
    }

    #[test]
    fn compat_detects_region_size_change() {
        // Changing `[pmu].callchain_dict_region_mb` / `metadata_filename_ring_mb`
        // must invalidate reuse, not silently inherit the old file's regions.
        let mut e = expected();
        e.callchain_dict_region_size = 256 * 1024 * 1024;
        let report = check_reuse_compat(&matching_header(), &e);
        assert_eq!(report.mismatches.len(), 1);
        assert_eq!(report.mismatches[0].name, "callchain_dict_region_size");

        let mut e = expected();
        e.metadata_filename_region_size = 8 * 1024 * 1024;
        let report = check_reuse_compat(&matching_header(), &e);
        assert_eq!(report.mismatches.len(), 1);
        assert_eq!(report.mismatches[0].name, "metadata_filename_region_size");

        let mut e = expected();
        e.mmap_pool_max = 65536;
        let report = check_reuse_compat(&matching_header(), &e);
        assert_eq!(report.mismatches.len(), 1);
        assert_eq!(report.mismatches[0].name, "mmap_pool_max");

        // A pid_max change shifts task_pid_record_max (= pid_max × depth).
        let mut e = expected();
        e.task_pid_record_max = 262144;
        let report = check_reuse_compat(&matching_header(), &e);
        assert_eq!(report.mismatches.len(), 1);
        assert_eq!(report.mismatches[0].name, "task_pid_record_max");
    }

    fn fresh_pmu_for_reuse() -> (tempfile::TempDir, PathBuf) {
        use crate::daemon::pmu::core::pmu_file::FileLayoutConfig;

        let tmpdir = tempfile::tempdir().unwrap();
        let path = tmpdir.path().join("reuse.pmu");
        let config = FileLayoutConfig {
            ring_buffer_size_mb: 1,
            num_numa_nodes: 1,
            callchain_dict_region_mb: 2,
            ..Default::default()
        };
        let header = PmuFileHeader::default();
        let _pmu_file = PmuFile::create(&path, &config, &header).unwrap();
        (tmpdir, path)
    }

    #[test]
    fn reuse_returns_persisted_write_pos_when_in_range() {
        use crate::daemon::pmu::core::counting_bloom::CountingBloomFilter;

        let (_tmp, path) = fresh_pmu_for_reuse();
        {
            let mut pmu_file = PmuFile::open(&path).unwrap();
            pmu_file.header_mut().callchain_dict_write_pos = 4096;
            pmu_file.flush_header().unwrap();
        }

        let pmu_file = PmuFile::open(&path).unwrap();
        let bloom = CountingBloomFilter::with_capacity(1024, 0.01);
        let (pos, _idx) = scan_callchain_dict_for_reuse(&pmu_file, &bloom).unwrap();
        assert_eq!(pos, 4096);
    }

    #[test]
    fn reuse_clamps_out_of_range_persisted_write_pos_to_zero() {
        use crate::daemon::pmu::core::counting_bloom::CountingBloomFilter;

        let (_tmp, path) = fresh_pmu_for_reuse();
        {
            let mut pmu_file = PmuFile::open(&path).unwrap();
            pmu_file.header_mut().callchain_dict_write_pos = u64::MAX;
            pmu_file.flush_header().unwrap();
        }

        let pmu_file = PmuFile::open(&path).unwrap();
        let bloom = CountingBloomFilter::with_capacity(1024, 0.01);
        let (pos, _idx) = scan_callchain_dict_for_reuse(&pmu_file, &bloom).unwrap();
        assert_eq!(pos, 0, "out-of-range write_pos must be reset to 0");
    }

    #[test]
    fn reuse_rebuilds_bloom_from_persisted_entries() {
        use crate::daemon::pmu::allocator::DICT_ENTRY_MAGIC;
        use crate::daemon::pmu::core::counting_bloom::CountingBloomFilter;

        let (_tmp, path) = fresh_pmu_for_reuse();

        // Write three legal callchain entries directly into the region,
        // then publish write_pos so the scanner walks all three.
        let entries: [(u64, u32, &[u64]); 3] = [
            (0xAAAA_AAAA_AAAA_AAAA, 2, &[0x1000, 0x2000]),
            (0xBBBB_BBBB_BBBB_BBBB, 3, &[0x3000, 0x4000, 0x5000]),
            (0xCCCC_CCCC_CCCC_CCCC, 1, &[0x6000]),
        ];

        let final_write_pos = {
            let mut pmu_file = PmuFile::open(&path).unwrap();
            let region_off = pmu_file.layout().callchain_dict_region_offset;
            let fd = pmu_file.raw_fd();
            let mut pos: u64 = 0;
            for (fp, nr, ips) in entries.iter() {
                let entry_size = 16 + (*nr as usize) * 8;
                let mut buf = vec![0u8; entry_size];
                buf[0..4].copy_from_slice(&DICT_ENTRY_MAGIC.to_ne_bytes());
                buf[4..8].copy_from_slice(&nr.to_ne_bytes());
                buf[8..16].copy_from_slice(&fp.to_ne_bytes());
                for (i, ip) in ips.iter().enumerate() {
                    let off = 16 + i * 8;
                    buf[off..off + 8].copy_from_slice(&ip.to_ne_bytes());
                }
                let n = unsafe {
                    libc::pwrite(
                        fd,
                        buf.as_ptr() as *const _,
                        entry_size,
                        (region_off + pos) as libc::off_t,
                    )
                };
                assert_eq!(n, entry_size as isize, "pwrite must succeed");
                pos += entry_size as u64;
            }
            pmu_file.header_mut().callchain_dict_write_pos = pos;
            pmu_file.flush_header().unwrap();
            pos
        };

        let pmu_file = PmuFile::open(&path).unwrap();
        let bloom = CountingBloomFilter::with_capacity(1024, 0.01);
        let (pos, live_entries) = scan_callchain_dict_for_reuse(&pmu_file, &bloom).unwrap();

        assert_eq!(pos, final_write_pos);
        assert_eq!(live_entries, entries.len() as u64);
        for (fp, _nr, _ips) in entries.iter() {
            assert!(
                bloom.probably_contains(*fp),
                "bloom must report fp {:#x} as present after rebuild",
                fp,
            );
        }
    }
}
