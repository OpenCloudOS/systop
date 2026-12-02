// IO monitoring - data collector
//
// Parses /proc/diskstats for block device statistics.
// Computes derived metrics: IOPS, throughput, latency, utilization, queue depth.
// Optionally reads /proc/{pid}/io for per-process IO stats.

use std::collections::HashMap;
use std::collections::VecDeque;
use std::time::{Duration, Instant};

use crate::collector::psi::PsiSummary;
use crate::collector::zero_copy::{
    HeapBufferReader, ProcDirScanner, ZeroCopyReader, parse_u64_fast,
};
use crate::top::home::process::ProcessInfo;

/// Maximum sparkline history length
const HISTORY_LEN: usize = 60;

/// How many per-process IO rows are kept (and, since comm/user are only read
/// for the survivors, how many extra /proc reads we pay for).
const MAX_PROC_IO_ROWS: usize = 100;

/// `/sys/block/{dev}/{device/model,size,queue/scheduler}` are static unless a
/// device is hot-plugged or the scheduler is retuned, so cache them instead of
/// paying ~3 file reads per device per tick.
const DEVICE_META_TTL: Duration = Duration::from_secs(30);

/// Sector size in bytes
const SECTOR_SIZE: u64 = 512;

// ============================================================================
// Data structures
// ============================================================================

/// Raw counters from /proc/diskstats
///
/// Fields correspond to Documentation/admin-guide/iostats.rst
#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
pub struct DiskRawCounters {
    pub read_ios: u64,
    pub read_merges: u64,
    pub read_sectors: u64,
    pub read_ticks: u64, // ms
    pub write_ios: u64,
    pub write_merges: u64,
    pub write_sectors: u64,
    pub write_ticks: u64, // ms
    pub in_flight: u64,
    pub io_ticks: u64,      // ms
    pub time_in_queue: u64, // ms (weighted)
    pub discard_ios: u64,
    pub discard_merges: u64,
    pub discard_sectors: u64,
    pub discard_ticks: u64,
    pub flush_ios: u64,
    pub flush_ticks: u64,
}

/// Derived metrics per device
#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
pub struct DiskDerivedMetrics {
    /// Read IOPS (ops/s)
    pub r_per_sec: f64,
    /// Write IOPS (ops/s)
    pub w_per_sec: f64,
    /// Read throughput (bytes/s)
    pub r_bytes_per_sec: f64,
    /// Write throughput (bytes/s)
    pub w_bytes_per_sec: f64,
    /// Read merges per second
    pub rrqm_per_sec: f64,
    /// Write merges per second
    pub wrqm_per_sec: f64,
    /// Average read latency (ms)
    pub r_await: f64,
    /// Average write latency (ms)
    pub w_await: f64,
    /// Average queue depth
    pub aqu_sz: f64,
    /// Device utilization (%)
    pub util_pct: f64,
    /// Average request size (sectors)
    pub avg_rq_sz: f64,
    /// Discard IOPS
    pub d_per_sec: f64,
    /// Flush IOPS
    pub f_per_sec: f64,
}

/// Device type classification
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum DeviceType {
    /// Physical disk (sd*, hd*, nvme*, vd*)
    Disk,
    /// Device-mapper (dm-*)
    DeviceMapper,
    /// Loop device (loop*)
    Loop,
    /// RAM disk (ram*)
    Ram,
    /// Other/unknown
    Other,
}

impl DeviceType {
    pub fn label(&self) -> &str {
        match self {
            DeviceType::Disk => "disk",
            DeviceType::DeviceMapper => "dm",
            DeviceType::Loop => "loop",
            DeviceType::Ram => "ram",
            DeviceType::Other => "other",
        }
    }
}

/// Complete info for a block device
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct BlockDevice {
    pub name: String,
    pub major: u32,
    pub minor: u32,
    pub dev_type: DeviceType,
    pub counters: DiskRawCounters,
    pub metrics: DiskDerivedMetrics,
    /// Device model from /sys/block/{dev}/device/model (or dm name)
    pub model: String,
    /// Device size in bytes
    pub size_bytes: u64,
    /// Scheduler from /sys/block/{dev}/queue/scheduler
    pub scheduler: String,
    /// Whether this is a partition (e.g., sda1)
    pub is_partition: bool,
    /// IOPS history for sparkline
    pub iops_history: VecDeque<f64>,
    /// Throughput (r+w bytes/s) history for sparkline
    pub throughput_history: VecDeque<f64>,
    /// Utilization history for sparkline
    pub util_history: VecDeque<f64>,
}

