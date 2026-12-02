// Daemon dry-run: validate the environment and estimate resource usage
// without actually starting the daemon.
//
// Focus: disk-space estimation. Other checks (root, paranoid level, fd
// limit, output dir writability, NUMA topology, reuse compatibility)
// surface fatal blockers before a real `daemon start`.

use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use crossterm::style::{Attribute, Stylize};
use serde::Serialize;

use super::config::{DaemonConfig, DaemonStartOptions, load_toml_config};
use super::util::{format_bytes, get_available_disk_space};

#[cfg(feature = "pmu")]
use super::pmu::startup::estimate_layout;
#[cfg(feature = "trigger")]
use super::trigger::TriggerConfig;

#[derive(Debug, Serialize)]
struct DryRunReport {
    config_file: PathBuf,
    output_dir: PathBuf,
    components: Vec<&'static str>,
    disk: DiskReport,
    #[cfg(feature = "pmu")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pmu: Option<PmuState>,
    blockers: Vec<String>,
    warnings: Vec<String>,
    passed: bool,
}

#[derive(Debug, Serialize)]
struct DiskReport {
    output_dir: PathBuf,
    available_kb: Option<u64>,
    estimates: Vec<DiskEstimate>,
    total_pre_allocated_kb: u64,
    total_steady_state_kb: u64,
    /// True when steady-state ceiling exceeds available space (informational).
    steady_state_exceeds_available: bool,
}

#[derive(Debug, Serialize)]
struct DiskEstimate {
    component: &'static str,
    /// Pre-allocated size (KiB) that exists immediately after `daemon start`.
    pre_allocated_kb: u64,
    /// Steady-state ceiling in KiB — the largest the on-disk footprint will
    /// reach under the configured rotation/retention policy. Equals
    /// `pre_allocated_kb` when the file is fixed-size.
    steady_state_kb: u64,
    notes: Vec<String>,
}

/// State of any pre-existing `.pmu` file in `output_dir` and whether the
/// daemon would reuse it on the next `daemon start`.
#[cfg(feature = "pmu")]
#[derive(Debug, Serialize)]
struct PmuState {
    #[serde(skip_serializing_if = "Option::is_none")]
    existing_file: Option<PathBuf>,
    #[serde(skip_serializing_if = "Option::is_none")]
    size_kb: Option<u64>,
    /// `Some(true)` = reusable as-is. `Some(false)` = present but
    /// incompatible (start would fail without `--clean`). `None` = no
    /// existing file.
    #[serde(skip_serializing_if = "Option::is_none")]
    compatible: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    incompatible_reason: Option<String>,
    /// Final reuse decision: true iff a compatible file exists AND
    /// `clean` is false.
    will_reuse: bool,
}

/// Convert bytes to KiB, rounding up so non-zero sizes never collapse to 0.
fn to_kb(bytes: u64) -> u64 {
    bytes.div_ceil(1024)
}

pub fn run_dryrun(config_path: &Path, json: bool) -> Result<()> {
    let report = build_report(config_path)?;

    if json {
        let s = serde_json::to_string_pretty(&report)
            .context("failed to serialize dry-run report as JSON")?;
        println!("{}", s);
    } else {
        render_text(&report);
    }

    if report.passed {
        Ok(())
    } else {
        anyhow::bail!("dry-run found {} blocker(s)", report.blockers.len());
    }
}

