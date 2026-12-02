// Daemon process management
//
// Daemonize (fork + setsid), signal handling, PID file management,
// and runtime status file management.

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};

use super::config::DaemonConfig;
#[cfg(feature = "module")]
use super::module::config::ModuleConfig;

/// Global flag for graceful shutdown
pub static RUNNING: AtomicBool = AtomicBool::new(true);

/// Install SIGTERM / SIGINT / SIGUSR1 signal handlers
pub fn install_signal_handlers() -> Result<()> {
    unsafe {
        // SIGTERM handler
        libc::signal(libc::SIGTERM, shutdown_handler as libc::sighandler_t);
        // SIGINT handler (Ctrl+C)
        libc::signal(libc::SIGINT, shutdown_handler as libc::sighandler_t);
        // SIGUSR1: ignore (previously used for snapshot requests)
        libc::signal(libc::SIGUSR1, libc::SIG_IGN);
    }
    Ok(())
}

extern "C" fn shutdown_handler(_sig: libc::c_int) {
    RUNNING.store(false, Ordering::SeqCst);
}

/// Write PID file
pub fn write_pid_file(path: &Path) -> Result<()> {
    let pid = unsafe { libc::getpid() };
    let mut file =
        fs::File::create(path).with_context(|| format!("failed to create PID file: {:?}", path))?;
    write!(file, "{}", pid)?;
    Ok(())
}

/// Remove PID file
pub fn remove_pid_file(path: &Path) {
    let _ = fs::remove_file(path);
}

/// Daemon runtime status info, written as TOML alongside the PID file
#[derive(Debug, Serialize, Deserialize)]
pub struct DaemonStatusInfo {
    pub pid: i32,
    pub start_time: String,
    pub start_timestamp: u64,
    #[cfg(feature = "module")]
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub module_config: Option<ModuleConfig>,
    pub output_dir: String,
    #[cfg(feature = "pmu")]
    pub pmu_enabled: bool,
    #[cfg(feature = "pmu")]
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pmu_mode: Option<String>,
    #[cfg(feature = "pmu")]
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pmu_freq: Option<u64>,
    #[cfg(feature = "pmu")]
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pmu_period: Option<u64>,
    #[cfg(feature = "pmu")]
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pmu_event: Option<String>,
    #[serde(default)]
    pub config_file: Option<String>,
}

/// Derive status file path in /dev/shm (tmpfs, memory-only, no disk I/O).
/// The file lives purely in RAM and is automatically cleaned up on reboot.
pub fn status_file_path(pid_file: &Path) -> PathBuf {
    let name = pid_file
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("systop");
    PathBuf::from(format!("/dev/shm/{}.status", name))
}

/// Write daemon status file (TOML) with current config
pub fn write_status_file(pid_file: &Path, config: &DaemonConfig) -> Result<()> {
    let status = DaemonStatusInfo {
        pid: unsafe { libc::getpid() },
        start_time: chrono::Local::now().format("%Y-%m-%d %H:%M:%S").to_string(),
        start_timestamp: std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs(),
        #[cfg(feature = "module")]
        module_config: config.module_config().cloned(),
        output_dir: config.output_dir.to_string_lossy().to_string(),
        #[cfg(feature = "pmu")]
        pmu_enabled: config.has_pmu(),
        #[cfg(feature = "pmu")]
        pmu_mode: config.pmu_config().map(|p| p.mode.clone()),
        #[cfg(feature = "pmu")]
        pmu_freq: config.pmu_config().map(|p| p.freq),
        #[cfg(feature = "pmu")]
        pmu_period: config.pmu_config().map(|p| p.period),
        #[cfg(feature = "pmu")]
        pmu_event: config.pmu_config().map(|p| p.event.clone()),
        config_file: config
            .config_file
            .as_ref()
            .map(|p| p.to_string_lossy().to_string()),
    };
    let path = status_file_path(pid_file);
    let toml_str = toml::to_string_pretty(&status).context("failed to serialize daemon status")?;
    fs::write(&path, toml_str)
        .with_context(|| format!("failed to write status file: {:?}", path))?;
    Ok(())
}

/// Remove daemon status file
pub fn remove_status_file(pid_file: &Path) {
    let _ = fs::remove_file(status_file_path(pid_file));
}

/// Read daemon status file
pub fn read_status_file(pid_file: &Path) -> Option<DaemonStatusInfo> {
    let path = status_file_path(pid_file);
    fs::read_to_string(&path)
        .ok()
        .and_then(|s| toml::from_str(&s).ok())
}

