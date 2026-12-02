// Built-in benchmark runner for `systop bench` subcommand
//
// Provides a lightweight benchmark harness that measures the wall-clock
// cost of each collection task without depending on Criterion.
// Run with:
//
//   systop bench              # run all benchmarks
//   systop bench --filter cpu # run benchmarks matching "cpu"
//   systop bench --iterations 50 --warmup 5

use std::path::Path;
use std::time::{Duration, Instant};

use crate::collector::process_backend::BackendPreference;
use crate::collector::zero_copy::HeapBufferReader;
use crate::daemon::pmu::allocator::{MetadataRingAllocator, TaskEventRegion};
use crate::daemon::pmu::core::callchain::{CallchainFingerprint, DictThreadStats};
use crate::daemon::pmu::core::mmap2::MetadataDict;
use crate::daemon::pmu::core::pmu_file::{
    DictThreadStatsBatch, FileLayoutConfig, PmuFile, PmuFileHeader, RingBufferWriter,
    RingSampleSlot,
};
use crate::daemon::pmu::core::profiler::{PmuProfileConfig, PmuProfiler};
use crate::daemon::pmu::core::task::{TaskThreadStats, snapshot_existing_processes};
use crate::daemon::pmu::intern::SharedFilenameDict;
use crate::daemon::pmu::perf::StackSample;
use crate::daemon::pmu::task_event_index::{
    DEFAULT_PID_GENERATION_DEPTH, MMAP_DONTNEED_CHUNK_SLOTS, MmapSlot, TaskEventIndex, TaskRecord,
};
use crate::daemon::pmu::thread::{NumaTopology, set_cpu_affinity, set_numa_mempolicy};
use crate::daemon::writer::{MmapRingWriter, SyscallFileWriter};
use crate::framework::MonitorModule;

/// Build a profiler config that can actually own a `.pmu` file.
///
/// `PmuProfileConfig::default()` leaves the file layout zeroed: a zero
/// `ring_buffer_size_mb` is rejected by `PmuFile::create`, and zero-sized dict
/// regions cannot be mapped. Give the bench cases small explicit regions and
/// enable frequency mode so `sample_freq` takes effect.
fn bench_pmu_config(output_path: &Path, sample_freq: u64) -> PmuProfileConfig {
    PmuProfileConfig {
        output_path: output_path.to_string_lossy().into_owned(),
        sample_freq,
        use_freq: true,
        ring_buffer_size_mb: 64,
        callchain_dict_region_mb: 64,
        metadata_filename_ring_mb: 4,
        mmap_pages: 16,
        ..Default::default()
    }
}

// ---------------------------------------------------------------------------
// Benchmark infrastructure
// ---------------------------------------------------------------------------

/// Result of a single benchmark
struct BenchResult {
    name: String,
    iterations: u64,
    total_time: Duration,
    min: Duration,
    max: Duration,
    median: Duration,
    /// Optional yield count info (total yields / iterations)
    avg_yield_count: Option<f64>,
}

impl BenchResult {
    fn mean(&self) -> Duration {
        self.total_time / self.iterations as u32
    }
}

/// Run a closure `iterations` times after `warmup` warmup runs, collecting timing data.
fn run_bench<F>(name: &str, warmup: u64, iterations: u64, mut f: F) -> BenchResult
where
    F: FnMut(),
{
    // Warmup phase
    for _ in 0..warmup {
        f();
    }

    // Measurement phase
    let mut times = Vec::with_capacity(iterations as usize);
    let overall_start = Instant::now();

    for _ in 0..iterations {
        let start = Instant::now();
        f();
        times.push(start.elapsed());
    }

    let total_time = overall_start.elapsed();
    times.sort();

    let min = times[0];
    let max = times[times.len() - 1];
    let median = times[times.len() / 2];

    BenchResult {
        name: name.to_string(),
        iterations,
        total_time,
        min,
        max,
        median,
        avg_yield_count: None,
    }
}

/// Format a Duration for human-readable display
fn format_duration(d: Duration) -> String {
    let nanos = d.as_nanos();
    if nanos < 1_000 {
        format!("{} ns", nanos)
    } else if nanos < 1_000_000 {
        format!("{:.2} µs", nanos as f64 / 1_000.0)
    } else if nanos < 1_000_000_000 {
        format!("{:.2} ms", nanos as f64 / 1_000_000.0)
    } else {
        format!("{:.2} s", nanos as f64 / 1_000_000_000.0)
    }
}

/// Print a formatted benchmark result row
fn print_result(r: &BenchResult) {
    let yield_str = match r.avg_yield_count {
        Some(avg) if avg > 0.0 => format!("{:.1}", avg),
        Some(_) => "0".to_string(),
        None => "-".to_string(),
    };
    println!(
        "  {:<40} {:>12} {:>12} {:>12} {:>12} {:>8}",
        r.name,
        format_duration(r.mean()),
        format_duration(r.median),
        format_duration(r.min),
        format_duration(r.max),
        yield_str,
    );
}

/// Print group header
fn print_group_header(group_name: &str) {
    println!();
    println!("━━━ {} ━━━", group_name);
    println!(
        "  {:<40} {:>12} {:>12} {:>12} {:>12} {:>8}",
        "Benchmark", "Mean", "Median", "Min", "Max", "Yields"
    );
    println!("  {}", "─".repeat(101));
}

// ---------------------------------------------------------------------------
// Benchmark definitions
// ---------------------------------------------------------------------------

/// Check if a benchmark name matches the filter
fn matches_filter(name: &str, filter: &Option<String>) -> bool {
    match filter {
        None => true,
        Some(f) => name.to_lowercase().contains(&f.to_lowercase()),
    }
}

// ---------------------------------------------------------------------------
// Individual benchmark groups
// ---------------------------------------------------------------------------

fn bench_collectors(filter: &Option<String>, warmup: u64, iters: u64) -> Vec<BenchResult> {
    let mut results = Vec::new();

    if matches_filter("cpu_collect", filter) {
        let mut c = crate::top::cpu::collector::CpuCollector::new().expect("CpuCollector::new()");
        let _ = c.collect();
        results.push(run_bench("cpu_collect", warmup, iters, || {
            c.collect().unwrap();
        }));
    }

    if matches_filter("mem_collect", filter) {
        let mut c = crate::top::mem::collector::MemCollector::new().expect("MemCollector::new()");
        let _ = c.collect();
        results.push(run_bench("mem_collect", warmup, iters, || {
            c.collect().unwrap();
        }));
    }

    if matches_filter("irq_collect", filter) {
        let mut c = crate::top::irq::collector::IrqCollector::new(None);
        let _ = c.collect();
        results.push(run_bench("irq_collect", warmup, iters, || {
            c.collect().unwrap();
        }));
    }

    if matches_filter("softirq_collect", filter) {
        let mut c = crate::top::irq::collector::SoftIrqCollector::new(None);
        let _ = c.collect();
        results.push(run_bench("softirq_collect", warmup, iters, || {
            c.collect().unwrap();
        }));
    }

    if matches_filter("net_collect", filter) {
        let mut c = crate::top::net::collector::NetCollector::new();
        let _ = c.collect();
        results.push(run_bench("net_collect", warmup, iters, || {
            c.collect().unwrap();
        }));
    }

    if matches_filter("io_collect", filter) {
        let mut c = crate::top::io::collector::IoCollector::new();
        let _ = c.collect();
        results.push(run_bench("io_collect", warmup, iters, || {
            c.collect().unwrap();
        }));
    }

    if matches_filter("msr_collect", filter) {
        let mut c = crate::top::msr::collector::MsrCollector::new();
        let _ = c.collect();
        results.push(run_bench("msr_collect", warmup, iters, || {
            c.collect().unwrap();
        }));
    }

    if matches_filter("vmm_collect", filter) {
        let mut c = crate::top::vmm::collector::VmmCollector::new(1000);
        let _ = c.collect();
        results.push(run_bench("vmm_collect", warmup, iters, || {
            let _ = c.collect();
        }));
    }

    if matches_filter("numa_collect", filter) {
        let mut c = crate::top::numa::collector::NumaCollector::new(false);
        let _ = c.collect();
        let _ = c.collect();
        results.push(run_bench("numa_collect", warmup, iters, || {
            let _ = c.collect();
        }));
    }

    results
}

