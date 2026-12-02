// Daemon utility functions
//
// Shared helper functions used across daemon submodules:
// formatting, CPU affinity, disk space, file cleanup, logging, sleep.

use std::fs;
use std::path::Path;
use std::sync::atomic::Ordering;
use std::time::Duration;

use anyhow::{Context, Result};

use super::process::RUNNING;

/// Raise the file descriptor limit (RLIMIT_NOFILE) to accommodate
/// perf_event fds on large machines (one fd per CPU).
///
/// On a 208-CPU machine, PMU profiling alone needs 208+ fds for perf events,
/// plus fds for ring buffer mmaps, log files, data files, etc.
/// The default soft limit (typically 1024) is far too low.
///
/// This function raises the soft limit to the hard limit (or at least 65536),
/// which is safe because we run as root.
pub fn raise_fd_limit() -> Result<()> {
    let mut rlim: libc::rlimit = unsafe { std::mem::zeroed() };
    let ret = unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut rlim) };
    if ret != 0 {
        anyhow::bail!(
            "getrlimit(RLIMIT_NOFILE) failed: {}",
            std::io::Error::last_os_error()
        );
    }

    let old_soft = rlim.rlim_cur;
    let hard = rlim.rlim_max;

    // Target: at least 65536, or the hard limit if lower
    let target = if hard == libc::RLIM_INFINITY {
        65536u64.max(old_soft)
    } else {
        hard.min(65536u64.max(old_soft))
    };

    if old_soft >= target {
        log::info!(
            "fd limit already sufficient: soft={}, hard={}",
            old_soft,
            hard
        );
        return Ok(());
    }

    rlim.rlim_cur = target;
    let ret = unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &rlim) };
    if ret != 0 {
        anyhow::bail!(
            "setrlimit(RLIMIT_NOFILE, {}) failed: {} (old soft={}, hard={})",
            target,
            std::io::Error::last_os_error(),
            old_soft,
            hard
        );
    }

    log::info!("Raised fd limit: {} → {} (hard={})", old_soft, target, hard);
    Ok(())
}

/// Exclude a mapping from core dumps via `madvise(MADV_DONTDUMP)`.
///
/// `.pmu` regions are multi-GiB file mappings whose pages are faulted in
/// lazily. Both the kernel's core writer and `gcore` walk every dumpable VMA
/// and read it, which faults in every not-yet-resident page — on a large host
/// this can inflate RSS by the whole `.pmu` size while the dump is being
/// produced. `MADV_DONTDUMP` sets `VM_DONTDUMP` (`dd` in `smaps`), so those
/// VMAs are skipped; the file itself stays intact and remains readable
/// through normal I/O. Data in these regions is a durable on-disk cache, not
/// process state, so omitting it does not cost debugging information.
///
/// Best-effort by design: old kernels (< 3.4) and restricted seccomp
/// profiles may reject the hint. That must not prevent collection, so a
/// failure is logged once and ignored rather than propagated.
pub fn exclude_from_core_dump(base: *mut u8, len: usize, what: &str) {
    if base.is_null() || len == 0 {
        return;
    }
    // SAFETY: `base` is a page-aligned address returned by a successful
    // mmap/mremap of at least `len` bytes; MADV_DONTDUMP only toggles a VMA
    // flag and never touches the mapped memory.
    let ret = unsafe { libc::madvise(base.cast(), len, libc::MADV_DONTDUMP) };
    if ret != 0 {
        log::warn!(
            "madvise(MADV_DONTDUMP) failed for {what} ({len} bytes): {}; \
             gcore may still fault in .pmu pages",
            std::io::Error::last_os_error()
        );
    }
}

