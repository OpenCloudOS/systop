// Daemon status and lifecycle commands
//
// stop_daemon(), daemon_status(), and detailed status printing.

use std::fs;
use std::path::Path;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};

use super::config::load_toml_config;
use super::process::{
    is_process_running, read_pid_file, read_status_file, remove_pid_file, remove_status_file,
};
use super::util::format_bytes;

/// How a stop request is delivered.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StopMode {
    /// SIGTERM first, escalating to SIGKILL if the daemon does not exit.
    Graceful,
    /// SIGKILL straight away: the daemon gets no chance to flush.
    Force,
}

/// How long to wait for a graceful exit before escalating to SIGKILL.
const GRACEFUL_TIMEOUT: Duration = Duration::from_secs(10);
/// How long to wait for a SIGKILLed daemon to actually disappear.
///
/// SIGKILL is not instantaneous: the kernel still has to tear down the
/// address space, and a production `.pmu` maps ~9 GiB (6 GiB ring + 1 GiB
/// arena + 2 GiB mmap pool). Measured on an idle 32-core box, unmapping
/// 6 GiB of dirty pages takes ~330 ms, so the previous fixed 500 ms sleep
/// had almost no margin on a loaded host.
const KILL_TIMEOUT: Duration = Duration::from_secs(10);
const POLL_INTERVAL: Duration = Duration::from_millis(50);

/// Send a signal, turning the ignored return value into a real error.
///
/// `ESRCH` is success: the daemon exited between the liveness check and
/// here, which is exactly the outcome we wanted.
fn send_signal(pid: i32, sig: libc::c_int, what: &str) -> Result<()> {
    if unsafe { libc::kill(pid, sig) } == 0 {
        return Ok(());
    }
    let err = std::io::Error::last_os_error();
    match err.raw_os_error() {
        Some(libc::ESRCH) => Ok(()),
        Some(libc::EPERM) => bail!(
            "not permitted to send {} to PID {} — the daemon runs as another \
             user; retry with sudo",
            what,
            pid
        ),
        _ => bail!("failed to send {} to PID {}: {}", what, pid, err),
    }
}

