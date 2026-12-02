// PMU Process Analysis — interactive TUI for viewing process info from .pmu files.
//
// Reads structured TaskEventIndex data and displays an interactive process tree.

pub mod app;
pub mod process;
pub mod ui;

use std::io::Write;
use std::path::Path;

use anyhow::{Context, Result, bail};

use std::collections::HashSet;

use crate::daemon::pmu::core::pmu_file::{EmbeddedDictReader, PidStatsResult, PmuFileReader};
use crate::daemon::pmu::metadata::TaskIndexReader;
use crate::daemon::pmu::task_event_index::{MmapSlot, TaskRecord};

use process::{ProcessStatus, ProcessTree};

/// Summary of loaded data, displayed in the TUI title bar.
pub struct LoadSummary {
    pub process_count: usize,
    pub event_count: u64,
    pub sample_count: u64,
    pub time_start: u64,
    pub time_end: u64,
    /// Wall-clock (CLOCK_REALTIME) ns of daemon start; 0 if unknown.
    pub daemon_start_ns: u64,
    pub input_filename: String,
}

/// Load all task records from the structured TaskEventIndex (new format).
///
/// Scans the TaskRecord array and the MMAP slot pool with a bounded `pread`
/// window rather than mapping the whole pre-allocated regions. The regions are
/// sized by `pid_max x generation_depth` (1 GiB + 256 MiB on a large host) even
/// when only a few thousand slots are occupied; mapping them faulted every
/// page into RSS. Traversal order and filters are unchanged, so the resulting
/// table is byte-for-byte identical to the previous implementation.
fn load_task_index_for_ps(reader: &PmuFileReader) -> Result<Vec<(TaskRecord, Vec<MmapSlot>)>> {
    let header = reader.header();
    let record_offset = header.task_pid_record_offset;
    let record_max = header.task_pid_record_max;
    let mmap2_offset = header.task_mmap_pool_offset;
    let mmap2_max = header.task_mmap_pool_max;

    if record_max == 0 {
        return Ok(Vec::new());
    }

    // Verify the file is large enough to cover the task index regions.
    // Kept verbatim (including the error text) so existing failure behaviour
    // is preserved; TaskIndexReader validates each region again at open time.
    let fd = reader.pmu_file().raw_fd();
    let file_size = unsafe {
        let mut st: libc::stat = std::mem::zeroed();
        if libc::fstat(fd, &mut st) != 0 {
            bail!("fstat failed: {}", std::io::Error::last_os_error());
        }
        st.st_size as u64
    };
    let mmap2_size = (mmap2_max as usize) * std::mem::size_of::<MmapSlot>();
    let required_end = mmap2_offset + mmap2_size as u64;
    if file_size < required_end {
        bail!(
            "TaskEventIndex regions extend beyond file (file={} required={})",
            file_size,
            required_end,
        );
    }

    let record_index = TaskIndexReader::open(
        reader,
        record_offset,
        record_max,
        std::mem::size_of::<TaskRecord>(),
    )?;
    let mmap_index = TaskIndexReader::open(
        reader,
        mmap2_offset,
        mmap2_max,
        std::mem::size_of::<MmapSlot>(),
    )?;

    // Build a one-shot PID -> Vec<MmapSlot> map by scanning the whole pool in
    // ascending index order, exactly as before (no FIFO cursor, no early exit).
    let mut pid_to_mmap2: std::collections::HashMap<u32, Vec<MmapSlot>> =
        std::collections::HashMap::new();
    if let Some(index) = &mmap_index {
        index.scan_slots(|_slot_index, bytes| {
            let Some(slot) = MmapSlot::from_bytes(bytes) else {
                return Ok(());
            };
            if slot.pid == 0 && slot.addr == 0 && slot.len == 0 {
                return Ok(());
            }
            pid_to_mmap2.entry(slot.pid).or_default().push(slot);
            Ok(())
        })?;
    }
    for slots in pid_to_mmap2.values_mut() {
        slots.sort_by_key(|s| s.time_ns);
    }

    let mut results: Vec<(TaskRecord, Vec<MmapSlot>)> = Vec::new();
    if let Some(index) = &record_index {
        index.scan_slots(|_slot_index, bytes| {
            let Some(record) = TaskRecord::from_bytes(bytes) else {
                return Ok(());
            };
            if record.id == 0 {
                return Ok(());
            }
            let mmap2s = pid_to_mmap2.get(&record.id).cloned().unwrap_or_default();
            results.push((record, mmap2s));
            Ok(())
        })?;
    }

    // Sort by creation_order for deterministic output
    results.sort_by_key(|(record, _)| record.creation_order);

    log::info!(
        "[pmu ps] loaded {} task records from TaskEventIndex",
        results.len()
    );
    Ok(results)
}

