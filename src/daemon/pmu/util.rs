use super::perf::MemMapping;
use anyhow::{Context, Result, bail};

// Branch prediction hints for stable Rust
//
// Provides `likely()` / `unlikely()` helpers that guide LLVM's block
// placement without requiring nightly `core::intrinsics`.  The trick
// is to call a `#[cold] #[inline(never)]` function on the improbable
// branch so LLVM moves that basic-block out-of-line.
/// Hint to the compiler that a condition is likely true.
///
/// On stable Rust, this uses `#[cold]` on the false-branch closure to bias
/// code layout. The compiler will place the cold path out-of-line, improving
/// instruction cache utilization on the hot path.
///
/// When `core::intrinsics::likely` becomes stable, this can be replaced.
#[inline(always)]
pub fn likely(b: bool) -> bool {
    if !b {
        cold_path();
    }
    b
}

/// Hint to the compiler that a condition is unlikely true.
///
/// Symmetric counterpart to `likely()`. The true-branch is marked cold,
/// so the compiler arranges code layout to favor the false (common) path.
#[inline(always)]
pub fn unlikely(b: bool) -> bool {
    if b {
        cold_path();
    }
    b
}

/// Marker function for cold code paths. The `#[cold]` attribute tells
/// LLVM this function is rarely called, causing the optimizer to:
///   1. Place calling basic blocks out-of-line (better i-cache)
///   2. Reduce branch prediction penalty on the hot path
///   3. Avoid inlining cold code into hot functions
#[cold]
#[inline(never)]
fn cold_path() {}

// ---- Time Spec Parser ----

/// Parse an absolute time specification string into a ktime
/// (nanoseconds, monotonic clock).
///
/// Only absolute datetime strings are accepted, e.g.
/// `"2026-03-23 15:00:00"` or `"2026-03-23 15:00:00.123"` (millisecond
/// precision), interpreted as local time. Stored sample times
/// are wall-clock (CLOCK_REALTIME) ns, so the parsed value is returned as-is.
/// Relative offsets like `+30s` / `-1m` were removed because they required
/// walking the ring buffer to find the file's first/last sample timestamp —
/// an expensive probe that dominated `convert` startup on multi-GiB rings,
/// while saving little over typing the absolute timestamp directly.
///
/// # Arguments
/// * `spec` — the absolute time specification string
pub fn parse_time_spec(spec: &str) -> Result<u64> {
    parse_datetime_to_realtime_ns(spec.trim())
}

/// Parse a datetime string like "2026-03-23 15:00:00" to realtime nanoseconds.
/// Interprets the string as local time. An optional `.mmm` suffix supplies
/// millisecond precision, e.g. "2026-03-23 15:00:00.123".
pub fn parse_datetime_to_realtime_ns(s: &str) -> Result<u64> {
    use chrono::{Local, NaiveDateTime, TimeZone};

    // Whole seconds first, then millisecond precision. Trying the exact-second
    // format first keeps the common path (and its error) unchanged while the
    // fallback accepts an optional `.mmm` suffix.
    const FORMATS: [&str; 2] = ["%Y-%m-%d %H:%M:%S", "%Y-%m-%d %H:%M:%S%.3f"];
    let dt = FORMATS
        .iter()
        .find_map(|fmt| NaiveDateTime::parse_from_str(s, fmt).ok())
        .with_context(|| {
            format!(
                "invalid datetime format: '{}' (expected 'YYYY-MM-DD HH:MM:SS' \
                 or 'YYYY-MM-DD HH:MM:SS.mmm')",
                s
            )
        })?;

    let local_dt = Local
        .from_local_datetime(&dt)
        .single()
        .with_context(|| format!("ambiguous local time: '{}'", s))?;

    Ok(local_dt.timestamp_nanos_opt().unwrap_or(0) as u64)
}

/// Convert a wall-clock (CLOCK_REALTIME) nanosecond value to a human-readable
/// local time string. Used for display purposes in merge/slice output.
pub fn format_ktime(realtime_ns: u64) -> String {
    let secs = (realtime_ns / 1_000_000_000) as i64;
    let nsecs = (realtime_ns % 1_000_000_000) as u32;
    match chrono::DateTime::from_timestamp(secs, nsecs) {
        Some(dt) => {
            let local: chrono::DateTime<chrono::Local> = dt.with_timezone(&chrono::Local);
            local.format("%Y-%m-%d %H:%M:%S").to_string()
        }
        None => format!("{}ns", realtime_ns),
    }
}