/// Per-process IO info (from /proc/{pid}/io)
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct ProcessIo {
    pub pid: u32,
    pub comm: String,
    pub user: String,
    pub read_bytes: u64,
    pub write_bytes: u64,
    pub read_bytes_per_sec: f64,
    pub write_bytes_per_sec: f64,
    pub syscr_per_sec: f64,
    pub syscw_per_sec: f64,
}

// ============================================================================
// IoCollector
// ============================================================================

/// IO snapshot: devices (sorted) + process IO + rates + partition filter.
/// `psi` is not recorded, so it stays empty on replay.
pub struct IoSnapshot {
    pub devices: Vec<BlockDevice>,
    pub proc_ios: Vec<ProcessIo>,
    pub show_partitions: bool,
    pub total_r_iops: f64,
    pub total_w_iops: f64,
    pub total_r_bytes_per_sec: f64,
    pub total_w_bytes_per_sec: f64,
    pub psi: PsiSummary,
    /// True when this snapshot was restored from a recording.
    pub replay: bool,
}

impl IoSnapshot {
    pub fn visible_device_count(&self) -> usize {
        if self.show_partitions {
            self.devices.len()
        } else {
            self.devices.iter().filter(|d| !d.is_partition).count()
        }
    }

    pub fn visible_devices(&self) -> Vec<&BlockDevice> {
        if self.show_partitions {
            self.devices.iter().collect()
        } else {
            self.devices.iter().filter(|d| !d.is_partition).collect()
        }
    }
}

pub struct IoCollector {
    reader: HeapBufferReader,
    proc_scanner: ProcDirScanner,
    /// Current block devices
    pub devices: Vec<BlockDevice>,
    /// Previous raw counters for delta computation
    prev_counters: HashMap<String, DiskRawCounters>,
    /// Timestamp of last collection
    last_collect: Instant,
    /// Elapsed seconds since last collection
    elapsed_secs: f64,
    /// Process IO data
    pub proc_ios: Vec<ProcessIo>,
    /// Previous process IO counters for delta (used only in standalone /proc scan mode)
    prev_proc_io: HashMap<u32, (u64, u64, u64, u64)>, // pid -> (read_bytes, write_bytes, syscr, syscw)
    /// Whether to show partitions
    pub show_partitions: bool,
    /// Aggregate totals
    pub total_r_iops: f64,
    pub total_w_iops: f64,
    pub total_r_bytes_per_sec: f64,
    pub total_w_bytes_per_sec: f64,
    /// When true, proc IO data comes from an external ProcessCollector;
    /// the internal collect_proc_io() scan is skipped.
    external_proc_io: bool,
    /// Cached `/sys/block/{dev}` metadata (model / size / scheduler).
    device_meta: HashMap<String, DeviceMeta>,
    device_meta_ts: Instant,
}

/// Static-ish sysfs metadata for one block device.
#[derive(Clone)]
struct DeviceMeta {
    model: String,
    size_bytes: u64,
    scheduler: String,
}

impl Default for IoCollector {
    fn default() -> Self {
        Self::new()
    }
}

impl IoCollector {
    pub fn new() -> Self {
        Self {
            reader: HeapBufferReader::new(16384),
            proc_scanner: ProcDirScanner::new(),
            devices: Vec::new(),
            prev_counters: HashMap::new(),
            device_meta: HashMap::new(),
            device_meta_ts: Instant::now() - DEVICE_META_TTL,
            last_collect: Instant::now(),
            elapsed_secs: 1.0,
            proc_ios: Vec::new(),
            prev_proc_io: HashMap::new(),
            show_partitions: false,
            total_r_iops: 0.0,
            total_w_iops: 0.0,
            total_r_bytes_per_sec: 0.0,
            total_w_bytes_per_sec: 0.0,
            external_proc_io: false,
        }
    }

    pub fn collect(&mut self) -> anyhow::Result<()> {
        let now = Instant::now();
        self.elapsed_secs = now.duration_since(self.last_collect).as_secs_f64();
        if self.elapsed_secs < 0.001 {
            self.elapsed_secs = 1.0;
        }
        self.last_collect = now;

        self.collect_diskstats()?;

        // Only scan /proc/{pid}/io directly if no external ProcessCollector is feeding us data.
        // When used within HomeCollector, process IO data is provided via update_proc_io_from_processes().
        if !self.external_proc_io {
            self.collect_proc_io();
        }

        Ok(())
    }