/// Raise RLIMIT_CORE so the daemon can dump core on crash (e.g. the
/// `SIGABRT` produced by `panic = "abort"`, or `SIGSEGV`).
///
/// Running as root, we lift both the soft and hard limit to infinity.
/// Whether a core file is actually written — and where — is still governed
/// by the kernel's `core_pattern` (use an absolute path or systemd-coredump,
/// since the daemon does not chdir away from its launch directory).
pub fn raise_core_limit() -> Result<()> {
    let rlim = libc::rlimit {
        rlim_cur: libc::RLIM_INFINITY,
        rlim_max: libc::RLIM_INFINITY,
    };
    if unsafe { libc::setrlimit(libc::RLIMIT_CORE, &rlim) } != 0 {
        anyhow::bail!(
            "setrlimit(RLIMIT_CORE, infinity) failed: {}",
            std::io::Error::last_os_error()
        );
    }

    // Re-assert the dumpable flag in case any earlier privileged operation
    // cleared it; without it the kernel skips the dump.
    unsafe { libc::prctl(libc::PR_SET_DUMPABLE, 1, 0, 0, 0) };

    log::info!("Raised core limit to unlimited (coredump enabled)");
    Ok(())
}

/// Read the system's maximum PID value from `/proc/sys/kernel/pid_max`.
///
/// This determines the upper bound of PID space and should be used to size
/// process maps instead of a hardcoded constant. On most 64-bit systems the
/// default is 4194304, but it can be configured up to 2^22 (4194304).
/// Falls back to 4194304 on read failure.
pub fn read_pid_max() -> u32 {
    const FALLBACK: u32 = 4_194_304;
    match fs::read_to_string("/proc/sys/kernel/pid_max") {
        Ok(s) => s.trim().parse::<u32>().unwrap_or(FALLBACK),
        Err(_) => FALLBACK,
    }
}

/// Format bytes into human-readable string (e.g. "1.23 GB", "456.7 MB")
pub fn format_bytes(bytes: u64) -> String {
    const KB: f64 = 1024.0;
    const MB: f64 = 1024.0 * 1024.0;
    const GB: f64 = 1024.0 * 1024.0 * 1024.0;

    let b = bytes as f64;
    if b >= GB {
        format!("{:.2} GB", b / GB)
    } else if b >= MB {
        format!("{:.1} MB", b / MB)
    } else if b >= KB {
        format!("{:.1} KB", b / KB)
    } else {
        format!("{} B", bytes)
    }
}

/// Get available disk space (in bytes) for the filesystem containing the given path.
/// Returns None if the path does not exist or statvfs fails.
pub fn get_available_disk_space(path: &Path) -> Option<u64> {
    use std::ffi::CString;

    // Use the path itself if it exists, otherwise walk up to find an existing ancestor
    let check_path = if path.exists() {
        path.to_path_buf()
    } else {
        let mut p = path.to_path_buf();
        loop {
            if !p.pop() {
                return None;
            }
            if p.exists() {
                break;
            }
        }
        p
    };

    let c_path = CString::new(check_path.to_str()?).ok()?;
    unsafe {
        let mut stat: libc::statvfs = std::mem::zeroed();
        if libc::statvfs(c_path.as_ptr(), &mut stat) == 0 {
            // f_bavail: free blocks available to non-root
            // f_frsize: fragment size (actual block size)
            Some(stat.f_bavail as u64 * stat.f_frsize as u64)
        } else {
            None
        }
    }
}

/// Clean all existing data and log files in the output directory.
///
/// Called when `--clean` is specified on `daemon start`.
/// Removes:
///   - `systop-*.dat`  — module data files
///   - `pmu-*.pmu`     — PMU perf data files
///   - `timeline-*.taskstate` — timeline long-wait recordings
///   - `systop.log`    — daemon log
///   - `trigger.log*`  — trigger log and its rotated copies
pub fn clean_output_dir(output_dir: &Path) -> Result<()> {
    if !output_dir.exists() {
        return Ok(());
    }

    let entries = fs::read_dir(output_dir)
        .with_context(|| format!("failed to read output directory: {:?}", output_dir))?;

    let mut removed = 0u64;
    let mut freed = 0u64;

    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        if let Some(name) = path.file_name().and_then(|n| n.to_str()) {
            let is_data_file = name.starts_with("systop-") && name.ends_with(".dat");
            let is_perf_file = name.starts_with("pmu-") && name.ends_with(".pmu");
            let is_timeline_file = name.starts_with("timeline-") && name.ends_with(".taskstate");
            let is_log_file =
                name == "systop.log" || name == "trigger.log" || name.starts_with("trigger.log.");
            if is_data_file || is_perf_file || is_timeline_file || is_log_file {
                let size = fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
                match fs::remove_file(&path) {
                    Ok(()) => {
                        log::info!("Cleaned: {} ({})", name, format_bytes(size));
                        removed += 1;
                        freed += size;
                    }
                    Err(e) => {
                        log::warn!("Failed to remove {}: {}", name, e);
                    }
                }
            }
        }
    }

    if removed > 0 {
        println!("Cleaned {} file(s), freed {}", removed, format_bytes(freed));
    }

    Ok(())
}

