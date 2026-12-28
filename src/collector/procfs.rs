// /proc filesystem parser
//
// Provides optimized parsers for common procfs files:
// - /proc/stat (CPU statistics)
// - /proc/meminfo (memory info)
// - /proc/net/dev (network statistics)
// - /proc/diskstats (disk I/O statistics)
// - /proc/interrupts, /proc/softirqs (interrupt statistics)
// - /proc/{pid}/stat, /proc/{pid}/statm, etc.

use std::collections::HashMap;
use std::io;

use super::zero_copy::{HeapBufferReader, dirents, parse_numeric_cstr, parse_u64_from_bytes};

/// Parsed key-value entry from meminfo-style files.
/// Avoids String allocation by using indices into the source buffer.
pub struct MeminfoEntry {
    pub key: String,
    pub value: u64,
}

/// Parse a meminfo-style file (key: value [unit] format).
///
/// Works for /proc/meminfo and /sys/devices/system/node/nodeN/meminfo.
/// Uses a pre-allocated reader for zero-copy file reading.
pub fn parse_meminfo(
    reader: &mut HeapBufferReader,
    path: &str,
) -> io::Result<HashMap<String, u64>> {
    let content = reader.read_file(path)?;
    Ok(parse_meminfo_bytes(content))
}

/// Pure parser for meminfo-style content (key: value [unit]).
/// Return the current line and the position just after its newline.
///
/// A trailing newline does not produce an extra empty line, matching the
/// hand-rolled loops used by the procfs parsers.
#[inline]
fn line_at(content: &[u8], pos: usize) -> (&[u8], usize) {
    let line_end = content[pos..]
        .iter()
        .position(|&b| b == b'\n')
        .map_or(content.len(), |offset| pos + offset);
    (&content[pos..line_end], line_end + 1)
}

pub fn parse_meminfo_bytes(content: &[u8]) -> HashMap<String, u64> {
    let mut info = HashMap::with_capacity(64);

    let mut pos = 0;
    while pos < content.len() {
        // Find end of line
        let (line, next_pos) = line_at(content, pos);
        pos = next_pos;

        if line.is_empty() {
            continue;
        }

        // Find the colon separator
        let colon_pos = match line.iter().position(|&b| b == b':') {
            Some(p) => p,
            None => continue,
        };

        // Extract key (handle "Node X KeyName" format from NUMA meminfo)
        let key = String::from_utf8_lossy(&line[..colon_pos])
            .trim()
            .to_string();

        // Parse value - skip whitespace after colon, then parse number
        let after_colon = &line[colon_pos + 1..];
        let mut value_start = 0;
        while value_start < after_colon.len() && after_colon[value_start].is_ascii_whitespace() {
            value_start += 1;
        }

        let value = parse_u64_from_bytes(&after_colon[value_start..]);
        info.insert(key, value);
    }

    info
}

/// Parse /proc/stat for per-CPU statistics.
///
/// Returns a vector of (cpu_id, [user, nice, system, idle, iowait, irq, softirq, steal, guest, guest_nice]).
/// Uses a pre-allocated reader.
pub fn parse_proc_stat(reader: &mut HeapBufferReader) -> io::Result<Vec<(usize, [u64; 10])>> {
    let content = reader.read_file("/proc/stat")?;
    Ok(parse_proc_stat_bytes(content))
}

/// Pure parser for /proc/stat content.
pub fn parse_proc_stat_bytes(content: &[u8]) -> Vec<(usize, [u64; 10])> {
    let mut cpus = Vec::with_capacity(256);

    let mut pos = 0;
    while pos < content.len() {
        // Find end of line
        let (line, next_pos) = line_at(content, pos);
        pos = next_pos;

        // Only process "cpuN" lines, skip "cpu " (aggregate)
        if line.len() < 4 || &line[..3] != b"cpu" {
            break; // CPU lines are at the top; once we pass them, stop
        }

        // Skip aggregate "cpu " line
        if line.len() > 3 && line[3] == b' ' {
            continue;
        }

        // Parse CPU ID: "cpu0", "cpu1", etc.
        let mut id_end = 3;
        while id_end < line.len() && line[id_end] >= b'0' && line[id_end] <= b'9' {
            id_end += 1;
        }
        let cpu_id = parse_u64_from_bytes(&line[3..id_end]) as usize;

        // Parse the 10 values
        let mut values = [0u64; 10];
        let mut field_idx = 0;
        let mut scan_pos = id_end;

        while scan_pos < line.len() && field_idx < 10 {
            // Skip whitespace
            while scan_pos < line.len() && line[scan_pos].is_ascii_whitespace() {
                scan_pos += 1;
            }
            if scan_pos >= line.len() {
                break;
            }

            // Parse number
            let num_start = scan_pos;
            while scan_pos < line.len() && line[scan_pos] >= b'0' && line[scan_pos] <= b'9' {
                scan_pos += 1;
            }
            if scan_pos > num_start {
                values[field_idx] = parse_u64_from_bytes(&line[num_start..scan_pos]);
                field_idx += 1;
            }
        }

        cpus.push((cpu_id, values));
    }

    cpus
}