    /// Cooperative collection: yields CPU between disk stats and per-process
    /// IO scanning, and periodically within the /proc/{pid}/io loop.
    pub fn collect_cooperative(&mut self, yield_fn: &mut dyn FnMut()) -> anyhow::Result<()> {
        let now = Instant::now();
        self.elapsed_secs = now.duration_since(self.last_collect).as_secs_f64();
        if self.elapsed_secs < 0.001 {
            self.elapsed_secs = 1.0;
        }
        self.last_collect = now;

        self.collect_diskstats()?;
        yield_fn();

        if !self.external_proc_io {
            self.collect_proc_io_cooperative(yield_fn);
        }

        Ok(())
    }

    /// Update process IO data from an external ProcessCollector's results.
    ///
    /// This avoids duplicate /proc traversal when both HomeCollector and IoCollector
    /// need per-process IO data. The ProcessCollector already reads /proc/{pid}/io
    /// via the ProcessBackend, so we reuse that data directly.
    ///
    /// `elapsed_secs` is the time interval for rate calculation.
    pub fn update_proc_io_from_processes(&mut self, processes: &[ProcessInfo], elapsed_secs: f64) {
        self.external_proc_io = true;
        let dt = if elapsed_secs > 0.001 {
            elapsed_secs
        } else {
            1.0
        };

        let mut new_proc_ios: Vec<ProcessIo> = Vec::with_capacity(processes.len());

        for p in processes {
            // ProcessInfo already has delta io_read_bytes / io_write_bytes per interval.
            // Convert them to rates.
            let rb_rate = p.io_read_bytes as f64 / dt;
            let wb_rate = p.io_write_bytes as f64 / dt;

            // Only include processes with non-zero cumulative IO
            if p.io_read_bytes == 0 && p.io_write_bytes == 0 {
                continue;
            }

            new_proc_ios.push(ProcessIo {
                pid: p.pid,
                comm: p.command.clone(),
                user: p.user.clone(),
                // ProcessInfo stores delta bytes per interval, not cumulative.
                // For ProcessIo.read_bytes/write_bytes (cumulative totals), we don't have the
                // cumulative value here; use delta as a best-effort display.
                read_bytes: p.io_read_bytes,
                write_bytes: p.io_write_bytes,
                read_bytes_per_sec: rb_rate,
                write_bytes_per_sec: wb_rate,
                syscr_per_sec: 0.0, // syscall rates not available from ProcessBackend
                syscw_per_sec: 0.0,
            });
        }

        // Sort by total IO rate descending
        new_proc_ios.sort_by(|a, b| {
            let total_a = a.read_bytes_per_sec + a.write_bytes_per_sec;
            let total_b = b.read_bytes_per_sec + b.write_bytes_per_sec;
            total_b
                .partial_cmp(&total_a)
                .unwrap_or(std::cmp::Ordering::Equal)
        });

        // Keep top 100
        new_proc_ios.truncate(100);

        self.proc_ios = new_proc_ios;
    }

    // ---- /proc/diskstats ----

