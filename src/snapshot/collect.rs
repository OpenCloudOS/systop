// Snapshot data collection.
//
// Gathers a one-shot diagnostic snapshot of the current system state by reusing
// the existing collectors (PSI, processes, cgroups, memory) plus D-state kernel
// stacks. The result is a serializable `Snapshot` that `format.rs` renders to
// text or JSON.

use serde::Serialize;

use crate::collector::psi::PsiCollector;
use crate::top::cg::collector::CgroupCollector;
use crate::top::home::collector::SystemInfo;
use crate::top::home::process::{ProcessCollector, ProcessSortField};
use crate::top::mem::collector::MemCollector;

/// One pressure resource's avg10 some/full (percent).
#[derive(Debug, Clone, Default, Serialize)]
pub struct PsiSnap {
    pub some_avg10: f32,
    pub full_avg10: f32,
}

/// A single top process row.
#[derive(Debug, Clone, Serialize)]
pub struct ProcSnap {
    pub pid: u32,
    pub comm: String,
    pub cpu_pct: f64,
    pub rss_kb: u64,
    pub state: char,
    pub io_read_bytes: u64,
    pub io_write_bytes: u64,
}

/// A cgroup that is throttled or has had OOM kills (alerting subset).
#[derive(Debug, Clone, Serialize)]
pub struct CgroupAlertSnap {
    pub name: String,
    pub runtime: String,
    pub cpu_pct: f64,
    pub throttle_pct: f64,
    pub oom_kill: u64,
}

/// A D-state (uninterruptible sleep) process and its kernel stack.
#[derive(Debug, Clone, Serialize)]
pub struct DStateStackSnap {
    pub pid: u32,
    pub comm: String,
    pub stack: Vec<String>,
}

/// Full system snapshot.
#[derive(Debug, Clone, Serialize)]
pub struct Snapshot {
    pub timestamp: String,
    pub host: String,
    pub kernel: String,
    pub arch: String,
    pub uptime: String,
    pub load1: f64,
    pub load5: f64,
    pub load15: f64,

    pub psi_cpu: Option<PsiSnap>,
    pub psi_mem: Option<PsiSnap>,
    pub psi_io: Option<PsiSnap>,

    pub mem_total_kb: u64,
    pub mem_used_kb: u64,
    pub mem_available_kb: u64,

    pub cgroup_mode: String,
    pub container_count: usize,
    pub cgroups_alert: Vec<CgroupAlertSnap>,

    pub top_processes: Vec<ProcSnap>,
    pub dstate_stacks: Vec<DStateStackSnap>,
}

/// Options controlling snapshot collection.
pub struct SnapshotOptions {
    pub top_n: usize,
    pub include_stacks: bool,
    /// Sampling interval (seconds) used to derive rates between two reads.
    pub interval_secs: f64,
}

impl Default for SnapshotOptions {
    fn default() -> Self {
        Self {
            top_n: 20,
            include_stacks: false,
            interval_secs: 1.0,
        }
    }
}