/// Initialize logging with configurable level and optional file output.
///
/// When `log_dir` is Some, logs are written to `<log_dir>/systop.log` file
/// with rotation support. When None, logs go to stderr (default env_logger behavior).
pub fn init_logging(log_level: &str, log_dir: Option<&Path>) -> Result<()> {
    let mut builder =
        env_logger::Builder::from_env(env_logger::Env::default().default_filter_or(log_level));
    // Friendly local-time timestamps, e.g. `2026-07-13 16:59:22.559`,
    // instead of env_logger's default ISO-8601 UTC (`2026-07-13T08:59:22.559Z`).
    builder.format(|buf, record| {
        use std::io::Write;
        writeln!(
            buf,
            "[{} {:<5} {}] {}",
            chrono::Local::now().format("%Y-%m-%d %H:%M:%S%.3f"),
            record.level(),
            record.target(),
            record.args()
        )
    });

    if let Some(dir) = log_dir {
        // Ensure log directory exists
        fs::create_dir_all(dir)
            .with_context(|| format!("failed to create log directory: {:?}", dir))?;

        let log_path = dir.join("systop.log");
        let log_file = fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&log_path)
            .with_context(|| format!("failed to open log file: {:?}", log_path))?;

        builder.target(env_logger::Target::Pipe(Box::new(log_file)));
    }

    builder.init();
    Ok(())
}

// ============================================================================
// Startup banner — rich colored output for daemon startup
// ============================================================================

use crossterm::style::{Attribute, StyledContent, Stylize};

use super::config::DaemonConfig;

/// Color theme helpers
pub(crate) fn styled_header(s: &str) -> StyledContent<&str> {
    s.bold().cyan()
}

pub(crate) fn styled_key(s: &str) -> StyledContent<&str> {
    s.dark_grey()
}

pub(crate) fn styled_val(s: &str) -> StyledContent<String> {
    s.to_string().white().attribute(Attribute::Bold)
}

fn styled_err(s: &str) -> StyledContent<&str> {
    s.red().attribute(Attribute::Bold)
}

pub(crate) fn styled_dim(s: &str) -> StyledContent<&str> {
    s.dark_grey()
}

fn module_color(name: &str) -> StyledContent<String> {
    match name {
        "cpu" => name.to_string().yellow().attribute(Attribute::Bold),
        "mem" => name.to_string().magenta().attribute(Attribute::Bold),
        "irq" => name.to_string().red().attribute(Attribute::Bold),
        "net" => name.to_string().cyan().attribute(Attribute::Bold),
        "io" => name.to_string().blue().attribute(Attribute::Bold),
        "vmm" => name.to_string().green().attribute(Attribute::Bold),
        "msr" => name.to_string().dark_yellow().attribute(Attribute::Bold),
        "process" | "proc" => "process".to_string().dark_cyan().attribute(Attribute::Bold),
        _ => name.to_string().white().attribute(Attribute::Bold),
    }
}

fn print_config_value(prefix: &str, value: &toml::Value, depth: usize) {
    let indent = "    ".repeat(depth);
    match value {
        toml::Value::Table(table) => {
            if !prefix.is_empty() {
                println!("{}{}:", indent, styled_key(prefix));
            }
            for (key, value) in table {
                print_config_value(key, value, depth + 1);
            }
        }
        _ => {
            let display_key = if prefix.is_empty() { "(root)" } else { prefix };
            println!(
                "{}{}: {}",
                indent,
                styled_key(display_key),
                styled_val(&format_toml_value(value))
            );
        }
    }
}

