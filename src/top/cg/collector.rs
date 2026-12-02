// cgroup / container data collector
//
// Walks the cgroup tree (v1 cpu controller or v2 unified) and collects a
// unified `CgroupStat` per active cgroup: CPU usage (delta-derived %), CFS
// throttle counters, memory usage/limit, pid counts. Container/runtime info is
// parsed from the path. Only cgroups with resident processes are reported, and
// the list is truncated to top-N by the active sort key.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::Instant;

use crate::collector::zero_copy::{HeapBufferReader, parse_u64_from_bytes};

use super::detect::{
    CgroupLayout, CgroupMode, ContainerInfo, is_container, parse_container, relative_path,
};

/// History length for the throttle sparkline (per cgroup).
const THROTTLE_HISTORY: usize = 60;

/// Sort key for the cgroup list view.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CgroupSort {
    Cpu,
    Throttle,
    Rss,
    Pids,
}

impl CgroupSort {
    pub fn label(&self) -> &'static str {
        match self {
            CgroupSort::Cpu => "CPU%",
            CgroupSort::Throttle => "THrtl%",
            CgroupSort::Rss => "RSS",
            CgroupSort::Pids => "PIDS",
        }
    }
    pub fn next(&self) -> Self {
        match self {
            CgroupSort::Cpu => CgroupSort::Throttle,
            CgroupSort::Throttle => CgroupSort::Rss,
            CgroupSort::Rss => CgroupSort::Pids,
            CgroupSort::Pids => CgroupSort::Cpu,
        }
    }
}

/// Unified per-cgroup statistics (version-agnostic; filled by v1/v2 readers).
#[derive(Debug, Clone, Default)]
pub struct CgroupStat {
    /// Normalized relative path, e.g. "/docker/abc" or "/kubepods.slice/...".
    pub path: String,
    pub container: ContainerInfo,
    /// Number of processes resident in this cgroup (from cgroup.procs).
    pub proc_count: u32,

    // --- CPU ---
    /// CPU usage as percent of one core (100% = 1 core fully used).
    pub cpu_pct: f64,
    /// CFS quota in microseconds per period (None = unlimited / "max").
    pub cpu_quota_us: Option<u64>,
    pub cpu_period_us: u64,
    /// Number of enforcement periods (cumulative).
    pub nr_periods: u64,
    /// Number of throttled periods (cumulative).
    pub nr_throttled: u64,
    /// Throttled time over the last interval, in microseconds.
    pub throttled_delta_us: u64,
    /// Throttle ratio over the interval: throttled_delta / interval (0..1+).
    pub throttle_pct: f64,

    // --- Memory ---
    pub mem_current_bytes: u64,
    /// Memory limit in bytes (None = unlimited).
    pub mem_max_bytes: Option<u64>,
    /// Cumulative OOM kills observed for this cgroup.
    pub mem_oom_kill: u64,

    // --- Pids ---
    pub pids_current: u64,
    pub pids_max: Option<u64>,
}

impl CgroupStat {
    /// Memory usage ratio vs. limit (0..1), None if unlimited.
    pub fn mem_ratio(&self) -> Option<f64> {
        match self.mem_max_bytes {
            Some(max) if max > 0 => Some(self.mem_current_bytes as f64 / max as f64),
            _ => None,
        }
    }
    pub fn is_container(&self) -> bool {
        is_container(&self.container)
    }
}

/// Per-cgroup raw counters retained across collects for delta computation.
/// Ticks a cached cgroup limit is reused before it is re-read.
///
/// Quotas and limits only change when an operator reconfigures the cgroup, so
/// re-reading them every tick is ~44% of this collector's file reads spent on
/// values that never move. They are still refreshed periodically so a runtime
/// reconfiguration is picked up rather than requiring a restart.
const LIMIT_CACHE_TICKS: u64 = 30;