    fn collect_diskstats(&mut self) -> anyhow::Result<()> {
        // Own the content so the reader borrow is released before the loop,
        // which needs `&mut self` for the device metadata cache.
        let content = self.reader.read_file_str("/proc/diskstats")?.to_owned();

        let mut new_devices: Vec<BlockDevice> = Vec::new();
        let mut total_r_iops: f64 = 0.0;
        let mut total_w_iops: f64 = 0.0;
        let mut total_r_bytes: f64 = 0.0;
        let mut total_w_bytes: f64 = 0.0;

        for line in content.lines() {
            let line = line.trim();
            if line.is_empty() {
                continue;
            }

            let fields: Vec<&str> = line.split_whitespace().collect();
            // /proc/diskstats has at least 14 fields (kernel 4.18+: up to 20)
            if fields.len() < 14 {
                continue;
            }

            let major: u32 = match fields[0].parse() {
                Ok(v) => v,
                Err(_) => continue,
            };
            let minor: u32 = match fields[1].parse() {
                Ok(v) => v,
                Err(_) => continue,
            };
            let name = fields[2].to_string();

            // Parse raw counters
            let counters = DiskRawCounters {
                read_ios: parse_field(fields.get(3)),
                read_merges: parse_field(fields.get(4)),
                read_sectors: parse_field(fields.get(5)),
                read_ticks: parse_field(fields.get(6)),
                write_ios: parse_field(fields.get(7)),
                write_merges: parse_field(fields.get(8)),
                write_sectors: parse_field(fields.get(9)),
                write_ticks: parse_field(fields.get(10)),
                in_flight: parse_field(fields.get(11)),
                io_ticks: parse_field(fields.get(12)),
                time_in_queue: parse_field(fields.get(13)),
                discard_ios: parse_field(fields.get(14)),
                discard_merges: parse_field(fields.get(15)),
                discard_sectors: parse_field(fields.get(16)),
                discard_ticks: parse_field(fields.get(17)),
                flush_ios: parse_field(fields.get(18)),
                flush_ticks: parse_field(fields.get(19)),
            };

            // Skip devices with zero activity ever (likely unused ram/loop)
            let dev_type = detect_device_type(&name);
            let is_partition = is_partition_device(&name, major, minor);

            // Skip loop and ram devices that have never had IO
            if matches!(dev_type, DeviceType::Loop | DeviceType::Ram)
                && counters.read_ios == 0
                && counters.write_ios == 0
            {
                continue;
            }

            // Compute derived metrics from delta
            let dt = self.elapsed_secs;
            let metrics = if let Some(prev) = self.prev_counters.get(&name) {
                compute_derived(&counters, prev, dt)
            } else {
                DiskDerivedMetrics::default()
            };

            // Device metadata from the TTL cache (sysfs reads are the costly part)
            let meta = self.device_meta(&name);

            // Preserve history from existing device
            let (mut iops_hist, mut tp_hist, mut util_hist) = self
                .devices
                .iter()
                .find(|d| d.name == name)
                .map(|d| {
                    (
                        d.iops_history.clone(),
                        d.throughput_history.clone(),
                        d.util_history.clone(),
                    )
                })
                .unwrap_or_else(|| {
                    (
                        VecDeque::with_capacity(HISTORY_LEN),
                        VecDeque::with_capacity(HISTORY_LEN),
                        VecDeque::with_capacity(HISTORY_LEN),
                    )
                });

            push_history(&mut iops_hist, metrics.r_per_sec + metrics.w_per_sec);
            push_history(
                &mut tp_hist,
                metrics.r_bytes_per_sec + metrics.w_bytes_per_sec,
            );
            push_history(&mut util_hist, metrics.util_pct);

            // Accumulate totals (only non-partition, non-loop, non-ram)
            if !is_partition && !matches!(dev_type, DeviceType::Loop | DeviceType::Ram) {
                total_r_iops += metrics.r_per_sec;
                total_w_iops += metrics.w_per_sec;
                total_r_bytes += metrics.r_bytes_per_sec;
                total_w_bytes += metrics.w_bytes_per_sec;
            }

            new_devices.push(BlockDevice {
                name: name.clone(),
                major,
                minor,
                dev_type,
                counters,
                metrics,
                model: meta.model,
                size_bytes: meta.size_bytes,
                scheduler: meta.scheduler,
                is_partition,
                iops_history: iops_hist,
                throughput_history: tp_hist,
                util_history: util_hist,
            });
        }

        // Store previous counters
        self.prev_counters.clear();
        for dev in &new_devices {
            self.prev_counters
                .insert(dev.name.clone(), dev.counters.clone());
        }

        // Sort: disk first, then dm, then loop/ram/other. Partitions after their parent.
        new_devices.sort_by(|a, b| {
            let type_order = |d: &BlockDevice| -> u8 {
                match d.dev_type {
                    DeviceType::Disk if !d.is_partition => 0,
                    DeviceType::Disk => 1, // partition
                    DeviceType::DeviceMapper => 2,
                    DeviceType::Loop => 3,
                    DeviceType::Ram => 4,
                    DeviceType::Other => 5,
                }
            };
            type_order(a).cmp(&type_order(b)).then(a.name.cmp(&b.name))
        });

        self.devices = new_devices;
        self.total_r_iops = total_r_iops;
        self.total_w_iops = total_w_iops;
        self.total_r_bytes_per_sec = total_r_bytes;
        self.total_w_bytes_per_sec = total_w_bytes;

        Ok(())
    }

    // ---- /proc/{pid}/io ----

    fn collect_proc_io(&mut self) {
        self.scan_proc_io(None);
    }

    /// Device metadata (model / size / scheduler) from a TTL cache.
    ///
    /// These come from `/sys/block/{dev}/...` and are read ~3 files per device;
    /// on a host with a few hundred block devices that dwarfs the cost of
    /// parsing /proc/diskstats itself.
    fn device_meta(&mut self, name: &str) -> DeviceMeta {
        if self.device_meta_ts.elapsed() >= DEVICE_META_TTL {
            self.device_meta.clear();
            self.device_meta_ts = Instant::now();
        }
        if let Some(meta) = self.device_meta.get(name) {
            return meta.clone();
        }
        let meta = DeviceMeta {
            model: read_device_model(name),
            size_bytes: read_device_size(name),
            scheduler: read_scheduler(name),
        };
        self.device_meta.insert(name.to_string(), meta.clone());
        meta
    }