fn build_report(config_path: &Path) -> Result<DryRunReport> {
    let toml = load_toml_config(config_path)
        .map_err(|error| anyhow::anyhow!("failed to load config {:?}: {}", config_path, error))?;

    let cfg = DaemonConfig::from_toml(
        &toml,
        DaemonStartOptions {
            config_path: config_path.to_path_buf(),
            pid_file: PathBuf::from("/var/run/systop.pid"),
            foreground: false,
            clean: false,
            default_output_dir: PathBuf::from("/var/log/systop"),
        },
    )?;

    let mut blockers: Vec<String> = Vec::new();
    let mut warnings: Vec<String> = Vec::new();

    check_root(&mut blockers);
    check_output_dir(&cfg.output_dir, &mut blockers);
    check_log_dir(cfg.log_dir.as_deref(), &cfg.output_dir, &mut blockers);
    check_fd_limit(&mut warnings);

    #[cfg(feature = "pmu")]
    check_perf_event_paranoid(&mut warnings);
    #[cfg(feature = "pmu")]
    let pmu_state = inspect_pmu_state(&cfg, &mut blockers);
    #[cfg(feature = "timeline")]
    if let Some(taskstate) = &cfg.taskstate_config {
        if let Err(error) = super::timeline::taskstate::collector_preflight(taskstate) {
            blockers.push(format!("timeline: {error:#}"));
        }
        warnings.push("timeline: static format/proc checks only; BPF permissions, verifier and actual dual-stack self-test are checked at startup. S/D capture precedes duration filtering; user frame-pointer stacks may be partial".into());
    }

    let estimates = collect_estimates(&cfg);
    let disk = build_disk_report(&cfg.output_dir, estimates, &mut blockers);
    let components = active_components(&cfg);

    let passed = blockers.is_empty();

    Ok(DryRunReport {
        config_file: config_path.to_path_buf(),
        output_dir: cfg.output_dir.clone(),
        components,
        disk,
        #[cfg(feature = "pmu")]
        pmu: pmu_state,
        blockers,
        warnings,
        passed,
    })
}

fn check_root(blockers: &mut Vec<String>) {
    let euid = unsafe { libc::geteuid() };
    if euid != 0 {
        blockers.push(format!(
            "systop daemon requires root privileges (euid={}, expected 0)",
            euid
        ));
    }
}

fn check_output_dir(dir: &Path, blockers: &mut Vec<String>) {
    let target = if dir.exists() {
        dir.to_path_buf()
    } else {
        match dir.parent() {
            Some(p) if p.as_os_str().is_empty() => PathBuf::from("."),
            Some(p) => p.to_path_buf(),
            None => PathBuf::from("/"),
        }
    };
    if dir.exists() {
        if let Err(e) = fs::metadata(dir).and_then(|m| {
            if m.is_dir() {
                Ok(())
            } else {
                Err(std::io::Error::other(format!(
                    "{:?} is not a directory",
                    dir
                )))
            }
        }) {
            blockers.push(format!("output_dir {:?} unusable: {}", dir, e));
            return;
        }
    } else if !target.exists() {
        blockers.push(format!(
            "output_dir {:?} does not exist and parent {:?} is missing",
            dir, target
        ));
        return;
    }

    let probe = target.join(".systop-dryrun.probe");
    match fs::File::create(&probe) {
        Ok(_) => {
            let _ = fs::remove_file(&probe);
        }
        Err(e) => blockers.push(format!(
            "cannot write to {} (output_dir or its parent): {}",
            target.display(),
            e
        )),
    }
}

fn check_log_dir(log_dir: Option<&Path>, output_dir: &Path, blockers: &mut Vec<String>) {
    let Some(log_dir) = log_dir else {
        return;
    };
    if log_dir == output_dir {
        return;
    }
    check_output_dir(log_dir, blockers);
}

fn check_fd_limit(warnings: &mut Vec<String>) {
    let mut rlim: libc::rlimit = unsafe { std::mem::zeroed() };
    let ret = unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut rlim) };
    if ret != 0 {
        warnings.push("getrlimit(RLIMIT_NOFILE) failed; daemon will retry at start".to_string());
        return;
    }
    let hard = rlim.rlim_max;
    if hard != libc::RLIM_INFINITY && hard < 65536 {
        warnings.push(format!(
            "RLIMIT_NOFILE hard={} (<65536); large machines may exhaust fds for perf_event_open",
            hard
        ));
    }
}

#[cfg(feature = "pmu")]
fn check_perf_event_paranoid(warnings: &mut Vec<String>) {
    let level = crate::collector::msr::perf_event_paranoid();
    if level > 1 {
        warnings.push(format!(
            "kernel.perf_event_paranoid={} (>1); PMU sampling may be denied unless run as root \
             or paranoid lowered to <=1",
            level
        ));
    }
}

