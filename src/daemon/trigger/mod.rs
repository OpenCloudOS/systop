// Trigger subsystem — eBPF triggered alerting for daemon mode
//
// Provides event-driven alerting via eBPF programs that detect anomalies
// in the kernel (scheduling delays, timer stalls, OOM kills, etc.).
// Events are reported through BPF ring buffers and written to a log file.
//
// Architecture:
//   Kernel: eBPF tracepoint programs → ring buffer (per-rule)
//   User:   TriggerManager drains ring buffers → TriggerLogWriter → file

mod bpf_loader;
mod common;
mod kallsyms;
pub mod long_dstate;
pub mod long_syscall;
pub mod long_vmexit;
pub(crate) mod monitor;
pub mod sched_delay;

use std::collections::HashMap;
use std::os::unix::io::RawFd;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use crossterm::style::Stylize;
use serde::{Deserialize, Serialize};

use super::component::{DaemonComponent, StartContext};
use super::config::{DaemonConfig, DaemonTomlConfig};
use super::util::{styled_dim, styled_header, styled_key, styled_val};
use super::writer::SyscallFileWriter;

// ============================================================================
// Configuration
// ============================================================================

/// Trigger subsystem configuration
#[derive(Debug, Clone, Serialize)]
pub struct TriggerConfig {
    /// Trigger log output path
    pub output: PathBuf,
    /// Max trigger log file size in bytes
    pub max_size: u64,
    /// Max number of rotated trigger log files
    pub max_files: u32,
    /// Global rate limit: max events per minute (0 = unlimited)
    pub rate_limit: u64,
    /// Global script to execute on trigger events (can be overridden per-rule)
    pub script: Option<PathBuf>,
    /// Script execution timeout in seconds (default: 10)
    pub script_timeout_sec: u64,
    /// Max concurrent script executions (default: 4)
    pub script_max_concurrent: usize,
    /// Enabled trigger rules with their configurations
    pub rules: Vec<TriggerRuleConfig>,
}

/// Per-rule configuration
#[derive(Debug, Clone, Serialize)]
pub struct TriggerRuleConfig {
    /// Rule name (must match a built-in eBPF program)
    pub name: String,
    /// Whether this rule is enabled
    pub enabled: bool,
    /// Rule-specific threshold in microseconds
    pub threshold_us: Option<u64>,
    /// Optional process name filter (empty = all processes)
    pub filter_comm: Option<String>,
    /// Optional process name exclusion filter: skip events from matching processes
    pub exclude_comm: Option<String>,
    /// Per-rule rate limit override: max events per minute (None = use global)
    pub rate_limit: Option<u64>,
    /// Per-rule script override (overrides global script for this rule)
    pub script: Option<PathBuf>,
    /// `long_syscall` only: syscall names or numbers to time. `None` means the
    /// built-in default set.
    pub syscall_ids: Option<Vec<String>>,
}

/// TOML config section for trigger
#[derive(Debug, Deserialize, Default, Clone)]
#[serde(default)]
pub struct TriggerTomlConfig {
    pub enabled: Option<bool>,
    pub output: Option<String>,
    pub max_size: Option<String>,
    pub max_files: Option<u32>,
    /// Global rate limit: max events per minute (default: 100)
    pub rate_limit: Option<u64>,
    /// Script to execute on trigger events
    pub script: Option<String>,
    /// Script execution timeout in seconds (default: 10)
    pub script_timeout_sec: Option<u64>,
    /// Max concurrent script executions (default: 4)
    pub script_max_concurrent: Option<usize>,
    pub rules: Option<Vec<TriggerRuleTomlConfig>>,
}

/// TOML config for a single trigger rule
#[derive(Debug, Deserialize, Clone)]
pub struct TriggerRuleTomlConfig {
    pub name: String,
    pub enabled: Option<bool>,
    pub threshold_us: Option<u64>,
    pub filter_comm: Option<String>,
    /// Optional process name exclusion filter (comma-separated, e.g. "ksoftirqd,migration")
    pub exclude_comm: Option<String>,
    /// Per-rule rate limit: max events per minute (overrides global)
    pub rate_limit: Option<u64>,
    /// Per-rule script override (overrides global script)
    pub script: Option<String>,
    /// `long_syscall` only: syscall names or numbers to time. Empty/absent
    /// means the built-in default set.
    pub syscall_ids: Option<Vec<String>>,
}