/// Collect a snapshot. This performs two sampling passes separated by
/// `interval_secs` so that CPU%, throttle%, and PSI stall rates are meaningful.
pub fn collect(opts: &SnapshotOptions) -> Snapshot {
    let sys = SystemInfo::collect();
    let load = read_loadavg();

    // Collectors that need two passes for deltas.
    let mut psi = PsiCollector::new();
    let mut cg = CgroupCollector::with_top_n(opts.top_n.max(50));
    let mut procs = ProcessCollector::new();
    let mut mem = MemCollector::new().ok();

    // First pass (baseline).
    let _ = psi.collect(opts.interval_secs);
    let _ = cg.collect();
    procs.collect();

    std::thread::sleep(std::time::Duration::from_secs_f64(opts.interval_secs));

    // Second pass (rates now valid).
    let _ = psi.collect(opts.interval_secs);
    let _ = cg.collect();
    procs.collect();
    procs.sort_by(ProcessSortField::Cpu, false, opts.top_n);
    if let Some(m) = mem.as_mut() {
        let _ = m.collect();
    }

    // PSI
    let (psi_cpu, psi_mem, psi_io) = if psi.available() {
        (
            Some(PsiSnap {
                some_avg10: psi.cpu.some.avg10,
                full_avg10: psi.cpu.full.avg10,
            }),
            Some(PsiSnap {
                some_avg10: psi.memory.some.avg10,
                full_avg10: psi.memory.full.avg10,
            }),
            Some(PsiSnap {
                some_avg10: psi.io.some.avg10,
                full_avg10: psi.io.full.avg10,
            }),
        )
    } else {
        (None, None, None)
    };

    // Memory totals (sum NUMA nodes, mirroring HomeCollector::aggregate_mem).
    let (mem_total_kb, mem_available_kb) = mem
        .as_ref()
        .map(|m| {
            let total: u64 = m.numa_info.iter().map(|n| n.total).sum();
            let avail: u64 = m.numa_info.iter().map(|n| n.available).sum();
            (total, avail)
        })
        .unwrap_or((0, 0));
    let mem_used_kb = mem_total_kb.saturating_sub(mem_available_kb);

    // Cgroup alerts: throttled or OOM-killed.
    let cgroups_alert: Vec<CgroupAlertSnap> = cg
        .cgroups
        .iter()
        .filter(|s| s.throttle_pct > 0.0 || s.mem_oom_kill > 0)
        .take(opts.top_n)
        .map(|s| CgroupAlertSnap {
            name: s.container.display_name.clone(),
            runtime: s
                .container
                .runtime
                .map(|r| r.label())
                .unwrap_or("-")
                .to_string(),
            cpu_pct: s.cpu_pct,
            throttle_pct: s.throttle_pct,
            oom_kill: s.mem_oom_kill,
        })
        .collect();

    // Top processes.
    let top_processes: Vec<ProcSnap> = procs
        .all
        .iter()
        .take(opts.top_n)
        .map(|p| ProcSnap {
            pid: p.pid,
            comm: p.command.clone(),
            cpu_pct: p.cpu_pct,
            rss_kb: p.rss_kb,
            state: p.state,
            io_read_bytes: p.io_read_bytes,
            io_write_bytes: p.io_write_bytes,
        })
        .collect();

    // D-state kernel stacks (best-effort; needs privilege to read /proc/<pid>/stack).
    let dstate_stacks = if opts.include_stacks {
        collect_dstate_stacks(&procs)
    } else {
        Vec::new()
    };

    Snapshot {
        timestamp: now_string(),
        host: sys.hostname.clone(),
        kernel: sys.kernel_version.clone(),
        arch: sys.arch.clone(),
        uptime: sys.uptime_str(),
        load1: load.0,
        load5: load.1,
        load15: load.2,
        psi_cpu,
        psi_mem,
        psi_io,
        mem_total_kb,
        mem_used_kb,
        mem_available_kb,
        cgroup_mode: cg.mode().label().to_string(),
        container_count: cg.container_count,
        cgroups_alert,
        top_processes,
        dstate_stacks,
    }
}

/// Read /proc/<pid>/stack for every D-state process in the list.
fn collect_dstate_stacks(procs: &ProcessCollector) -> Vec<DStateStackSnap> {
    let mut out = Vec::new();
    for p in procs.all.iter().filter(|p| p.state == 'D') {
        let path = format!("/proc/{}/stack", p.pid);
        let stack = match std::fs::read_to_string(&path) {
            Ok(content) => content
                .lines()
                .filter_map(|l| {
                    // Format: "[<0>] func+0x.../0x..." — keep the symbol part.
                    l.split_once("] ").map(|(_, sym)| sym.trim().to_string())
                })
                .collect::<Vec<_>>(),
            Err(_) => continue,
        };
        if !stack.is_empty() {
            out.push(DStateStackSnap {
                pid: p.pid,
                comm: p.command.clone(),
                stack,
            });
        }
    }
    out
}

fn read_loadavg() -> (f64, f64, f64) {
    std::fs::read_to_string("/proc/loadavg")
        .ok()
        .and_then(|s| {
            let parts: Vec<&str> = s.split_whitespace().collect();
            if parts.len() >= 3 {
                Some((
                    parts[0].parse().unwrap_or(0.0),
                    parts[1].parse().unwrap_or(0.0),
                    parts[2].parse().unwrap_or(0.0),
                ))
            } else {
                None
            }
        })
        .unwrap_or((0.0, 0.0, 0.0))
}

/// Current wall-clock time as "YYYY-MM-DD HH:MM:SS.mmm" via chrono.
fn now_string() -> String {
    chrono::Local::now()
        .format("%Y-%m-%d %H:%M:%S%.3f")
        .to_string()
}