#[cfg(feature = "pmu")]
fn inspect_pmu_state(cfg: &DaemonConfig, blockers: &mut Vec<String>) -> Option<PmuState> {
    let pmu_cfg = cfg.pmu_config()?;

    let explicit_output = if pmu_cfg.output_explicit {
        Some(pmu_cfg.output_path.as_path())
    } else {
        None
    };
    let pair = super::pmu::reuse::find_latest_pmu_pair(&cfg.output_dir, explicit_output);

    let Some(pair) = pair else {
        return Some(PmuState {
            existing_file: None,
            size_kb: None,
            compatible: None,
            incompatible_reason: None,
            will_reuse: false,
        });
    };

    let size_kb = fs::metadata(&pair.pmu).ok().map(|m| to_kb(m.len()));

    let (compatible, incompatible_reason) = match super::pmu::startup::decide_startup_mode(cfg) {
        Ok(_) => (Some(true), None),
        Err(e) => {
            let reason = format!("{}", e);
            if !cfg.clean {
                blockers.push(format!(
                    "existing PMU file is incompatible with current config: {} (rerun with \
                     `--clean` on `daemon start` to discard history)",
                    reason
                ));
            }
            (Some(false), Some(reason))
        }
    };

    let will_reuse = !cfg.clean && compatible == Some(true);

    Some(PmuState {
        existing_file: Some(pair.pmu),
        size_kb,
        compatible,
        incompatible_reason,
        will_reuse,
    })
}

#[cfg_attr(
    not(any(
        feature = "pmu",
        feature = "timeline",
        feature = "module",
        feature = "trigger"
    )),
    allow(unused_mut, unused_variables)
)]
fn collect_estimates(cfg: &DaemonConfig) -> Vec<DiskEstimate> {
    let mut out = Vec::new();

    #[cfg(feature = "timeline")]
    if let Some(taskstate) = &cfg.taskstate_config {
        use crate::daemon::timeline::taskstate::lifecycle;

        let capacity_bytes = taskstate.capacity_mb.saturating_mul(1024 * 1024);
        // Read-only: dryrun must report the reuse/cleanup decision without
        // deleting anything or rewriting the configured stub path.
        let dir = taskstate
            .output
            .parent()
            .unwrap_or(std::path::Path::new("."));
        let plan = lifecycle::plan_for(dir, &taskstate.output, capacity_bytes);
        let mode = if plan.decision.is_reuse() {
            format!("reuse [REUSED] {}", plan.decision.path().display())
        } else {
            format!("create [NEW] {}", plan.decision.path().display())
        };
        out.push(DiskEstimate {
            component: "taskstate",
            pre_allocated_kb: taskstate.capacity_mb * 1024,
            // Single-file ring: the ceiling is exactly one capacity_mb file.
            steady_state_kb: taskstate.capacity_mb * 1024,
            notes: vec![
                format!(
                    "single-file ring, hard ceiling {} MiB (capacity_mb), {}",
                    capacity_bytes / (1024 * 1024),
                    mode
                ),
                format!(
                    "existing segments: {} ({} bytes); would remove {} legacy segment(s) on startup; --clean clears all first",
                    plan.existing_count,
                    plan.existing_bytes,
                    plan.delete_paths.len()
                ),
                "startup removes every timeline-*.taskstate except the reused one (ordinary, non-hardlinked files only); an incompatible ring (reboot/PMU rebuild/capacity change) is rebuilt automatically, discarding its retained records".into(),
                "BPF payload: bounded 16384 thread/context/wake entries, 4096 candidates and 16384 stacks x 32 addresses; 16 perf pages per online CPU, map bookkeeping is additional".into(),
            ],
        });
    }

    #[cfg(feature = "pmu")]
    if let Some(pmu) = cfg.pmu_config() {
        match estimate_layout(cfg) {
            Ok(layout) => {
                let mut notes = vec![
                    format!(
                        "header={} + ring={} × {} NUMA node(s)",
                        format_bytes(layout.header_size),
                        format_bytes(layout.ring_buffer_stride),
                        layout.num_numa_nodes,
                    ),
                    format!(
                        "callchain dict region={}, metadata filename ring={}",
                        format_bytes(pmu.callchain_dict_region_mb * 1024 * 1024),
                        format_bytes(pmu.metadata_filename_ring_mb * 1024 * 1024),
                    ),
                    format!(
                        "mmap pool={} (from mmap_pool_mb), pid record array={} (pid_max × {} gen)",
                        format_bytes(layout.mmap_pool_size),
                        format_bytes(layout.task_records_size),
                        pmu.task_pid_generation_depth,
                    ),
                ];
                if pmu.mode == "freq" {
                    notes.push(format!(
                        "raw events grow at file tail (~freq {}Hz × CPUs sampled)",
                        pmu.freq
                    ));
                } else {
                    notes.push(format!(
                        "raw events grow at file tail (~period {} events)",
                        pmu.period
                    ));
                }
                out.push(DiskEstimate {
                    component: "pmu",
                    pre_allocated_kb: to_kb(layout.file_size),
                    steady_state_kb: to_kb(layout.file_size),
                    notes,
                });
            }
            Err(e) => {
                out.push(DiskEstimate {
                    component: "pmu",
                    pre_allocated_kb: 0,
                    steady_state_kb: 0,
                    notes: vec![format!("layout estimation failed: {}", e)],
                });
            }
        }
    }

    #[cfg(feature = "module")]
    if let Some(mc) = cfg.module_config()
        && !mc.modules.is_empty()
    {
        let rotate_min = mc.data_rotate_interval_sec / 60;
        let max_age_h = mc.max_age_sec / 3600;
        let est_files = (mc.max_age_sec / mc.data_rotate_interval_sec.max(1)).max(1);
        out.push(DiskEstimate {
            component: "module",
            pre_allocated_kb: 0,
            steady_state_kb: 0,
            notes: vec![
                format!("modules: {}", mc.modules.join(", ")),
                format!(
                    "rotate every {} min, retention {} h → up to {} .dat file(s) on disk",
                    rotate_min, max_age_h, est_files
                ),
                "size depends on collected payload; observed ~1-10 MB/h per active module"
                    .to_string(),
            ],
        });
    }

    #[cfg(feature = "trigger")]
    if let Some(tc) = cfg.trigger_config() {
        out.push(trigger_estimate(tc));
    }

    out
}