// ============================================================================
// Event types
// ============================================================================

/// Severity level for trigger events
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TriggerSeverity {
    Warning,
    Critical,
}

/// A structured trigger event ready for logging
#[derive(Debug, Clone)]
pub struct TriggerEvent {
    pub timestamp_ns: u64,
    pub rule_name: String,
    pub severity: TriggerSeverity,
    /// Structured key-value fields for machine parsing
    pub fields: Vec<(String, String)>,
}

// ============================================================================
// TriggerRule trait
// ============================================================================

/// Trait for a trigger rule backed by eBPF program
pub trait TriggerRule: Send {
    /// Rule name (e.g. "sched_delay", "hardclock_stuck")
    fn name(&self) -> &str;

    /// Initialize: load BPF program, create maps, attach to tracepoints
    fn init(&mut self) -> Result<()>;

    /// Whether the BPF program is currently loaded and attached.
    fn available_flag(&self) -> bool;

    /// Update the availability flag after init or cleanup.
    fn set_available_flag(&mut self, available: bool);

    /// Raw ring buffer payloads waiting to be decoded.
    fn drain_raw(&mut self) -> Vec<Vec<u8>>;

    /// Descriptor that becomes readable when trigger events are pending.
    fn ring_buf_fd(&mut self) -> Option<RawFd>;

    /// Drop the loaded BPF program and its ring buffer.
    fn clear_prog(&mut self);

    /// Decode one raw ring buffer payload into a loggable event.
    fn decode_event(&mut self, data: &[u8]) -> Option<TriggerEvent>;

    /// Check if the rule is available (BPF loaded and attached successfully)
    fn available(&self) -> bool {
        self.available_flag()
    }

    /// Drain pending events from ring buffer.
    /// Returns parsed events ready for logging.
    fn drain_events(&mut self) -> Vec<TriggerEvent> {
        let raw_events = self.drain_raw();
        let mut events = Vec::with_capacity(raw_events.len());
        for raw in &raw_events {
            if let Some(event) = self.decode_event(raw) {
                events.push(event);
            }
        }
        events
    }

    /// File descriptors that become readable when trigger events are pending.
    fn ring_buf_fds(&mut self) -> Vec<RawFd> {
        self.ring_buf_fd().into_iter().collect()
    }

    /// Cleanup: detach BPF programs, close fds
    fn cleanup(&mut self) {
        self.clear_prog();
        self.set_available_flag(false);
    }
}

// ============================================================================
// TriggerLogWriter
// ============================================================================

/// Trigger log file writer with size-based rotation
pub struct TriggerLogWriter {
    path: PathBuf,
    writer: SyscallFileWriter,
    current_size: u64,
    max_size: u64,
    max_files: u32,
}

impl TriggerLogWriter {
    pub fn new(path: &Path, max_size: u64, max_files: u32) -> Result<Self> {
        // Ensure parent directory exists
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("failed to create trigger log directory: {:?}", parent))?;
        }

        let writer = SyscallFileWriter::open_append(path)?;
        let current_size = std::fs::metadata(path).map(|m| m.len()).unwrap_or(0);

        Ok(Self {
            path: path.to_path_buf(),
            writer,
            current_size,
            max_size,
            max_files,
        })
    }

    pub fn write_event(&mut self, event: &TriggerEvent) -> Result<()> {
        let ts = format_ktime_to_wall(event.timestamp_ns);
        let severity = match event.severity {
            TriggerSeverity::Warning => "WARN",
            TriggerSeverity::Critical => "CRIT",
        };

        let fields_str: String = event
            .fields
            .iter()
            .map(|(k, v)| format!("{}={}", k, v))
            .collect::<Vec<_>>()
            .join(" ");

        let line = format!(
            "[{}] {} {}: {}\n",
            ts, severity, event.rule_name, fields_str
        );

        self.writer
            .write(line.as_bytes())
            .context("failed to write trigger event")?;
        self.current_size += line.len() as u64;

        // Rotate if needed
        if self.current_size >= self.max_size {
            self.rotate()?;
        }

        Ok(())
    }

    pub fn flush(&mut self) -> Result<()> {
        self.writer.flush().context("failed to flush trigger log")
    }

    /// Flush buffer + fsync to ensure trigger log data is persisted to disk.
    pub fn sync_all(&mut self) -> Result<()> {
        self.writer.sync_all().context("failed to sync trigger log")
    }

    fn rotate(&mut self) -> Result<()> {
        self.writer.flush()?;

        // trigger.log → trigger.log.1 → trigger.log.2 → ... → trigger.log.N (delete)
        for i in (1..self.max_files).rev() {
            let from = format_rotated_path(&self.path, i);
            let to = format_rotated_path(&self.path, i + 1);
            if from.exists() {
                std::fs::rename(&from, &to)?;
            }
        }

        // Current file → .1
        let rotated = format_rotated_path(&self.path, 1);
        std::fs::rename(&self.path, &rotated)?;

        // Open new file using SyscallFileWriter
        self.writer = SyscallFileWriter::open_append(&self.path)?;
        self.current_size = 0;

        // Delete overflow files
        let overflow = format_rotated_path(&self.path, self.max_files);
        let _ = std::fs::remove_file(&overflow);

        Ok(())
    }
}