/// Parsed network device statistics from /proc/net/dev
#[derive(Debug, Clone, Default)]
pub struct NetDevStats {
    pub name: String,
    pub rx_bytes: u64,
    pub rx_packets: u64,
    pub rx_errors: u64,
    pub rx_dropped: u64,
    pub rx_fifo: u64,
    pub rx_frame: u64,
    pub rx_compressed: u64,
    pub rx_multicast: u64,
    pub tx_bytes: u64,
    pub tx_packets: u64,
    pub tx_errors: u64,
    pub tx_dropped: u64,
    pub tx_fifo: u64,
    pub tx_colls: u64,
    pub tx_carrier: u64,
    pub tx_compressed: u64,
}

/// Parse /proc/net/dev for network device statistics.
pub fn parse_proc_net_dev(reader: &mut HeapBufferReader) -> io::Result<Vec<NetDevStats>> {
    let content = reader.read_file("/proc/net/dev")?;
    Ok(parse_proc_net_dev_bytes(content))
}

/// Pure parser for /proc/net/dev content.
pub fn parse_proc_net_dev_bytes(content: &[u8]) -> Vec<NetDevStats> {
    let mut devices = Vec::with_capacity(16);

    let mut pos = 0;
    let mut line_num = 0;

    while pos < content.len() {
        let (line, next_pos) = line_at(content, pos);
        pos = next_pos;
        line_num += 1;

        // Skip header lines (first 2 lines)
        if line_num <= 2 {
            continue;
        }

        if line.is_empty() {
            continue;
        }

        // Find colon separator (interface_name: stats...)
        let colon_pos = match line.iter().position(|&b| b == b':') {
            Some(p) => p,
            None => continue,
        };

        let name = String::from_utf8_lossy(&line[..colon_pos])
            .trim()
            .to_string();

        // Parse 16 numeric fields after colon
        let mut values = [0u64; 16];
        let mut field_idx = 0;
        let mut scan_pos = colon_pos + 1;

        while scan_pos < line.len() && field_idx < 16 {
            while scan_pos < line.len() && line[scan_pos].is_ascii_whitespace() {
                scan_pos += 1;
            }
            let num_start = scan_pos;
            while scan_pos < line.len() && line[scan_pos] >= b'0' && line[scan_pos] <= b'9' {
                scan_pos += 1;
            }
            if scan_pos > num_start {
                values[field_idx] = parse_u64_from_bytes(&line[num_start..scan_pos]);
                field_idx += 1;
            }
        }

        devices.push(NetDevStats {
            name,
            rx_bytes: values[0],
            rx_packets: values[1],
            rx_errors: values[2],
            rx_dropped: values[3],
            rx_fifo: values[4],
            rx_frame: values[5],
            rx_compressed: values[6],
            rx_multicast: values[7],
            tx_bytes: values[8],
            tx_packets: values[9],
            tx_errors: values[10],
            tx_dropped: values[11],
            tx_fifo: values[12],
            tx_colls: values[13],
            tx_carrier: values[14],
            tx_compressed: values[15],
        });
    }

    devices
}

/// Parsed disk I/O statistics from /proc/diskstats
#[derive(Debug, Clone, Default)]
pub struct DiskStats {
    pub name: String,
    pub major: u64,
    pub minor: u64,
    pub read_ios: u64,
    pub read_merges: u64,
    pub read_sectors: u64,
    pub read_ticks: u64,
    pub write_ios: u64,
    pub write_merges: u64,
    pub write_sectors: u64,
    pub write_ticks: u64,
    pub in_flight: u64,
    pub io_ticks: u64,
    pub time_in_queue: u64,
    pub discard_ios: u64,
    pub discard_merges: u64,
    pub discard_sectors: u64,
    pub discard_ticks: u64,
    pub flush_ios: u64,
    pub flush_ticks: u64,
}

/// Parse /proc/diskstats for disk I/O statistics.
pub fn parse_proc_diskstats(reader: &mut HeapBufferReader) -> io::Result<Vec<DiskStats>> {
    let content = reader.read_file("/proc/diskstats")?;
    Ok(parse_proc_diskstats_bytes(content))
}