fn format_toml_value(value: &toml::Value) -> String {
    match value {
        toml::Value::String(s) => s.clone(),
        toml::Value::Array(items) => items
            .iter()
            .map(format_toml_value)
            .collect::<Vec<_>>()
            .join(", "),
        _ => value.to_string(),
    }
}

fn print_config(config: &DaemonConfig) {
    println!("  {}", styled_header("Config"));
    println!("  {}", "─".repeat(44).dark_grey());

    match toml::Value::try_from(config) {
        Ok(value) => print_config_value("", &value, 0),
        Err(err) => println!(
            "    {} {}",
            styled_key("error"),
            styled_err(&err.to_string())
        ),
    }
    println!();
}

/// Called before daemonize() so output goes to the user's terminal.
///
/// The `.pmu` reuse decision is deliberately not rendered here: only the
/// PMU component's `preflight()` knows which file is actually in play, and
/// it prints `[REUSED]` / `[NEW]` itself.
pub fn print_startup_banner(config: &DaemonConfig, active_components: &[&str]) {
    #[cfg(feature = "module")]
    let has_modules = active_components.contains(&"module");
    #[cfg(feature = "pmu")]
    let has_pmu = active_components.contains(&"pmu");
    #[cfg(feature = "trigger")]
    let has_trigger = active_components.contains(&"trigger");
    let _ = active_components;

    // ── ASCII Art Logo ──
    // Inner width of the box (between the two │ characters)
    const BOX_INNER: usize = 38;

    // Helper: pad a line to BOX_INNER width (content is placed with leading 1-space indent)
    let pad_line = |s: &str| -> String {
        let visible_len = s.len();
        if visible_len >= BOX_INNER {
            s.to_string()
        } else {
            format!("{}{}", s, " ".repeat(BOX_INNER - visible_len))
        }
    };

    let art_lines: [&str; 4] = [
        " ___  _  _  ___  _____  ___  ___    ",
        "/ __|| || |/ __||_   _|/ _ \\| _ \\   ",
        "\\__ \\|_  _|\\__ \\  | | | (_) |  _/   ",
        "|___/  |_| |___/  |_|  \\___/|_|     ",
    ];

    println!();
    println!("  {}", format!("┌{}┐", "─".repeat(BOX_INNER)).cyan());
    for line in &art_lines {
        println!("  {}", pad_line(&format!("│  {}│", line)).bold().cyan());
    }
    println!("  {}", format!("└{}┘", "─".repeat(BOX_INNER)).cyan());
    println!();

    // ── Features ──
    #[cfg(feature = "module")]
    let feat_modules = if has_modules {
        "●".green().to_string()
    } else {
        "○".dark_grey().to_string()
    };
    #[cfg(feature = "pmu")]
    let feat_pmu = if has_pmu {
        "●".green().to_string()
    } else {
        "○".dark_grey().to_string()
    };
    #[cfg(feature = "trigger")]
    let feat_trigger = if has_trigger {
        "●".green().to_string()
    } else {
        "○".dark_grey().to_string()
    };

    print!("  {}", styled_header("Features:"));
    #[cfg(feature = "module")]
    print!(" {} Modules ", feat_modules);
    #[cfg(feature = "pmu")]
    print!(" {} PMU ", feat_pmu);
    #[cfg(feature = "trigger")]
    print!(" {} Trigger", feat_trigger);
    println!();
    println!();

    print_config(config);

    // ── Modules ──
    #[cfg(feature = "module")]
    if let Some(module_config) = config
        .module_config()
        .filter(|module| !module.modules.is_empty())
    {
        println!("  {}", styled_header("Modules"));
        println!("  {}", "─".repeat(44).dark_grey());

        for (i, name) in module_config.modules.iter().enumerate() {
            let interval_sec = if let Some(&user_sec) = module_config.module_intervals.get(name) {
                format!("{}s", user_sec)
            } else {
                let default_sec = default_module_interval_sec(name);
                format!("{}s", default_sec)
            };
            let user_mark = if module_config.module_intervals.contains_key(name) {
                " ✎".dark_yellow().to_string()
            } else {
                String::new()
            };

            println!(
                "    {} {}  {}{}",
                styled_dim(&format!("#{}", i + 1)),
                module_color(name),
                styled_dim(&format!("every {}", interval_sec)),
                user_mark
            );
        }
        println!();
    }
}