    /// Cooperative version of collect_proc_io: yields CPU every 100 PIDs
    /// to avoid monopolizing CPU in daemon mode.
    fn collect_proc_io_cooperative(&mut self, yield_fn: &mut dyn FnMut()) {
        self.scan_proc_io(Some(yield_fn));
    }

    /// Scan `/proc/{pid}/io` for every process and keep the top
    /// [`MAX_PROC_IO_ROWS`] by IO rate.
    ///
    /// Two things dominate the cost on a busy host (measured ~75 ms/tick for
    /// ~3000 processes before this rewrite):
    ///   * per-PID allocations — `format!` for the path plus `to_string()` for
    ///     the content. Both are gone: the path is written into a reusable
    ///     stack buffer and the content is parsed in place;
    ///   * `comm` / `user` lookups for every IO-active process. They are now
    ///     read **after** truncation, so at most `MAX_PROC_IO_ROWS × 2` extra
    ///     /proc reads per tick.
    fn scan_proc_io(&mut self, mut yield_fn: Option<&mut dyn FnMut()>) {
        let pids = self.proc_scanner.scan_pids();
        let dt = self.elapsed_secs;

        let mut new_prev: HashMap<u32, (u64, u64, u64, u64)> = HashMap::with_capacity(pids.len());
        let mut candidates: Vec<ProcIoCandidate> = Vec::new();
        let mut path_buf = [0u8; 32];
        let mut io_buf = [0u8; 512];

        for (idx, pid) in pids.iter().enumerate() {
            let pid = *pid;

            // Yield CPU every 100 PIDs (daemon mode)
            if idx > 0
                && idx % 100 == 0
                && let Some(f) = yield_fn.as_mut()
            {
                f();
            }

            // Read /proc/{pid}/io using openat + pread
            let rel_path = build_proc_io_path(&mut path_buf, pid);
            let (read_bytes, write_bytes, syscr, syscw) =
                match self.proc_scanner.pread_relative_str(rel_path, &mut io_buf) {
                    Ok(content) => parse_proc_io(content),
                    Err(_) => continue, // Permission denied or process exited
                };

            // Compute rates
            let (rb_rate, wb_rate, sr_rate, sw_rate) =
                if let Some(&(prev_rb, prev_wb, prev_sr, prev_sw)) = self.prev_proc_io.get(&pid) {
                    (
                        delta(read_bytes, prev_rb) as f64 / dt,
                        delta(write_bytes, prev_wb) as f64 / dt,
                        delta(syscr, prev_sr) as f64 / dt,
                        delta(syscw, prev_sw) as f64 / dt,
                    )
                } else {
                    (0.0, 0.0, 0.0, 0.0)
                };

            new_prev.insert(pid, (read_bytes, write_bytes, syscr, syscw));

            // Only include processes with non-zero IO
            if read_bytes == 0 && write_bytes == 0 {
                continue;
            }

            candidates.push(ProcIoCandidate {
                pid,
                read_bytes,
                write_bytes,
                rb_rate,
                wb_rate,
                sr_rate,
                sw_rate,
            });
        }

        // Sort by total IO rate descending, truncate, and only then pay for
        // the comm/user lookups.
        candidates.sort_by(|a, b| {
            (b.rb_rate + b.wb_rate)
                .partial_cmp(&(a.rb_rate + a.wb_rate))
                .unwrap_or(std::cmp::Ordering::Equal)
        });
        candidates.truncate(MAX_PROC_IO_ROWS);

        let mut new_proc_ios: Vec<ProcessIo> = Vec::with_capacity(candidates.len());
        for c in candidates {
            new_proc_ios.push(ProcessIo {
                pid: c.pid,
                comm: read_proc_comm(c.pid),
                user: read_proc_user(c.pid),
                read_bytes: c.read_bytes,
                write_bytes: c.write_bytes,
                read_bytes_per_sec: c.rb_rate,
                write_bytes_per_sec: c.wb_rate,
                syscr_per_sec: c.sr_rate,
                syscw_per_sec: c.sw_rate,
            });
        }

        self.proc_ios = new_proc_ios;
        self.prev_proc_io = new_prev;
    }
}

// ============================================================================
// Utility functions
// ============================================================================

/// A process with non-zero IO, before the comm/user lookups.
struct ProcIoCandidate {
    pid: u32,
    read_bytes: u64,
    write_bytes: u64,
    rb_rate: f64,
    wb_rate: f64,
    sr_rate: f64,
    sw_rate: f64,
}