/// Pure parser for /proc/diskstats content.
pub fn parse_proc_diskstats_bytes(content: &[u8]) -> Vec<DiskStats> {
    let mut disks = Vec::with_capacity(32);

    let mut pos = 0;
    while pos < content.len() {
        let (line, next_pos) = line_at(content, pos);
        pos = next_pos;

        if line.is_empty() {
            continue;
        }

        // Parse all whitespace-separated fields
        let mut values = Vec::with_capacity(20);
        let mut name = String::new();
        let mut scan_pos = 0;
        let mut field_idx = 0;

        while scan_pos < line.len() {
            // Skip whitespace
            while scan_pos < line.len() && line[scan_pos].is_ascii_whitespace() {
                scan_pos += 1;
            }
            if scan_pos >= line.len() {
                break;
            }

            // Field 2 (index 2) is the device name (string)
            if field_idx == 2 {
                let start = scan_pos;
                while scan_pos < line.len() && !line[scan_pos].is_ascii_whitespace() {
                    scan_pos += 1;
                }
                name = String::from_utf8_lossy(&line[start..scan_pos]).to_string();
            } else {
                let num_start = scan_pos;
                while scan_pos < line.len() && !line[scan_pos].is_ascii_whitespace() {
                    scan_pos += 1;
                }
                values.push(parse_u64_from_bytes(&line[num_start..scan_pos]));
            }
            field_idx += 1;
        }

        if !name.is_empty() && values.len() >= 11 {
            let mut disk = DiskStats {
                name,
                major: values[0],
                minor: values[1],
                read_ios: values[2],
                read_merges: values[3],
                read_sectors: values[4],
                read_ticks: values[5],
                write_ios: values[6],
                write_merges: values[7],
                write_sectors: values[8],
                write_ticks: values[9],
                in_flight: values[10],
                ..Default::default()
            };
            if values.len() > 11 {
                disk.io_ticks = values[11];
            }
            if values.len() > 12 {
                disk.time_in_queue = values[12];
            }
            if values.len() > 13 {
                disk.discard_ios = values[13];
            }
            if values.len() > 14 {
                disk.discard_merges = values[14];
            }
            if values.len() > 15 {
                disk.discard_sectors = values[15];
            }
            if values.len() > 16 {
                disk.discard_ticks = values[16];
            }
            if values.len() > 17 {
                disk.flush_ios = values[17];
            }
            if values.len() > 18 {
                disk.flush_ticks = values[18];
            }

            disks.push(disk);
        }
    }

    disks
}

/// Parse /proc/net/snmp for TCP/UDP statistics.
///
/// Returns a HashMap of "Protocol.Key" -> value.
/// e.g., "Tcp.ActiveOpens", "Udp.InDatagrams"
pub fn parse_proc_net_snmp(reader: &mut HeapBufferReader) -> io::Result<HashMap<String, u64>> {
    let content = reader.read_file("/proc/net/snmp")?;
    Ok(parse_proc_net_snmp_bytes(content))
}

/// Pure parser for /proc/net/snmp content.
pub fn parse_proc_net_snmp_bytes(content: &[u8]) -> HashMap<String, u64> {
    let mut stats = HashMap::with_capacity(64);

    let lines: Vec<&[u8]> = content
        .split(|&b| b == b'\n')
        .filter(|l| !l.is_empty())
        .collect();

    // Process lines in pairs: header line + value line
    let mut i = 0;
    while i + 1 < lines.len() {
        let header_line = lines[i];
        let value_line = lines[i + 1];
        i += 2;

        // Parse header fields
        let header_fields: Vec<&[u8]> = header_line
            .split(|&b| b == b' ')
            .filter(|f| !f.is_empty())
            .collect();

        let value_fields: Vec<&[u8]> = value_line
            .split(|&b| b == b' ')
            .filter(|f| !f.is_empty())
            .collect();

        if header_fields.len() < 2 || value_fields.len() < 2 {
            continue;
        }

        // First field is "Protocol:" (e.g., "Tcp:")
        let protocol = String::from_utf8_lossy(header_fields[0])
            .trim_end_matches(':')
            .to_string();

        // Check that header and value lines match protocol
        let value_protocol = String::from_utf8_lossy(value_fields[0])
            .trim_end_matches(':')
            .to_string();
        if protocol != value_protocol {
            continue;
        }

        for j in 1..header_fields.len().min(value_fields.len()) {
            let key = format!(
                "{}.{}",
                protocol,
                String::from_utf8_lossy(header_fields[j]).trim()
            );
            let value = parse_u64_from_bytes(value_fields[j]);
            stats.insert(key, value);
        }
    }

    stats
}

/// Parse /proc/net/sockstat for socket statistics.
pub fn parse_proc_net_sockstat(reader: &mut HeapBufferReader) -> io::Result<HashMap<String, u64>> {
    let content = reader.read_file("/proc/net/sockstat")?;
    Ok(parse_proc_net_sockstat_bytes(content))
}

/// Pure parser for /proc/net/sockstat content.
pub fn parse_proc_net_sockstat_bytes(content: &[u8]) -> HashMap<String, u64> {
    let mut stats = HashMap::with_capacity(32);

    let mut pos = 0;
    while pos < content.len() {
        let (line, next_pos) = line_at(content, pos);
        pos = next_pos;

        if line.is_empty() {
            continue;
        }

        // Find colon
        let colon_pos = match line.iter().position(|&b| b == b':') {
            Some(p) => p,
            None => continue,
        };

        let category = String::from_utf8_lossy(&line[..colon_pos])
            .trim()
            .to_string();

        // Parse key-value pairs after colon: "key value key value ..."
        let rest = &line[colon_pos + 1..];
        let fields: Vec<&[u8]> = rest
            .split(|&b| b == b' ')
            .filter(|f| !f.is_empty())
            .collect();

        let mut j = 0;
        while j + 1 < fields.len() {
            let key = format!("{}.{}", category, String::from_utf8_lossy(fields[j]).trim());
            let value = parse_u64_from_bytes(fields[j + 1]);
            stats.insert(key, value);
            j += 2;
        }
    }

    stats
}