/// Wait for `pid` to disappear, polling until `timeout` elapses.
fn wait_for_exit(pid: i32, timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    loop {
        if !is_process_running(pid) {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(POLL_INTERVAL);
    }
}

/// Stop a running daemon.
pub fn stop_daemon(pid_file: &Path, mode: StopMode) -> Result<()> {
    stop_daemon_with(pid_file, mode, GRACEFUL_TIMEOUT, KILL_TIMEOUT)
}

/// Timeout-injectable body of [`stop_daemon`], so tests can exercise the
/// escalation path without waiting ten seconds for it.
fn stop_daemon_with(
    pid_file: &Path,
    mode: StopMode,
    graceful_timeout: Duration,
    kill_timeout: Duration,
) -> Result<()> {
    let pid = read_pid_file(pid_file).context("no running daemon found")?;

    if !is_process_running(pid) {
        remove_pid_file(pid_file);
        remove_status_file(pid_file);
        bail!("daemon not running (stale PID file removed)");
    }

    let killed = match mode {
        StopMode::Graceful => {
            log::info!("Sending SIGTERM to daemon (PID {})", pid);
            send_signal(pid, libc::SIGTERM, "SIGTERM")?;

            if wait_for_exit(pid, graceful_timeout) {
                cleanup_after_exit(pid_file);
                println!("Daemon stopped (PID {})", pid);
                return Ok(());
            }

            log::warn!("Daemon did not stop gracefully, sending SIGKILL");
            eprintln!(
                "daemon did not exit within {}s, escalating to SIGKILL",
                graceful_timeout.as_secs()
            );
            true
        }
        StopMode::Force => {
            log::warn!("Force-stopping daemon (PID {}) with SIGKILL", pid);
            true
        }
    };

    if killed {
        send_signal(pid, libc::SIGKILL, "SIGKILL")?;
    }

    // Only declare success once the process is actually gone. The PID file
    // is what stops `daemon start` from launching a second daemon over the
    // same `.pmu`, so removing it while the old one is still tearing down
    // would let two writers share one file.
    if !wait_for_exit(pid, kill_timeout) {
        bail!(
            "PID {} is still alive {}s after SIGKILL (stuck in uninterruptible I/O?); \
             PID file left in place so no second daemon can start",
            pid,
            kill_timeout.as_secs()
        );
    }

    cleanup_after_exit(pid_file);
    println!("Daemon killed (PID {})", pid);
    if mode == StopMode::Force {
        // Be specific about what was skipped: the `.pmu` is mmap(MAP_SHARED),
        // so its pages are in the page cache and the kernel writes them back
        // even though the process died — only a machine crash would lose
        // them. Module recordings are the ones with data in userspace.
        println!(
            "  no graceful flush: module recordings lose the in-flight block; \
             .pmu samples survive (kernel writes back the mapping) but the \
             newest ones may not be indexed"
        );
    }

    Ok(())
}

fn cleanup_after_exit(pid_file: &Path) {
    remove_pid_file(pid_file);
    remove_status_file(pid_file);
}

/// Query daemon status
pub fn daemon_status(pid_file: &Path) -> Result<()> {
    match read_pid_file(pid_file) {
        Ok(pid) => {
            if is_process_running(pid) {
                println!("systop daemon is \x1b[32mrunning\x1b[0m (PID {})", pid);
                print_daemon_details(pid, pid_file);
            } else {
                println!("systop daemon is \x1b[31mnot running\x1b[0m (stale PID file)");
                remove_pid_file(pid_file);
                remove_status_file(pid_file);
            }
        }
        Err(_) => {
            println!("systop daemon is \x1b[31mnot running\x1b[0m");
        }
    }
    Ok(())
}

/// Print detailed daemon information
fn print_daemon_details(pid: i32, pid_file: &Path) {
    // Read status file for config info
    let status = read_status_file(pid_file);

    // --- Uptime ---
    if let Some(ref st) = status {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        let uptime_secs = now.saturating_sub(st.start_timestamp);
        println!("  Started:     {}", st.start_time);
        println!("  Uptime:      {}", format_duration(uptime_secs));

        // --- Process resource usage from /proc ---
        if let Some((rss_kb, cpu_time)) = get_process_resource(pid) {
            println!("  Memory(RSS): {}", format_bytes(rss_kb * 1024));
            println!("  CPU time:    {}", cpu_time);
        }

        // --- Configuration: read from config file if available ---
        println!();
        println!("  \x1b[1mConfiguration:\x1b[0m");

        let toml_config = st
            .config_file
            .as_ref()
            .and_then(|path| load_toml_config(Path::new(path)).ok());

        if let Some(ref path) = st.config_file {
            println!("  Config file: {}", path);
        }

        if let Some(ref toml) = toml_config {
            print_toml_config(toml);
        } else {
            print_fallback_config(st);
        }

        // --- Runtime statistics from all compiled-in subsystems ---
        super::print_runtime_stats(&st.output_dir, uptime_secs, pid);

        // --- Data files ---
        println!();
        println!("  \x1b[1mData files:\x1b[0m");
        print_data_files_summary(&st.output_dir);
    } else {
        // Fallback: try /proc/{pid}/stat for start time
        if let Some(uptime) = get_process_uptime(pid) {
            println!("  Uptime:      {}", uptime);
        }
        // Process resource usage (no config available)
        if let Some((rss_kb, cpu_time)) = get_process_resource(pid) {
            println!("  Memory(RSS): {}", format_bytes(rss_kb * 1024));
            println!("  CPU time:    {}", cpu_time);
        }
    }
}

/// Format a duration in seconds to a human-readable string.
fn format_duration(secs: u64) -> String {
    let days = secs / 86400;
    let hours = (secs % 86400) / 3600;
    let mins = (secs % 3600) / 60;
    let s = secs % 60;
    if days > 0 {
        format!("{}d {}h {}m {}s", days, hours, mins, s)
    } else if hours > 0 {
        format!("{}h {}m {}s", hours, mins, s)
    } else if mins > 0 {
        format!("{}m {}s", mins, s)
    } else {
        format!("{}s", s)
    }
}

/// Print fallback configuration from the status file (when TOML is unavailable).
fn print_fallback_config(st: &super::process::DaemonStatusInfo) {
    println!("  Output:      {}", st.output_dir);
}

/// Get process uptime string from /proc/{pid}/stat
fn get_process_uptime(pid: i32) -> Option<String> {
    let sys_uptime: f64 = fs::read_to_string("/proc/uptime")
        .ok()?
        .split_whitespace()
        .next()?
        .parse()
        .ok()?;

    let stat = fs::read_to_string(format!("/proc/{}/stat", pid)).ok()?;
    let after_comm = stat.rfind(')')? + 2;
    let fields: Vec<&str> = stat[after_comm..].split_whitespace().collect();
    let starttime_ticks: u64 = fields.get(19)?.parse().ok()?;
    let tick_hz = unsafe { libc::sysconf(libc::_SC_CLK_TCK) } as f64;
    let start_secs = starttime_ticks as f64 / tick_hz;
    let uptime_secs = (sys_uptime - start_secs).max(0.0) as u64;

    Some(format_duration(uptime_secs))
}

/// Get process RSS and CPU time from /proc/{pid}/stat + /proc/{pid}/statm
fn get_process_resource(pid: i32) -> Option<(u64, String)> {
    let statm = fs::read_to_string(format!("/proc/{}/statm", pid)).ok()?;
    let rss_pages: u64 = statm.split_whitespace().nth(1)?.parse().ok()?;
    let page_size = unsafe { libc::sysconf(libc::_SC_PAGESIZE) } as u64;
    let rss_kb = rss_pages * page_size / 1024;

    let stat = fs::read_to_string(format!("/proc/{}/stat", pid)).ok()?;
    let after_comm = stat.rfind(')')? + 2;
    let fields: Vec<&str> = stat[after_comm..].split_whitespace().collect();
    let utime: u64 = fields.get(11)?.parse().ok()?;
    let stime: u64 = fields.get(12)?.parse().ok()?;
    let tick_hz = unsafe { libc::sysconf(libc::_SC_CLK_TCK) } as f64;
    let total_secs = (utime + stime) as f64 / tick_hz;
    let mins = (total_secs / 60.0) as u64;
    let secs = total_secs % 60.0;
    let cpu_str = if mins > 0 {
        format!("{}m {:.1}s", mins, secs)
    } else {
        format!("{:.2}s", secs)
    };

    Some((rss_kb, cpu_str))
}

/// Print full configuration from TOML config file.
fn print_toml_config(toml: &super::config::DaemonTomlConfig) {
    // [common] section
    if let Some(common) = toml.common() {
        if let Some(ref output) = common.output_dir {
            println!("  Output:      {}", output);
        }
        if let Some(budget) = common.max_collect_time_us {
            println!("  Budget:      {}us max collect time", budget);
        }
        if let Some(ref log_level) = common.log_level {
            println!("  Log level:   {}", log_level);
        }
        if let Some(ref log_dir) = common.log_dir {
            println!("  Log dir:     {}", log_dir);
        }
        if let Some(fg) = common.foreground {
            println!("  Foreground:  {}", fg);
        }
    }

    // Feature-gated subsystems (module / pmu / trigger) via StatusReporter registry.
    super::print_extra_toml_sections(toml);
}

/// Print summary of data files in output directory
fn print_data_files_summary(output_dir: &str) {
    let dir = Path::new(output_dir);
    if !dir.exists() {
        println!("    (output directory does not exist)");
        return;
    }

    let mut dat_files: Vec<(String, u64, std::time::SystemTime)> = Vec::new();
    let mut perf_files: Vec<(String, u64, std::time::SystemTime)> = Vec::new();
    let mut total_dat_size: u64 = 0;
    let mut total_perf_size: u64 = 0;

    if let Ok(entries) = fs::read_dir(dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            if let (Some(name), Ok(meta)) = (
                path.file_name().and_then(|n| n.to_str()),
                fs::metadata(&path),
            ) && meta.is_file()
            {
                let size = meta.len();
                let modified = meta.modified().unwrap_or(std::time::UNIX_EPOCH);
                if name.starts_with("systop-") && name.ends_with(".dat") {
                    total_dat_size += size;
                    dat_files.push((name.to_string(), size, modified));
                } else if name.starts_with("pmu-") && name.ends_with(".pmu") {
                    total_perf_size += size;
                    perf_files.push((name.to_string(), size, modified));
                }
            }
        }
    }

    // Sort by modification time (newest first)
    dat_files.sort_by(|a, b| b.2.cmp(&a.2));
    perf_files.sort_by(|a, b| b.2.cmp(&a.2));

    if dat_files.is_empty() && perf_files.is_empty() {
        println!("    (no data files)");
        return;
    }

    if !dat_files.is_empty() {
        println!(
            "    .dat files:  {} files, {} total",
            dat_files.len(),
            format_bytes(total_dat_size)
        );
        if let Some(newest) = dat_files.first() {
            println!("      newest: {} ({})", newest.0, format_bytes(newest.1));
        }
        if dat_files.len() > 1
            && let Some(oldest) = dat_files.last()
        {
            println!("      oldest: {} ({})", oldest.0, format_bytes(oldest.1));
        }
    }

    if !perf_files.is_empty() {
        println!(
            "    .pmu files:  {} files, {} total",
            perf_files.len(),
            format_bytes(total_perf_size)
        );
        if let Some(newest) = perf_files.first() {
            println!("      newest: {} ({})", newest.0, format_bytes(newest.1));
        }
        if perf_files.len() > 1
            && let Some(oldest) = perf_files.last()
        {
            println!("      oldest: {} ({})", oldest.0, format_bytes(oldest.1));
        }

        for (name, _size, _modified) in &perf_files {
            let file_path = dir.join(name);
            let _ = super::print_file_details(&file_path, name);
        }
    }

    println!(
        "    total disk:  {}",
        format_bytes(total_dat_size + total_perf_size)
    );
}