/// Write the null-terminated relative path `"<pid>/io\0"` into a reusable
/// buffer. Avoids a `format!` allocation per process (~3000 per tick).
#[inline]
fn build_proc_io_path(buf: &mut [u8; 32], pid: u32) -> &[u8] {
    let mut digits = [0u8; 10];
    let mut n = 0;
    let mut v = pid;
    loop {
        digits[n] = b'0' + (v % 10) as u8;
        n += 1;
        v /= 10;
        if v == 0 {
            break;
        }
    }
    let mut len = 0;
    while n > 0 {
        n -= 1;
        buf[len] = digits[n];
        len += 1;
    }
    buf[len..len + 4].copy_from_slice(b"/io\0");
    len += 4;
    &buf[..len]
}

/// Parse `/proc/{pid}/io` into `(read_bytes, write_bytes, syscr, syscw)`
/// without allocating.
#[inline]
fn parse_proc_io(content: &str) -> (u64, u64, u64, u64) {
    let mut read_bytes = 0;
    let mut write_bytes = 0;
    let mut syscr = 0;
    let mut syscw = 0;

    for line in content.split('\n') {
        let Some((key, val)) = line.split_once(':') else {
            continue;
        };
        let v = parse_u64_fast(val.trim());
        match key.trim() {
            "read_bytes" => read_bytes = v,
            "write_bytes" => write_bytes = v,
            "syscr" => syscr = v,
            "syscw" => syscw = v,
            _ => {}
        }
    }

    (read_bytes, write_bytes, syscr, syscw)
}

#[inline]
fn delta(cur: u64, prev: u64) -> u64 {
    cur.saturating_sub(prev)
}

#[inline]
fn parse_field(f: Option<&&str>) -> u64 {
    f.and_then(|s| s.parse().ok()).unwrap_or(0)
}

fn push_history(hist: &mut VecDeque<f64>, val: f64) {
    if hist.len() >= HISTORY_LEN {
        hist.pop_front();
    }
    hist.push_back(val);
}

/// Compute derived metrics from delta counters
fn compute_derived(cur: &DiskRawCounters, prev: &DiskRawCounters, dt: f64) -> DiskDerivedMetrics {
    let dr_ios = delta(cur.read_ios, prev.read_ios);
    let dw_ios = delta(cur.write_ios, prev.write_ios);
    let dr_sectors = delta(cur.read_sectors, prev.read_sectors);
    let dw_sectors = delta(cur.write_sectors, prev.write_sectors);
    let dr_ticks = delta(cur.read_ticks, prev.read_ticks);
    let dw_ticks = delta(cur.write_ticks, prev.write_ticks);
    let dr_merges = delta(cur.read_merges, prev.read_merges);
    let dw_merges = delta(cur.write_merges, prev.write_merges);
    let d_io_ticks = delta(cur.io_ticks, prev.io_ticks);
    let d_time_in_queue = delta(cur.time_in_queue, prev.time_in_queue);
    let dd_ios = delta(cur.discard_ios, prev.discard_ios);
    let df_ios = delta(cur.flush_ios, prev.flush_ios);

    let total_ios = dr_ios + dw_ios;

    DiskDerivedMetrics {
        r_per_sec: dr_ios as f64 / dt,
        w_per_sec: dw_ios as f64 / dt,
        r_bytes_per_sec: (dr_sectors * SECTOR_SIZE) as f64 / dt,
        w_bytes_per_sec: (dw_sectors * SECTOR_SIZE) as f64 / dt,
        rrqm_per_sec: dr_merges as f64 / dt,
        wrqm_per_sec: dw_merges as f64 / dt,
        r_await: if dr_ios > 0 {
            dr_ticks as f64 / dr_ios as f64
        } else {
            0.0
        },
        w_await: if dw_ios > 0 {
            dw_ticks as f64 / dw_ios as f64
        } else {
            0.0
        },
        aqu_sz: d_time_in_queue as f64 / dt / 1000.0,
        util_pct: (d_io_ticks as f64 / dt / 1000.0 * 100.0).min(100.0),
        avg_rq_sz: if total_ios > 0 {
            (dr_sectors + dw_sectors) as f64 / total_ios as f64
        } else {
            0.0
        },
        d_per_sec: dd_ios as f64 / dt,
        f_per_sec: df_ios as f64 / dt,
    }
}