/// Load process data from a .pmu file.
pub fn load_process_data(
    input: &Path,
    from_ns: u64,
    to_ns: u64,
    with_samples: bool,
    cpu_filter: Option<&HashSet<u32>>,
) -> Result<(ProcessTree, LoadSummary)> {
    let reader = PmuFileReader::open(input)?;
    let creation_ns = reader.header().creation_timestamp_ns;

    let layout = reader.pmu_file().layout();
    if layout.task_index_records_size == 0 {
        bail!("No process event data found in this .pmu file");
    }

    let filename_reader = EmbeddedDictReader::open_metadata_filename(reader.pmu_file())?
        .with_context(|| {
            format!(
                "{} has no embedded metadata filename region",
                input.display()
            )
        })?;
    let filename_map = filename_reader.read_filename_dict()?;

    let pid_stats = if with_samples {
        reader.scan_pid_stats(Some(from_ns), Some(to_ns), cpu_filter)?
    } else {
        PidStatsResult {
            pid_counts: Default::default(),
            time_start: 0,
            time_end: 0,
            total_samples: 0,
        }
    };

    let records = load_task_index_for_ps(&reader)?;
    if records.is_empty() && pid_stats.total_samples == 0 {
        bail!("No process event data found in this .pmu file");
    }
    let tree =
        ProcessTree::build_from_task_index(&records, &filename_map, &pid_stats, from_ns, to_ns)?;

    let input_filename = input
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_else(|| input.display().to_string());

    let summary = LoadSummary {
        process_count: tree.process_count(),
        event_count: tree.total_events,
        sample_count: tree.total_samples,
        time_start: tree.time_start,
        time_end: tree.time_end,
        daemon_start_ns: creation_ns,
        input_filename,
    };

    Ok((tree, summary))
}

/// Main entry point for `systop pmu ps`.
pub fn run_pmu_ps(
    input: &Path,
    from_ns: u64,
    to_ns: u64,
    with_samples: bool,
    cpu_filter: Option<&HashSet<u32>>,
) -> Result<()> {
    // Initialize logging
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("info"))
        .format_timestamp_millis()
        .try_init()
        .ok();

    println!("Loading process data from: {}", input.display());

    let (tree, summary) = load_process_data(input, from_ns, to_ns, with_samples, cpu_filter)?;

    println!(
        "Loaded: {} processes, {} events, {} samples",
        summary.process_count, summary.event_count, summary.sample_count
    );

    // Launch TUI
    app::run_tui(tree, summary)
}

/// Non-interactive dump entry point for `systop pmu ps --dump`.
///
/// Loads process data the same way as the TUI path and prints a filtered,
/// sorted, optionally size-limited process table to stdout. Intended for
/// scripted testing and machine-consumable output.
pub fn run_pmu_ps_dump(
    input: &Path,
    format: &str,
    filter: Option<&str>,
    sort_key: &str,
    limit: usize,
    from_ns: u64,
    to_ns: u64,
    with_samples: bool,
    cpu_filter: Option<&HashSet<u32>>,
) -> Result<()> {
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("warn"))
        .format_timestamp_millis()
        .try_init()
        .ok();

    let (tree, summary) = load_process_data(input, from_ns, to_ns, with_samples, cpu_filter)?;

    let predicates = parse_filter(filter)?;
    let mut rows: Vec<&process::ProcessInfo> = tree
        .processes
        .values()
        .filter(|p| predicates.iter().all(|pred| pred.matches(p)))
        .collect();

    sort_rows(&mut rows, sort_key)?;

    if limit > 0 && rows.len() > limit {
        rows.truncate(limit);
    }

    let stdout = std::io::stdout();
    let mut out = stdout.lock();
    match format {
        "json" => write_json(&mut out, &summary, &rows)?,
        "text" => write_text(&mut out, &summary, &rows)?,
        other => bail!("unknown --format: {} (expected: text|json)", other),
    }
    Ok(())
}

enum Predicate {
    PidEq(u32),
    PpidEq(u32),
    CommEq(String),
    CommContains(String),
    StatusEq(ProcessStatus),
    MinSamples(u64),
}