#[cfg(test)]
mod tests {
    use super::super::process::{Liveness, process_liveness, status_file_path};
    use super::*;
    use std::process::Command;
    use std::sync::atomic::{AtomicU32, Ordering};

    /// A stand-in daemon: orphaned like the real one, so init reaps it.
    ///
    /// This topology matters. A direct child of the test process becomes a
    /// zombie when killed — nothing calls wait(2) on it — and a zombie still
    /// answers `kill(pid, 0)`, so `stop_daemon` would never see it exit. The
    /// real daemon double-forks and is reparented to init, which reaps it,
    /// so the fixture reproduces that rather than the easier, wrong shape.
    struct Fixture {
        _dir: tempfile::TempDir,
        pid_file: std::path::PathBuf,
        pid: i32,
    }

    impl Fixture {
        /// `trap_term`: ignore SIGTERM, to exercise the escalation path. An
        /// ignored disposition survives exec(2), so `trap '' TERM` followed
        /// by `exec sleep` yields a process that genuinely resists SIGTERM.
        fn new(trap_term: bool) -> Self {
            // The status file lives at a GLOBAL path (/dev/shm/<stem>.status),
            // so the stem must be unique: a test using "systop" would delete
            // a real daemon's status file on the developer's machine.
            static SEQ: AtomicU32 = AtomicU32::new(0);
            let stem = format!(
                "systop-test-{}-{}",
                std::process::id(),
                SEQ.fetch_add(1, Ordering::Relaxed)
            );

            let dir = tempfile::tempdir().expect("tempdir");
            let pid_file = dir.path().join(format!("{stem}.pid"));
            let trap = if trap_term { "trap '' TERM; " } else { "" };
            // `$!`, not `$$`: POSIX defines `$$` as the PID of the *invoking*
            // shell and subshells inherit it, so `$$` inside the background
            // block names the outer shell, which is about to exit. `$!` in
            // the outer shell names the background subshell, and `exec`
            // replaces that subshell in place, so the PID stays valid.
            let script = format!(
                "{{ {trap}exec sleep 60; }} & echo $! > '{}'",
                pid_file.display()
            );

            // The outer shell exits immediately, so the backgrounded process
            // (now `sleep`) is orphaned onto init — verified PPID 1.
            let status = Command::new("sh")
                .arg("-c")
                .arg(&script)
                .status()
                .expect("spawn victim");
            assert!(status.success(), "victim launcher failed");

            let pid = Self::await_pid(&pid_file);
            std::fs::write(status_file_path(&pid_file), "").expect("status file");

            Self {
                _dir: dir,
                pid_file,
                pid,
            }
        }