fn format_rotated_path(base: &Path, index: u32) -> PathBuf {
    let name = base.file_name().unwrap_or_default().to_string_lossy();
    base.with_file_name(format!("{}.{}", name, index))
}

/// Convert kernel ktime_ns to a wall-clock timestamp string.
///
/// Uses the difference between CLOCK_MONOTONIC and CLOCK_REALTIME to
/// convert ktime (monotonic) to wall-clock time.
fn format_ktime_to_wall(ktime_ns: u64) -> String {
    // Get current monotonic and realtime clocks
    let mut mono = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    let mut real = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    unsafe {
        libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut mono);
        libc::clock_gettime(libc::CLOCK_REALTIME, &mut real);
    }

    // Compute offset: realtime - monotonic
    let mono_ns = mono.tv_sec as u64 * 1_000_000_000 + mono.tv_nsec as u64;
    let real_ns = real.tv_sec as u64 * 1_000_000_000 + real.tv_nsec as u64;

    // Convert ktime to realtime
    let wall_ns = if real_ns >= mono_ns {
        ktime_ns + (real_ns - mono_ns)
    } else {
        ktime_ns.saturating_sub(mono_ns - real_ns)
    };

    let secs = (wall_ns / 1_000_000_000) as i64;
    let millis = ((wall_ns % 1_000_000_000) / 1_000_000) as u32;

    // Format using chrono
    if let Some(dt) = chrono::DateTime::from_timestamp(secs, millis * 1_000_000) {
        let local = dt.with_timezone(&chrono::Local);
        local.format("%Y-%m-%d %H:%M:%S%.3f").to_string()
    } else {
        format!("{}.{:03}", secs, millis)
    }
}

/// Parse a size string like "10M", "1G", "512K" into bytes
pub fn parse_size_string(s: &str) -> Result<u64> {
    let s = s.trim();
    if s.is_empty() {
        anyhow::bail!("empty size string");
    }

    let (num_str, multiplier) = if s.ends_with('G') || s.ends_with('g') {
        (&s[..s.len() - 1], 1024 * 1024 * 1024u64)
    } else if s.ends_with('M') || s.ends_with('m') {
        (&s[..s.len() - 1], 1024 * 1024u64)
    } else if s.ends_with('K') || s.ends_with('k') {
        (&s[..s.len() - 1], 1024u64)
    } else {
        (s, 1u64)
    };

    let num: u64 = num_str
        .trim()
        .parse()
        .with_context(|| format!("invalid size number: '{}'", num_str))?;

    Ok(num * multiplier)
}

// ============================================================================
// RateLimiter — Token Bucket per rule
// ============================================================================

/// Per-rule rate limiter using token bucket algorithm.
///
/// Allows up to `max_per_min` events per minute. When the rate is exceeded,
/// events are suppressed and a summary line is emitted periodically.
struct RuleRateLimiter {
    /// Maximum events allowed per minute (0 = unlimited)
    max_per_min: u64,
    /// Available tokens (each token allows one event)
    tokens: f64,
    /// Last time tokens were replenished
    last_refill: Instant,
    /// Number of events suppressed since last summary
    suppressed_count: u64,
    /// Timestamp of first suppressed event in current window
    suppressed_since: Option<Instant>,
}

impl RuleRateLimiter {
    fn new(max_per_min: u64) -> Self {
        Self {
            max_per_min,
            tokens: max_per_min as f64,
            last_refill: Instant::now(),
            suppressed_count: 0,
            suppressed_since: None,
        }
    }