impl Predicate {
    fn matches(&self, p: &process::ProcessInfo) -> bool {
        match self {
            Predicate::PidEq(v) => p.pid == *v,
            Predicate::PpidEq(v) => p.ppid == *v,
            Predicate::CommEq(s) => p.comm == *s,
            Predicate::CommContains(s) => p.comm.contains(s.as_str()),
            Predicate::StatusEq(s) => p.status == *s,
            Predicate::MinSamples(n) => p.sample_count >= *n,
        }
    }
}

fn parse_filter(filter: Option<&str>) -> Result<Vec<Predicate>> {
    let Some(raw) = filter else {
        return Ok(Vec::new());
    };
    let mut out = Vec::new();
    for part in raw.split(',').map(str::trim).filter(|s| !s.is_empty()) {
        // Match `comm~SUBSTR` first (substring), then `key=value`.
        if let Some(idx) = part.find('~') {
            let (k, v) = (&part[..idx], &part[idx + 1..]);
            if k.trim() != "comm" {
                bail!("filter: '~' operator only supported on 'comm', got {:?}", k);
            }
            out.push(Predicate::CommContains(v.to_string()));
            continue;
        }
        let Some(idx) = part.find('=') else {
            bail!("filter: missing '=' in predicate {:?}", part);
        };
        let (k, v) = (part[..idx].trim(), part[idx + 1..].trim());
        let pred = match k {
            "pid" => Predicate::PidEq(v.parse().context("filter pid not a u32")?),
            "ppid" => Predicate::PpidEq(v.parse().context("filter ppid not a u32")?),
            "comm" => Predicate::CommEq(v.to_string()),
            "status" => match v {
                "alive" => Predicate::StatusEq(ProcessStatus::Alive),
                "exited" => Predicate::StatusEq(ProcessStatus::Exited),
                _ => bail!("filter status: expected alive|exited, got {:?}", v),
            },
            "min_samples" => {
                Predicate::MinSamples(v.parse().context("filter min_samples not a u64")?)
            }
            _ => bail!("filter: unknown key {:?}", k),
        };
        out.push(pred);
    }
    Ok(out)
}

fn sort_rows(rows: &mut [&process::ProcessInfo], key: &str) -> Result<()> {
    match key {
        "samples" => rows.sort_by(|a, b| {
            b.sample_count
                .cmp(&a.sample_count)
                .then_with(|| a.pid.cmp(&b.pid))
        }),
        "pid" => rows.sort_by_key(|p| p.pid),
        "ppid" => rows.sort_by(|a, b| a.ppid.cmp(&b.ppid).then_with(|| a.pid.cmp(&b.pid))),
        "comm" => rows.sort_by(|a, b| a.comm.cmp(&b.comm).then_with(|| a.pid.cmp(&b.pid))),
        "fork_time" => rows.sort_by(|a, b| {
            a.fork_time
                .cmp(&b.fork_time)
                .then_with(|| a.pid.cmp(&b.pid))
        }),
        other => bail!(
            "unknown --sort: {} (expected: samples|pid|comm|ppid|fork_time)",
            other
        ),
    }
    Ok(())
}

fn write_text<W: Write>(
    w: &mut W,
    summary: &LoadSummary,
    rows: &[&process::ProcessInfo],
) -> Result<()> {
    writeln!(
        w,
        "# input={} processes={} events={} samples={} time_start={} time_end={}",
        summary.input_filename,
        summary.process_count,
        summary.event_count,
        summary.sample_count,
        summary.time_start,
        summary.time_end,
    )?;
    writeln!(
        w,
        "{:>7} {:>7} {:>8} {:>10} {:>6} {:<8} COMM",
        "PID", "PPID", "SAMPLES", "FORK_TIME", "MMAPS", "STATUS"
    )?;
    for p in rows {
        let status = match p.status {
            ProcessStatus::Alive => "alive",
            ProcessStatus::Exited => "exited",
        };
        writeln!(
            w,
            "{:>7} {:>7} {:>8} {:>10} {:>6} {:<8} {}",
            p.pid,
            p.ppid,
            p.sample_count,
            p.fork_time,
            p.mmaps.len(),
            status,
            p.comm,
        )?;
    }
    Ok(())
}