/// Parse /proc/{pid}/maps and return a list of MemMappings.
///
/// Keeps file-backed mappings (e.g., /usr/lib/libc.so.6), `[vdso]`, and —
/// since they are where JIT code lives — anonymous *executable* mappings,
/// reported as `//anon`. Filters out non-executable anonymous mappings
/// (heap, stack, data) and special mappings like `[vvar]`, `[vsyscall]`,
/// `[heap]`, `[stack]`.
pub fn read_proc_maps(pid: u32) -> Result<Vec<MemMapping>> {
    let maps_path = format!("/proc/{}/maps", pid);
    let content = std::fs::read_to_string(&maps_path)
        .with_context(|| format!("failed to read {}", maps_path))?;
    parse_proc_maps(&content)
}

/// Parse the content of a /proc/{pid}/maps file.
///
/// Each line has the format:
///   address           perms offset  dev   inode   pathname
///   7f1234000000-7f1234021000 r-xp 00000000 08:01 12345  /usr/lib/libc.so.6
/// Root-injectable variant of [`read_proc_maps`] for tests/benches:
/// reads `<proc_root>/<pid>/maps` from a synthetic proc tree.
pub fn read_proc_maps_at(proc_root: &std::path::Path, pid: u32) -> Result<Vec<MemMapping>> {
    let maps_path = proc_root.join(pid.to_string()).join("maps");
    let content = std::fs::read_to_string(&maps_path)
        .with_context(|| format!("failed to read {}", maps_path.display()))?;
    parse_proc_maps(&content)
}

/// Parse a comma-separated PID list, e.g. `"1234,5678"`.
///
/// Unlike `--cpus`, ranges are deliberately rejected: PIDs are not contiguous
/// in any meaningful sense, and a typo such as `1-4194304` would silently
/// expand into millions of entries. Duplicates are collapsed; surrounding
/// whitespace and empty fields (`"1,,2"`) are tolerated.
///
/// Every error names `--exclude` so the message is actionable on its own —
/// this is the only caller, and callers do not layer extra context on top.
pub fn parse_pid_list(s: &str) -> Result<Vec<u32>> {
    let mut pids = Vec::new();
    for part in s.split(',') {
        let part = part.trim();
        if part.is_empty() {
            continue;
        }
        if part.contains('-') {
            anyhow::bail!(
                "--exclude: invalid PID '{}': ranges are not supported — list PIDs \
                 individually, e.g. --exclude 1234,5678",
                part
            );
        }
        let pid: u32 = part
            .parse()
            .with_context(|| format!("--exclude: invalid PID '{}'", part))?;
        pids.push(pid);
    }
    if pids.is_empty() {
        anyhow::bail!("--exclude: empty PID list");
    }
    pids.sort_unstable();
    pids.dedup();
    Ok(pids)
}