    /// Check if an event is allowed. Returns true if allowed, false if suppressed.
    fn allow(&mut self) -> bool {
        if self.max_per_min == 0 {
            return true; // unlimited
        }

        self.refill();

        if self.tokens >= 1.0 {
            self.tokens -= 1.0;
            true
        } else {
            // Suppressed
            self.suppressed_count += 1;
            if self.suppressed_since.is_none() {
                self.suppressed_since = Some(Instant::now());
            }
            false
        }
    }

    /// Refill tokens based on elapsed time (token bucket algorithm).
    fn refill(&mut self) {
        let now = Instant::now();
        let elapsed = now.duration_since(self.last_refill);
        let elapsed_secs = elapsed.as_secs_f64();

        // Replenish: max_per_min / 60.0 tokens per second
        let new_tokens = elapsed_secs * (self.max_per_min as f64 / 60.0);
        self.tokens = (self.tokens + new_tokens).min(self.max_per_min as f64);
        self.last_refill = now;
    }

    /// Take the suppression summary if any events were suppressed.
    /// Returns (suppressed_count, duration_secs) and resets the counter.
    fn take_suppression_summary(&mut self) -> Option<(u64, f64)> {
        if self.suppressed_count == 0 {
            return None;
        }

        let duration = self
            .suppressed_since
            .map(|s| s.elapsed().as_secs_f64())
            .unwrap_or(0.0);

        let count = self.suppressed_count;
        self.suppressed_count = 0;
        self.suppressed_since = None;

        Some((count, duration))
    }
}

// ============================================================================
// ScriptExecutor — async script execution for trigger events
// ============================================================================

/// Executes user-defined scripts when trigger events fire.
///
/// # Script Contract
///
/// Scripts are invoked with event context passed as environment variables:
///
/// | Variable | Description | Example |
/// |----------|-------------|--------|
/// | `SYTOP_TRIGGER_RULE` | Rule name | `sched_delay` |
/// | `SYTOP_TRIGGER_SEVERITY` | `WARN` or `CRIT` | `WARN` |
/// | `SYTOP_TRIGGER_TIMESTAMP` | Wall-clock timestamp | `2024-03-15 17:00:00.123` |
/// | `SYTOP_TRIGGER_FIELDS` | key=value pairs (space-separated) | `pid=1234 delay=15.3ms` |
/// | `SYTOP_TRIGGER_<KEY>` | Each field as uppercase env var | `SYTOP_TRIGGER_PID=1234` |
///
/// Scripts must:
/// - Be executable (`chmod +x`)
/// - Exit within the configured timeout (default: 10s), or be killed with SIGKILL
/// - Use exit code 0 for success; non-zero is logged as a warning
/// - Not rely on stdin (stdin is /dev/null)
///
/// stdout/stderr of scripts are discarded (redirected to /dev/null).
struct ScriptExecutor {
    /// Global script path (used when rule has no per-rule override)
    global_script: Option<PathBuf>,
    /// Per-rule script overrides (rule_name → script_path)
    rule_scripts: HashMap<String, PathBuf>,
    /// Script execution timeout
    timeout: Duration,
    /// Maximum concurrent script executions
    max_concurrent: usize,
    /// Current number of running script processes
    running_count: Arc<AtomicUsize>,
    /// Total scripts launched
    total_launched: u64,
    /// Total scripts skipped due to concurrency limit
    total_skipped: u64,
    /// Total scripts that failed (non-zero exit, timeout, spawn error)
    total_failed: u64,
}

impl ScriptExecutor {
    fn new(
        global_script: Option<PathBuf>,
        rule_scripts: HashMap<String, PathBuf>,
        timeout_sec: u64,
        max_concurrent: usize,
    ) -> Self {
        Self {
            global_script,
            rule_scripts,
            timeout: Duration::from_secs(timeout_sec),
            max_concurrent,
            running_count: Arc::new(AtomicUsize::new(0)),
            total_launched: 0,
            total_skipped: 0,
            total_failed: 0,
        }
    }

    /// Check if any script is configured (globally or per-rule)
    fn has_scripts(&self) -> bool {
        self.global_script.is_some() || !self.rule_scripts.is_empty()
    }