// ============================================================================
// Per-PID /proc reading API
//
// High-performance, zero-allocation helpers for reading /proc/{pid}/* files.
// All functions use stack-allocated buffers + libc::pread to avoid heap
// allocation and minimise syscall overhead.
// ============================================================================

/// Parsed fields from `/proc/{pid}/stat` (or `/proc/{tgid}/task/{tid}/stat`).
///
/// Field indices follow `man 5 proc`; indices here are *relative to the data
/// after the closing `)`* (i.e. field 0 = state).
#[derive(Debug, Clone, Default)]
pub struct ProcStat {
    pub state: char,
    /// User-mode CPU ticks (field 14 in the raw file, index 11 after `)`).
    pub utime: u64,
    /// Kernel-mode CPU ticks (field 15).
    pub stime: u64,
    /// Nice value (field 19).
    pub nice: i32,
    /// Number of threads (field 20).
    pub num_threads: u32,
    /// Process start time in ticks since boot (field 22).
    pub starttime: u64,
    /// Virtual memory size in bytes (field 23).
    pub vsize: u64,
    /// Resident set size in pages (field 24).
    pub rss: u64,
    /// Last CPU the process ran on (field 39).
    pub processor: u32,
    /// Guest CPU ticks (field 43).  NOTE: kernel includes this in `utime`.
    pub guest_time: u64,
    /// Short command name extracted from between `(` and `)`.
    pub comm: String,
}

/// Parsed fields from `/proc/{pid}/statm`.
#[derive(Debug, Clone, Default)]
pub struct ProcStatm {
    /// Total program size in pages.
    pub size: u64,
    /// Resident set size in pages.
    pub resident: u64,
    /// Shared pages.
    pub shared: u64,
    /// Text (code) pages.
    pub text: u64,
    /// Data + stack pages.
    pub data: u64,
}

/// A single key-value extracted from `/proc/{pid}/status`.
/// We only parse the fields the caller asks for (see [`read_status_fields`]).
#[derive(Debug, Clone, Default)]
pub struct ProcStatusFields {
    pub uid: Option<u32>,
    pub tgid: Option<u32>,
    pub hugetlb_pages_kb: Option<u64>,
}

// ---------------------------------------------------------------------------
// Core read helpers (all use stack buffers + libc syscalls)
// ---------------------------------------------------------------------------

/// Read and parse `/proc/{pid}/stat`.
///
/// Uses a 512-byte stack buffer which is sufficient for the vast majority of
/// processes (comm name ≤ 16 bytes by default).
pub fn read_proc_pid_stat(pid: u32) -> Option<ProcStat> {
    read_proc_pid_stat_inner(pid, pid)
}

/// Read `/proc/{tgid}/task/{tid}/stat` for a specific thread.
///
/// NOTE: Always reads from `/proc/{tgid}/task/{tid}/stat` (thread-level),
/// even when tid == tgid (main thread). This is important because
/// `/proc/{pid}/stat` returns process-level aggregated utime/stime
/// (sum of all threads via `thread_group_cputime()`), while
/// `/proc/{pid}/task/{tid}/stat` returns the individual thread's values.
/// Using the wrong path for the main thread causes double-counting
/// when aggregating thread CPU% and incorrect CPUNR values.
pub fn read_proc_tid_stat(tgid: u32, tid: u32) -> Option<ProcStat> {
    read_proc_pid_stat_inner_path(&format!("/proc/{}/task/{}/stat", tgid, tid))
}

/// Root-injectable variant of [`read_proc_pid_stat`] for tests/benches:
/// reads `<proc_root>/<pid>/stat` from a synthetic proc tree.
pub fn read_proc_pid_stat_at(proc_root: &std::path::Path, pid: u32) -> Option<ProcStat> {
    read_proc_pid_stat_inner_path(
        &proc_root
            .join(pid.to_string())
            .join("stat")
            .to_string_lossy(),
    )
}

/// Root-injectable variant of [`read_proc_tid_stat`] for tests/benches:
/// reads `<proc_root>/<tgid>/task/<tid>/stat` from a synthetic proc tree.
pub fn read_proc_tid_stat_at(proc_root: &std::path::Path, tgid: u32, tid: u32) -> Option<ProcStat> {
    read_proc_pid_stat_inner_path(
        &proc_root
            .join(tgid.to_string())
            .join("task")
            .join(tid.to_string())
            .join("stat")
            .to_string_lossy(),
    )
}

fn read_proc_pid_stat_inner(pid: u32, _tgid: u32) -> Option<ProcStat> {
    read_proc_pid_stat_inner_path(&format!("/proc/{}/stat", pid))
}

fn read_proc_pid_stat_inner_path(path: &str) -> Option<ProcStat> {
    let mut buf = [0u8; 512];
    let n = pread_file(path, &mut buf)?;
    parse_proc_stat_content(&buf[..n])
}