pub fn parse_proc_maps(content: &str) -> Result<Vec<MemMapping>> {
    let mut maps = Vec::new();

    for line in content.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }

        // Split into fields
        let parts: Vec<&str> = line.splitn(6, char::is_whitespace).collect();
        if parts.len() < 5 {
            continue; // malformed line
        }

        // Parse address range: "start-end"
        let addr_range = parts[0];
        let (start_str, end_str) = match addr_range.split_once('-') {
            Some(pair) => pair,
            None => continue,
        };
        let start = u64::from_str_radix(start_str, 16).unwrap_or(0);
        let end = u64::from_str_radix(end_str, 16).unwrap_or(0);
        if end <= start {
            continue;
        }

        // Parse permissions: "rwxp" or "r-xp" etc. We only need the
        // executable bit (third character) to drive PERF_RECORD_MMAP
        // header.misc classification.
        let is_exec = parts[1].as_bytes().get(2).copied() == Some(b'x');

        // Parse offset
        let pgoff = u64::from_str_radix(parts[2], 16).unwrap_or(0);

        // Parse pathname (optional, may have leading whitespace)
        let pathname = if parts.len() >= 6 {
            parts[5].trim().to_string()
        } else {
            String::new()
        };

        // Anonymous mappings carry no pathname. They used to be dropped
        // wholesale, but that loses every JIT code cache: the JVM maps its
        // code heap once at startup (`rwxp`, anonymous) and writes compiled
        // methods into it, and CPython 3.12+'s perf trampolines live in the
        // same kind of region. With no entry covering those addresses,
        // `perf` has no map for the sample, never builds a DSO for it, and
        // therefore never consults `/tmp/perf-<pid>.map` — Java frames stay
        // `[unknown] ([unknown])` even when a JIT symbol map is present.
        //
        // Keep the executable ones under perf's own `//anon` spelling, which
        // is what makes perf treat the region as a JIT candidate. Drop the
        // non-executable ones (heap, stack, data): they can never hold
        // instructions and would only bloat the output.
        let pathname = if pathname.is_empty() {
            if !is_exec {
                continue;
            }
            "//anon".to_string()
        } else if pathname.starts_with('[') && pathname != "[vdso]" {
            // Skip [heap], [stack], [vvar], [vsyscall], etc.
            // Keep [vdso] as it's useful for symbol resolution.
            continue;
        } else {
            pathname
        };

        maps.push(MemMapping {
            addr: start,
            len: end - start,
            pgoff,
            is_exec,
            filename: pathname,
        });
    }

    // Truncate to u16::MAX if too many entries
    if maps.len() > u16::MAX as usize {
        maps.truncate(u16::MAX as usize);
    }

    Ok(maps)
}

/// Read a little-endian `u32` at byte offset `off` from `bytes`.
///
/// Panics if `off + 4 > bytes.len()`. Used on byte buffers holding
/// perf_event records whose layout is statically known by the caller.
#[inline]
pub fn read_u32_le(bytes: &[u8], off: usize) -> u32 {
    u32::from_ne_bytes([bytes[off], bytes[off + 1], bytes[off + 2], bytes[off + 3]])
}