/// Minimal hand-rolled JSON writer (avoids pulling in serde_json as a new dep).
///
/// Only the scalar types we emit (u32/u64/str/bool) are handled; strings
/// escape `\`, `"`, and control chars per RFC 8259.
fn write_json<W: Write>(
    w: &mut W,
    summary: &LoadSummary,
    rows: &[&process::ProcessInfo],
) -> Result<()> {
    write!(w, "{{\"summary\":{{")?;
    write!(w, "\"input_filename\":")?;
    write_json_str(w, &summary.input_filename)?;
    write!(w, ",\"process_count\":{}", summary.process_count)?;
    write!(w, ",\"event_count\":{}", summary.event_count)?;
    write!(w, ",\"sample_count\":{}", summary.sample_count)?;
    write!(w, ",\"time_start_ns\":{}", summary.time_start)?;
    write!(w, ",\"time_end_ns\":{}", summary.time_end)?;
    write!(w, ",\"daemon_start_ns\":{}", summary.daemon_start_ns)?;
    write!(w, "}},\"processes\":[")?;
    for (i, p) in rows.iter().enumerate() {
        if i > 0 {
            write!(w, ",")?;
        }
        let status = match p.status {
            ProcessStatus::Alive => "alive",
            ProcessStatus::Exited => "exited",
        };
        write!(w, "{{\"pid\":{}", p.pid)?;
        write!(w, ",\"ppid\":{}", p.ppid)?;
        write!(w, ",\"comm\":")?;
        write_json_str(w, &p.comm)?;
        write!(w, ",\"status\":\"{}\"", status)?;
        write!(w, ",\"fork_time_ns\":{}", p.fork_time)?;
        write!(w, ",\"exit_time_ns\":{}", p.exit_time)?;
        write!(w, ",\"sample_count\":{}", p.sample_count)?;
        write!(w, ",\"mmap_count\":{}", p.mmaps.len())?;
        write!(w, ",\"tids\":[")?;
        for (j, t) in p.tids.iter().enumerate() {
            if j > 0 {
                write!(w, ",")?;
            }
            write!(w, "{}", t)?;
        }
        write!(w, "]}}")?;
    }
    writeln!(w, "]}}")?;
    Ok(())
}