/// Ticks between full re-scans of the cgroup tree.
///
/// Walking the tree and reading every `cgroup.procs` to decide which cgroups
/// are live is the most expensive part of a collect — `cgroup.procs` is far
/// slower to read than a plain counter file, and it is read once per directory
/// rather than once per live cgroup. The set changes only when containers start
/// or stop, so re-scanning every few ticks keeps it fresh enough while removing
/// the walk from most ticks.
const DIR_CACHE_TICKS: u64 = 5;

/// Ticks between reads of cumulative / low-frequency counters.
///
/// `oom_kill` is cumulative and OOM events are rare; `pids.current` moves only
/// as processes fork and exit. A few ticks of lag is invisible on screen.
const SLOW_CACHE_TICKS: u64 = 5;

#[derive(Debug, Clone, Default)]
struct PrevCounters {
    cpu_usage_ns: u64,
    throttled_us: u64,
    /// Cached limits, re-read every [`LIMIT_CACHE_TICKS`] ticks.
    cpu_quota_us: Option<i64>,
    cpu_period_us: u64,
    mem_max_bytes: Option<u64>,
    pids_max: Option<u64>,
    /// `None` until the limits have been read once.
    limits_tick: Option<u64>,
    /// Cached slow counters, re-read every [`SLOW_CACHE_TICKS`] ticks.
    oom_kill: u64,
    pids_current: u64,
    slow_tick: Option<u64>,
}

/// Whether a value cached at `cached_at` has outlived `ttl` ticks.
fn cache_stale(cached_at: Option<u64>, tick: u64, ttl: u64) -> bool {
    match cached_at {
        None => true,
        Some(t) => tick.saturating_sub(t) >= ttl,
    }
}

/// cgroup collector.
/// Cgroup snapshot: render data + throttle histories.
pub struct CgSnapshot {
    pub cgroups: Vec<CgroupStat>,
    pub sort: CgroupSort,
    pub mode: CgroupMode,
    pub available: bool,
    pub throttle_history: HashMap<String, std::collections::VecDeque<u64>>,
}

pub struct CgroupCollector {
    layout: CgroupLayout,
    reader: HeapBufferReader,
    /// Top-N cap on the reported cgroup list.
    pub top_n: usize,
    pub sort: CgroupSort,
    /// Active cgroup stats from the last collect, sorted by `sort`.
    pub cgroups: Vec<CgroupStat>,
    /// Aggregate counters for the homepage panel.
    pub container_count: usize,
    pub throttled_count: usize,
    pub oom_total_recent: u64,

    /// Delta state keyed by cgroup relative path.
    prev: HashMap<String, PrevCounters>,
    /// Throttle history (throttled_delta_us per tick) keyed by path.
    throttle_history: HashMap<String, std::collections::VecDeque<u64>>,
    /// Baseline OOM totals for "recent" delta, keyed by path.
    oom_baseline: HashMap<String, u64>,
    last_collect: Option<Instant>,
    /// Tick counter driving the limit / slow-counter caches.
    collect_count: u64,
    /// Active (dir, process count) pairs plus the tick they were scanned at.
    dir_cache: Option<(u64, Vec<(PathBuf, u32)>)>,
    /// Files read so far — test-only instrumentation for the caching above.
    #[cfg(test)]
    read_count: u64,
}

impl CgroupCollector {
    pub fn new() -> Self {
        Self::with_top_n(100)
    }

    pub fn with_top_n(top_n: usize) -> Self {
        Self {
            layout: CgroupLayout::detect(),
            reader: HeapBufferReader::new(8192),
            top_n: top_n.clamp(10, 500),
            sort: CgroupSort::Cpu,
            cgroups: Vec::new(),
            container_count: 0,
            throttled_count: 0,
            oom_total_recent: 0,
            prev: HashMap::new(),
            throttle_history: HashMap::new(),
            oom_baseline: HashMap::new(),
            last_collect: None,
            collect_count: 0,
            dir_cache: None,
            #[cfg(test)]
            read_count: 0,
        }
    }

    pub fn mode(&self) -> CgroupMode {
        self.layout.mode
    }

    pub fn available(&self) -> bool {
        self.layout.mode != CgroupMode::Unavailable
    }