/// Detect device type from name
fn detect_device_type(name: &str) -> DeviceType {
    if name.starts_with("sd")
        || name.starts_with("hd")
        || name.starts_with("nvme")
        || name.starts_with("vd")
        || name.starts_with("xvd")
        || name.starts_with("dasd")
    {
        DeviceType::Disk
    } else if name.starts_with("dm-") {
        DeviceType::DeviceMapper
    } else if name.starts_with("loop") {
        DeviceType::Loop
    } else if name.starts_with("ram") {
        DeviceType::Ram
    } else {
        DeviceType::Other
    }
}

/// Check if a device is a partition (e.g., sda1, nvme0n1p1)
fn is_partition_device(name: &str, _major: u32, _minor: u32) -> bool {
    // dm-* are never partitions
    if name.starts_with("dm-") || name.starts_with("loop") || name.starts_with("ram") {
        return false;
    }
    // nvme: partitions end with pN
    if name.starts_with("nvme") {
        // nvme0n1 is disk, nvme0n1p1 is partition
        if let Some(idx) = name.rfind('p') {
            // Check if there are digits after the 'p' and also digits before it (namespace)
            if idx > 4 && name[idx + 1..].chars().all(|c| c.is_ascii_digit()) {
                // Ensure the char before p is a digit (part of n1, not the device prefix)
                if name.as_bytes()[idx - 1].is_ascii_digit() {
                    return true;
                }
            }
        }
        return false;
    }
    // sd/hd/vd/xvd: partitions end with digit(s)
    if name.starts_with("sd")
        || name.starts_with("hd")
        || name.starts_with("vd")
        || name.starts_with("xvd")
    {
        // sda is disk, sda1 is partition
        // Check if last char is digit but the one before is alpha
        let bytes = name.as_bytes();
        if bytes.len() > 2 {
            let last = bytes[bytes.len() - 1];
            if last.is_ascii_digit() {
                // Find where the digit suffix starts
                let mut alpha_end = bytes.len();
                for i in (0..bytes.len()).rev() {
                    if !bytes[i].is_ascii_digit() {
                        alpha_end = i + 1;
                        break;
                    }
                }
                // If there are letters before the digits, it's a partition
                if alpha_end > 2 && alpha_end < bytes.len() {
                    return true;
                }
            }
        }
        return false;
    }
    // For other devices, use minor number heuristic (partitions typically have minor > 0)
    // but this is unreliable; default to false
    false
}

/// Read device model string using ZeroCopyReader
fn read_device_model(name: &str) -> String {
    thread_local! {
        static READER: std::cell::RefCell<ZeroCopyReader> = std::cell::RefCell::new(ZeroCopyReader::new());
    }
    READER.with(|r| {
        let mut reader = r.borrow_mut();
        // Try /sys/block/{name}/device/model first
        let model_path = format!("/sys/block/{}/device/model", name);
        if let Ok(model) = reader.read_file(&model_path) {
            return model.trim().to_string();
        }
        // For dm-* devices, try the dm name
        if name.starts_with("dm-") {
            let dm_name_path = format!("/sys/block/{}/dm/name", name);
            if let Ok(dm_name) = reader.read_file(&dm_name_path) {
                return dm_name.trim().to_string();
            }
        }
        String::new()
    })
}

/// Read device size in bytes from sysfs using ZeroCopyReader
fn read_device_size(name: &str) -> u64 {
    thread_local! {
        static READER: std::cell::RefCell<ZeroCopyReader> = std::cell::RefCell::new(ZeroCopyReader::new());
    }
    READER.with(|r| {
        let path = format!("/sys/block/{}/size", name);
        r.borrow_mut().read_u64(&path).unwrap_or(0) * SECTOR_SIZE
    })
}

/// Read IO scheduler using ZeroCopyReader
fn read_scheduler(name: &str) -> String {
    thread_local! {
        static READER: std::cell::RefCell<ZeroCopyReader> = std::cell::RefCell::new(ZeroCopyReader::new());
    }
    READER.with(|r| {
        let path = format!("/sys/block/{}/queue/scheduler", name);
        if let Ok(content) = r.borrow_mut().read_file(&path) {
            // Format: "noop deadline [cfq]" - the active one is in brackets
            let content = content.trim();
            if let Some(start) = content.find('[')
                && let Some(end) = content.find(']')
            {
                return content[start + 1..end].to_string();
            }
            return content.to_string();
        }
        String::new()
    })
}

/// Read process comm (short name) using centralized procfs API
fn read_proc_comm(pid: u32) -> String {
    crate::collector::procfs::read_proc_pid_comm(pid).unwrap_or_else(|| "?".to_string())
}