fn write_json_str<W: Write>(w: &mut W, s: &str) -> Result<()> {
    write!(w, "\"")?;
    for c in s.chars() {
        match c {
            '"' => write!(w, "\\\"")?,
            '\\' => write!(w, "\\\\")?,
            '\n' => write!(w, "\\n")?,
            '\r' => write!(w, "\\r")?,
            '\t' => write!(w, "\\t")?,
            c if (c as u32) < 0x20 => write!(w, "\\u{:04x}", c as u32)?,
            c => write!(w, "{}", c)?,
        }
    }
    write!(w, "\"")?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::io::Write;
    use std::os::fd::AsRawFd;

    use super::*;
    use crate::daemon::pmu::core::pmu_file::{PmuFileHeader, PmuFileReader};
    use crate::daemon::pmu::task_event_index::{MmapSlot, TaskRecord};

    const RECORD_OFFSET: u64 = 4096;
    const POOL_OFFSET: u64 = 8192;
    const RECORD_MAX: u32 = 12;
    const POOL_MAX: u32 = 8;

    fn fixture(records: &[TaskRecord], slots: &[MmapSlot]) -> tempfile::NamedTempFile {
        let mut file = tempfile::NamedTempFile::new().unwrap();
        file.as_file().set_len(16384).unwrap();
        let header = PmuFileHeader {
            task_pid_record_offset: RECORD_OFFSET,
            task_pid_record_max: RECORD_MAX,
            task_pid_generation_depth: 4,
            task_mmap_pool_offset: POOL_OFFSET,
            task_mmap_pool_max: POOL_MAX,
            ..PmuFileHeader::default()
        };
        file.write_all(header.to_bytes()).unwrap();
        for (i, record) in records.iter().enumerate() {
            assert_eq!(
                unsafe {
                    libc::pwrite(
                        file.as_raw_fd(),
                        (record as *const TaskRecord).cast(),
                        64,
                        (RECORD_OFFSET + i as u64 * 64) as libc::off_t,
                    )
                },
                64
            );
        }
        for (i, slot) in slots.iter().enumerate() {
            assert_eq!(
                unsafe {
                    libc::pwrite(
                        file.as_raw_fd(),
                        (slot as *const MmapSlot).cast(),
                        64,
                        (POOL_OFFSET + i as u64 * 64) as libc::off_t,
                    )
                },
                64
            );
        }
        file
    }

    fn task(id: u32, tgid: u32, creation_order: u32) -> TaskRecord {
        TaskRecord {
            id,
            tgid,
            ppid: 1,
            creation_order,
            ..TaskRecord::ZERO
        }
    }

    fn slot(pid: u32, addr: u64, time_ns: u64) -> MmapSlot {
        MmapSlot {
            pid,
            addr,
            len: 0x1000,
            time_ns,
            ..MmapSlot::ZERO
        }
    }

    /// Reference implementation of the old mmap-based loader: same traversal
    /// order, same filters, same sorts. The new reader must match it exactly.
    fn reference_load(file: &tempfile::NamedTempFile) -> Vec<(TaskRecord, Vec<MmapSlot>)> {
        let mut buf = vec![0u8; 16384];
        assert_eq!(
            unsafe { libc::pread(file.as_raw_fd(), buf.as_mut_ptr().cast(), buf.len(), 0,) },
            buf.len() as isize
        );
        let mut pid_to_mmap2: std::collections::HashMap<u32, Vec<MmapSlot>> =
            std::collections::HashMap::new();
        for i in 0..POOL_MAX {
            let off = (POOL_OFFSET + i as u64 * 64) as usize;
            let s = MmapSlot::from_bytes(&buf[off..off + 64]).unwrap();
            if s.pid == 0 && s.addr == 0 && s.len == 0 {
                continue;
            }
            pid_to_mmap2.entry(s.pid).or_default().push(s);
        }
        for slots in pid_to_mmap2.values_mut() {
            slots.sort_by_key(|s| s.time_ns);
        }
        let mut results = Vec::new();
        for i in 0..RECORD_MAX {
            let off = (RECORD_OFFSET + i as u64 * 64) as usize;
            let record = TaskRecord::from_bytes(&buf[off..off + 64]).unwrap();
            if record.id == 0 {
                continue;
            }
            results.push((
                record,
                pid_to_mmap2.get(&record.id).cloned().unwrap_or_default(),
            ));
        }
        results.sort_by_key(|(record, _)| record.creation_order);
        results
    }

    fn assert_same(
        actual: &[(TaskRecord, Vec<MmapSlot>)],
        expected: &[(TaskRecord, Vec<MmapSlot>)],
    ) {
        assert_eq!(actual.len(), expected.len());
        for (a, e) in actual.iter().zip(expected.iter()) {
            assert_eq!(a.0.id, e.0.id);
            assert_eq!(a.0.tgid, e.0.tgid);
            assert_eq!(a.0.ppid, e.0.ppid);
            assert_eq!(a.0.creation_order, e.0.creation_order);
            assert_eq!(a.1.len(), e.1.len());
            for (x, y) in a.1.iter().zip(e.1.iter()) {
                assert_eq!(x.pid, y.pid);
                assert_eq!(x.addr, y.addr);
                assert_eq!(x.len, y.len);
                assert_eq!(x.time_ns, y.time_ns);
            }
        }
    }

    #[test]
    fn pread_loader_matches_mmap_reference_exactly() {
        let records = vec![
            task(10, 10, 30),
            task(11, 10, 10),
            task(10, 10, 20), // second generation of pid 10
            task(12, 12, 5),
        ];
        let slots = vec![
            slot(10, 0x1000, 200),
            slot(10, 0x2000, 100), // out of timestamp order
            slot(11, 0x3000, 50),
            MmapSlot::ZERO, // zero separator must be skipped
            slot(12, 0x4000, 300),
        ];
        let file = fixture(&records, &slots);
        let reader = PmuFileReader::open(file.path()).unwrap();
        let actual = load_task_index_for_ps(&reader).unwrap();
        let expected = reference_load(&file);
        assert_same(&actual, &expected);
        // Spot-check the ordering guarantees that the dump output depends on.
        let orders: Vec<u32> = actual.iter().map(|(r, _)| r.creation_order).collect();
        assert_eq!(orders, vec![5, 10, 20, 30]);
        let pid10: Vec<u64> = actual
            .iter()
            .find(|(r, _)| r.id == 10 && r.creation_order == 30)
            .unwrap()
            .1
            .iter()
            .map(|s| s.time_ns)
            .collect();
        assert_eq!(pid10, vec![100, 200]);
    }

    #[test]
    fn empty_regions_produce_no_rows() {
        let file = fixture(&[], &[]);
        let reader = PmuFileReader::open(file.path()).unwrap();
        assert!(load_task_index_for_ps(&reader).unwrap().is_empty());
    }

    #[test]
    fn truncated_file_keeps_the_original_error() {
        let file = fixture(&[], &[]);
        // required_end = POOL_OFFSET + POOL_MAX * 64 = 8704.
        file.as_file().set_len(8600).unwrap();
        let reader = PmuFileReader::open(file.path()).unwrap();
        let err = load_task_index_for_ps(&reader).unwrap_err().to_string();
        assert!(
            err.contains("TaskEventIndex regions extend beyond file"),
            "{err}"
        );
    }
}