#[cfg(feature = "module")]
fn default_module_interval_sec(module_name: &str) -> u64 {
    match module_name {
        "mem" => 60,
        "irq" | "net" | "io" | "msr" => 10,
        "vmm" | "process" | "proc" => 60,
        _ => 1,
    }
}

/// Print the final "daemon started" message with PID.
pub fn print_daemon_started(pid: u32, foreground: bool) {
    println!(
        "  🚀  {} {}{}",
        "Daemon started".green().attribute(Attribute::Bold),
        styled_dim(&format!("PID {}", pid)),
        if foreground { " (foreground)" } else { "" }
    );
    println!();
    println!(
        "  💡  {}",
        styled_dim("Use `systop daemon status` check daemon status")
    );
    println!();
}

/// Interruptible sleep that checks RUNNING flag
pub fn sleep_interruptible(duration: Duration) {
    let step = Duration::from_millis(100);
    let mut remaining = duration;

    while remaining > Duration::ZERO && RUNNING.load(Ordering::SeqCst) {
        let sleep_time = remaining.min(step);
        std::thread::sleep(sleep_time);
        remaining = remaining.saturating_sub(sleep_time);
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;

    /// Find the `VmFlags:` line of the VMA containing `addr` in smaps.
    fn vm_flags_of(addr: usize) -> Option<String> {
        let smaps = std::fs::read_to_string("/proc/self/smaps").ok()?;
        let mut in_range = false;
        for line in smaps.lines() {
            if let Some((range, _)) = line.split_once(' ')
                && let Some((start, end)) = range.split_once('-')
            {
                let start = usize::from_str_radix(start, 16).ok()?;
                let end = usize::from_str_radix(end, 16).ok()?;
                in_range = start <= addr && addr < end;
            }
            if in_range && line.starts_with("VmFlags:") {
                return Some(line.to_string());
            }
        }
        None
    }

    /// Map a real file (mirrors a `.pmu` region), apply the helper, and
    /// verify the kernel actually set `VM_DONTDUMP` (`dd` in VmFlags).
    #[test]
    fn exclude_from_core_dump_marks_file_mapping_with_dd() {
        let file = tempfile::NamedTempFile::new().unwrap();
        file.as_file().set_len(64 * 1024).unwrap();
        use std::os::fd::AsRawFd;
        let len = 64 * 1024usize;
        let ptr = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                len,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_SHARED,
                file.as_file().as_raw_fd(),
                0,
            )
        };
        assert_ne!(ptr, libc::MAP_FAILED, "mmap failed");
        let base = ptr as *mut u8;

        let flags_before = vm_flags_of(base as usize);
        assert!(
            flags_before
                .as_deref()
                .is_some_and(|f| !f.split_whitespace().any(|x| x == "dd")),
            "fresh mapping must be dumpable: {flags_before:?}"
        );

        exclude_from_core_dump(base, len, "test .pmu region");

        let flags_after = vm_flags_of(base as usize).expect("VmFlags line for mapping");
        assert!(
            flags_after.split_whitespace().any(|x| x == "dd"),
            "MADV_DONTDUMP did not set the dd VMA flag: {flags_after}"
        );

        // The mapping must still be readable/writable — MADV_DONTDUMP only
        // toggles a VMA flag, it must not discard or unmap any data.
        unsafe {
            std::ptr::write_volatile(base, 0x5A);
            assert_eq!(std::ptr::read_volatile(base), 0x5A);
            libc::munmap(ptr, len);
        }
    }

    #[test]
    fn null_or_zero_length_is_a_no_op() {
        exclude_from_core_dump(std::ptr::null_mut(), 0, "empty");
        exclude_from_core_dump(std::ptr::null_mut(), 4096, "null");
        // Must not panic or touch errno-dependent state.
    }
}