    /// Resolve which script to execute for a given rule.
    /// Per-rule script takes precedence over global script.
    fn resolve_script(&self, rule_name: &str) -> Option<&Path> {
        self.rule_scripts
            .get(rule_name)
            .map(|p| p.as_path())
            .or(self.global_script.as_deref())
    }

    /// Execute the script for a trigger event (non-blocking).
    /// Spawns a child process in background with a watchdog thread for timeout.
    fn execute(&mut self, event: &TriggerEvent) {
        let script = match self.resolve_script(&event.rule_name) {
            Some(s) => s.to_path_buf(),
            None => return, // No script configured for this rule
        };

        // Check concurrency limit
        let current = self.running_count.load(Ordering::Relaxed);
        if current >= self.max_concurrent {
            self.total_skipped += 1;
            log::debug!(
                "trigger script skipped: concurrency limit reached ({}/{})",
                current,
                self.max_concurrent
            );
            return;
        }

        // Build environment variables
        let ts = format_ktime_to_wall(event.timestamp_ns);
        let severity = match event.severity {
            TriggerSeverity::Warning => "WARN",
            TriggerSeverity::Critical => "CRIT",
        };

        // Build key=value fields string (space-separated, no JSON dependency)
        let fields_str = event
            .fields
            .iter()
            .map(|(k, v)| format!("{}={}", k, v))
            .collect::<Vec<_>>()
            .join(" ");

        let mut envs: Vec<(String, String)> = vec![
            ("SYTOP_TRIGGER_RULE".to_string(), event.rule_name.clone()),
            ("SYTOP_TRIGGER_SEVERITY".to_string(), severity.to_string()),
            ("SYTOP_TRIGGER_TIMESTAMP".to_string(), ts),
            ("SYTOP_TRIGGER_FIELDS".to_string(), fields_str),
        ];

        // Add each field as SYTOP_TRIGGER_<KEY> (uppercase)
        for (k, v) in &event.fields {
            let env_key = format!("SYTOP_TRIGGER_{}", k.to_uppercase());
            envs.push((env_key, v.clone()));
        }

        // Spawn child process
        let result = Command::new(&script)
            .envs(envs)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn();

        match result {
            Ok(child) => {
                self.running_count.fetch_add(1, Ordering::Relaxed);
                self.total_launched += 1;

                // Spawn a watchdog thread to wait for the child and enforce timeout
                let running_count = Arc::clone(&self.running_count);
                let timeout = self.timeout;
                let script_path = script.clone();
                let rule_name = event.rule_name.clone();

                if let Err(e) = std::thread::Builder::new()
                    .name("trigger-script".to_string())
                    .spawn(move || {
                        Self::watchdog(child, timeout, &script_path, &rule_name, &running_count);
                    })
                {
                    self.running_count.fetch_sub(1, Ordering::Relaxed);
                    self.total_failed += 1;
                    log::warn!("trigger script: failed to spawn watchdog thread: {}", e);
                }
            }
            Err(e) => {
                self.total_failed += 1;
                log::warn!(
                    "trigger script: failed to execute {:?} for rule '{}': {}",
                    script,
                    event.rule_name,
                    e
                );
            }
        }
    }

    /// Watchdog: wait for child process with timeout enforcement.
    fn watchdog(
        mut child: std::process::Child,
        timeout: Duration,
        script_path: &Path,
        rule_name: &str,
        running_count: &AtomicUsize,
    ) {
        let start = Instant::now();
        let poll_interval = Duration::from_millis(100);

        loop {
            match child.try_wait() {
                Ok(Some(status)) => {
                    // Process exited
                    running_count.fetch_sub(1, Ordering::Relaxed);
                    if !status.success() {
                        log::warn!(
                            "trigger script {:?} (rule '{}') exited with {}",
                            script_path,
                            rule_name,
                            status
                        );
                    }
                    return;
                }
                Ok(None) => {
                    // Still running — check timeout
                    if start.elapsed() >= timeout {
                        log::warn!(
                            "trigger script {:?} (rule '{}') exceeded timeout ({:?}), killing",
                            script_path,
                            rule_name,
                            timeout
                        );
                        let _ = child.kill();
                        let _ = child.wait(); // reap zombie
                        running_count.fetch_sub(1, Ordering::Relaxed);
                        return;
                    }
                    std::thread::sleep(poll_interval);
                }
                Err(e) => {
                    log::warn!(
                        "trigger script {:?} (rule '{}'): wait error: {}",
                        script_path,
                        rule_name,
                        e
                    );
                    running_count.fetch_sub(1, Ordering::Relaxed);
                    return;
                }
            }
        }
    }

