use std::fs;
use std::path::Path;

use super::super::util::format_bytes;
use super::core::pmu_file::{HeaderStatsWriter, PmuFile, PmuFileHeader, PmuFileReader};
use super::metadata::TaskIndexReader;
use super::task_event_index::TaskRecord;
use crate::daemon::pmu::core::pmu_file;

pub fn print_pmu_file_details(path: &Path, name: &str) {
    let reader = match PmuFileReader::open(path) {
        Ok(r) => r,
        Err(e) => {
            println!("      \x1b[33m⚠ cannot read {}: {}\x1b[0m", name, e);
            return;
        }
    };

    let header = reader.header();
    let layout = reader.pmu_file().layout();
    let file_size = std::fs::metadata(path).map(|m| m.len()).unwrap_or(0);
    let format_used = |used: u64, total: u64| -> String {
        format!("{}/{} used", format_bytes(used), format_bytes(total))
    };
    let format_used_pct = |used: u64, total: u64| -> String {
        let pct = if total > 0 {
            used.min(total) as f64 / total as f64 * 100.0
        } else {
            0.0
        };
        format!("{:.2}%", pct)
    };
    let pid_index_usage = read_pid_index_usage(
        reader.pmu_file(),
        layout.task_index_ht_offset,
        header.task_pid_ht_capacity,
    );
    let pid_record_usages = read_task_record_array_usages(
        &reader,
        layout.task_index_records_offset,
        header.task_pid_record_max,
        header.task_pid_generation_depth.max(1),
    );

    println!();
    println!("      \x1b[1m{}\x1b[0m  (flags=0x{:x})", name, header.flags);

    // Sampling config
    let mode_str = if header.flags & crate::daemon::pmu::core::pmu_file::PMU_FLAG_PERIOD_MODE != 0 {
        format!("period={}", header.sample_freq)
    } else {
        format!("freq={}Hz", header.sample_freq)
    };
    println!(
        "        sampling:  {} event_type={} event_config={}",
        mode_str, header.event_type, header.event_config
    );
    println!(
        "        timeline:  {}",
        if header.flags & pmu_file::PMU_FLAG_TIMELINE != 0 {
            "enabled"
        } else {
            "disabled"
        }
    );
    if header.flags & pmu_file::PMU_FLAG_TIMELINE != 0 {
        println!(
            "          slots={} lost={}",
            header.stats_timeline_slots, header.stats_timeline_lost
        );
    }

    // Section layout table
    println!("        \x1b[1msections:\x1b[0m");
    println!(
        "          {:<20} {:>12} {:>12} {:>28} {:>12}",
        "region", "offset", "size", "usage", "used"
    );
    println!("          {}", "─".repeat(88));

    println!(
        "          {:<20} {:>12} {:>12} {:>28} {:>12}",
        "header",
        format!("0x{:x}", layout.header_offset),
        format_bytes(layout.header_size),
        "",
        ""
    );

    if layout.chunk_index_offset > 0 && layout.chunk_index_stride > 0 {
        let total_chunk_index_size = layout.chunk_index_stride * layout.num_numa_nodes as u64;
        println!(
            "          {:<20} {:>12} {:>12} {:>28} {:>12}",
            "chunk index",
            format!("0x{:x}", layout.chunk_index_offset),
            format_bytes(total_chunk_index_size),
            "",
            ""
        );
    }

    // Per-NUMA ring buffers (part of main .pmu file)
    //
    // Each NUMA node has its own atomic sample counter in the header
    // (`stats_samples_per_numa[i]`), updated by Reader threads after
    // publishing samples.
    for i in 0..layout.num_numa_nodes {
        let ring_offset = layout.ring_buffers_offset + i as u64 * layout.ring_buffer_stride;
        let total_slots = layout.slots_per_ring;

        // Report the real published-sample count (`stats_samples_per_numa`),
        // not the chunk-acquire-time write cursor (`ring_head`). `ring_head`
        // advances by `target_n` slots at chunk acquisition even when the
        // chunk is barely filled, which over-reports samples by an order of
        // magnitude on idle hosts. The published-sample counter is bumped
        // only after a chunk is fully written and released, so it is the
        // honest per-session sample count (the same source as
        // `total_samples`).
        let samples = header.stats_samples_per_numa[i as usize];
        let used_slots = if total_slots == 0 {
            0
        } else {
            samples.min(total_slots)
        };
        let fill_pct = if total_slots > 0 {
            used_slots as f64 / total_slots as f64 * 100.0
        } else {
            0.0
        };
        // The cumulative sample counter can exceed the ring capacity once the
        // ring has wrapped; `used_slots` is capped for display only.
        let wrapped = samples > 0 && samples >= total_slots;

        println!(
            "          {:<20} {:>12} {:>12} {:>28} {:>12}",
            format!("ring buffer [N{}]", i),
            format!("0x{:x}", ring_offset),
            format_bytes(layout.ring_buffer_stride),
            format!("{} samples", used_slots),
            if wrapped {
                "wrapped".to_string()
            } else {
                format!("{:.2}%", fill_pct)
            }
        );
    }

    // Task event index regions (PID index array + record array + MMAP2 pool)
    if layout.task_index_ht_offset > 0 && layout.task_index_ht_size > 0 {
        println!(
            "          {:<20} {:>12} {:>12} {:>28} {:>12}",
            "pid index array",
            format!("0x{:x}", layout.task_index_ht_offset),
            format_bytes(layout.task_index_ht_size),
            format_hash_usage(pid_index_usage, "slots"),
            format_hash_used_pct(pid_index_usage)
        );
    }
    if layout.task_index_records_offset > 0 && layout.task_index_records_size > 0 {
        let record_size = std::mem::size_of::<TaskRecord>() as u64;
        for (generation, usage) in pid_record_usages.iter().enumerate() {
            println!(
                "          {:<20} {:>12} {:>12} {:>28} {:>12}",
                format!("pid record array {}", generation),
                format!(
                    "0x{:x}",
                    layout.task_index_records_offset + generation as u64 * record_size
                ),
                format_bytes(usage.total as u64 * record_size),
                format!("{}/{} records", usage.used, usage.total),
                format!("{:.2}%", hash_used_pct(*usage))
            );
        }
    }
    if layout.task_index_mmap_offset > 0 && layout.task_index_mmap_size > 0 {
        println!(
            "          {:<20} {:>12} {:>12} {:>28} {:>12}",
            "mmap pool",
            format!("0x{:x}", layout.task_index_mmap_offset),
            format_bytes(layout.task_index_mmap_size),
            format_used(
                header.stats_mmap_pool_used_bytes,
                layout.task_index_mmap_size
            ),
            format_used_pct(
                header.stats_mmap_pool_used_bytes,
                layout.task_index_mmap_size
            )
        );
    }

    // In-.pmu dictionary regions.
    if layout.callchain_dict_region_offset > 0 && layout.callchain_dict_region_size > 0 {
        println!(
            "          {:<20} {:>12} {:>12} {:>28} {:>12}",
            "callchain",
            format!("0x{:x}", layout.callchain_dict_region_offset),
            format_bytes(layout.callchain_dict_region_size),
            format!(
                "{}/{}",
                format_bytes(header.stats_dict_region_used_bytes),
                format_bytes(layout.callchain_dict_region_size)
            ),
            format_used_pct(
                header.stats_dict_region_used_bytes,
                layout.callchain_dict_region_size
            )
        );
    }
    if layout.metadata_filename_region_offset > 0 && layout.metadata_filename_region_size > 0 {
        println!(
            "          {:<20} {:>12} {:>12} {:>28} {:>12}",
            "metadata filename",
            format!("0x{:x}", layout.metadata_filename_region_offset),
            format_bytes(layout.metadata_filename_region_size),
            format!(
                "{}/{}",
                format_bytes(header.stats_metadata_filename_used_bytes),
                format_bytes(layout.metadata_filename_region_size)
            ),
            format_used_pct(
                header.stats_metadata_filename_used_bytes,
                layout.metadata_filename_region_size
            )
        );
    }

    // Total
    println!("          {}", "─".repeat(88));
    println!(
        "          {:<20} {:>12} {:>12} {:>28} {:>12}",
        "total file",
        "",
        format_bytes(file_size),
        "",
        ""
    );

    // Summary: total samples across all NUMA nodes
    let total_samples = reader.total_samples();
    println!("        total samples: {}", total_samples);

    // Per-NUMA exact time range from chunk index probing.
    if let Ok(Some(_newest_time)) = reader.sample_newest_time() {
        // Sample times are stored as wall-clock (CLOCK_REALTIME) ns.
        let fmt_time = |realtime_ns: u64| -> String {
            let secs = (realtime_ns / 1_000_000_000) as i64;
            let nanos = (realtime_ns % 1_000_000_000) as u32;
            if let Some(dt) = chrono::DateTime::from_timestamp(secs, nanos) {
                let local: chrono::DateTime<chrono::Local> = dt.into();
                local.format("%Y-%m-%d %H:%M:%S").to_string()
            } else {
                format!("{}ns", realtime_ns)
            }
        };

        let fmt_duration = |secs: f64| -> String {
            if secs >= 3600.0 {
                format!("{:.1}h", secs / 3600.0)
            } else if secs >= 60.0 {
                format!("{:.1}m", secs / 60.0)
            } else {
                format!("{:.1}s", secs)
            }
        };

        match reader.sample_time_range_per_numa() {
            Ok(per_numa) => {
                for (numa, range) in per_numa.iter().enumerate() {
                    if let Some((t_min, t_max)) = *range {
                        let span_ns = t_max.saturating_sub(t_min);
                        let span_secs = span_ns as f64 / 1_000_000_000.0;
                        println!(
                            "        numa {} range: {} → {} ({})",
                            numa,
                            fmt_time(t_min),
                            fmt_time(t_max),
                            fmt_duration(span_secs),
                        );
                    } else {
                        println!("        numa {} range: (no samples)", numa);
                    }
                }
            }
            Err(e) => {
                println!("        numa range:    <error: {}>", e);
            }
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct HashUsage {
    used: u32,
    total: u32,
    insert_full_count: u64,
    probe_too_long_count: u64,
    delete_fallback_count: u64,
    max_probe_observed: u32,
}

fn read_pid_index_usage(pmu_file: &PmuFile, offset: u64, len: u32) -> Option<HashUsage> {
    if offset == 0 || len == 0 {
        return None;
    }

    let size = (len as u64) * std::mem::size_of::<u32>() as u64;
    let mmap = pmu_file.mmap_region(offset, size).ok()?;
    if mmap.len() < std::mem::size_of::<u32>() {
        return None;
    }

    let used = unsafe { std::ptr::read_unaligned(mmap.as_ptr() as *const u32) };
    Some(HashUsage {
        used,
        total: len.saturating_sub(1),
        ..HashUsage::default()
    })
}

fn read_task_record_array_usages(
    reader: &PmuFileReader,
    offset: u64,
    max_records: u32,
    generation_depth: u32,
) -> Vec<HashUsage> {
    if offset == 0 || max_records == 0 {
        return Vec::new();
    }

    let generation_depth = generation_depth.max(1) as u64;
    let records_per_generation = (max_records as u64) / generation_depth;
    if records_per_generation == 0 {
        return Vec::new();
    }

    // Read through the bounded pread window instead of mapping the whole
    // (up to 1 GiB) record array. A single sequential pass counts occupied
    // slots for every generation; the previous nested loop visited the same
    // indices in a different order but produced identical counts.
    let Ok(Some(index)) = TaskIndexReader::open(
        reader,
        offset,
        max_records,
        std::mem::size_of::<TaskRecord>(),
    ) else {
        return Vec::new();
    };

    let mut used = vec![0u32; generation_depth as usize];
    let Ok(()) = index.scan_slots(|slot_index, bytes| {
        let generation = (slot_index % generation_depth) as usize;
        let pid = slot_index / generation_depth;
        if pid >= records_per_generation {
            return Ok(());
        }
        if TaskRecord::from_bytes(bytes).is_some_and(|record| record.id != 0) {
            used[generation] += 1;
        }
        Ok(())
    }) else {
        return Vec::new();
    };

    used.into_iter()
        .map(|used| HashUsage {
            used,
            total: records_per_generation as u32,
            ..HashUsage::default()
        })
        .collect()
}

fn format_hash_usage(usage: Option<HashUsage>, unit: &str) -> String {
    let Some(usage) = usage else {
        return "usage unavailable".to_string();
    };

    let pressure_events = usage
        .insert_full_count
        .saturating_add(usage.probe_too_long_count)
        .saturating_add(usage.delete_fallback_count);
    if pressure_events == 0 && usage.max_probe_observed == 0 {
        return format!("{}/{} {} used", usage.used, usage.total, unit);
    }
    format!(
        "{}/{} {} used, max_probe={}, drops={}",
        usage.used, usage.total, unit, usage.max_probe_observed, pressure_events
    )
}

fn format_hash_used_pct(usage: Option<HashUsage>) -> String {
    let Some(usage) = usage else {
        return "".to_string();
    };

    let pct = hash_used_pct(usage);
    let pressure = if pct >= 90.0 {
        ", high load"
    } else if pct >= 80.0 {
        ", elevated load"
    } else {
        ""
    };

    format!("{:.2}%{}", pct, pressure)
}

fn hash_used_pct(usage: HashUsage) -> f64 {
    if usage.total > 0 {
        usage.used.min(usage.total) as f64 / usage.total as f64 * 100.0
    } else {
        0.0
    }
}

struct SchedstatGroup {
    /// Total on-CPU run time (nanoseconds) from kernel scheduler
    total_run_ns: u64,
    /// Total nonvoluntary context switches (preempted by scheduler)
    total_nonvoluntary: u64,
    /// Number of threads in this group
    thread_count: u32,
}

impl SchedstatGroup {
    fn new() -> Self {
        Self {
            total_run_ns: 0,
            total_nonvoluntary: 0,
            thread_count: 0,
        }
    }

    fn add(&mut self, run_ns: u64, nonvoluntary: u64) {
        self.total_run_ns += run_ns;
        self.total_nonvoluntary += nonvoluntary;
        self.thread_count += 1;
    }
}

struct ThreadStatus {
    name: &'static str,
    common: CommonThreadStatus,
    detail: ThreadStatusDetail,
}

struct CommonThreadStatus {
    correctness: Vec<String>,
    throughput: String,
    sla: Option<SlaStatus>,
    last_scheduled: String,
}

struct SlaStatus {
    avg_run: String,
    thread_count: Option<u32>,
    slices: u64,
    voluntary: u64,
    preempted: u64,
}

enum ThreadStatusDetail {
    None,
    TaskWriter(TaskWriterStatus),
    DictWriter(DictWriterStatus),
}

struct TaskWriterStatus {
    process_events: ProcessEventCounts,
    mmap_pool_evicted: u64,
}

struct ProcessEventCounts {
    fork: u64,
    exec: u64,
    exit: u64,
    mmap: u64,
}

struct DictWriterStatus {
    callchain_data: Option<CallchainDataStatus>,
    bloom: Option<BloomStatus>,
    mmap_filename_inserts: u64,
    metadata_filename_wraps: u64,
    metadata_filename_oversize_drops: u64,
}

struct CallchainDataStatus {
    avg_depth: f64,
    wrap_count: u64,
    overwrite_count: u64,
    oversize_drop_count: u64,
    active_count: u64,
    duplicate_skipped: u64,
    bloom_decrement_skipped: u64,
    avg_entry_size: Option<f64>,
}

struct BloomStatus {
    hits: u64,
    total: u64,
}

/// Collect schedstat data from /proc/<pid>/task/<tid>/schedstat for all PMU threads.
///
/// Returns (ring_group, task_writer_group, dict_writer_group).
/// Thread classification by /proc/comm name:
///   - Ring:        "pmu-r-*"    (e.g. pmu-r-0-0, pmu-r-n0)
///   - Task Writer: "pmu-task"    (exact match, 8 chars)
///   - Dict Writer: "pmu-dict"    (exact match, 8 chars)
fn collect_pmu_thread_schedstat(pid: i32) -> (SchedstatGroup, SchedstatGroup, SchedstatGroup) {
    let mut ring = SchedstatGroup::new();
    let mut task_writer = SchedstatGroup::new();
    let mut dict_writer = SchedstatGroup::new();

    let task_dir = format!("/proc/{}/task", pid);
    let entries = match fs::read_dir(&task_dir) {
        Ok(e) => e,
        Err(_) => return (ring, task_writer, dict_writer),
    };

    for entry in entries.flatten() {
        let tid = entry.file_name();
        let tid_str = tid.to_string_lossy();

        // Read thread comm name
        let comm_path = format!("/proc/{}/task/{}/comm", pid, tid_str);
        let comm = match fs::read_to_string(&comm_path) {
            Ok(c) => c.trim().to_string(),
            Err(_) => continue,
        };

        // Classify thread by comm name prefix
        let group = if comm.starts_with("pmu-r-") {
            Some(&mut ring)
        } else if comm == "pmu-task" {
            Some(&mut task_writer)
        } else if comm == "pmu-dict" {
            Some(&mut dict_writer)
        } else {
            None
        };

        // Read schedstat and nonvoluntary context switches
        let schedstat_path = format!("/proc/{}/task/{}/schedstat", pid, tid_str);
        let run_ns = if let Ok(content) = fs::read_to_string(&schedstat_path) {
            let fields: Vec<&str> = content.split_whitespace().collect();
            if !fields.is_empty() {
                fields[0].parse::<u64>().unwrap_or(0)
            } else {
                0
            }
        } else {
            0
        };

        let status_path = format!("/proc/{}/task/{}/status", pid, tid_str);
        let nonvoluntary = if let Ok(content) = fs::read_to_string(&status_path) {
            let mut nonvol = 0u64;
            for line in content.lines() {
                if let Some(v) = line.strip_prefix("nonvoluntary_ctxt_switches:") {
                    nonvol = v.trim().parse().unwrap_or(0);
                }
            }
            nonvol
        } else {
            0
        };

        // v11: the per-thread `se.exec_start` read has been removed
        // entirely — `last scheduled:` is now served by the mmap'd
        // header's `stats_*_last_scheduled_wall_ns` fields, which each
        // worker publishes via `fetch_max(Relaxed)` on `CLOCK_REALTIME`
        // in its own hot path (see `HeaderStatsWriter::mark_*_scheduled`).

        if let Some(group) = group {
            group.add(run_ns, nonvoluntary);
        }
    }

    (ring, task_writer, dict_writer)
}

fn format_rate(count: u64, uptime_secs: u64) -> String {
    if uptime_secs > 0 {
        format!("{:.0}/s", count as f64 / uptime_secs as f64)
    } else {
        "n/a".to_string()
    }
}

fn format_avg_run(group: &SchedstatGroup, wake_count: u64) -> String {
    let actual_slices = wake_count + group.total_nonvoluntary;
    match group.total_run_ns.checked_div(actual_slices) {
        Some(avg) => format!("avg {avg}ns/slice"),
        None => "N/A".to_string(),
    }
}

fn build_sla_status(
    group: &SchedstatGroup,
    wake_count: u64,
    include_thread_count: bool,
) -> Option<SlaStatus> {
    if group.thread_count == 0 {
        return None;
    }

    Some(SlaStatus {
        avg_run: format_avg_run(group, wake_count),
        thread_count: include_thread_count.then_some(group.thread_count),
        slices: wake_count + group.total_nonvoluntary,
        voluntary: wake_count,
        preempted: group.total_nonvoluntary,
    })
}

fn format_last_scheduled(wall_ns: u64, now_wall_ns: u64) -> String {
    if wall_ns == 0 {
        return "never".to_string();
    }
    if now_wall_ns <= wall_ns {
        return "just now".to_string();
    }

    let delta_ns = now_wall_ns - wall_ns;
    let mut secs = delta_ns / 1_000_000_000;
    if secs == 0 {
        return format!("{}ms ago", delta_ns / 1_000_000);
    }

    let hours = secs / 3600;
    secs %= 3600;
    let mins = secs / 60;
    secs %= 60;
    let mut parts: Vec<String> = Vec::with_capacity(3);
    if hours > 0 {
        parts.push(format!("{}h", hours));
    }
    if mins > 0 || hours > 0 {
        parts.push(format!("{}m", mins));
    }
    parts.push(format!("{}s", secs));
    format!("{} ago", parts.join(" "))
}

fn print_thread_status(status: &ThreadStatus) {
    println!("    {}:", status.name);
    for line in &status.common.correctness {
        println!("      correctness: {}", line);
    }
    println!("      throughput:  {}", status.common.throughput);
    if let Some(sla) = &status.common.sla {
        match sla.thread_count {
            Some(thread_count) => println!(
                "      SLA:         {}  ({} threads, {} slices, voluntary={}, preempted={})",
                sla.avg_run, thread_count, sla.slices, sla.voluntary, sla.preempted,
            ),
            None => println!(
                "      SLA:         {}  ({} slices, voluntary={}, preempted={})",
                sla.avg_run, sla.slices, sla.voluntary, sla.preempted,
            ),
        }
    }
    println!("      scheduled:   {}", status.common.last_scheduled);

    match &status.detail {
        ThreadStatusDetail::None => {}
        ThreadStatusDetail::TaskWriter(detail) => {
            println!(
                "      events:      fork={} exec={} exit={} mmap={}",
                detail.process_events.fork,
                detail.process_events.exec,
                detail.process_events.exit,
                detail.process_events.mmap,
            );
            println!("      mmap pool:   evicted={}", detail.mmap_pool_evicted);
        }
        ThreadStatusDetail::DictWriter(detail) => {
            if let Some(callchain) = &detail.callchain_data {
                let avg_size = match callchain.avg_entry_size {
                    Some(v) => format!("{:.0}B", v),
                    None => "-".to_string(),
                };
                println!(
                    "      callchain: live={}, avg_depth={:.1}, avg_size={}",
                    callchain.active_count, callchain.avg_depth, avg_size,
                );
                println!(
                    "      circular:  wraps={}, overwrites={}, oversize_drops={}",
                    callchain.wrap_count, callchain.overwrite_count, callchain.oversize_drop_count,
                );
                println!(
                    "      dedup:     duplicate_skipped={}, bloom_decrement_skipped={}",
                    callchain.duplicate_skipped, callchain.bloom_decrement_skipped,
                );
            }
            println!(
                "      metadata:  filename wraps={} drops={}",
                detail.metadata_filename_wraps, detail.metadata_filename_oversize_drops,
            );
            if let Some(bloom) = &detail.bloom {
                println!(
                    "      bloom:       hit {:.1}% ({}/{})",
                    bloom.hits as f64 / bloom.total as f64 * 100.0,
                    bloom.hits,
                    bloom.total,
                );
            }
            println!("      mmap:        fnam={}", detail.mmap_filename_inserts,);
        }
    }
}

/// Print PMU runtime statistics.
///
/// Sample/event counters are read from the mmap'd .pmu file header (zero-latency).
/// Thread wake time statistics are read from /proc/<pid>/task/<tid>/schedstat,
/// which provides kernel-scheduler-level on-CPU run time — more accurate than
/// the in-process CLOCK_THREAD_CPUTIME_ID measurements.
pub fn print_pmu_runtime_stats_from_header(output_dir: &str, uptime_secs: u64, pid: i32) {
    let dir = Path::new(output_dir);
    if !dir.exists() {
        return;
    }

    // Find the newest .pmu file
    let mut pmu_files: Vec<(std::path::PathBuf, std::time::SystemTime)> = Vec::new();
    if let Ok(entries) = fs::read_dir(dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            if let (Some(name), Ok(meta)) = (
                path.file_name().and_then(|n| n.to_str()),
                fs::metadata(&path),
            ) && meta.is_file()
                && name.starts_with("pmu-")
                && name.ends_with(".pmu")
            {
                let modified = meta.modified().unwrap_or(std::time::UNIX_EPOCH);
                pmu_files.push((path, modified));
            }
        }
    }

    if pmu_files.is_empty() {
        return;
    }

    // Sort by modification time (newest first)
    pmu_files.sort_by(|a, b| b.1.cmp(&a.1));
    let newest_pmu = &pmu_files[0].0;

    // Open the .pmu file and mmap the header
    let pmu_file = match PmuFile::open_readonly(newest_pmu) {
        Ok(f) => f,
        Err(_) => return,
    };

    let header_mmap = match pmu_file.mmap_header() {
        Ok(m) => m,
        Err(_) => return,
    };

    let stats_reader = HeaderStatsWriter::new(header_mmap);

    macro_rules! load {
        ($field:ident) => {
            unsafe { stats_reader.atomic_load(std::mem::offset_of!(PmuFileHeader, $field)) }
        };
    }

    let samples_processed = {
        let n = pmu_file.header().num_numa_nodes as usize;
        (0..n)
            .map(|i| stats_reader.load_samples_per_numa(i))
            .sum::<u64>()
    };
    let dropped = load!(stats_dropped);
    let fork_count = load!(stats_fork_count);
    let exec_count = load!(stats_exec_count);
    let exit_count = load!(stats_exit_count);
    let mmap_count = load!(stats_mmap_count);
    let numa_nodes = pmu_file.header().num_numa_nodes;

    let sample_process_wake_count = load!(stats_sample_process_wake_count);
    let task_wake_count = load!(stats_task_wake_count);

    let dict_inserts = load!(stats_dict_inserts);
    let dict_wake_count = load!(stats_dict_wake_count);
    let dict_hits = load!(stats_dict_hits);
    let dict_misses = load!(stats_dict_misses);
    let metadata_filename_oversize_drops = load!(stats_metadata_filename_oversize_drops);
    let task_record_full_drops = load!(stats_task_record_full_drops);
    let task_mmap_full_drops = load!(stats_task_mmap_full_drops);
    let task_prepared_dropped = load!(stats_task_prepared_dropped);
    let dict_region_used_bytes = load!(stats_dict_region_used_bytes);
    let dict_region_size_bytes = load!(stats_dict_region_size_bytes);
    let mmap_filename_inserts = load!(stats_mmap_filename_inserts);
    let mmap_pool_evicted = load!(stats_mmap_pool_evicted);
    let callchain_dict_wrap_count = load!(stats_callchain_dict_wrap_count);
    let callchain_dict_overwrite_count = load!(stats_callchain_dict_overwrite_count);
    let callchain_dict_oversize_drop_count = load!(stats_callchain_dict_oversize_drop_count);
    let callchain_dict_active_count = load!(stats_callchain_dict_active_count);
    let callchain_dict_duplicate_skipped = load!(stats_callchain_dict_duplicate_skipped);
    let callchain_dict_bloom_decrement_skipped =
        load!(stats_callchain_dict_bloom_decrement_skipped);
    let metadata_filename_wraps = load!(stats_metadata_filename_wraps);

    let task_events_lost = load!(stats_task_events_lost);

    let ring_last_sched_wall_ns = load!(stats_ring_last_scheduled_wall_ns);
    let task_last_sched_wall_ns = load!(stats_task_last_scheduled_wall_ns);
    let dict_last_sched_wall_ns = load!(stats_dict_last_scheduled_wall_ns);

    // Chunk bitmap / madvise counters were retired — `release_chunk`
    // still runs `madvise(DONTNEED)` and slow-owner still emits a
    // warn-level log, but we no longer surface dedicated counters in
    // `daemon status`.
    // Note: the former `stats_refcount_delta_drops` counter was retired
    // when the refcount hand-off switched from a single-slot `AtomicPtr`
    // to an unbounded MPSC queue per Reader — deltas are now never
    // dropped, so there is nothing to observe here.

    // Collect thread wake time stats from /proc schedstat (kernel scheduler data).
    //
    // The former Data Writer group was removed with the Reader-writes-ring
    // refactor; Reader schedstat now covers both read and write phases.
    let (sched_ring, sched_task, sched_dict) = collect_pmu_thread_schedstat(pid);

    let now_wall_ns: u64 = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0);

    let mut ring_correctness = Vec::new();
    if dropped > 0 {
        ring_correctness.push(format!("\x1b[31msamples dropped={}\x1b[0m", dropped));
    } else {
        ring_correctness.push("dropped=0".to_string());
    }

    let mut task_correctness = Vec::new();
    if task_events_lost > 0 {
        task_correctness.push(format!(
            "\x1b[31mtask_events_lost={}\x1b[0m  ← ring overflow",
            task_events_lost,
        ));
    }
    if task_record_full_drops > 0 || task_mmap_full_drops > 0 {
        eprintln!(
            "\x1b[33mtask_index_full_drops: records={} mmap={}\x1b[0m",
            task_record_full_drops, task_mmap_full_drops,
        );
    }
    if task_prepared_dropped > 0 {
        task_correctness.push(format!(
            "\x1b[33mtask_handoff_drops: total={}\x1b[0m",
            task_prepared_dropped,
        ));
    }

    if task_correctness.is_empty() {
        task_correctness.push("ok".to_string());
    }

    let mut dict_correctness = Vec::new();
    if metadata_filename_oversize_drops > 0 {
        dict_correctness.push(format!(
            "\x1b[33mmetadata_filename_oversize_drops={}\x1b[0m",
            metadata_filename_oversize_drops,
        ));
    }
    if dict_correctness.is_empty() {
        dict_correctness.push("ok".to_string());
    }

    let total_process_events = fork_count + exec_count + exit_count + mmap_count;
    let avg_callchain_depth = if dict_region_size_bytes > 0 && dict_inserts > 0 {
        let payload_bytes = dict_region_used_bytes.saturating_sub(dict_inserts * 16);
        payload_bytes as f64 / dict_inserts as f64 / 8.0
    } else {
        0.0
    };
    let avg_entry_size = if callchain_dict_active_count > 0 {
        Some(dict_region_used_bytes as f64 / callchain_dict_active_count as f64)
    } else {
        None
    };
    let bloom_total = dict_hits + dict_misses;

    let statuses = [
        ThreadStatus {
            name: "ring",
            common: CommonThreadStatus {
                correctness: ring_correctness,
                throughput: format!(
                    "{} samples ({})",
                    samples_processed,
                    format_rate(samples_processed, uptime_secs),
                ),
                sla: build_sla_status(&sched_ring, sample_process_wake_count, true),
                last_scheduled: format_last_scheduled(ring_last_sched_wall_ns, now_wall_ns),
            },
            detail: ThreadStatusDetail::None,
        },
        ThreadStatus {
            name: "task writer",
            common: CommonThreadStatus {
                correctness: task_correctness,
                throughput: format!(
                    "{} events ({})",
                    total_process_events,
                    format_rate(total_process_events, uptime_secs),
                ),
                sla: build_sla_status(&sched_task, task_wake_count, false),
                last_scheduled: format_last_scheduled(task_last_sched_wall_ns, now_wall_ns),
            },
            detail: ThreadStatusDetail::TaskWriter(TaskWriterStatus {
                process_events: ProcessEventCounts {
                    fork: fork_count,
                    exec: exec_count,
                    exit: exit_count,
                    mmap: mmap_count,
                },
                mmap_pool_evicted,
            }),
        },
        ThreadStatus {
            name: "dict writer",
            common: CommonThreadStatus {
                correctness: dict_correctness,
                throughput: format!(
                    "{} inserts ({})",
                    dict_inserts,
                    format_rate(dict_inserts, uptime_secs),
                ),
                sla: build_sla_status(&sched_dict, dict_wake_count, false),
                last_scheduled: format_last_scheduled(dict_last_sched_wall_ns, now_wall_ns),
            },
            detail: ThreadStatusDetail::DictWriter(DictWriterStatus {
                callchain_data: (dict_region_size_bytes > 0).then_some(CallchainDataStatus {
                    avg_depth: avg_callchain_depth,
                    wrap_count: callchain_dict_wrap_count,
                    overwrite_count: callchain_dict_overwrite_count,
                    oversize_drop_count: callchain_dict_oversize_drop_count,
                    active_count: callchain_dict_active_count,
                    duplicate_skipped: callchain_dict_duplicate_skipped,
                    bloom_decrement_skipped: callchain_dict_bloom_decrement_skipped,
                    avg_entry_size,
                }),
                bloom: (bloom_total > 0).then_some(BloomStatus {
                    hits: dict_hits,
                    total: bloom_total,
                }),
                mmap_filename_inserts,
                metadata_filename_wraps,
                metadata_filename_oversize_drops,
            }),
        },
    ];

    println!();
    println!("  \x1b[1mPMU Runtime:\x1b[0m");
    for status in &statuses {
        print_thread_status(status);
    }
    println!("    NUMA nodes:      {}", numa_nodes);
    if pmu_file.header().flags & pmu_file::PMU_FLAG_TIMELINE != 0 {
        println!(
            "    Timeline:        enabled, slots={}, lost={}",
            load!(stats_timeline_slots),
            load!(stats_timeline_lost)
        );
    }
}

#[cfg(all(test, feature = "pmu"))]
mod tests {
    use super::*;

    #[test]
    fn formats_hash_slot_usage() {
        let usage = HashUsage {
            used: 25,
            total: 100,
            ..HashUsage::default()
        };
        assert_eq!(format_hash_usage(Some(usage), "slots"), "25/100 slots used");
        assert_eq!(format_hash_used_pct(Some(usage)), "25.00%");
    }

    #[test]
    fn formats_empty_hash_usage() {
        let usage = HashUsage {
            used: 0,
            total: 100,
            ..HashUsage::default()
        };
        assert_eq!(format_hash_usage(Some(usage), "slots"), "0/100 slots used");
        assert_eq!(format_hash_used_pct(Some(usage)), "0.00%");
    }

    #[test]
    fn formats_hash_usage_pressure() {
        let usage = HashUsage {
            used: 90,
            total: 100,
            ..HashUsage::default()
        };
        assert_eq!(
            format_hash_usage(Some(usage), "records"),
            "90/100 records used"
        );
        assert_eq!(format_hash_used_pct(Some(usage)), "90.00%, high load");
    }

    #[test]
    fn formats_unavailable_hash_usage() {
        assert_eq!(format_hash_usage(None, "slots"), "usage unavailable");
        assert_eq!(format_hash_used_pct(None), "");
    }
}