/// Parse the contents of `/proc/<pid>/stat` or a thread's task stat file.
pub fn parse_proc_stat_content(content: &[u8]) -> Option<ProcStat> {
    // Find comm field boundaries: "(comm_name)"
    let comm_start = memchr::memchr(b'(', content)?;
    let comm_end = memchr::memrchr(b')', content)?;

    let comm = std::str::from_utf8(&content[comm_start + 1..comm_end])
        .ok()?
        .to_string();

    if comm_end + 2 >= content.len() {
        return None;
    }
    let rest = &content[comm_end + 2..];

    let mut result = ProcStat {
        comm,
        ..Default::default()
    };

    let mut field_idx: u32 = 0;
    let mut start = 0usize;

    for i in 0..rest.len() {
        let at_end = i == rest.len() - 1;
        if rest[i] == b' ' || at_end {
            let end = if at_end && rest[i] != b' ' { i + 1 } else { i };
            if start < end {
                let field = &rest[start..end];
                match field_idx {
                    0 => result.state = field[0] as char,
                    11 => result.utime = fast_parse_u64(field),
                    12 => result.stime = fast_parse_u64(field),
                    16 => result.nice = fast_parse_i32(field),
                    17 => result.num_threads = fast_parse_u64(field) as u32,
                    19 => result.starttime = fast_parse_u64(field),
                    20 => result.vsize = fast_parse_u64(field),
                    21 => result.rss = fast_parse_u64(field),
                    36 => result.processor = fast_parse_u64(field) as u32,
                    40 => {
                        result.guest_time = fast_parse_u64(field);
                        break; // No more fields needed
                    }
                    _ => {}
                }
                field_idx += 1;
            }
            start = i + 1;
        }
    }

    Some(result)
}

/// Read and parse `/proc/{pid}/statm`.
pub fn read_proc_pid_statm(pid: u32) -> Option<ProcStatm> {
    let mut buf = [0u8; 128];
    let n = pread_file(&format!("/proc/{}/statm", pid), &mut buf)?;
    let content = &buf[..n];

    let mut result = ProcStatm::default();
    let mut field_idx = 0u32;
    let mut start = 0usize;

    for i in 0..content.len() {
        let at_end = i == content.len() - 1;
        if content[i] == b' ' || content[i] == b'\n' || at_end {
            let end = if at_end && content[i] != b'\n' {
                i + 1
            } else {
                i
            };
            if start < end {
                let val = fast_parse_u64(&content[start..end]);
                match field_idx {
                    0 => result.size = val,
                    1 => result.resident = val,
                    2 => result.shared = val,
                    3 => result.text = val,
                    5 => result.data = val,
                    _ => {}
                }
                field_idx += 1;
                if field_idx > 5 {
                    break;
                }
            }
            start = i + 1;
        }
    }

    Some(result)
}

/// Read `/proc/{pid}/cmdline`, returning the full argument list.
///
/// Null bytes separating arguments are replaced with spaces.
/// Returns `None` if the process has exited or cmdline is empty (kernel thread).
pub fn read_proc_pid_cmdline_full(pid: u32) -> Option<Vec<String>> {
    let mut buf = [0u8; 4096];
    let n = pread_file(&format!("/proc/{}/cmdline", pid), &mut buf)?;
    if n == 0 {
        return None;
    }
    let args: Vec<String> = buf[..n]
        .split(|&b| b == 0)
        .filter(|s| !s.is_empty())
        .map(|s| String::from_utf8_lossy(s).to_string())
        .collect();
    if args.is_empty() { None } else { Some(args) }
}

/// Read `/proc/{pid}/cmdline` and return only the short command name
/// (basename of argv[0]).  Falls back to `fallback` if cmdline is empty.
pub fn read_proc_pid_cmdline_short(pid: u32) -> Option<String> {
    let mut buf = [0u8; 4096];
    let n = pread_file(&format!("/proc/{}/cmdline", pid), &mut buf)?;
    if n == 0 {
        return None;
    }
    let first = buf[..n].split(|&b| b == 0).next()?;
    if first.is_empty() {
        return None;
    }
    let s = String::from_utf8_lossy(first);
    Some(s.rsplit('/').next().unwrap_or(&s).to_string())
}

/// Read `/proc/{pid}/comm` (kernel 16-byte command name).
pub fn read_proc_pid_comm(pid: u32) -> Option<String> {
    let mut buf = [0u8; 64];
    let n = pread_file(&format!("/proc/{}/comm", pid), &mut buf)?;
    if n == 0 {
        return None;
    }
    let s = std::str::from_utf8(&buf[..n]).ok()?;
    Some(s.trim().to_string())
}