    /// Whole throttle-history map (for snapshotting).
    pub fn throttle_history_map(&self) -> &HashMap<String, std::collections::VecDeque<u64>> {
        &self.throttle_history
    }

    pub fn collect(&mut self) -> anyhow::Result<()> {
        if !self.available() {
            return Ok(());
        }

        let now = Instant::now();
        let interval_secs = self
            .last_collect
            .map(|t| now.duration_since(t).as_secs_f64())
            .unwrap_or(1.0)
            .max(0.001);
        self.last_collect = Some(now);

        self.collect_count += 1;
        // The tree walk is the expensive part, so it is reused for a few ticks
        // (see `take_active_dirs`).
        let (scan_tick, dirs) = self.take_active_dirs();
        let mut stats: Vec<CgroupStat> = Vec::with_capacity(dirs.len());
        let mut seen_paths: Vec<String> = Vec::with_capacity(dirs.len());

        for (dir, proc_count) in &dirs {
            let rel = relative_path(&self.layout.cpu_root, dir);
            let mut stat = CgroupStat {
                path: rel.clone(),
                container: parse_container(&rel),
                proc_count: *proc_count,
                ..Default::default()
            };

            match self.layout.mode {
                CgroupMode::V1 => self.fill_v1(dir, &rel, &mut stat, interval_secs),
                CgroupMode::V2 => self.fill_v2(dir, &rel, &mut stat, interval_secs),
                CgroupMode::Unavailable => {}
            }

            self.push_throttle_history(&rel, stat.throttled_delta_us);
            seen_paths.push(rel);
            stats.push(stat);
        }
        self.dir_cache = Some((scan_tick, dirs));

        // Drop delta state for cgroups that disappeared.
        self.prune_state(&seen_paths);

        // Aggregates for homepage.
        self.container_count = stats.iter().filter(|s| s.is_container()).count();
        self.throttled_count = stats.iter().filter(|s| s.throttle_pct > 0.0).count();
        self.oom_total_recent = stats.iter().map(|s| s.mem_oom_kill).sum();

        self.sort_and_truncate(&mut stats);
        self.cgroups = stats;
        Ok(())
    }

    /// Re-sort the current list by a (possibly new) sort key without recollecting.
    pub fn resort(&mut self) {
        let mut stats = std::mem::take(&mut self.cgroups);
        self.sort_and_truncate(&mut stats);
        self.cgroups = stats;
    }

    fn sort_and_truncate(&self, stats: &mut Vec<CgroupStat>) {
        match self.sort {
            CgroupSort::Cpu => stats.sort_by(|a, b| {
                b.cpu_pct
                    .partial_cmp(&a.cpu_pct)
                    .unwrap_or(std::cmp::Ordering::Equal)
            }),
            CgroupSort::Throttle => stats.sort_by(|a, b| {
                b.throttle_pct
                    .partial_cmp(&a.throttle_pct)
                    .unwrap_or(std::cmp::Ordering::Equal)
            }),
            CgroupSort::Rss => stats.sort_by(|a, b| b.mem_current_bytes.cmp(&a.mem_current_bytes)),
            CgroupSort::Pids => stats.sort_by(|a, b| b.pids_current.cmp(&a.pids_current)),
        }
        stats.truncate(self.top_n);
    }

    /// The live cgroups as `(dir, resident process count)` pairs, re-scanned
    /// every [`DIR_CACHE_TICKS`] ticks.
    ///
    /// The pair list is taken out of `self` so the caller can iterate it while
    /// still calling `&mut self` methods; `dir_cache` is put back afterwards.
    fn take_active_dirs(&mut self) -> (u64, Vec<(PathBuf, u32)>) {
        let (at, dirs) = self.dir_cache.take().unwrap_or((0, Vec::new()));
        if at == 0 || self.collect_count.saturating_sub(at) >= DIR_CACHE_TICKS {
            let mut live = Vec::new();
            for dir in self.discover_active_dirs() {
                let n = self.count_procs(&dir);
                if n > 0 {
                    live.push((dir, n));
                }
            }
            return (self.collect_count, live);
        }
        (at, dirs)
    }