#[cfg(feature = "trigger")]
fn trigger_estimate(tc: &TriggerConfig) -> DiskEstimate {
    let total = tc.max_size.saturating_mul(u64::from(tc.max_files) + 1);
    DiskEstimate {
        component: "trigger",
        pre_allocated_kb: 0,
        steady_state_kb: to_kb(total),
        notes: vec![
            format!("output: {}", tc.output.display()),
            format!(
                "rotation: 1 active + {} archived × {} each",
                tc.max_files,
                format_bytes(tc.max_size)
            ),
        ],
    }
}

fn build_disk_report(
    output_dir: &Path,
    estimates: Vec<DiskEstimate>,
    blockers: &mut Vec<String>,
) -> DiskReport {
    let available_bytes = get_available_disk_space(output_dir);

    let mut total_pre_kb = 0u64;
    let mut total_steady_kb = 0u64;
    for e in &estimates {
        total_pre_kb = total_pre_kb.saturating_add(e.pre_allocated_kb);
        total_steady_kb = total_steady_kb.saturating_add(e.steady_state_kb);
    }

    let mut steady_state_exceeds_available = false;
    if let Some(b) = available_bytes {
        let avail_kb = to_kb(b);
        if total_pre_kb > avail_kb {
            blockers.push(format!(
                "pre-allocated {} exceeds available {} on {}",
                format_bytes(total_pre_kb.saturating_mul(1024)),
                format_bytes(b),
                output_dir.display(),
            ));
        } else if total_steady_kb > avail_kb {
            steady_state_exceeds_available = true;
        }
    }

    DiskReport {
        output_dir: output_dir.to_path_buf(),
        available_kb: available_bytes.map(to_kb),
        estimates,
        total_pre_allocated_kb: total_pre_kb,
        total_steady_state_kb: total_steady_kb,
        steady_state_exceeds_available,
    }
}

#[cfg_attr(
    not(any(
        feature = "pmu",
        feature = "timeline",
        feature = "module",
        feature = "trigger"
    )),
    allow(unused_mut, unused_variables)
)]
fn active_components(cfg: &DaemonConfig) -> Vec<&'static str> {
    let mut active: Vec<&'static str> = Vec::new();
    #[cfg(feature = "pmu")]
    if cfg.pmu_config().is_some() {
        active.push("pmu");
    }
    #[cfg(feature = "timeline")]
    if cfg.taskstate_config.is_some() {
        active.push("taskstate");
    }
    #[cfg(feature = "module")]
    if cfg.has_modules() {
        active.push("module");
    }
    #[cfg(feature = "trigger")]
    if cfg.trigger_config().is_some() {
        active.push("trigger");
    }
    let _ = cfg;
    active
}