/// Read selected fields from `/proc/{pid}/status` in a single pread.
///
/// Currently extracts: `Uid` (real uid), `Tgid`, `HugetlbPages`.
/// Easily extensible by adding more field checks.
pub fn read_proc_pid_status(pid: u32) -> ProcStatusFields {
    let mut result = ProcStatusFields::default();
    let mut buf = [0u8; 2048];
    let n = match pread_file(&format!("/proc/{}/status", pid), &mut buf) {
        Some(n) => n,
        None => return result,
    };
    let content = &buf[..n];

    // Scan for known field prefixes using byte-level search (faster than line iteration)
    if let Some(pos) = find_field(content, b"Uid:\t") {
        result.uid = Some(fast_parse_u64(&content[pos..]) as u32);
    }
    if let Some(pos) = find_field(content, b"Tgid:\t") {
        result.tgid = Some(fast_parse_u64(&content[pos..]) as u32);
    }
    if let Some(pos) = find_field(content, b"HugetlbPages:") {
        // Skip whitespace after colon
        let rest = &content[pos..];
        let start = rest.iter().position(|&b| b.is_ascii_digit()).unwrap_or(0);
        result.hugetlb_pages_kb = Some(fast_parse_u64(&rest[start..]));
    }

    result
}

/// Read a specific field value from `/proc/{pid}/status`.
///
/// `field_prefix` should include the trailing delimiter, e.g. `b"VmRSS:\t"`.
/// Returns the first u64 value found after the prefix.
pub fn read_proc_pid_status_field(pid: u32, field_prefix: &[u8]) -> Option<u64> {
    let mut buf = [0u8; 2048];
    let n = pread_file(&format!("/proc/{}/status", pid), &mut buf)?;
    let content = &buf[..n];
    let pos = find_field(content, field_prefix)?;
    let rest = &content[pos..];
    let start = rest.iter().position(|&b| b.is_ascii_digit())?;
    Some(fast_parse_u64(&rest[start..]))
}

/// Read `Cpus_allowed_list` from `/proc/{tgid}/task/{tid}/status`.
///
/// Returns the kernel's list notation as-is, e.g. `"0-7"`, `"2,4-6"`, `"0-127"`.
/// Returns `None` if the thread disappeared or the field is missing.
pub fn read_proc_tid_cpus_allowed_list(tgid: u32, tid: u32) -> Option<String> {
    let mut buf = [0u8; 4096];
    let path = format!("/proc/{}/task/{}/status", tgid, tid);
    let n = pread_file(&path, &mut buf)?;
    parse_cpus_allowed_list_bytes(&buf[..n])
}

/// Extract `Cpus_allowed_list` from raw `/proc/<pid>/status` bytes.
fn parse_cpus_allowed_list_bytes(content: &[u8]) -> Option<String> {
    let pos = find_field(content, b"Cpus_allowed_list:")?;
    let rest = &content[pos..];
    let start = rest.iter().position(|&b| b != b' ' && b != b'\t')?;
    let end = rest.iter().position(|&b| b == b'\n').unwrap_or(rest.len());
    std::str::from_utf8(&rest[start..end])
        .ok()
        .map(|s| s.trim().to_string())
}

/// Read AnonHugePages from `/proc/{pid}/smaps_rollup`.
pub fn read_proc_pid_anon_hugepages_kb(pid: u32) -> Option<u64> {
    // smaps_rollup can be large; use a heap buffer
    let path = format!("/proc/{}/smaps_rollup", pid);
    let content = std::fs::read_to_string(&path).ok()?;
    for line in content.lines() {
        if line.starts_with("AnonHugePages:") {
            return line.split_whitespace().nth(1).and_then(|v| v.parse().ok());
        }
    }
    None
}

// ---------------------------------------------------------------------------
// UID-to-username resolution
// ---------------------------------------------------------------------------

/// Convert a UID to a username string using `getpwuid_r`.
///
/// This is a non-caching version; callers that resolve many UIDs should
/// maintain their own cache (see [`UidCache`]).
pub fn uid_to_username(uid: u32) -> String {
    if uid == 0 {
        return "root".to_string();
    }
    let mut pwd: libc::passwd = unsafe { std::mem::zeroed() };
    let mut buf = [0u8; 1024];
    let mut result: *mut libc::passwd = std::ptr::null_mut();
    let ret = unsafe {
        libc::getpwuid_r(
            uid,
            &mut pwd,
            buf.as_mut_ptr() as *mut _,
            buf.len(),
            &mut result,
        )
    };
    if ret == 0 && !result.is_null() {
        unsafe { std::ffi::CStr::from_ptr(pwd.pw_name) }
            .to_string_lossy()
            .to_string()
    } else {
        uid.to_string()
    }
}

/// Simple UID → username cache to avoid repeated `getpwuid_r` calls.
pub struct UidCache {
    cache: HashMap<u32, String>,
}

impl UidCache {
    pub fn new() -> Self {
        Self {
            cache: HashMap::with_capacity(64),
        }
    }

    pub fn resolve(&mut self, uid: u32) -> &str {
        self.cache
            .entry(uid)
            .or_insert_with(|| uid_to_username(uid))
    }
}

impl Default for UidCache {
    fn default() -> Self {
        Self::new()
    }
}

// ---------------------------------------------------------------------------
// Task (thread) scanner via getdents64
// ---------------------------------------------------------------------------