/// Read PID from PID file
pub fn read_pid_file(path: &Path) -> Result<i32> {
    let content =
        fs::read_to_string(path).with_context(|| format!("failed to read PID file: {:?}", path))?;
    let pid: i32 = content
        .trim()
        .parse()
        .with_context(|| format!("invalid PID in file: {:?}", path))?;
    Ok(pid)
}

/// What `kill(pid, 0)` could establish about a process.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Liveness {
    /// The process exists and we may signal it.
    Running,
    /// The process exists but belongs to another user (EPERM).
    ///
    /// Worth distinguishing: a plain `kill(pid, 0) == 0` test reports this
    /// case as *dead*, so an unprivileged `systop daemon stop` used to
    /// delete a live root daemon's PID file and report it as stale — which
    /// then let `daemon start` launch a second daemon over the same `.pmu`.
    Denied,
    /// No such process (ESRCH).
    Gone,
}

/// Classify a PID without signalling it.
pub fn process_liveness(pid: i32) -> Liveness {
    if unsafe { libc::kill(pid, 0) } == 0 {
        return Liveness::Running;
    }
    match std::io::Error::last_os_error().raw_os_error() {
        Some(libc::EPERM) => Liveness::Denied,
        _ => Liveness::Gone,
    }
}

/// Check if a process with given PID is running.
///
/// A process we are not allowed to signal is still running; see
/// [`Liveness::Denied`].
pub fn is_process_running(pid: i32) -> bool {
    !matches!(process_liveness(pid), Liveness::Gone)
}

/// Daemonize the current process (double-fork + setsid).
///
/// Returns the final daemon PID to the original parent process (which then
/// prints it and exits), while the daemon grandchild continues execution.
///
/// The flow is:
///   Original parent  ──fork──►  Child 1  ──fork──►  Child 2 (daemon)
///        │                         │                      │
///        │  reads PID from pipe    │  exits immediately   │  writes PID to pipe
///        ▼                         ▼                      ▼
///    prints PID & exits         exits(0)            continues as daemon
pub fn daemonize() -> Result<u32> {
    unsafe {
        // Create a pipe so the daemon grandchild can send its PID back
        // to the original parent for accurate "Daemon started PID xxx" output.
        let mut pipe_fds: [libc::c_int; 2] = [0; 2];
        if libc::pipe(pipe_fds.as_mut_ptr()) < 0 {
            bail!("pipe() failed: {}", std::io::Error::last_os_error());
        }
        let pipe_read = pipe_fds[0];
        let pipe_write = pipe_fds[1];

        // First fork
        let pid = libc::fork();
        if pid < 0 {
            bail!("first fork() failed: {}", std::io::Error::last_os_error());
        }
        if pid > 0 {
            // Original parent: close write end, read daemon PID from pipe
            libc::close(pipe_write);
            let mut daemon_pid: u32 = 0;
            let n = libc::read(
                pipe_read,
                &mut daemon_pid as *mut u32 as *mut libc::c_void,
                std::mem::size_of::<u32>(),
            );
            libc::close(pipe_read);
            if n == std::mem::size_of::<u32>() as isize {
                // Print the daemon started message with the correct PID
                super::util::print_daemon_started(daemon_pid, false);
            }
            std::process::exit(0);
        }

        // Child 1: close read end (only grandchild writes)
        libc::close(pipe_read);

        // Create new session
        if libc::setsid() < 0 {
            libc::close(pipe_write);
            bail!("setsid() failed: {}", std::io::Error::last_os_error());
        }

        // Second fork (prevent acquiring a controlling terminal)
        let pid = libc::fork();
        if pid < 0 {
            libc::close(pipe_write);
            bail!("second fork() failed: {}", std::io::Error::last_os_error());
        }
        if pid > 0 {
            // Child 1 exits; pipe_write is inherited by grandchild
            libc::close(pipe_write);
            std::process::exit(0);
        }

        // Grandchild (final daemon): send our PID to the original parent
        let my_pid = libc::getpid() as u32;
        libc::write(
            pipe_write,
            &my_pid as *const u32 as *const libc::c_void,
            std::mem::size_of::<u32>(),
        );
        libc::close(pipe_write);

        // Redirect stdin/stdout/stderr to /dev/null
        let devnull = libc::open(c"/dev/null".as_ptr(), libc::O_RDWR);
        if devnull >= 0 {
            libc::dup2(devnull, libc::STDIN_FILENO);
            libc::dup2(devnull, libc::STDOUT_FILENO);
            libc::dup2(devnull, libc::STDERR_FILENO);
            if devnull > 2 {
                libc::close(devnull);
            }
        }

        // Set umask
        libc::umask(0o022);

        Ok(my_pid)
    }
}