/// Read a little-endian `u64` at byte offset `off` from `bytes`.
#[inline]
pub fn read_u64_le(bytes: &[u8], off: usize) -> u64 {
    u64::from_ne_bytes([
        bytes[off],
        bytes[off + 1],
        bytes[off + 2],
        bytes[off + 3],
        bytes[off + 4],
        bytes[off + 5],
        bytes[off + 6],
        bytes[off + 7],
    ])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_pid_list_accepts_and_normalizes() {
        assert_eq!(parse_pid_list("1234").unwrap(), vec![1234]);
        assert_eq!(parse_pid_list("1234,5678").unwrap(), vec![1234, 5678]);
        // Sorted and deduplicated.
        assert_eq!(parse_pid_list("5678,1234,5678").unwrap(), vec![1234, 5678]);
        // Whitespace and empty fields are tolerated.
        assert_eq!(parse_pid_list(" 42 , 7 ,").unwrap(), vec![7, 42]);
        // PID 0 (the swapper) is a legitimate exclusion target.
        assert_eq!(parse_pid_list("0").unwrap(), vec![0]);
    }

    #[test]
    fn parse_pid_list_rejects_ranges_and_garbage() {
        // Ranges are refused on purpose: a typo like "1-4194304" would
        // otherwise expand into millions of entries.
        let err = parse_pid_list("1-100").unwrap_err().to_string();
        assert!(err.contains("ranges are not supported"), "got: {err}");
        assert!(
            err.contains("--exclude"),
            "error should name the flag: {err}"
        );

        assert!(parse_pid_list("abc").is_err());
        assert!(parse_pid_list("12x").is_err());
        assert!(parse_pid_list("-5").is_err());
        // An all-empty list is an error rather than a silent no-op filter.
        assert!(parse_pid_list("").is_err());
        assert!(parse_pid_list(" , ").is_err());
    }

    #[test]
    fn test_parse_time_spec_absolute_datetime() {
        let result = parse_time_spec("2026-03-23 12:00:00");
        assert!(result.is_ok(), "absolute time parse should succeed");
        let realtime = result.unwrap();
        assert!(realtime > 0, "realtime should be positive");
    }

    #[test]
    fn test_parse_time_spec_millisecond_datetime() {
        let whole = parse_time_spec("2026-03-23 12:00:00").unwrap();
        let with_ms = parse_time_spec("2026-03-23 12:00:00.500").unwrap();
        assert_eq!(
            with_ms - whole,
            500_000_000,
            "500ms suffix must add 500_000_000 ns"
        );

        // Zero-padded milliseconds are accepted and stay sub-second.
        let with_ms = parse_time_spec("2026-03-23 12:00:00.005").unwrap();
        assert_eq!(with_ms - whole, 5_000_000, "005ms = 5_000_000 ns");

        // Missing/invalid fractional digits are rejected.
        assert!(parse_time_spec("2026-03-23 12:00:00.").is_err());
        assert!(parse_time_spec("2026-03-23 12:00:00.12").is_err());
    }

    fn make_test_mapping(addr: u64, len: u64, filename: &str) -> MemMapping {
        MemMapping {
            addr,
            len,
            pgoff: 0,
            is_exec: true,
            filename: filename.to_string(),
        }
    }

    #[test]
    fn test_parse_proc_maps() {
        let content = "\
7f1234000000-7f1234021000 r-xp 00000000 08:01 12345  /usr/lib/libc.so.6
7f1234021000-7f1234025000 rw-p 00021000 08:01 12345  /usr/lib/libc.so.6
7ffc12340000-7ffc12360000 rw-p 00000000 00:00 0      [stack]
7ffc12380000-7ffc12382000 r--p 00000000 00:00 0      [vvar]
7ffc12382000-7ffc12384000 r-xp 00000000 00:00 0      [vdso]
55555555a000-55555555b000 r-xp 0000a000 08:01 67890  /usr/bin/myapp
7f1234100000-7f1234200000 rw-p 00000000 00:00 0
";

        let maps = parse_proc_maps(content).unwrap();

        // Should have: libc.so.6 (r-xp), libc.so.6 (rw-p), [vdso], myapp
        // Filtered out: [stack], [vvar], anonymous (no path)
        assert_eq!(maps.len(), 4);

        assert_eq!(maps[0].addr, 0x7f1234000000);
        assert_eq!(maps[0].len, 0x21000);
        assert_eq!(maps[0].pgoff, 0);
        assert_eq!(maps[0].filename, "/usr/lib/libc.so.6");
        assert!(maps[0].is_exec);

        assert_eq!(maps[1].filename, "/usr/lib/libc.so.6");
        assert!(!maps[1].is_exec);

        assert_eq!(maps[2].filename, "[vdso]");
        assert!(maps[2].is_exec);

        assert_eq!(maps[3].addr, 0x55555555a000);
        assert_eq!(maps[3].filename, "/usr/bin/myapp");
        assert!(maps[3].is_exec);
    }

    #[test]
    fn anonymous_executable_mappings_are_kept_for_jit_resolution() {
        // A JVM code cache: anonymous, writable *and* executable. This is the
        // mapping `perf` needs in order to build a DSO for JIT addresses and
        // consult `/tmp/perf-<pid>.map`; dropping it is what left Java frames
        // as `[unknown] ([unknown])`.
        let content = "\
7f6a15000000-7f6a15350000 rwxp 00000000 00:00 0
7f1234100000-7f1234200000 rw-p 00000000 00:00 0
7f1234200000-7f1234300000 r-xp 00000000 00:00 0
";

        let maps = parse_proc_maps(content).unwrap();

        // The rwxp code cache and the r-xp anonymous region are kept; the
        // non-executable rw-p one (heap-style) stays filtered.
        assert_eq!(maps.len(), 2, "got {maps:?}");

        assert_eq!(maps[0].addr, 0x7f6a15000000);
        assert_eq!(maps[0].len, 0x350000);
        assert_eq!(maps[0].filename, "//anon");
        assert!(maps[0].is_exec, "code cache must be marked executable");

        assert_eq!(maps[1].addr, 0x7f1234200000);
        assert_eq!(maps[1].filename, "//anon");
        assert!(maps[1].is_exec);

        assert!(
            !maps.iter().any(|m| m.addr == 0x7f1234100000),
            "non-executable anonymous mapping must stay filtered"
        );
    }

    #[test]
    fn test_read_proc_maps_self() {
        // Read our own process maps — should succeed and have at least one entry
        let maps = read_proc_maps(std::process::id()).unwrap();
        assert!(
            !maps.is_empty(),
            "our own process should have at least one mapping"
        );

        // Should contain at least one executable mapping
        let has_exe = maps.iter().any(|m| m.is_exec);
        assert!(has_exe, "should have at least one executable mapping");
    }
}