    /// Reap completed child processes (called from cleanup).
    /// Waits briefly for any remaining scripts to finish.
    fn wait_for_pending(&self) {
        let deadline = Instant::now() + Duration::from_secs(3);
        while self.running_count.load(Ordering::Relaxed) > 0 {
            if Instant::now() >= deadline {
                log::warn!(
                    "trigger script cleanup: {} scripts still running after timeout",
                    self.running_count.load(Ordering::Relaxed)
                );
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    }
}

// ============================================================================
// TriggerManager
// ============================================================================

/// Central trigger manager that orchestrates all trigger rules
pub struct TriggerManager {
    /// Active trigger rules
    rules: Vec<Box<dyn TriggerRule>>,
    /// Log writer with rotation
    writer: TriggerLogWriter,
    /// Per-rule rate limiters (keyed by rule name)
    rate_limiters: HashMap<String, RuleRateLimiter>,
    /// Script executor for running user-defined scripts on trigger events
    script_executor: ScriptExecutor,
    /// Statistics
    total_events: u64,
    total_suppressed: u64,
    events_per_rule: HashMap<String, u64>,
}

impl TriggerManager {
    /// Create TriggerManager from config, loading only enabled rules
    pub fn new(config: &TriggerConfig) -> Result<Self> {
        let mut rules: Vec<Box<dyn TriggerRule>> = Vec::new();
        let mut rate_limiters: HashMap<String, RuleRateLimiter> = HashMap::new();
        let global_rate_limit = config.rate_limit;

        for rule_config in &config.rules {
            if !rule_config.enabled {
                log::info!("trigger rule '{}' disabled, skipping", rule_config.name);
                continue;
            }

            let mut rule: Box<dyn TriggerRule> = match rule_config.name.as_str() {
                "sched_delay" => Box::new(sched_delay::SchedDelayRule::new(rule_config)),
                "long_vmexit" => Box::new(long_vmexit::LongVmexitRule::new(rule_config)),
                "long_dstate" => Box::new(long_dstate::LongDstateRule::new(rule_config)),
                "long_syscall" => Box::new(long_syscall::LongSyscallRule::new(rule_config)),
                _ => {
                    log::warn!("unknown trigger rule: '{}', skipping", rule_config.name);
                    continue;
                }
            };

            match rule.init() {
                Ok(()) => {
                    // Per-rule rate limit overrides global; default to global
                    let limit = rule_config.rate_limit.unwrap_or(global_rate_limit);
                    log::info!(
                        "trigger rule '{}' loaded successfully (rate_limit={}{})",
                        rule.name(),
                        if limit == 0 {
                            "unlimited".to_string()
                        } else {
                            format!("{}/min", limit)
                        },
                        if rule_config.rate_limit.is_some() {
                            ", per-rule override"
                        } else {
                            ""
                        }
                    );
                    rate_limiters.insert(rule.name().to_string(), RuleRateLimiter::new(limit));
                    rules.push(rule);
                }
                Err(e) => {
                    log::warn!(
                        "trigger rule '{}' failed to init: {:#}",
                        rule_config.name,
                        e
                    );
                }
            }
        }

        let writer = TriggerLogWriter::new(&config.output, config.max_size, config.max_files)?;

        // Build per-rule script map
        let mut rule_scripts = HashMap::new();
        for rule_config in &config.rules {
            if let Some(ref script) = rule_config.script {
                rule_scripts.insert(rule_config.name.clone(), script.clone());
            }
        }

        let script_executor = ScriptExecutor::new(
            config.script.clone(),
            rule_scripts,
            config.script_timeout_sec,
            config.script_max_concurrent,
        );

        if script_executor.has_scripts() {
            log::info!(
                "trigger script executor initialized (timeout={}s, max_concurrent={})",
                config.script_timeout_sec,
                config.script_max_concurrent
            );
        }

        Ok(Self {
            rules,
            writer,
            rate_limiters,
            script_executor,
            total_events: 0,
            total_suppressed: 0,
            events_per_rule: HashMap::new(),
        })
    }

    /// Number of active (loaded) rules
    pub fn active_rule_count(&self) -> usize {
        self.rules.len()
    }

    /// Drain pending events and write them to log.
    ///
    /// Events are subject to per-rule rate limiting. When a rule exceeds its
    /// rate limit, excess events are suppressed and a summary line is emitted.
    pub fn drain_and_write(&mut self) -> Result<u64> {
        let mut total = 0u64;
        let mut need_flush = false;

        for rule in &mut self.rules {
            let events = rule.drain_events();
            if events.is_empty() {
                continue;
            }

            let rule_name = rule.name().to_string();
            let mut limiter = self.rate_limiters.get_mut(&rule_name);

            for event in &events {
                let allowed = match limiter {
                    Some(ref mut lim) => lim.allow(),
                    None => true, // No limiter = unlimited
                };

                if allowed {
                    self.writer.write_event(event)?;
                    // Execute script if configured
                    self.script_executor.execute(event);
                    *self
                        .events_per_rule
                        .entry(event.rule_name.clone())
                        .or_insert(0) += 1;
                    total += 1;
                    need_flush = true;
                } else {
                    self.total_suppressed += 1;
                }
            }

            // Emit suppression summary if events were suppressed
            if let Some(ref mut lim) = limiter
                && let Some((count, duration)) = lim.take_suppression_summary()
            {
                let summary = TriggerEvent {
                    timestamp_ns: 0, // will use current wall time
                    rule_name: rule_name.clone(),
                    severity: TriggerSeverity::Warning,
                    fields: vec![
                        ("suppressed".to_string(), count.to_string()),
                        ("duration".to_string(), format!("{:.1}s", duration)),
                        ("rate_limit".to_string(), format!("{}/min", lim.max_per_min)),
                    ],
                };
                self.writer.write_event(&summary)?;
                need_flush = true;
                log::info!(
                    "trigger rate limit: suppressed {} '{}' events in {:.1}s (limit: {}/min)",
                    count,
                    rule_name,
                    duration,
                    lim.max_per_min
                );
            }
        }

        if need_flush {
            self.writer.flush()?;
        }
        self.total_events += total;
        Ok(total)
    }

    pub fn ring_buf_fds(&mut self) -> Vec<RawFd> {
        let mut fds = Vec::new();
        for rule in &mut self.rules {
            fds.extend(rule.ring_buf_fds());
        }
        fds
    }

    pub fn flush(&mut self) -> Result<()> {
        self.writer.flush()
    }

    /// Cleanup all rules and flush + fsync trigger log to disk.
    pub fn cleanup(&mut self) {
        for rule in &mut self.rules {
            rule.cleanup();
        }
        // Wait for any in-flight script executions to finish
        self.script_executor.wait_for_pending();
        if self.script_executor.total_launched > 0 {
            log::info!(
                "trigger scripts summary: launched={}, skipped={}, failed={}",
                self.script_executor.total_launched,
                self.script_executor.total_skipped,
                self.script_executor.total_failed
            );
        }
        // Ensure trigger log data is persisted to disk on shutdown
        if let Err(e) = self.writer.sync_all() {
            log::warn!("failed to sync trigger log on cleanup: {:#}", e);
        }
    }
}

impl Drop for TriggerManager {
    fn drop(&mut self) {
        self.cleanup();
    }
}

// ============================================================================
// DaemonComponent integration
// ============================================================================

/// Trigger daemon component — owns the runtime config and the monitor handle.
pub struct Trigger {
    config: TriggerConfig,
    monitor: Option<monitor::TriggerMonitor>,
}

impl DaemonComponent for Trigger {
    fn name(&self) -> &'static str {
        "trigger"
    }

    fn print_banner(&self, _config: &DaemonConfig) {
        print_config_banner(&self.config);
    }

    fn start(&mut self, _ctx: &mut StartContext) -> Result<()> {
        let monitor =
            monitor::start(&self.config).context("trigger monitor initialization failed")?;
        self.monitor = Some(monitor);
        Ok(())
    }

    fn stop(self: Box<Self>) -> Result<()> {
        if let Some(monitor) = self.monitor {
            monitor.stop()?;
        }
        Ok(())
    }
}

/// Construct a trigger component from daemon config.
/// Returns `Ok(None)` when triggers are disabled or no rules are configured.
pub fn build(config: &DaemonConfig) -> Result<Option<Box<dyn DaemonComponent>>> {
    let Some(trigger_config) = config.trigger_config() else {
        return Ok(None);
    };
    Ok(Some(Box::new(Trigger {
        config: trigger_config.clone(),
        monitor: None,
    })))
}

/// Render the `[trigger]` block of the startup banner.
fn print_config_banner(trigger: &TriggerConfig) {
    println!("  {}", styled_header("Trigger Rules"));
    println!("  {}", "─".repeat(44).dark_grey());
    for rule in &trigger.rules {
        if rule.enabled {
            let thresh = rule
                .threshold_us
                .map(|t| format!(" (≥{}μs)", t))
                .unwrap_or_default();
            println!(
                "    {} {}{}",
                "▸".green(),
                styled_val(&rule.name),
                styled_dim(&thresh)
            );
        }
    }
    println!(
        "    {} {}",
        styled_key("output  "),
        styled_dim(&trigger.output.display().to_string())
    );
    if let Some(ref script) = trigger.script {
        println!(
            "    {} {}",
            styled_key("script  "),
            styled_dim(&script.display().to_string())
        );
    }
    println!();
}

// ============================================================================
// StatusReporter implementation
// ============================================================================

/// Trigger status reporter for `daemon status` output.
pub struct StatusReporterImpl;

impl super::StatusReporter for StatusReporterImpl {
    fn print_toml_config(&self, toml: &DaemonTomlConfig) {
        let Some(ref trigger) = toml.trigger else {
            return;
        };
        let enabled = trigger.enabled.unwrap_or(false);
        if enabled {
            println!("  Trigger:     enabled");
            if let Some(ref rules) = trigger.rules {
                for rule in rules {
                    let rule_enabled = rule.enabled.unwrap_or(true);
                    let thresh = rule
                        .threshold_us
                        .map(|t| format!(" (≥{}us)", t))
                        .unwrap_or_default();
                    println!(
                        "    {} {}{}",
                        if rule_enabled { "▸" } else { "○" },
                        rule.name,
                        thresh
                    );
                }
            }
        } else {
            println!("  Trigger:     disabled");
        }
    }