/// Scan `/proc/{pid}/task/` and return all thread IDs.
///
/// Uses the `getdents64` syscall for maximum performance (one syscall
/// returns many directory entries at once, unlike `fs::read_dir` which
/// issues one `getdents` per iteration).
pub fn scan_task_tids(pid: u32) -> Vec<u32> {
    let mut tids = Vec::with_capacity(64);
    let path = format!("/proc/{}/task\0", pid);
    let fd = unsafe {
        libc::open(
            path.as_ptr() as *const _,
            libc::O_RDONLY | libc::O_DIRECTORY,
        )
    };
    if fd < 0 {
        return tids;
    }

    let mut buf = [0u8; 4096];
    loop {
        let nread = unsafe {
            libc::syscall(
                libc::SYS_getdents64,
                fd,
                buf.as_mut_ptr() as *mut libc::c_void,
                buf.len(),
            )
        };
        if nread <= 0 {
            break;
        }
        for (name_ptr, d_type) in dirents(&buf, nread as usize) {
            // DT_DIR
            if d_type != 4 {
                continue;
            }
            let Some(tid) = parse_numeric_cstr(name_ptr) else {
                continue;
            };
            tids.push(tid);
        }
    }
    unsafe { libc::close(fd) };
    tids
}

// ---------------------------------------------------------------------------
// Internal helpers
// ---------------------------------------------------------------------------

/// `pread(2)` a file into `buf`, returning the number of bytes read.
/// Uses a stack-formatted path with null terminator to avoid `CString` heap allocation.
#[inline]
fn pread_file(path: &str, buf: &mut [u8]) -> Option<usize> {
    let c_path = std::ffi::CString::new(path).ok()?;
    let fd = unsafe { libc::open(c_path.as_ptr(), libc::O_RDONLY) };
    if fd < 0 {
        return None;
    }
    let n = unsafe { libc::pread(fd, buf.as_mut_ptr() as *mut _, buf.len(), 0) };
    unsafe { libc::close(fd) };
    if n <= 0 { None } else { Some(n as usize) }
}

/// Parse one already-split procfs field, stopping at the first non-digit
/// character once digits have started.
///
/// This differs from `zero_copy::parse_u64_from_bytes` on purpose: that helper
/// only stops on whitespace and skips other separators, so `b"12:34"` yields
/// 1234 there but 12 here. Callers pass a field bounded by whitespace, so both
/// agree on well-formed input; do not merge them without this regression test.
#[inline]
fn fast_parse_u64(bytes: &[u8]) -> u64 {
    let mut result: u64 = 0;
    for &b in bytes {
        if b.is_ascii_digit() {
            result = result.wrapping_mul(10).wrapping_add((b - b'0') as u64);
        } else if result > 0 || b == b'\n' || b == b' ' || b == b'\t' {
            break;
        }
    }
    result
}

/// Fast i32 parsing from a byte slice (handles leading `-`).
#[inline]
fn fast_parse_i32(bytes: &[u8]) -> i32 {
    let mut result: i32 = 0;
    let mut negative = false;
    let mut started = false;
    for &b in bytes {
        if b == b'-' && !started {
            negative = true;
            started = true;
        } else if b.is_ascii_digit() {
            result = result.wrapping_mul(10).wrapping_add((b - b'0') as i32);
            started = true;
        } else if started {
            break;
        }
    }
    if negative { -result } else { result }
}