        /// The PID file is written by the child, so poll until it lands.
        fn await_pid(pid_file: &std::path::Path) -> i32 {
            for _ in 0..200 {
                if let Ok(pid) = read_pid_file(pid_file)
                    && is_process_running(pid)
                {
                    return pid;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            panic!("victim never reported its PID");
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            unsafe { libc::kill(self.pid, libc::SIGKILL) };
            let _ = std::fs::remove_file(status_file_path(&self.pid_file));
        }
    }

    #[test]
    fn liveness_reports_a_live_process() {
        let f = Fixture::new(false);
        assert_eq!(process_liveness(f.pid), Liveness::Running);
        assert!(is_process_running(f.pid));
    }

    #[test]
    fn liveness_reports_a_dead_process_as_gone() {
        let f = Fixture::new(false);
        let pid = f.pid;
        unsafe { libc::kill(pid, libc::SIGKILL) };
        assert!(
            wait_for_exit(pid, Duration::from_secs(5)),
            "an orphaned victim must be reaped by init"
        );
        assert_eq!(process_liveness(pid), Liveness::Gone);
        assert!(!is_process_running(pid));
    }

    #[test]
    fn force_kills_without_waiting_for_a_graceful_exit() {
        let f = Fixture::new(true); // ignores SIGTERM
        let pid = f.pid;

        let start = Instant::now();
        stop_daemon(&f.pid_file, StopMode::Force).expect("force stop");
        let elapsed = start.elapsed();

        assert!(!is_process_running(pid), "process should be gone");
        // The graceful path would spend 10s on SIGTERM first; --force exists
        // precisely so that wait does not happen.
        assert!(
            elapsed < Duration::from_secs(2),
            "force stop took {elapsed:?}; it must not wait out the graceful timeout"
        );
        assert!(!f.pid_file.exists(), "PID file must be removed");
        assert!(
            !status_file_path(&f.pid_file).exists(),
            "status file must be removed"
        );
    }

    #[test]
    fn graceful_stop_uses_sigterm_and_cleans_up() {
        let f = Fixture::new(false);
        let pid = f.pid;

        stop_daemon(&f.pid_file, StopMode::Graceful).expect("graceful stop");

        assert!(!is_process_running(pid));
        assert!(!f.pid_file.exists(), "PID file must be removed");
        assert!(
            !status_file_path(&f.pid_file).exists(),
            "status file must be removed"
        );
    }

    #[test]
    fn graceful_stop_escalates_when_sigterm_is_ignored() {
        let f = Fixture::new(true);
        let pid = f.pid;

        // Short graceful window so the test does not sit through the real
        // ten seconds; the escalation logic is identical.
        stop_daemon_with(
            &f.pid_file,
            StopMode::Graceful,
            Duration::from_millis(300),
            Duration::from_secs(5),
        )
        .expect("escalated stop");

        assert!(
            !is_process_running(pid),
            "SIGKILL must follow an ignored SIGTERM"
        );
        assert!(!f.pid_file.exists());
    }

    #[test]
    fn stop_removes_a_stale_pid_file_and_reports_it() {
        let f = Fixture::new(false);
        unsafe { libc::kill(f.pid, libc::SIGKILL) };
        assert!(wait_for_exit(f.pid, Duration::from_secs(5)), "victim gone");

        let err = stop_daemon(&f.pid_file, StopMode::Graceful)
            .expect_err("a dead daemon must not report success");
        assert!(
            err.to_string().contains("not running"),
            "unexpected error: {err}"
        );
        assert!(!f.pid_file.exists(), "stale PID file must be cleared");
    }

    #[test]
    fn stop_without_a_pid_file_fails_cleanly() {
        let dir = tempfile::tempdir().expect("tempdir");
        let missing = dir.path().join("absent.pid");
        for mode in [StopMode::Graceful, StopMode::Force] {
            let err = stop_daemon(&missing, mode).expect_err("no daemon to stop");
            assert!(
                err.to_string().contains("no running daemon"),
                "unexpected error: {err}"
            );
        }
    }

    #[test]
    fn the_pid_file_survives_a_sigkill_that_does_not_remove_the_process() {
        // The PID file is what stops `daemon start` from launching a second
        // daemon over the same .pmu, so it must only be removed once the
        // process is confirmed gone.
        //
        // A zombie is the deterministic way to test that: it is signalable
        // (kill returns 0, so this exercises the post-SIGKILL wait rather
        // than the EPERM path) yet never disappears until reaped. It is also
        // a real shape — a daemon whose parent has not reaped it.
        let dir = tempfile::tempdir().expect("tempdir");
        let pid_file = dir.path().join("zombie.pid");

        let mut child = Command::new("sh")
            .arg("-c")
            .arg("exit 0")
            .spawn()
            .expect("spawn");
        let pid = child.id() as i32;
        std::fs::write(&pid_file, pid.to_string()).expect("write pid");

        // Deliberately not reaped: wait for it to become a zombie.
        let mut zombie = false;
        for _ in 0..200 {
            if matches!(
                std::fs::read_to_string(format!("/proc/{pid}/stat"))
                    .ok()
                    .and_then(|s| s
                        .rsplit(')')
                        .next()
                        .map(|r| r.split_whitespace().next() == Some("Z"))),
                Some(true)
            ) {
                zombie = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(zombie, "child did not become a zombie");
        assert!(
            is_process_running(pid),
            "a zombie still answers kill(pid, 0)"
        );

        let err = stop_daemon_with(
            &pid_file,
            StopMode::Force,
            Duration::from_millis(100),
            Duration::from_millis(300),
        )
        .expect_err("a process that never disappears must not report success");

        assert!(
            err.to_string().contains("still alive"),
            "unexpected error: {err}"
        );
        assert!(
            pid_file.exists(),
            "PID file must survive so no second daemon can start"
        );

        child.wait().expect("reap");
    }

    #[test]
    fn signalling_another_user_s_daemon_is_reported_not_silently_ignored() {
        // PID 1 always exists and is root-owned. Unprivileged callers must
        // get a clear error instead of the old behaviour, where the kill
        // return value was dropped and the tool claimed success.
        let euid = unsafe { libc::geteuid() };
        let res = send_signal(1, libc::SIGTERM, "SIGTERM");
        if euid == 0 {
            // As root the signal is delivered (init ignores it), so there is
            // nothing to report.
            assert!(res.is_ok(), "root may signal PID 1: {res:?}");
        } else {
            let err = res.expect_err("EPERM must surface");
            let msg = err.to_string();
            assert!(msg.contains("not permitted"), "unexpected error: {msg}");
            assert!(
                msg.contains("sudo"),
                "the error should say how to fix it: {msg}"
            );
        }
    }

    #[test]
    fn the_pid_file_survives_a_kill_that_never_takes_effect() {
        // The PID file is what stops `daemon start` from launching a second
        // daemon over the same .pmu, so it must not be removed unless the
        // process is confirmed gone. PID 1 exists and cannot be killed from
        // a test, which is the closest stand-in for a daemon wedged in
        // uninterruptible I/O.
        let dir = tempfile::tempdir().expect("tempdir");
        let pid_file = dir.path().join("init.pid");
        std::fs::write(&pid_file, "1").expect("write pid");

        let err = stop_daemon_with(
            &pid_file,
            StopMode::Force,
            Duration::from_millis(100),
            Duration::from_millis(300),
        )
        .expect_err("killing PID 1 must not be reported as success");

        // Either the signal was refused (EPERM) or it landed and init
        // ignored it; both outcomes must keep the PID file.
        let msg = err.to_string();
        assert!(
            msg.contains("not permitted") || msg.contains("still alive"),
            "unexpected error: {msg}"
        );
        assert!(
            pid_file.exists(),
            "PID file must survive so no second daemon can start"
        );
    }
}