    /// Discover cgroup directories that may hold processes (depth-limited walk).
    fn discover_active_dirs(&self) -> Vec<PathBuf> {
        let root = self.layout.cpu_root.clone();
        let mut out = Vec::with_capacity(128);
        // Always include the root itself.
        out.push(root.clone());
        // BFS up to a bounded depth to avoid pathological deep trees.
        const MAX_DEPTH: usize = 6;
        let mut frontier = vec![(root, 0usize)];
        while let Some((dir, depth)) = frontier.pop() {
            if depth >= MAX_DEPTH {
                continue;
            }
            let entries = match std::fs::read_dir(&dir) {
                Ok(e) => e,
                Err(_) => continue,
            };
            for entry in entries.flatten() {
                let path = entry.path();
                if path.is_dir() {
                    out.push(path.clone());
                    frontier.push((path, depth + 1));
                }
            }
        }
        out
    }

    /// Count processes resident directly in a cgroup (lines in cgroup.procs).
    fn count_procs(&mut self, dir: &Path) -> u32 {
        let path = dir.join("cgroup.procs");
        let path_str = path.to_string_lossy();
        #[cfg(test)]
        {
            self.read_count += 1;
        }
        match self.reader.read_file(&path_str) {
            Ok(bytes) => bytecount_lines(bytes),
            Err(_) => 0,
        }
    }

    /// Fill stats for cgroup v1 (cpu+cpuacct, memory, pids controllers).
    fn fill_v1(&mut self, cpu_dir: &Path, rel: &str, stat: &mut CgroupStat, interval_secs: f64) {
        // cpuacct.usage (nanoseconds, cumulative) -> CPU%
        if let Some(usage_ns) = self.read_u64(&cpu_dir.join("cpuacct.usage")) {
            let prev = self.prev.entry(rel.to_string()).or_default();
            let delta_ns = usage_ns.saturating_sub(prev.cpu_usage_ns);
            if prev.cpu_usage_ns != 0 {
                // delta_ns / (interval_secs * 1e9) * 100 = percent of one core
                stat.cpu_pct = delta_ns as f64 / (interval_secs * 1e9) * 100.0;
            }
            prev.cpu_usage_ns = usage_ns;
        }

        // cpu.stat: nr_periods, nr_throttled, throttled_time (ns)
        if let Some(content) = self.read_str(&cpu_dir.join("cpu.stat")) {
            let mut throttled_ns = 0u64;
            for line in content.lines() {
                let mut p = line.split_whitespace();
                match (p.next(), p.next()) {
                    (Some("nr_periods"), Some(v)) => stat.nr_periods = v.parse().unwrap_or(0),
                    (Some("nr_throttled"), Some(v)) => stat.nr_throttled = v.parse().unwrap_or(0),
                    (Some("throttled_time"), Some(v)) => throttled_ns = v.parse().unwrap_or(0),
                    _ => {}
                }
            }
            let throttled_us = throttled_ns / 1000;
            let prev = self.prev.entry(rel.to_string()).or_default();
            if prev.throttled_us != 0 || throttled_us != 0 {
                let delta = throttled_us.saturating_sub(prev.throttled_us);
                stat.throttled_delta_us = if prev.throttled_us == 0 { 0 } else { delta };
            }
            stat.throttle_pct = stat.throttled_delta_us as f64 / (interval_secs * 1e6) * 100.0;
            prev.throttled_us = throttled_us;
        }

        // memory controller (mirror path under memory_root)
        let mem_dir = self.layout.memory_root.join(rel.trim_start_matches('/'));
        // Current usage moves constantly, so it is always read fresh.
        if let Some(v) = self.read_u64(&mem_dir.join("memory.usage_in_bytes")) {
            stat.mem_current_bytes = v;
        }

        let pids_dir = self.layout.pids_root.join(rel.trim_start_matches('/'));
        self.refresh_limits_v1(rel, cpu_dir, &mem_dir, &pids_dir);
        self.refresh_slow(
            rel,
            |this: &mut Self| this.read_oom_v1(&mem_dir),
            |this: &mut Self| this.read_u64(&pids_dir.join("pids.current")),
        );

        let p = self.prev.get(rel).expect("refreshed above");
        stat.cpu_period_us = p.cpu_period_us;
        stat.cpu_quota_us = match p.cpu_quota_us {
            Some(q) if q > 0 => Some(q as u64),
            _ => None,
        };
        stat.mem_max_bytes = p.mem_max_bytes;
        stat.pids_max = p.pids_max;
        stat.mem_oom_kill = p.oom_kill;
        stat.pids_current = p.pids_current;
    }