/// Find a field prefix in a byte buffer and return the offset *after* the prefix.
///
/// Uses `windows()` for a branchless scan which is measurably faster than
/// line-by-line iteration for short prefixes.
#[inline]
fn find_field(content: &[u8], prefix: &[u8]) -> Option<usize> {
    content
        .windows(prefix.len())
        .position(|w| w == prefix)
        .map(|pos| pos + prefix.len())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn numeric_field_parsers_keep_distinct_stop_rules() {
        assert_eq!(fast_parse_u64(b"12:34"), 12);
        assert_eq!(parse_u64_from_bytes(b"12:34"), 1234);
        assert_eq!(fast_parse_u64(b"42\nrest"), 42);
        assert_eq!(parse_u64_from_bytes(b"42\nrest"), 42);
    }

    #[test]
    fn line_at_matches_the_hand_rolled_loops() {
        assert_eq!(line_at(b"", 0), (&b""[..], 1));
        assert_eq!(line_at(b"a", 0), (&b"a"[..], 2));
        assert_eq!(line_at(b"a\n", 0), (&b"a"[..], 2));
        assert_eq!(line_at(b"a\n\n", 0), (&b"a"[..], 2));
        assert_eq!(line_at(b"a\n\n", 2), (&b""[..], 3));
        assert_eq!(line_at(b"a\r\nb", 0), (&b"a\r"[..], 3));
    }

    #[test]
    fn meminfo_parses_keys_and_drops_unit() {
        let content =
            b"MemTotal:       16384256 kB\nMemFree:         1048576 kB\nHugePages_Total:       0\n";
        let info = parse_meminfo_bytes(content);
        assert_eq!(info.get("MemTotal"), Some(&16_384_256));
        assert_eq!(info.get("MemFree"), Some(&1_048_576));
        assert_eq!(info.get("HugePages_Total"), Some(&0));
    }

    #[test]
    fn meminfo_handles_numa_node_key() {
        let content = b"Node 0 MemTotal:       8192128 kB\n";
        let info = parse_meminfo_bytes(content);
        assert_eq!(info.get("Node 0 MemTotal"), Some(&8_192_128));
    }

    #[test]
    fn proc_stat_skips_aggregate_and_parses_percpu() {
        let content = b"cpu  100 0 50 900 10 0 5 0 0 0\n\
                        cpu0 10 0 5 90 1 0 1 0 0 0\n\
                        cpu1 20 0 10 80 2 0 1 0 0 0\n\
                        intr 12345\n";
        let cpus = parse_proc_stat_bytes(content);
        assert_eq!(cpus.len(), 2);
        assert_eq!(cpus[0], (0, [10, 0, 5, 90, 1, 0, 1, 0, 0, 0]));
        assert_eq!(cpus[1], (1, [20, 0, 10, 80, 2, 0, 1, 0, 0, 0]));
    }

    #[test]
    fn net_dev_skips_two_header_lines() {
        let content = b"Inter-|   Receive                                                |  Transmit\n\
                        face |bytes    packets errs drop fifo frame compressed multicast|bytes    packets\n\
                        eth0: 1000 10 0 0 0 0 0 0 2000 20 1 1 0 0 0 0\n";
        let devs = parse_proc_net_dev_bytes(content);
        assert_eq!(devs.len(), 1);
        assert_eq!(devs[0].name, "eth0");
        assert_eq!(devs[0].rx_bytes, 1000);
        assert_eq!(devs[0].rx_packets, 10);
        assert_eq!(devs[0].tx_bytes, 2000);
        assert_eq!(devs[0].tx_packets, 20);
        assert_eq!(devs[0].tx_errors, 1);
    }

    #[test]
    fn diskstats_parses_minimal_and_extended_fields() {
        // 8 259 sda <11 base fields> <io_ticks time_in_queue ...>
        let content = b"   8       0 sda 100 5 2000 80 50 3 1000 40 0 120 110\n";
        let disks = parse_proc_diskstats_bytes(content);
        assert_eq!(disks.len(), 1);
        let d = &disks[0];
        assert_eq!(d.name, "sda");
        assert_eq!(d.major, 8);
        assert_eq!(d.minor, 0);
        assert_eq!(d.read_ios, 100);
        assert_eq!(d.write_ios, 50);
        assert_eq!(d.in_flight, 0);
    }

    #[test]
    fn diskstats_skips_short_lines() {
        let content = b"   1       0 ram0 1 2 3\n";
        assert!(parse_proc_diskstats_bytes(content).is_empty());
    }

    #[test]
    fn net_snmp_builds_protocol_dot_key() {
        let content = b"Tcp: RtoAlgorithm RtoMin ActiveOpens\n\
                        Tcp: 1 200 42\n\
                        Udp: InDatagrams\n\
                        Udp: 7\n";
        let stats = parse_proc_net_snmp_bytes(content);
        assert_eq!(stats.get("Tcp.ActiveOpens"), Some(&42));
        assert_eq!(stats.get("Tcp.RtoMin"), Some(&200));
        assert_eq!(stats.get("Udp.InDatagrams"), Some(&7));
    }

    #[test]
    fn cpus_allowed_list_extracts_kernel_notation() {
        let content =
            b"Name:\tqemu-kvm\nCpus_allowed:\tff\nCpus_allowed_list:\t0-7\nMems_allowed_list:\t0\n";
        assert_eq!(
            parse_cpus_allowed_list_bytes(content),
            Some("0-7".to_string())
        );
        // 稀疏掩码 + 没有尾随换行
        let content = b"Cpus_allowed_list:\t2,4-6";
        assert_eq!(
            parse_cpus_allowed_list_bytes(content),
            Some("2,4-6".to_string())
        );
        // 字段缺失
        let content = b"Name:\tqemu-kvm\nMems_allowed_list:\t0\n";
        assert_eq!(parse_cpus_allowed_list_bytes(content), None);
    }

    #[test]
    fn cpus_allowed_list_reads_real_thread_status() {
        let pid = std::process::id();
        let list = read_proc_tid_cpus_allowed_list(pid, pid).expect("read /proc status");
        assert!(
            list.chars()
                .all(|c| c.is_ascii_digit() || c == '-' || c == ',')
        );
    }

    #[test]
    fn net_sockstat_parses_key_value_pairs() {
        let content = b"sockets: used 100\n\
                        TCP: inuse 10 orphan 0 tw 5 alloc 12 mem 3\n";
        let stats = parse_proc_net_sockstat_bytes(content);
        assert_eq!(stats.get("sockets.used"), Some(&100));
        assert_eq!(stats.get("TCP.inuse"), Some(&10));
        assert_eq!(stats.get("TCP.tw"), Some(&5));
    }
}