// ============================================================================
// Text renderer
// ============================================================================

fn render_text(r: &DryRunReport) {
    print_banner();

    println!("  {}", header("Configuration"));
    println!("    config file:  {}", r.config_file.display());
    println!("    output_dir:   {}", r.output_dir.display());
    println!();

    #[cfg(feature = "pmu")]
    if let Some(p) = &r.pmu {
        print_pmu_state_text(p);
    }

    print_disk_section_text(&r.disk);
    print_components_section_text(&r.components);

    println!();
    if r.passed {
        println!(
            "  {}  {}",
            "✓".green().attribute(Attribute::Bold),
            "dry-run passed — environment is ready to start systop"
                .green()
                .attribute(Attribute::Bold)
        );
    } else {
        println!(
            "  {}  {}",
            "✗".red().attribute(Attribute::Bold),
            "dry-run failed — fix the blockers below before `daemon start`"
                .red()
                .attribute(Attribute::Bold)
        );
        for b in &r.blockers {
            println!("  {}  {}", "✗".red().attribute(Attribute::Bold), b);
        }
    }
    for w in &r.warnings {
        println!("  {}  {}", "!".yellow().attribute(Attribute::Bold), w);
    }
    println!();
}

#[cfg(feature = "pmu")]
fn print_pmu_state_text(p: &PmuState) {
    println!("  {}", header("PMU state"));
    match &p.existing_file {
        Some(path) => {
            let size = p
                .size_kb
                .map(|kb| format_bytes(kb.saturating_mul(1024)))
                .unwrap_or_else(|| "?".to_string());
            println!("    existing file: {} ({})", path.display(), size);
            match p.compatible {
                Some(true) if p.will_reuse => {
                    println!("    status:        compatible — will be reused on `daemon start`")
                }
                Some(true) => {
                    println!("    status:        compatible (clean=true → would be discarded)")
                }
                Some(false) => {
                    println!(
                        "    status:        incompatible — `daemon start` will fail without --clean"
                    );
                    if let Some(r) = &p.incompatible_reason {
                        println!("    reason:        {}", r);
                    }
                }
                None => {}
            }
        }
        None => {
            println!("    existing file: (none — fresh start)");
        }
    }
    println!();
}

fn print_disk_section_text(d: &DiskReport) {
    println!("  {}", header("Disk usage estimate"));

    match d.available_kb {
        Some(kb) => println!(
            "    available:    {} on {}",
            format_bytes(kb.saturating_mul(1024)),
            d.output_dir.display()
        ),
        None => println!(
            "    available:    (statvfs failed for {})",
            d.output_dir.display()
        ),
    }

    if d.estimates.is_empty() {
        println!("    (no components produce on-disk data)");
        println!();
        return;
    }

    println!(
        "    {:<10} {:>14} {:>14}",
        "component", "pre-allocated", "steady-state"
    );
    for e in &d.estimates {
        println!(
            "    {:<10} {:>14} {:>14}",
            e.component,
            format_bytes(e.pre_allocated_kb.saturating_mul(1024)),
            format_bytes(e.steady_state_kb.saturating_mul(1024)),
        );
        for note in &e.notes {
            println!("      · {}", note);
        }
    }
    println!(
        "    {:<10} {:>14} {:>14}",
        "TOTAL",
        format_bytes(d.total_pre_allocated_kb.saturating_mul(1024)),
        format_bytes(d.total_steady_state_kb.saturating_mul(1024)),
    );

    if d.steady_state_exceeds_available
        && let Some(kb) = d.available_kb
    {
        println!(
            "    {}  steady-state {} > available {}; expect rotation-driven evictions",
            "!".yellow().attribute(Attribute::Bold),
            format_bytes(d.total_steady_state_kb.saturating_mul(1024)),
            format_bytes(kb.saturating_mul(1024)),
        );
    }
    println!();
}

fn print_components_section_text(active: &[&'static str]) {
    println!("  {}", header("Components"));
    if active.is_empty() {
        println!("    (none — daemon would refuse to start)");
    } else {
        println!("    enabled: {}", active.join(", "));
    }
    println!();
}

fn header(s: &str) -> String {
    format!("{}", s.bold().cyan())
}

fn print_banner() {
    println!();
    println!("  {}", "systop daemon dry-run".bold().cyan());
    println!("  {}", "─".repeat(44).dark_grey());
}