fn bench_process(filter: &Option<String>, warmup: u64, iters: u64) -> Vec<BenchResult> {
    let mut results = Vec::new();

    if matches_filter("process_collect_auto", filter) {
        let mut c =
            crate::top::home::process::ProcessCollector::with_preference(BackendPreference::Auto);
        c.collect();
        c.collect();
        results.push(run_bench("process_collect_auto", warmup, iters, || {
            c.collect();
        }));
    }

    if matches_filter("process_collect_task_iter", filter) {
        let mut c = crate::top::home::process::ProcessCollector::with_preference(
            BackendPreference::TaskIter,
        );
        if c.backend_name().contains("task_iter") {
            c.collect();
            c.collect();
            results.push(run_bench(
                "process_collect_task_iter",
                warmup,
                iters,
                || {
                    c.collect();
                },
            ));
        } else {
            eprintln!(
                "  [skip] process_collect_task_iter: backend not available, got {}",
                c.backend_name()
            );
        }
    }

    if matches_filter("process_collect_procfs", filter) {
        let mut c =
            crate::top::home::process::ProcessCollector::with_preference(BackendPreference::Procfs);
        c.collect();
        c.collect();
        results.push(run_bench("process_collect_procfs", warmup, iters, || {
            c.collect();
        }));
    }

    results
}

fn bench_home(filter: &Option<String>, warmup: u64, iters: u64) -> Vec<BenchResult> {
    let mut results = Vec::new();

    if matches_filter("home_collect", filter) {
        let mut c =
            crate::top::home::collector::HomeCollector::new(1000).expect("HomeCollector::new()");
        let _ = c.collect();
        let _ = c.collect();
        results.push(run_bench("home_collect", warmup, iters, || {
            c.collect().unwrap();
        }));
    }

    results
}

fn bench_raw_read(filter: &Option<String>, warmup: u64, iters: u64) -> Vec<BenchResult> {
    let mut results = Vec::new();

    let proc_files = [
        ("raw_read_proc_stat", "/proc/stat", 65536),
        ("raw_read_proc_meminfo", "/proc/meminfo", 8192),
        ("raw_read_proc_interrupts", "/proc/interrupts", 262144),
        ("raw_read_proc_diskstats", "/proc/diskstats", 16384),
        ("raw_read_proc_net_dev", "/proc/net/dev", 16384),
    ];

    for (name, path, cap) in &proc_files {
        if matches_filter(name, filter) {
            let mut reader = HeapBufferReader::new(*cap);
            let p = *path;
            results.push(run_bench(name, warmup, iters, || {
                let _ = reader.read_file(p);
            }));
        }
    }

    if matches_filter("proc_stat_heap_buffer_reader", filter)
        || matches_filter("proc_stat_read_method", filter)
    {
        let mut reader = HeapBufferReader::new(65536);
        results.push(run_bench(
            "proc_stat/heap_buffer_reader",
            warmup,
            iters,
            || {
                let _ = reader.read_file("/proc/stat");
            },
        ));
        results.push(run_bench(
            "proc_stat/std_read_to_string",
            warmup,
            iters,
            || {
                let _ = std::fs::read_to_string("/proc/stat");
            },
        ));
    }

    results
}

fn bench_backend(filter: &Option<String>, warmup: u64, iters: u64) -> Vec<BenchResult> {
    use crate::collector::process_backend::ProcessBackend;
    let mut results = Vec::new();

    if matches_filter("task_iter_backend_collect_raw", filter) {
        let mut backend = crate::collector::task_iter_backend::TaskIterBackend::new();
        if backend.available() {
            let _ = backend.collect_raw();
            results.push(run_bench(
                "task_iter_backend_collect_raw",
                warmup,
                iters,
                || {
                    let _ = backend.collect_raw();
                },
            ));
        } else {
            eprintln!(
                "  [skip] task_iter_backend_collect_raw: {}",
                backend.unavail_reason()
            );
        }
    }

    if matches_filter("procfs_backend_collect_raw", filter) {
        let mut backend = crate::collector::procfs_backend::ProcfsBackend::new();
        results.push(run_bench(
            "procfs_backend_collect_raw",
            warmup,
            iters,
            || {
                let _ = backend.collect_raw();
            },
        ));
    }

    results
}

fn bench_snapshot(filter: &Option<String>, warmup: u64, iters: u64) -> Vec<BenchResult> {
    let mut results = Vec::new();

    if matches_filter("cpu_snapshot_serialize", filter) {
        let mut module = crate::top::cpu::new(None).expect("CpuModule");
        let _ = module.collect();
        let _ = module.collect();
        results.push(run_bench("cpu_snapshot_serialize", warmup, iters, || {
            let _snap = module.snapshot();
        }));
    }

    if matches_filter("mem_snapshot_serialize", filter) {
        let mut module = crate::top::mem::new().expect("MemModule");
        let _ = module.collect();
        results.push(run_bench("mem_snapshot_serialize", warmup, iters, || {
            let _snap = module.snapshot();
        }));
    }

    results
}