    /// Re-read the v1 quota/limit files when the cached copies go stale.
    fn refresh_limits_v1(&mut self, rel: &str, cpu_dir: &Path, mem_dir: &Path, pids_dir: &Path) {
        let tick = self.collect_count;
        let stale = match self.prev.get(rel) {
            Some(p) => cache_stale(p.limits_tick, tick, LIMIT_CACHE_TICKS),
            None => true,
        };
        if !stale {
            return;
        }
        let quota = self.read_i64(&cpu_dir.join("cpu.cfs_quota_us"));
        let period = self.read_u64(&cpu_dir.join("cpu.cfs_period_us"));
        // v1 uses a huge sentinel for "unlimited".
        let mem_limit = match self.read_u64(&mem_dir.join("memory.limit_in_bytes")) {
            Some(v) if v >= UNLIMITED_V1 => None,
            other => other,
        };
        let pids_max = self
            .read_str(&pids_dir.join("pids.max"))
            .and_then(|s| s.trim().parse().ok());
        let p = self.prev.entry(rel.to_string()).or_default();
        p.cpu_quota_us = quota;
        p.cpu_period_us = period.unwrap_or(0);
        p.mem_max_bytes = mem_limit;
        p.pids_max = pids_max;
        p.limits_tick = Some(tick);
    }

    /// OOM kill counter from v1 `memory.oom_control`.
    fn read_oom_v1(&mut self, mem_dir: &Path) -> Option<u64> {
        let content = self.read_str(&mem_dir.join("memory.oom_control"))?;
        for line in content.lines() {
            if let Some(v) = line.strip_prefix("oom_kill ") {
                return Some(v.trim().parse().unwrap_or(0));
            }
        }
        None
    }

    /// Re-read cumulative / low-frequency counters when their cache goes stale.
    fn refresh_slow(
        &mut self,
        rel: &str,
        read_oom: impl Fn(&mut Self) -> Option<u64>,
        read_pids: impl Fn(&mut Self) -> Option<u64>,
    ) {
        let tick = self.collect_count;
        let stale = match self.prev.get(rel) {
            Some(p) => cache_stale(p.slow_tick, tick, SLOW_CACHE_TICKS),
            None => true,
        };
        if !stale {
            return;
        }
        let oom_kill = read_oom(self).unwrap_or(0);
        let pids_current = read_pids(self).unwrap_or(0);
        let p = self.prev.entry(rel.to_string()).or_default();
        p.oom_kill = oom_kill;
        p.pids_current = pids_current;
        p.slow_tick = Some(tick);
    }