    fn print_runtime_stats(&self, _output_dir: &str, _uptime_secs: u64, _pid: i32) -> bool {
        // Trigger subsystem has no runtime stats to print
        false
    }

    fn print_file_details(&self, _path: &std::path::Path, _name: &str) -> bool {
        // Trigger does not own any file types for detailed inspection
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct MockRule {
        available: bool,
        raw: Vec<Vec<u8>>,
        fd: Option<RawFd>,
        cleared: bool,
    }

    impl TriggerRule for MockRule {
        fn name(&self) -> &str {
            "mock"
        }

        fn init(&mut self) -> Result<()> {
            Ok(())
        }

        fn available_flag(&self) -> bool {
            self.available
        }

        fn set_available_flag(&mut self, available: bool) {
            self.available = available;
        }

        fn drain_raw(&mut self) -> Vec<Vec<u8>> {
            std::mem::take(&mut self.raw)
        }

        fn ring_buf_fd(&mut self) -> Option<RawFd> {
            self.fd
        }

        fn clear_prog(&mut self) {
            self.cleared = true;
            self.raw.clear();
        }

        fn decode_event(&mut self, data: &[u8]) -> Option<TriggerEvent> {
            let first = *data.first()?;
            if first == 0 {
                return None;
            }
            Some(TriggerEvent {
                timestamp_ns: u64::from(first),
                rule_name: "mock".to_string(),
                severity: TriggerSeverity::Warning,
                fields: Vec::new(),
            })
        }
    }

    #[test]
    fn default_methods_decode_drain_and_cleanup() {
        let mut rule = MockRule {
            available: true,
            raw: vec![vec![1], vec![0], vec![2]],
            fd: Some(7),
            cleared: false,
        };
        assert!(rule.available());
        assert_eq!(rule.ring_buf_fds(), vec![7]);
        assert_eq!(rule.name(), "mock");

        let events = rule.drain_events();
        assert_eq!(events.len(), 2);
        assert_eq!(events[0].timestamp_ns, 1);
        assert_eq!(events[1].timestamp_ns, 2);

        rule.cleanup();
        assert!(!rule.available());
        assert!(rule.cleared);
        assert!(rule.drain_events().is_empty());

        rule.cleanup();
        assert!(!rule.available());
    }
}