/// Read process user name from UID using centralized procfs API
fn read_proc_user(pid: u32) -> String {
    let status = crate::collector::procfs::read_proc_pid_status(pid);
    match status.uid {
        Some(uid) => crate::collector::procfs::uid_to_username(uid),
        None => "?".to_string(),
    }
}

// uid_to_username is now provided by crate::collector::procfs::uid_to_username

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn proc_io_path_is_built_without_allocating() {
        let mut buf = [0u8; 32];
        // Same buffer reused for a second pid: the old digits must not leak.
        assert_eq!(build_proc_io_path(&mut buf, 1234), b"1234/io\0");
        assert_eq!(build_proc_io_path(&mut buf, 7), b"7/io\0");
    }

    #[test]
    fn proc_io_parser_picks_the_four_counters() {
        let content = "\
rchar: 111
wchar: 222
syscr: 3
syscw: 4
read_bytes: 4096
write_bytes: 8192
cancelled_write_bytes: 0
";
        assert_eq!(parse_proc_io(content), (4096, 8192, 3, 4));
        // Missing keys stay zero instead of panicking.
        assert_eq!(parse_proc_io(""), (0, 0, 0, 0));
    }

    #[test]
    fn device_type_classification() {
        assert_eq!(detect_device_type("sda"), DeviceType::Disk);
        assert_eq!(detect_device_type("nvme0n1"), DeviceType::Disk);
        assert_eq!(detect_device_type("vda"), DeviceType::Disk);
        assert_eq!(detect_device_type("dm-0"), DeviceType::DeviceMapper);
        assert_eq!(detect_device_type("loop3"), DeviceType::Loop);
        assert_eq!(detect_device_type("ram0"), DeviceType::Ram);
        assert_eq!(detect_device_type("md0"), DeviceType::Other);
    }

    #[test]
    fn partition_detection_sd_and_nvme() {
        assert!(!is_partition_device("sda", 8, 0));
        assert!(is_partition_device("sda1", 8, 1));
        assert!(is_partition_device("sda15", 8, 15));
        // nvme: namespace device is not a partition; pN suffix is.
        assert!(!is_partition_device("nvme0n1", 259, 0));
        assert!(is_partition_device("nvme0n1p1", 259, 1));
        // dm/loop/ram are never partitions.
        assert!(!is_partition_device("dm-0", 253, 0));
        assert!(!is_partition_device("loop0", 7, 0));
    }

    #[test]
    fn derived_metrics_basic_rates_and_latency() {
        let prev = DiskRawCounters::default();
        let cur = DiskRawCounters {
            read_ios: 10,
            write_ios: 5,
            read_sectors: 80,
            write_sectors: 40,
            read_ticks: 20,  // await = 20/10 = 2.0 ms
            write_ticks: 15, // await = 15/5  = 3.0 ms
            io_ticks: 500,
            time_in_queue: 2000,
            ..Default::default()
        };
        let m = compute_derived(&cur, &prev, 1.0);
        assert_eq!(m.r_per_sec, 10.0);
        assert_eq!(m.w_per_sec, 5.0);
        assert_eq!(m.r_bytes_per_sec, 80.0 * SECTOR_SIZE as f64);
        assert_eq!(m.w_bytes_per_sec, 40.0 * SECTOR_SIZE as f64);
        assert!((m.r_await - 2.0).abs() < 1e-9);
        assert!((m.w_await - 3.0).abs() < 1e-9);
        // util = io_ticks/dt/1000*100 = 500/1000*100 = 50%
        assert!((m.util_pct - 50.0).abs() < 1e-9);
        // aqu_sz = time_in_queue/dt/1000 = 2.0
        assert!((m.aqu_sz - 2.0).abs() < 1e-9);
        // avg_rq_sz = (80+40)/(10+5) = 8.0
        assert!((m.avg_rq_sz - 8.0).abs() < 1e-9);
    }

    #[test]
    fn derived_util_is_capped_at_100() {
        let prev = DiskRawCounters::default();
        let cur = DiskRawCounters {
            io_ticks: 2000, // 2000/1000*100 = 200% → clamp to 100
            ..Default::default()
        };
        let m = compute_derived(&cur, &prev, 1.0);
        assert!((m.util_pct - 100.0).abs() < 1e-9);
    }

    #[test]
    fn derived_zero_when_no_ios() {
        let prev = DiskRawCounters::default();
        let cur = DiskRawCounters::default();
        let m = compute_derived(&cur, &prev, 1.0);
        assert_eq!(m.r_await, 0.0);
        assert_eq!(m.w_await, 0.0);
        assert_eq!(m.avg_rq_sz, 0.0);
    }
}