    /// Fill stats for cgroup v2 (unified hierarchy).
    fn fill_v2(&mut self, dir: &Path, rel: &str, stat: &mut CgroupStat, interval_secs: f64) {
        // cpu.stat: usage_usec, nr_periods, nr_throttled, throttled_usec
        if let Some(content) = self.read_str(&dir.join("cpu.stat")) {
            let mut usage_usec = 0u64;
            let mut throttled_usec = 0u64;
            for line in content.lines() {
                let mut p = line.split_whitespace();
                match (p.next(), p.next()) {
                    (Some("usage_usec"), Some(v)) => usage_usec = v.parse().unwrap_or(0),
                    (Some("nr_periods"), Some(v)) => stat.nr_periods = v.parse().unwrap_or(0),
                    (Some("nr_throttled"), Some(v)) => stat.nr_throttled = v.parse().unwrap_or(0),
                    (Some("throttled_usec"), Some(v)) => throttled_usec = v.parse().unwrap_or(0),
                    _ => {}
                }
            }
            let prev = self.prev.entry(rel.to_string()).or_default();
            // usage_usec is microseconds; store as ns for shared PrevCounters field.
            let usage_ns = usage_usec.saturating_mul(1000);
            if prev.cpu_usage_ns != 0 {
                let delta_ns = usage_ns.saturating_sub(prev.cpu_usage_ns);
                stat.cpu_pct = delta_ns as f64 / (interval_secs * 1e9) * 100.0;
            }
            prev.cpu_usage_ns = usage_ns;

            if prev.throttled_us != 0 {
                stat.throttled_delta_us = throttled_usec.saturating_sub(prev.throttled_us);
            }
            stat.throttle_pct = stat.throttled_delta_us as f64 / (interval_secs * 1e6) * 100.0;
            prev.throttled_us = throttled_usec;
        }

        // memory.current moves constantly, so it is always read fresh.
        if let Some(v) = self.read_u64(&dir.join("memory.current")) {
            stat.mem_current_bytes = v;
        }

        self.refresh_limits_v2(rel, dir);
        self.refresh_slow(
            rel,
            |this: &mut Self| {
                let content = this.read_str(&dir.join("memory.events"))?;
                for line in content.lines() {
                    if let Some(v) = line.strip_prefix("oom_kill ") {
                        return Some(v.trim().parse().unwrap_or(0));
                    }
                }
                None
            },
            |this: &mut Self| this.read_u64(&dir.join("pids.current")),
        );

        let p = self.prev.get(rel).expect("refreshed above");
        stat.cpu_period_us = p.cpu_period_us;
        stat.cpu_quota_us = match p.cpu_quota_us {
            Some(q) if q > 0 => Some(q as u64),
            _ => None,
        };
        stat.mem_max_bytes = p.mem_max_bytes;
        stat.pids_max = p.pids_max;
        stat.mem_oom_kill = p.oom_kill;
        stat.pids_current = p.pids_current;
    }

    /// Re-read the v2 `*.max` files when the cached copies go stale.
    fn refresh_limits_v2(&mut self, rel: &str, dir: &Path) {
        let tick = self.collect_count;
        let stale = match self.prev.get(rel) {
            Some(p) => cache_stale(p.limits_tick, tick, LIMIT_CACHE_TICKS),
            None => true,
        };
        if !stale {
            return;
        }
        // cpu.max: "max 100000" or "50000 100000"
        let (quota, period) = match self.read_str(&dir.join("cpu.max")) {
            Some(content) => {
                let mut p = content.split_whitespace();
                match (p.next(), p.next()) {
                    (Some(q), Some(period)) => (
                        if q == "max" { None } else { q.parse().ok() },
                        period.parse().unwrap_or(0),
                    ),
                    _ => (None, 0),
                }
            }
            None => (None, 0),
        };
        let parse_limit = |content: String| {
            let t = content.trim();
            if t == "max" { None } else { t.parse().ok() }
        };
        let mem_max = self.read_str(&dir.join("memory.max")).and_then(parse_limit);
        let pids_max = self.read_str(&dir.join("pids.max")).and_then(parse_limit);
        let p = self.prev.entry(rel.to_string()).or_default();
        p.cpu_quota_us = quota;
        p.cpu_period_us = period;
        p.mem_max_bytes = mem_max;
        p.pids_max = pids_max;
        p.limits_tick = Some(tick);
    }

    fn push_throttle_history(&mut self, rel: &str, val: u64) {
        let hist = self
            .throttle_history
            .entry(rel.to_string())
            .or_insert_with(|| std::collections::VecDeque::with_capacity(THROTTLE_HISTORY));
        if hist.len() >= THROTTLE_HISTORY {
            hist.pop_front();
        }
        hist.push_back(val);
    }