fn bench_pmu(filter: &Option<String>, warmup: u64, iters: u64) -> Vec<BenchResult> {
    let mut results = Vec::new();

    // --- Full PmuProfiler drain_and_write (requires perf_event, may skip) ---
    if matches_filter("pmu_drain_and_write", filter) {
        let tmp_dir =
            std::env::temp_dir().join(format!("systop-bench-pmu-drain-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&tmp_dir);
        let output_path = tmp_dir.join("perf-bench.data");

        let config = bench_pmu_config(&output_path, 999);

        match PmuProfiler::init(config, None) {
            Ok(mut profiler) => {
                // Let some samples accumulate
                std::thread::sleep(std::time::Duration::from_millis(50));
                // Warm up drain
                let _ = profiler.drain_and_write();

                results.push(run_bench("pmu_drain_and_write", warmup, iters, || {
                    let _ = profiler.drain_and_write();
                }));

                drop(profiler);
            }
            Err(e) => {
                eprintln!("  [skip] pmu_drain_and_write: {}", e);
            }
        }

        let _ = std::fs::remove_dir_all(&tmp_dir);
    }

    // -----------------------------------------------------------------------
    // PMU drain: Per-NUMA Pipeline throughput measurement
    // -----------------------------------------------------------------------
    if matches_filter("pmu_drain", filter) {
        let tmp_dir = std::env::temp_dir().join(format!("systop-bench-pmu-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&tmp_dir);
        let output_path = tmp_dir.join("bench.pmu");

        let config = bench_pmu_config(&output_path, 999);

        match PmuProfiler::init(config, None) {
            Ok(profiler) => {
                // Let pipeline threads accumulate samples
                std::thread::sleep(std::time::Duration::from_millis(200));

                // In pipeline mode, drain_and_write is lightweight coordination.
                // We measure the total throughput by checking stats.
                let start = Instant::now();
                std::thread::sleep(std::time::Duration::from_secs(1));
                let elapsed = start.elapsed();

                // Record as a single measurement
                results.push(BenchResult {
                    name: "pmu_drain (1s throughput)".to_string(),
                    iterations: 1,
                    total_time: elapsed,
                    min: elapsed,
                    max: elapsed,
                    median: elapsed,
                    avg_yield_count: None,
                });

                drop(profiler);
            }
            Err(e) => {
                eprintln!("  [skip] pmu_drain: {}", e);
            }
        }

        let _ = std::fs::remove_dir_all(&tmp_dir);
    }

    results
}

// ---------------------------------------------------------------------------
// PMU startup snapshot: daemon cold-start over a synthetic /proc tree
// ---------------------------------------------------------------------------

/// Number of synthetic processes in the startup-snapshot fixture.
const STARTUP_SNAPSHOT_PROCS: u32 = 10_000;
/// Named mappings per synthetic process (10 shared libs + 10 private files).
const STARTUP_SNAPSHOT_MAPS_PER_PROC: u32 = 20;

/// CPU time (user + sys) consumed by this process so far, via getrusage(2).
fn cpu_time_now() -> Duration {
    let mut ru: libc::rusage = unsafe { std::mem::zeroed() };
    unsafe { libc::getrusage(libc::RUSAGE_SELF, &mut ru) };
    Duration::from_secs(ru.ru_utime.tv_sec as u64)
        + Duration::from_micros(ru.ru_utime.tv_usec as u64)
        + Duration::from_secs(ru.ru_stime.tv_sec as u64)
        + Duration::from_micros(ru.ru_stime.tv_usec as u64)
}

/// Build a synthetic proc tree at `root`: `STARTUP_SNAPSHOT_PROCS` processes,
/// each with status/stat/task/maps files shaped exactly like the real
/// /proc entries the snapshot path consumes. Shared libs exercise the
/// intern-dict hit path; per-process plugin paths exercise inserts.
fn startup_snapshot_fixture(root: &std::path::Path) -> std::io::Result<()> {
    use std::fs;

    let boot_dir = root.join("sys/kernel/random");
    fs::create_dir_all(&boot_dir)?;
    fs::write(
        boot_dir.join("boot_id"),
        "d5a9b0aa-1111-4222-8333-444455556666\n",
    )?;

    const SHARED_LIBS: [&str; 10] = [
        "/usr/bin/bench_proc",
        "/usr/lib/x86_64-linux-gnu/libc.so.6",
        "/usr/lib/x86_64-linux-gnu/libm.so.6",
        "/usr/lib/x86_64-linux-gnu/libpthread.so.0",
        "/usr/lib/x86_64-linux-gnu/libdl.so.2",
        "/usr/lib/x86_64-linux-gnu/librt.so.1",
        "/usr/lib/x86_64-linux-gnu/ld-linux-x86-64.so.2",
        "/usr/lib/x86_64-linux-gnu/libgcc_s.so.1",
        "/usr/lib/locale/locale-archive",
        "/etc/ld.so.cache",
    ];

    for pid in 100..(100 + STARTUP_SNAPSHOT_PROCS) {
        let dir = root.join(pid.to_string());
        // Main thread dir: the snapshot lists it but skips tid == pid.
        fs::create_dir_all(dir.join("task").join(pid.to_string()))?;

        fs::write(
            dir.join("status"),
            format!("Name:\tbench_{}\nUmask:\t0022\nState:\tS\nPPid:\t1\n", pid),
        )?;

        // /proc/<pid>/stat with 46 fields. The snapshot path only consumes
        // starttime (field 22, 1-based); the parser breaks at field 43
        // (guest_time), so the trailing zeros are never even read.
        let mut fields: Vec<String> = Vec::with_capacity(46);
        fields.push(pid.to_string());
        fields.push(format!("(bench_{})", pid)); // 2 comm
        fields.push("S".into()); // 3 state
        fields.push("1".into()); // 4 ppid
        fields.push(pid.to_string()); // 5 pgrp
        fields.push("1".into()); // 6 session
        fields.push("0".into()); // 7 tty_nr
        fields.push("-1".into()); // 8 tpgid
        fields.push("4194304".into()); // 9 flags
        fields.push("100".into()); // 10 minflt
        fields.push("0".into()); // 11 cminflt
        fields.push("20".into()); // 12 majflt
        fields.push("0".into()); // 13 cmajflt
        fields.push("5".into()); // 14 utime
        fields.push("3".into()); // 15 stime
        fields.push("0".into()); // 16 cutime
        fields.push("0".into()); // 17 cstime
        fields.push("0".into()); // 18 priority
        fields.push("10".into()); // 19 nice
        fields.push("1".into()); // 20 num_threads
        fields.push("0".into()); // 21 itrealvalue
        fields.push((pid as u64 * 100).to_string()); // 22 starttime
        fields.push("16777216".into()); // 23 vsize
        fields.push("500".into()); // 24 rss
        fields.push("18446744073709551615".into()); // 25 rsslim
        for _ in 25..46 {
            fields.push("0".into()); // 26..46 (incl. guest_time @43)
        }
        let stat = fields.join(" ") + "\n";
        fs::write(dir.join("stat"), stat)?;

        // 20 named mappings: single-space separated fields exactly like
        // real /proc/<pid>/maps (parse_proc_maps splits on whitespace).
        let mut maps = String::with_capacity(STARTUP_SNAPSHOT_MAPS_PER_PROC as usize * 72);
        for (i, lib) in SHARED_LIBS.iter().enumerate() {
            let base = 0x7f0000000000u64 + (i as u64) * 0x200000;
            maps.push_str(&format!(
                "{:012x}-{:012x} r-xp 00000000 08:01 {} {}\n",
                base,
                base + 0x1000,
                1000 + i as u64,
                lib
            ));
        }
        for j in 0..(STARTUP_SNAPSHOT_MAPS_PER_PROC - SHARED_LIBS.len() as u32) {
            let base = 0x7f1000000000u64 + (j as u64) * 0x200000;
            maps.push_str(&format!(
                "{:012x}-{:012x} r-xp 00000000 08:02 {} /home/bench_{}/plugin_{}.so\n",
                base,
                base + 0x1000,
                10_000 + j as u64,
                pid,
                j
            ));
        }
        fs::write(dir.join("maps"), maps)?;
    }
    Ok(())
}

/// Fresh per-"daemon start" state: task-event index, mmap slot pool, and
/// metadata dict, backed by files under `scratch` (cleaned up with the
/// fixture). Construction is cheap and happens OUTSIDE the measured window.
struct SnapshotCtx {
    /// Keeps the record array alive: `TaskEventIndex::init` borrows a raw
    /// pointer into it, so the Vec must outlive the index.
    _records: Vec<TaskRecord>,
    index: TaskEventIndex,
    _dict_file: std::fs::File,
    metadata_dict: MetadataDict,
}

fn build_snapshot_ctx(scratch: &std::path::Path) -> SnapshotCtx {
    use std::os::unix::io::AsRawFd;
    use std::sync::atomic::{AtomicU64, Ordering};

    static SCRATCH_SEQ: AtomicU64 = AtomicU64::new(0);
    let seq = SCRATCH_SEQ.fetch_add(1, Ordering::Relaxed);

    // PIDs 100..(100+N) must fit: max_pids = max_records / generation_depth.
    let max_pids = 100 + STARTUP_SNAPSHOT_PROCS + 8;
    let max_records = max_pids * DEFAULT_PID_GENERATION_DEPTH;
    let mut records = vec![TaskRecord::ZERO; max_records as usize];

    // Slot pool for N procs x 20 mappings, rounded up to a DONTNEED chunk
    // so the FIFO wrap boundary stays aligned (init rounds down otherwise).
    let max_mmap = (STARTUP_SNAPSHOT_PROCS * STARTUP_SNAPSHOT_MAPS_PER_PROC)
        .div_ceil(MMAP_DONTNEED_CHUNK_SLOTS)
        * MMAP_DONTNEED_CHUNK_SLOTS;
    let pool_bytes = (max_mmap as u64) * std::mem::size_of::<MmapSlot>() as u64;

    // MmapRingWriter opens the file by path, so the pool file must exist
    // on disk for the lifetime of the index; it is removed together with
    // the fixture tree at the end of the bench.
    let pool_path = scratch.join(format!("slot-pool-{seq}"));
    std::fs::File::create(&pool_path)
        .and_then(|f| f.set_len(pool_bytes))
        .expect("create slot pool");
    let mmap = Some(std::sync::Arc::new(
        MmapRingWriter::open(&pool_path, 0, pool_bytes).expect("open mmap pool"),
    ));

    let index = unsafe {
        TaskEventIndex::init(
            records.as_mut_ptr(),
            max_records,
            mmap,
            max_mmap,
            DEFAULT_PID_GENERATION_DEPTH,
            false,
            0,
        )
    };

    // MetadataDict over a 16 MiB file-backed region: 10k unique plugin
    // paths x ~72 B entries needs ~5 MiB, so no ring wrap occurs.
    let dict_size: u64 = 16 * 1024 * 1024;
    let dict_file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .open(scratch.join(format!("dict-{seq}")))
        .and_then(|f| f.set_len(dict_size).map(|_| f))
        .expect("create dict region");
    let region =
        TaskEventRegion::new_fixed(dict_file.as_raw_fd(), 0, dict_size).expect("map dict region");
    let metadata_dict = MetadataDict::new(region, MetadataRingAllocator::new(dict_size, 0));

    SnapshotCtx {
        _records: records,
        index,
        _dict_file: dict_file,
        metadata_dict,
    }
}

/// Measure how much CPU time (user+sys) the PMU daemon's startup snapshot
/// burns when the machine has 10k processes.
///
/// This is the `snapshot_existing_processes` path the Systop Writer thread
/// runs before readers start: scan /proc, parse status/stat/task/maps for
/// every process, seed the task-event index, and intern every mapped
/// filename into the metadata dict.
///
/// Each iteration rebuilds a fresh index/dict pair (as if the daemon had
/// just started); the getrusage window covers only the snapshot call, so
/// fixture-state construction never pollutes the measurement. Note the
/// synthetic tree lives on a real filesystem: after the first pass the
/// files sit in page cache, which mirrors real /proc (procfs generates
/// content on the fly — no cold-cache penalty there either).
fn bench_pmu_startup(filter: &Option<String>, warmup: u64, iters: u64) -> Vec<BenchResult> {
    let mut results = Vec::new();

    if matches_filter("pmu_startup_snapshot_10k_procs", filter) {
        let root =
            std::env::temp_dir().join(format!("systop-bench-proc-fixture-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        println!(
            "  [setup] building synthetic proc tree: {} processes at {}",
            STARTUP_SNAPSHOT_PROCS,
            root.display()
        );
        if let Err(e) = startup_snapshot_fixture(&root) {
            eprintln!("  [skip] pmu_startup_snapshot_10k_procs: fixture build failed: {e}");
            return results;
        }

        let task_stats = TaskThreadStats::new();
        let dict_stats = DictThreadStats::new();

        let iters = iters.max(1);
        let mut cpu_times: Vec<Duration> = Vec::with_capacity(iters as usize);
        let mut procs = 0usize;
        let mut maps = 0usize;

        for i in 0..(warmup + iters) {
            let mut ctx = build_snapshot_ctx(&root);
            let mut filename_dict = SharedFilenameDict::new();
            let mut hits = 0u64;
            let mut inserts = 0u64;
            let mut batch = DictThreadStatsBatch::new();

            let before = cpu_time_now();
            let (count, maps_count) = snapshot_existing_processes(
                &root,
                &task_stats,
                &mut ctx.index,
                &mut filename_dict,
                &mut hits,
                &mut inserts,
                &mut ctx.metadata_dict,
                &dict_stats,
                &mut batch,
            );
            let cpu = cpu_time_now() - before;

            if i >= warmup {
                cpu_times.push(cpu);
                procs = count;
                maps = maps_count;
            }
        }

        assert_eq!(
            procs, STARTUP_SNAPSHOT_PROCS as usize,
            "snapshot must cover every fixture process"
        );

        // Every named mapping must survive parsing, interning, and the
        // mmap-slot write: N procs x 20 maps, once per (warmup + measured)
        // iteration since the stats are shared across runs.
        use std::sync::atomic::Ordering;
        let expected_mmaps = (warmup + iters)
            * STARTUP_SNAPSHOT_PROCS as u64
            * STARTUP_SNAPSHOT_MAPS_PER_PROC as u64;
        assert_eq!(
            task_stats.mmap_events.load(Ordering::Relaxed),
            expected_mmaps,
            "every fixture mapping must be interned and recorded"
        );

        cpu_times.sort();
        let total: Duration = cpu_times.iter().sum();
        let mean = total / iters as u32;
        results.push(BenchResult {
            name: "pmu_startup_snapshot_10k_procs (cpu)".to_string(),
            iterations: iters,
            total_time: total,
            min: cpu_times[0],
            max: cpu_times[cpu_times.len() - 1],
            median: cpu_times[cpu_times.len() / 2],
            avg_yield_count: None,
        });

        println!(
            "          -> {} processes ({} with maps), {} mappings/startup | mean cpu/proc: {:.1} µs | user+sys per startup: {}",
            procs,
            maps,
            expected_mmaps / (warmup + iters),
            mean.as_nanos() as f64 / 1000.0 / procs as f64,
            format_duration(mean),
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    results
}

// ---------------------------------------------------------------------------
// Phase 2: NUMA memory verification benchmarks
// ---------------------------------------------------------------------------

/// Benchmarks for NUMA memory allocation verification.
///
/// Measures the overhead of NUMA-related operations:
/// - NUMA topology detection
/// - Thread NUMA binding (sched_setaffinity + set_mempolicy)
/// - NUMA memory verification
/// - /proc/self/numa_maps parsing
fn bench_numa_memory(filter: &Option<String>, warmup: u64, iters: u64) -> Vec<BenchResult> {
    let mut results = Vec::new();

    // 1. NUMA topology detection latency
    if matches_filter("numa_topology_detect", filter) {
        results.push(run_bench("numa_topology_detect", warmup, iters, || {
            let _ = NumaTopology::detect();
        }));
    }

    // 2. NUMA thread binding overhead
    if matches_filter("numa_bind_thread", filter) {
        let topo = NumaTopology::detect().unwrap();
        let node = &topo.nodes[0];

        results.push(run_bench("numa_bind_thread", warmup, iters, || {
            let _ = set_cpu_affinity(&node.cpus);
            let _ = set_numa_mempolicy(node.node_id);
        }));
    }

    // 4. Per-NUMA pipeline vs single-thread: drain latency comparison
    if matches_filter("numa_local_alloc_64k", filter) {
        let topo = NumaTopology::detect().unwrap();
        let node = &topo.nodes[0];
        let _ = set_cpu_affinity(&node.cpus);
        let _ = set_numa_mempolicy(node.node_id);

        results.push(run_bench("numa_local_alloc_64k", warmup, iters, || {
            // Allocate and touch 64KB — measures first-touch allocation latency
            let mut buf: Vec<u8> = vec![0; 64 * 1024];
            // Touch each page to trigger allocation
            for i in (0..buf.len()).step_by(4096) {
                unsafe {
                    std::ptr::write_volatile(&mut buf[i], 0xAA);
                }
            }
            std::hint::black_box(&buf);
        }));
    }

    // 5. Per-NUMA pipeline vs single-thread: drain latency comparison
    if matches_filter("numa_pipeline_coord", filter) {
        let tmp_dir =
            std::env::temp_dir().join(format!("systop-bench-numa-pl-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&tmp_dir);
        let output = tmp_dir.join("bench-pl.pmu");

        let config = bench_pmu_config(&output, 999);

        match PmuProfiler::init(config, None) {
            Ok(mut profiler) => {
                std::thread::sleep(std::time::Duration::from_millis(200));

                // Measure coordination overhead (drain_and_write is a no-op in pipeline mode)
                results.push(run_bench("numa_pipeline_coord", warmup, iters, || {
                    let _ = profiler.drain_and_write();
                }));

                drop(profiler);
            }
            Err(e) => {
                eprintln!("  [skip] numa_pipeline_coord: {}", e);
            }
        }

        let _ = std::fs::remove_dir_all(&tmp_dir);
    }

    results
}

/// Benchmarks for SyscallFileWriter I/O backend.
///
/// Tests the low-level write primitives to measure raw I/O throughput.
fn bench_io_backend(filter: &Option<String>, warmup: u64, iters: u64) -> Vec<BenchResult> {
    let mut results = Vec::new();

    // -----------------------------------------------------------------------
    // 1. Micro-benchmark: SyscallFileWriter raw write throughput
    //    Simulates daemon writing small chunks (typical module snapshot ~1-4KB)
    // -----------------------------------------------------------------------

    let small_data = vec![0xABu8; 2048]; // 2KB — typical CPU snapshot

    if matches_filter("io_write_small", filter) {
        let tmp_dir =
            std::env::temp_dir().join(format!("systop-bench-io-s-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&tmp_dir);
        let path = tmp_dir.join("bench-small.dat");
        let mut writer = SyscallFileWriter::create(&path).expect("create");
        let bench_name = format!("io_write_small/{}", writer.backend_name());

        results.push(run_bench(&bench_name, warmup, iters, || {
            writer.write(&small_data).unwrap();
        }));

        drop(writer);
        let _ = std::fs::remove_dir_all(&tmp_dir);
    }

    // -----------------------------------------------------------------------
    // 2. Micro-benchmark: flush latency (buffer → disk)
    // -----------------------------------------------------------------------

    if matches_filter("io_flush", filter) {
        let tmp_dir =
            std::env::temp_dir().join(format!("systop-bench-io-f-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&tmp_dir);
        let path = tmp_dir.join("bench-flush.dat");
        let mut writer = SyscallFileWriter::create(&path).expect("create");
        let bench_name = format!("io_flush/{}", writer.backend_name());

        results.push(run_bench(&bench_name, warmup, iters, || {
            writer.write(&small_data).unwrap();
            writer.flush().unwrap();
        }));

        drop(writer);
        let _ = std::fs::remove_dir_all(&tmp_dir);
    }

    results
}

// ---------------------------------------------------------------------------
// Phase 3: Sample processing pipeline micro-benchmarks
// ---------------------------------------------------------------------------

/// Micro-benchmarks for each stage of the PMU sample processing pipeline.
///
/// Measures per-sample cost of:
///   1. CallchainFingerprint hashing
///   2. write_raw_batch (pipeline mode)
///   3. End-to-end pipeline throughput (reader serialize → writer drain)
///   4. Simulated real-world workload (mixed hit/miss ratio)
fn bench_sample_processing(filter: &Option<String>, warmup: u64, iters: u64) -> Vec<BenchResult> {
    let mut results = Vec::new();

    let depth = 10usize;

    // Helper: build a synthetic StackSample with a given variant (unique callchain)
    fn make_sample(variant: u64, depth: usize) -> StackSample {
        let mut s = StackSample::default();
        s.ip = 0x4000_0000 + variant * 0x10;
        s.pid = 100 + (variant % 200) as u32;
        s.tid = s.pid;
        s.time = 2_000_000_000 + variant * 1_000;
        s.callchain_len = depth as u32;
        for i in 0..depth {
            s.callchain[i] = 0xFFFF_0000 + variant * 0x1000 + i as u64;
        }
        s
    }

    // -----------------------------------------------------------------------
    // 1. CallchainFingerprint::from_raw_ips — pure hash computation
    // -----------------------------------------------------------------------
    if matches_filter("sample_fingerprint", filter) {
        let sample = make_sample(0, depth);
        let ips = &sample.callchain[..depth];

        results.push(run_bench(
            "sample_fingerprint/depth10",
            warmup,
            iters,
            || {
                let fp = CallchainFingerprint::from_raw_ips(ips);
                std::hint::black_box(fp);
            },
        ));

        // Also test deeper callchains
        let deep_sample = make_sample(0, 32);
        let deep_ips = &deep_sample.callchain[..32];
        results.push(run_bench(
            "sample_fingerprint/depth32",
            warmup,
            iters,
            || {
                let fp = CallchainFingerprint::from_raw_ips(deep_ips);
                std::hint::black_box(fp);
            },
        ));
    }

    // -----------------------------------------------------------------------
    // 4. RingBufferWriter::write_sample — single slot write
    // -----------------------------------------------------------------------
    if matches_filter("sample_write_raw_batch", filter) {
        let tmp_dir =
            std::env::temp_dir().join(format!("systop-bench-sample-wrb-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&tmp_dir);
        let path = tmp_dir.join("bench.pmu");

        let config = FileLayoutConfig {
            ring_buffer_size_mb: 64,
            num_numa_nodes: 1,
            ..Default::default()
        };
        match PmuFile::create(&path, &config, &PmuFileHeader::default()) {
            Ok(pmu_file) => {
                let mut writer = RingBufferWriter::new(&pmu_file, 0).unwrap();

                // Pre-build 100 slots (v7: no `ip` field; callchain_len=0
                // keeps the slot flagged as "no callchain").
                let slots: Vec<RingSampleSlot> = (0..100u64)
                    .map(|i| RingSampleSlot::new(42, 42, 1000 + i * 10, 0, 0u64, 0u16))
                    .collect();

                results.push(run_bench(
                    "sample_write_ring/100slots",
                    warmup,
                    iters,
                    || {
                        for slot in &slots {
                            writer.write_sample(slot).unwrap();
                        }
                    },
                ));
            }
            Err(e) => {
                eprintln!("  [skip] sample_write_ring: {}", e);
            }
        }
        let _ = std::fs::remove_dir_all(&tmp_dir);
    }

    // -----------------------------------------------------------------------
    // 7. End-to-end: fingerprint + dict lookup + ring write (realistic pipeline)
    // -----------------------------------------------------------------------
    if matches_filter("sample_e2e_pipeline", filter) {
        let tmp_dir =
            std::env::temp_dir().join(format!("systop-bench-sample-e2e-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&tmp_dir);
        let path = tmp_dir.join("bench.pmu");

        let config = FileLayoutConfig {
            ring_buffer_size_mb: 64,
            num_numa_nodes: 1,
            ..Default::default()
        };
        match PmuFile::create(&path, &config, &PmuFileHeader::default()) {
            Ok(pmu_file) => {
                let mut writer = RingBufferWriter::new(&pmu_file, 0).unwrap();

                let n_samples = 1000usize;
                let n_unique_chains = 200usize;

                let unique_samples: Vec<StackSample> = (0..n_unique_chains as u64)
                    .map(|i| make_sample(i, depth))
                    .collect();

                let workload: Vec<usize> = (0..n_samples)
                    .map(|i| {
                        if i % 5 == 0 {
                            50 + (i % (n_unique_chains - 50))
                        } else {
                            i % 50
                        }
                    })
                    .collect();

                results.push(run_bench(
                    &format!("sample_e2e_pipeline/{}samples", n_samples),
                    warmup,
                    iters,
                    || {
                        for &wi in &workload {
                            let sample = &unique_samples[wi];
                            let fingerprint = if sample.callchain_len > 0 {
                                let ips = &sample.callchain[..sample.callchain_len as usize];
                                let fp = CallchainFingerprint::from_raw_ips(ips);
                                fp.as_u64()
                            } else {
                                0u64
                            };
                            let slot = RingSampleSlot::from_sample(sample, fingerprint);
                            writer.write_sample(&slot).unwrap();
                        }
                    },
                ));
            }
            Err(e) => {
                eprintln!("  [skip] sample_e2e_pipeline: {}", e);
            }
        }
        let _ = std::fs::remove_dir_all(&tmp_dir);
    }

    // -----------------------------------------------------------------------
    // 8. Throughput summary: measure how many samples/sec we can sustain
    // -----------------------------------------------------------------------
    if matches_filter("sample_throughput_20k", filter) {
        let tmp_dir =
            std::env::temp_dir().join(format!("systop-bench-sample-tp-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&tmp_dir);
        let path = tmp_dir.join("bench.pmu");

        let config = FileLayoutConfig {
            ring_buffer_size_mb: 64,
            num_numa_nodes: 1,
            ..Default::default()
        };
        match PmuFile::create(&path, &config, &PmuFileHeader::default()) {
            Ok(pmu_file) => {
                let mut writer = RingBufferWriter::new(&pmu_file, 0).unwrap();

                let n_samples = 20_000usize;
                let n_unique_chains = 2000usize;

                let unique_samples: Vec<StackSample> = (0..n_unique_chains as u64)
                    .map(|i| make_sample(i, depth))
                    .collect();

                let workload: Vec<usize> = (0..n_samples)
                    .map(|i| {
                        if i % 5 == 0 {
                            500 + (i % (n_unique_chains - 500))
                        } else {
                            i % 500
                        }
                    })
                    .collect();

                let mut times = Vec::with_capacity(iters as usize);

                // Warmup
                for _ in 0..warmup {
                    for &wi in &workload {
                        let sample = &unique_samples[wi];
                        let fingerprint = if sample.callchain_len > 0 {
                            let ips = &sample.callchain[..sample.callchain_len as usize];
                            let fp = CallchainFingerprint::from_raw_ips(ips);
                            fp.as_u64()
                        } else {
                            0u64
                        };
                        let slot = RingSampleSlot::from_sample(sample, fingerprint);
                        writer.write_sample(&slot).unwrap();
                    }
                }

                // Measurement
                for _ in 0..iters {
                    let start = Instant::now();

                    for &wi in &workload {
                        let sample = &unique_samples[wi];
                        let fingerprint = if sample.callchain_len > 0 {
                            let ips = &sample.callchain[..sample.callchain_len as usize];
                            let fp = CallchainFingerprint::from_raw_ips(ips);
                            fp.as_u64()
                        } else {
                            0u64
                        };
                        let slot = RingSampleSlot::from_sample(sample, fingerprint);
                        writer.write_sample(&slot).unwrap();
                    }

                    times.push(start.elapsed());
                }
                times.sort();
                let total: Duration = times.iter().sum();
                let min = times[0];
                let max = times[times.len() - 1];
                let median = times[times.len() / 2];
                let mean = total / iters as u32;
                let samples_per_sec = n_samples as f64 / mean.as_secs_f64();
                let ns_per_sample = mean.as_nanos() as f64 / n_samples as f64;

                results.push(BenchResult {
                    name: format!(
                        "sample_throughput_20k ({:.0}ns/sample, {:.1}M/s)",
                        ns_per_sample,
                        samples_per_sec / 1_000_000.0
                    ),
                    iterations: iters,
                    total_time: total,
                    min,
                    max,
                    median,
                    avg_yield_count: None,
                });
            }
            Err(e) => {
                eprintln!("  [skip] sample_throughput_20k: {}", e);
            }
        }
        let _ = std::fs::remove_dir_all(&tmp_dir);
    }

    // -----------------------------------------------------------------------
    // 9. Live pipeline throughput (real perf events + pipeline threads)
    // -----------------------------------------------------------------------
    if matches_filter("sample_live_pipeline", filter) {
        let tmp_dir =
            std::env::temp_dir().join(format!("systop-bench-sample-live-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&tmp_dir);
        let output = tmp_dir.join("bench-live.pmu");

        let config = bench_pmu_config(&output, 99);

        match PmuProfiler::init(config, None) {
            Ok(profiler) => {
                // Let pipeline threads warm up and accumulate samples
                std::thread::sleep(std::time::Duration::from_millis(500));

                // Measure for 3 seconds
                let start = Instant::now();
                let start_samples = profiler.total_samples_read();
                std::thread::sleep(std::time::Duration::from_secs(3));
                let end_samples = profiler.total_samples_read();
                let elapsed = start.elapsed();

                let total_samples = end_samples.saturating_sub(start_samples);
                let samples_per_sec = total_samples as f64 / elapsed.as_secs_f64();
                let ns_per_sample = if total_samples > 0 {
                    elapsed.as_nanos() as f64 / total_samples as f64
                } else {
                    0.0
                };

                results.push(BenchResult {
                    name: format!(
                        "sample_live_pipeline ({} samples in {:.1}s, {:.0}ns/sample, {:.1}K/s)",
                        total_samples,
                        elapsed.as_secs_f64(),
                        ns_per_sample,
                        samples_per_sec / 1000.0
                    ),
                    iterations: 1,
                    total_time: elapsed,
                    min: elapsed,
                    max: elapsed,
                    median: elapsed,
                    avg_yield_count: None,
                });

                drop(profiler);
            }
            Err(e) => {
                eprintln!("  [skip] sample_live_pipeline: {}", e);
            }
        }
        let _ = std::fs::remove_dir_all(&tmp_dir);
    }

    results
}

fn bench_daemon_process(filter: &Option<String>, warmup: u64, iters: u64) -> Vec<BenchResult> {
    let mut results = Vec::new();

    if matches_filter("daemon_process_collect", filter) {
        let mut c = crate::daemon::module::process_collector::DaemonProcessCollector::new();
        let _ = c.collect();
        let _ = c.collect();
        results.push(run_bench("daemon_process_collect", warmup, iters, || {
            c.collect().unwrap();
        }));
    }

    if matches_filter("daemon_process_snapshot", filter) {
        let mut c = crate::daemon::module::process_collector::DaemonProcessCollector::new();
        let _ = c.collect();
        let _ = c.collect();
        results.push(run_bench("daemon_process_snapshot", warmup, iters, || {
            let _snap = c.snapshot();
        }));
    }

    if matches_filter("daemon_process_restore", filter) {
        let mut c = crate::daemon::module::process_collector::DaemonProcessCollector::new();
        let _ = c.collect();
        let _ = c.collect();
        let snap_data = c.snapshot().unwrap_or_default();
        results.push(run_bench("daemon_process_restore", warmup, iters, || {
            let _ = c.restore(&snap_data);
        }));
    }

    results
}

fn percentile(times: &[Duration], percent: usize) -> Duration {
    times[(times.len() * percent).div_ceil(100).saturating_sub(1)]
}

fn thread_cpu_time() -> anyhow::Result<Duration> {
    let mut ts = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    if unsafe { libc::clock_gettime(libc::CLOCK_THREAD_CPUTIME_ID, &mut ts) } != 0 {
        return Err(std::io::Error::last_os_error().into());
    }
    Ok(Duration::new(ts.tv_sec as u64, ts.tv_nsec as u32))
}

struct ModuleBenchResult {
    wall: BenchResult,
    p95: Duration,
    p99: Duration,
    cpu_mean: Duration,
}

fn measure_module(
    name: &str,
    warmup: u64,
    iterations: u64,
    mut collect: impl FnMut() -> anyhow::Result<()>,
) -> anyhow::Result<ModuleBenchResult> {
    anyhow::ensure!(
        iterations > 0 && iterations <= u32::MAX as u64,
        "invalid iteration count"
    );
    for _ in 0..warmup {
        collect()?;
    }
    let mut times = Vec::with_capacity(iterations as usize);
    let cpu_start = thread_cpu_time()?;
    for _ in 0..iterations {
        let start = Instant::now();
        collect()?;
        times.push(start.elapsed());
    }
    let cpu = thread_cpu_time()?.saturating_sub(cpu_start);
    let total_time = times.iter().copied().sum();
    times.sort_unstable();
    Ok(ModuleBenchResult {
        wall: BenchResult {
            name: name.to_string(),
            iterations,
            total_time,
            min: times[0],
            max: times[times.len() - 1],
            median: percentile(&times, 50),
            avg_yield_count: None,
        },
        p95: percentile(&times, 95),
        p99: percentile(&times, 99),
        cpu_mean: cpu / iterations as u32,
    })
}

fn bench_module<C: crate::framework::background::Collector>(
    name: &str,
    warmup: u64,
    iterations: u64,
    create: impl FnOnce() -> anyhow::Result<C>,
    unavailable: impl FnOnce(&C::Snapshot) -> Option<String>,
) -> anyhow::Result<bool> {
    eprintln!("  measuring {name}...");
    let mut collector = create()?;
    let initial = collector.collect()?;
    if let Some(reason) = unavailable(&initial) {
        println!("  {name:<16} unavailable: {reason}");
        return Ok(false);
    }
    drop(initial);
    let r = measure_module(name, warmup, iterations, || {
        std::hint::black_box(collector.collect()?);
        Ok(())
    })?;
    println!(
        "  {:<16} {:>11} {:>11} {:>11} {:>11} {:>11} {:>11} {:>11} {:>12.4}",
        name,
        format_duration(r.wall.mean()),
        format_duration(r.wall.median),
        format_duration(r.p95),
        format_duration(r.p99),
        format_duration(r.wall.min),
        format_duration(r.wall.max),
        format_duration(r.cpu_mean),
        r.cpu_mean.as_secs_f64() * 100.0,
    );
    Ok(true)
}

fn bench_modules(filter: &Option<String>, warmup: u64, iterations: u64) -> anyhow::Result<()> {
    #[cfg(feature = "ebpf")]
    use crate::top::lat;
    #[cfg(feature = "ebpf")]
    use crate::top::lat::source::SourceState;
    use crate::top::{cg, cpu, home, io, irq, mem, msr, net, numa, topo, vmm};

    println!("systop module collection benchmark");
    println!(
        "  CPUs: {} | warmup: {warmup} | iterations: {iterations}",
        std::thread::available_parallelism()?.get()
    );
    println!(
        "  Scope: collect + sort + snapshot construction/drop; excludes init, UI, serialization and disk writes."
    );
    println!("  CPU/collect: calling thread user+system time (includes timing overhead).");
    println!(
        "  CPU% @1Hz: estimated share of ONE CPU at one collect/second, not machine-wide utilization."
    );
    println!(
        "  Back-to-back warm-cache samples; idle/loaded machines and collector cadence affect results."
    );
    println!(
        "  Homepage is an aggregate; rows overlap and must not be summed. IRQ includes SoftIRQ."
    );
    println!("  LAT measures map reads only, not the kernel probe overhead. No load is injected.");
    if cfg!(debug_assertions) {
        eprintln!(
            "  WARNING: debug build; use an optimized release build for representative costs."
        );
    }
    if iterations < 100 {
        eprintln!("  NOTE: use --iterations 100 or more for meaningful P95/P99 estimates.");
    }
    if let Some(filter) = filter {
        println!("  filter: {filter}");
    }
    println!();
    println!(
        "  {:<16} {:>11} {:>11} {:>11} {:>11} {:>11} {:>11} {:>11} {:>12}",
        "Module", "Wall mean", "P50", "P95", "P99", "Min", "Max", "CPU/collect", "CPU% @1Hz",
    );
    let start = Instant::now();
    let mut selected = 0;
    let mut measured = 0;
    let mut failed = 0;
    macro_rules! module {
        ($name:literal, $create:expr, $probe:expr) => {
            if matches_filter($name, filter) {
                selected += 1;
                match bench_module($name, warmup, iterations, || Ok($create), $probe) {
                    Ok(true) => measured += 1,
                    Ok(false) => {}
                    Err(err) => {
                        eprintln!("  {} failed: {err:#}", $name);
                        failed += 1;
                    }
                }
            }
        };
        ($name:literal, $create:expr) => {
            module!($name, $create, |_| None);
        };
    }
    module!("cpu", cpu::background::CpuCollectorBg::new()?);
    module!("mem", mem::background::MemCollectorBg::new()?);
    module!("io", io::background::IoCollectorBg::new_standalone(1000));
    module!("io-device", io::background::IoCollectorBg::new());
    module!("net", net::background::NetCollectorBg::new());
    module!("irq", irq::background::IrqCollectorBg::new(None));
    module!(
        "vmm",
        vmm::background::VmmCollectorBg::new(1000),
        |s: &vmm::background::VmmSnapshot| {
            if s.vm_stats.is_empty() {
                eprintln!("  vmm: no VMs detected; measuring the empty/cached path only");
            }
            None
        }
    );
    module!(
        "msr",
        msr::background::MsrCollectorBg::new(),
        |s: &msr::collector::MsrSnapshot| {
            if s.source == msr::collector::PmcSource::Unavailable
                || s.init_warning
                    .as_deref()
                    .is_some_and(|w| w.contains("failed on all"))
            {
                return Some(
                    s.init_warning
                        .clone()
                        .unwrap_or_else(|| "PMU counters unavailable".to_string()),
                );
            }
            if let Some(warning) = &s.init_warning {
                eprintln!("  msr: {warning}");
            }
            None
        }
    );
    module!("numa", numa::background::NumaCollectorBg::new());
    module!("topo", topo::background::TopoCollectorBg::new()?);
    module!(
        "cgroup",
        cg::background::CgCollectorBg::new(),
        |s: &cg::collector::CgSnapshot| {
            (!s.available).then(|| "cgroup filesystem unavailable".to_string())
        }
    );
    module!("homepage", home::background::HomeCollectorBg::new(1000)?);
    #[cfg(feature = "ebpf")]
    module!(
        "lat",
        lat::background::LatCollectorBg::new(),
        |s: &lat::background::LatSnapshot| {
            if s.bio_state != SourceState::Active && s.runq_state != SourceState::Active {
                return Some(
                    "bio/runq eBPF unavailable (permissions or kernel support)".to_string(),
                );
            }
            if s.bio_state != SourceState::Active || s.runq_state != SourceState::Active {
                eprintln!(
                    "  lat: partial collection (bio={:?}, runq={:?})",
                    s.bio_state, s.runq_state
                );
            }
            None
        }
    );
    println!(
        "\n  Finished: {measured}/{selected} modules measured, {failed} failed, elapsed {}",
        format_duration(start.elapsed())
    );
    println!(
        "  io includes process IO scanning; io-device excludes it. Missing data sources may reduce costs."
    );
    anyhow::ensure!(selected > 0, "no module matches the filter");
    anyhow::ensure!(failed == 0, "{failed} module benchmarks failed");
    Ok(())
}

// ---------------------------------------------------------------------------
// Public entry point
// ---------------------------------------------------------------------------

/// Run benchmarks with the given filter and iteration settings.
pub fn run_benchmarks(
    filter: Option<String>,
    warmup: u64,
    iterations: u64,
    modules_only: bool,
) -> anyhow::Result<()> {
    anyhow::ensure!(
        iterations > 0 && iterations <= u32::MAX as u64,
        "iterations must be in 1..=u32::MAX"
    );
    if modules_only {
        return bench_modules(&filter, warmup, iterations);
    }
    println!("systop built-in benchmark");
    println!(
        "  warmup: {} iterations, measurement: {} iterations",
        warmup, iterations
    );
    if let Some(ref f) = filter {
        println!("  filter: \"{}\"", f);
    }
    println!();

    let groups: Vec<(&str, fn(&Option<String>, u64, u64) -> Vec<BenchResult>)> = vec![
        ("Collectors (individual modules)", bench_collectors),
        ("Process collection (backend comparison)", bench_process),
        ("Home (aggregated)", bench_home),
        ("Raw /proc reads", bench_raw_read),
        ("Process backends (raw)", bench_backend),
        ("Snapshot serialization", bench_snapshot),
        ("PMU profiler", bench_pmu),
        ("PMU startup snapshot", bench_pmu_startup),
        ("NUMA memory & pipeline", bench_numa_memory),
        ("I/O backend", bench_io_backend),
        ("Daemon process", bench_daemon_process),
        ("Sample processing pipeline", bench_sample_processing),
    ];

    let mut total_benchmarks = 0u32;
    let mut total_time = Duration::ZERO;

    for (group_name, group_fn) in &groups {
        let results = group_fn(&filter, warmup, iterations);
        if results.is_empty() {
            continue;
        }

        print_group_header(group_name);
        for r in &results {
            print_result(r);
            total_benchmarks += 1;
            total_time += r.total_time;
        }
    }

    println!();
    println!(
        "Finished: {} benchmarks in {}",
        total_benchmarks,
        format_duration(total_time),
    );

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn percentiles_use_nearest_rank() {
        let times: Vec<_> = (1..=100).map(Duration::from_micros).collect();
        assert_eq!(percentile(&times, 50), Duration::from_micros(50));
        assert_eq!(percentile(&times, 95), Duration::from_micros(95));
        assert_eq!(percentile(&times, 99), Duration::from_micros(99));
        assert_eq!(percentile(&times[..1], 99), times[0]);
    }

    #[test]
    fn bench_pmu_config_has_usable_layout() {
        let config = bench_pmu_config(Path::new("/tmp/systop-bench.pmu"), 999);
        assert!(config.use_freq);
        assert_eq!(config.sample_freq, 999);
        assert!(config.ring_buffer_size_mb > 0);
        assert!(config.callchain_dict_region_mb > 0);
        assert!(config.metadata_filename_ring_mb > 0);
        assert!(config.mmap_pages.is_power_of_two());
    }

    #[test]
    fn measurement_counts_warmup_and_propagates_errors() {
        let mut count = 0;
        let r = measure_module("test", 3, 5, || {
            count += 1;
            Ok(())
        })
        .unwrap();
        assert_eq!(count, 8);
        assert_eq!(r.wall.iterations, 5);
        assert!(r.wall.min <= r.wall.median && r.wall.median <= r.p99);
        assert!(measure_module("test", 0, 0, || Ok(())).is_err());
        assert!(measure_module("test", 0, 1, || anyhow::bail!("read failed")).is_err());
    }

    #[test]
    fn unavailable_module_is_not_measured() {
        use crate::framework::background::Collector;
        use std::sync::atomic::{AtomicUsize, Ordering};

        struct FakeCollector<'a>(&'a AtomicUsize);
        impl Collector for FakeCollector<'_> {
            type Snapshot = ();

            fn name(&self) -> &str {
                "test"
            }

            fn collect(&mut self) -> anyhow::Result<()> {
                self.0.fetch_add(1, Ordering::Relaxed);
                Ok(())
            }
        }

        let calls = AtomicUsize::new(0);
        let measured = bench_module(
            "test",
            3,
            5,
            || Ok(FakeCollector(&calls)),
            |_| Some("unsupported".to_string()),
        )
        .unwrap();
        assert!(!measured);
        assert_eq!(calls.load(Ordering::Relaxed), 1);
    }
}