    fn prune_state(&mut self, seen: &[String]) {
        let set: std::collections::HashSet<&str> = seen.iter().map(|s| s.as_str()).collect();
        self.prev.retain(|k, _| set.contains(k.as_str()));
        self.throttle_history
            .retain(|k, _| set.contains(k.as_str()));
        self.oom_baseline.retain(|k, _| set.contains(k.as_str()));
    }

    // --- small read helpers (best-effort, None on error) ---

    fn read_u64(&mut self, path: &Path) -> Option<u64> {
        let s = path.to_string_lossy();
        #[cfg(test)]
        {
            self.read_count += 1;
        }
        match self.reader.read_file(&s) {
            Ok(bytes) => Some(parse_u64_from_bytes(bytes)),
            Err(_) => None,
        }
    }

    fn read_i64(&mut self, path: &Path) -> Option<i64> {
        let s = path.to_string_lossy();
        #[cfg(test)]
        {
            self.read_count += 1;
        }
        match self.reader.read_file_str(&s) {
            Ok(content) => content.trim().parse().ok(),
            Err(_) => None,
        }
    }

    fn read_str(&mut self, path: &Path) -> Option<String> {
        let s = path.to_string_lossy();
        #[cfg(test)]
        {
            self.read_count += 1;
        }
        match self.reader.read_file_str(&s) {
            Ok(content) => Some(content.to_string()),
            Err(_) => None,
        }
    }
}

impl Default for CgroupCollector {
    fn default() -> Self {
        Self::new()
    }
}

/// v1 "unlimited" memory sentinel (page-aligned LONG_MAX region).
const UNLIMITED_V1: u64 = 0x7FFF_FFFF_FFFF_F000;

/// Count newline-delimited lines (non-empty) in a byte buffer.
fn bytecount_lines(bytes: &[u8]) -> u32 {
    let mut count = 0u32;
    let mut had_content = false;
    for &b in bytes {
        if b == b'\n' {
            count += 1;
            had_content = false;
        } else {
            had_content = true;
        }
    }
    if had_content {
        count += 1;
    }
    count
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_bytecount_lines() {
        assert_eq!(bytecount_lines(b""), 0);
        assert_eq!(bytecount_lines(b"123\n"), 1);
        assert_eq!(bytecount_lines(b"123\n456\n"), 2);
        assert_eq!(bytecount_lines(b"123\n456"), 2);
    }

    #[test]
    fn test_collector_new_no_panic() {
        let mut c = CgroupCollector::new();
        let _ = c.collect();
    }

    #[test]
    fn test_sort_cycle() {
        assert_eq!(CgroupSort::Cpu.next(), CgroupSort::Throttle);
        assert_eq!(CgroupSort::Pids.next(), CgroupSort::Cpu);
    }

    /// Proves the caching above actually skips reads: a warm tick must read
    /// fewer files than the tick that seeded the caches.
    #[test]
    fn warm_tick_reads_fewer_files_than_a_cold_one() {
        let mut c = CgroupCollector::new();
        c.collect().unwrap();
        if c.cgroups.is_empty() {
            return; // No active cgroups here, so there is nothing to cache.
        }
        let cold = c.read_count;
        c.collect().unwrap();
        let warm = c.read_count - cold;
        assert!(
            warm < cold,
            "warm tick read {warm} files, cold tick read {cold} — caching is not taking effect"
        );
    }

    /// A value is only reused while it is younger than its TTL; the very first
    /// tick has nothing cached yet.
    #[test]
    fn test_cache_stale() {
        assert!(cache_stale(None, 1, LIMIT_CACHE_TICKS));
        assert!(!cache_stale(Some(1), 5, LIMIT_CACHE_TICKS));
        assert!(cache_stale(
            Some(1),
            1 + LIMIT_CACHE_TICKS,
            LIMIT_CACHE_TICKS
        ));
        assert!(!cache_stale(Some(1), 2, SLOW_CACHE_TICKS));
        assert!(cache_stale(Some(1), 1 + SLOW_CACHE_TICKS, SLOW_CACHE_TICKS));
    }
}
