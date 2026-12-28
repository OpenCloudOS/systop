// Process detail view for homepage
//
// Displays detailed process information, open file descriptors,
// and CPU hotspot functions when a process is selected from the list.

use std::collections::HashSet;
use std::time::Instant;

use crossterm::event::{KeyCode, KeyEvent};
use ratatui::{
    Frame,
    layout::{Constraint, Direction, Layout, Rect},
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::{Block, Borders, Paragraph, Scrollbar, ScrollbarOrientation, ScrollbarState},
};

use crate::collector::procfs::{ProcStat, read_proc_pid_stat};
use crate::framework::RenderCtx;
use crate::framework::keymap;
use crate::framework::widgets::{format_bytes, usage_color};

use super::process::ProcessInfo;
use super::process_profiler::{HotspotEntry, ProcessProfiler, ProfilerStatus};

// ============================================================================
// FD entry (from /proc/{pid}/fd)
// ============================================================================

/// A file descriptor entry resolved from /proc/{pid}/fd
#[derive(Debug, Clone)]
pub struct FdEntry {
    pub fd: u32,
    pub fd_type: String, // reg, chr, sock, fifo, dir, anon
    pub path: String,    // resolved path or socket info
}

// ============================================================================
// ProcessDetailView
// ============================================================================

/// Process detail view state and data
pub struct ProcessDetailView {
    /// Target process PID
    pub pid: u32,
    /// Target thread group ID (for thread detail)
    pub tgid: u32,
    /// Whether viewing a thread (tgid != pid)
    pub is_thread: bool,
    /// Process command name (short)
    pub command: String,
    /// Full command line from /proc/{pid}/cmdline
    pub cmdline: String,
    /// User name
    pub user: String,
    /// Cgroup path (read once on enter)
    pub cgroup: String,
    /// Wait channel (read once on enter)
    pub wchan: String,
    /// Scheduling policy
    pub sched_policy: String,

    /// File descriptor list
    pub fd_list: Vec<FdEntry>,
    /// Whether fd list is expanded
    pub fd_expanded: bool,
    /// Total fd count (may exceed displayed count)
    pub fd_total: usize,

    /// Perf profiler for hotspot sampling
    pub profiler: ProcessProfiler,
    /// Cached hotspot entries for rendering
    pub hotspots: Vec<HotspotEntry>,

    /// Scroll offset for fd list (used when expanded)
    pub fd_scroll: usize,

    /// Profiler status for perf-top-style header
    pub profiler_status: ProfilerStatus,

    /// Set of expanded node paths. A path is a sequence of indices from root to the expanded node.
    /// e.g., [2] = top-level entry 2, [2, 0] = first child of entry 2, [2, 0, 1] = second grandchild.
    pub expanded_entries: HashSet<Vec<usize>>,
    /// Currently selected/highlighted row in flattened hotspot list (for expanding)
    pub hotspot_selected: usize,

    /// Whether process has exited (stale data mode)
    pub process_exited: bool,

    /// Whether the `h` help overlay is up
    pub show_help: bool,
}

impl ProcessDetailView {
    /// Create a new detail view for the given process
    pub fn new(pid: u32, tgid: u32, user: &str, command: &str) -> Self {
        let is_thread = tgid != pid;

        // Read static data
        let cmdline = Self::read_cmdline(pid);
        let cgroup = Self::read_cgroup(pid);
        let wchan = Self::read_wchan(pid);
        let sched_policy = Self::read_sched_policy(pid);

        // Read fd list
        let (fd_list, fd_total) = Self::read_fd_list(pid);

        // Create profiler
        let profiler = ProcessProfiler::new(pid);
        let profiler_status = profiler.status();

        Self {
            pid,
            tgid,
            is_thread,
            command: command.to_string(),
            cmdline,
            user: user.to_string(),
            cgroup,
            wchan,
            sched_policy,
            fd_list,
            fd_expanded: false,
            fd_total,
            profiler,
            hotspots: Vec::new(),
            fd_scroll: 0,
            profiler_status,
            expanded_entries: HashSet::new(),
            hotspot_selected: 0,
            process_exited: false,
            show_help: false,
        }
    }

    /// Called each tick to drain perf samples and update hotspot data
    pub fn tick(&mut self) {
        // Check if process exited
        if self.profiler.process_exited {
            self.process_exited = true;
        }

        // Drain perf samples
        self.profiler.drain_samples();

        // Update cached hotspots with callchain data
        self.hotspots = self.profiler.get_hotspots_with_callchain(200, 10);
        self.profiler_status = self.profiler.status();
    }

    /// Refresh: re-read fd list and maps
    pub fn refresh(&mut self) {
        if !self.process_exited {
            let (fd_list, fd_total) = Self::read_fd_list(self.pid);
            self.fd_list = fd_list;
            self.fd_total = fd_total;
            self.profiler.refresh_maps();
            self.wchan = Self::read_wchan(self.pid);
        }
    }

    /// Reset perf sampling data
    pub fn reset_samples(&mut self) {
        self.profiler.reset_samples();
        self.hotspots.clear();
        self.hotspot_selected = 0;
        self.expanded_entries.clear();
        self.profiler_status = self.profiler.status();
    }

    /// Toggle expand/collapse for the currently selected hotspot entry.
    /// The selected row maps to a tree path via the flattened row list.
    pub fn toggle_expand_selected(&mut self) {
        if let Some(path) = self.selected_path() {
            if self.expanded_entries.contains(&path) {
                // Collapse: also remove all descendant paths
                self.expanded_entries.retain(|p| !p.starts_with(&path));
            } else {
                self.expanded_entries.insert(path);
            }
        }
    }

    /// Collapse the currently selected entry
    pub fn collapse_selected(&mut self) {
        if let Some(path) = self.selected_path() {
            if self.expanded_entries.contains(&path) {
                // Collapse this node and all descendants
                self.expanded_entries.retain(|p| !p.starts_with(&path));
            } else if path.len() > 1 {
                // If not expanded, collapse the parent
                let parent = path[..path.len() - 1].to_vec();
                self.expanded_entries.retain(|p| !p.starts_with(&parent));
            }
        }
    }

    /// Get the tree path of the currently selected flattened row.
    pub fn selected_path(&self) -> Option<Vec<usize>> {
        let mut row = 0usize;
        for (idx, entry) in self.hotspots.iter().enumerate() {
            let path = vec![idx];
            if let Some(found) = Self::find_path_at_row(
                entry,
                &path,
                &self.expanded_entries,
                self.hotspot_selected,
                &mut row,
            ) {
                return Some(found);
            }
        }
        None
    }

    /// Recursively find which tree path corresponds to the given target row.
    fn find_path_at_row(
        entry: &HotspotEntry,
        path: &[usize],
        expanded: &HashSet<Vec<usize>>,
        target_row: usize,
        current_row: &mut usize,
    ) -> Option<Vec<usize>> {
        if *current_row == target_row {
            return Some(path.to_vec());
        }
        *current_row += 1;

        if expanded.contains(&path.to_vec()) {
            for (ci, child) in entry.children.iter().enumerate() {
                let mut child_path = path.to_vec();
                child_path.push(ci);
                if let Some(found) =
                    Self::find_path_at_row(child, &child_path, expanded, target_row, current_row)
                {
                    return Some(found);
                }
            }
        }
        None
    }

    // ========================================================================
    // Data reading helpers
    // ========================================================================

    fn read_cmdline(pid: u32) -> String {
        let path = format!("/proc/{}/cmdline", pid);
        std::fs::read_to_string(&path)
            .ok()
            .map(|s| s.replace('\0', " ").trim().to_string())
            .unwrap_or_default()
    }

    fn read_cgroup(pid: u32) -> String {
        let path = format!("/proc/{}/cgroup", pid);
        std::fs::read_to_string(&path)
            .ok()
            .and_then(|s| {
                // Take the first non-empty cgroup path
                s.lines().find_map(|line| {
                    let parts: Vec<&str> = line.splitn(3, ':').collect();
                    if parts.len() >= 3 && !parts[2].is_empty() {
                        Some(parts[2].to_string())
                    } else {
                        None
                    }
                })
            })
            .unwrap_or_else(|| "-".to_string())
    }

    fn read_wchan(pid: u32) -> String {
        let path = format!("/proc/{}/wchan", pid);
        std::fs::read_to_string(&path)
            .ok()
            .map(|s| {
                let trimmed = s.trim();
                if trimmed == "0" || trimmed.is_empty() {
                    "-".to_string()
                } else {
                    trimmed.to_string()
                }
            })
            .unwrap_or_else(|| "-".to_string())
    }

    fn read_sched_policy(pid: u32) -> String {
        let path = format!("/proc/{}/sched", pid);
        std::fs::read_to_string(&path)
            .ok()
            .and_then(|s| {
                s.lines().next().map(|first_line| {
                    // First line contains: "command_name (pid, #threads: N)"
                    // We want the policy from the body
                    first_line.to_string()
                })
            })
            .and_then(|_| {
                // Try to get actual policy from stat
                let stat_path = format!("/proc/{}/stat", pid);
                std::fs::read_to_string(&stat_path).ok().and_then(|s| {
                    let fields: Vec<&str> = s.split_whitespace().collect();
                    if fields.len() > 40 {
                        fields.get(40).map(|&p| match p {
                            "0" => "SCHED_NORMAL".to_string(),
                            "1" => "SCHED_FIFO".to_string(),
                            "2" => "SCHED_RR".to_string(),
                            "3" => "SCHED_BATCH".to_string(),
                            "5" => "SCHED_IDLE".to_string(),
                            "6" => "SCHED_DEADLINE".to_string(),
                            _ => format!("policy={}", p),
                        })
                    } else {
                        None
                    }
                })
            })
            .unwrap_or_else(|| "-".to_string())
    }

    /// Read /proc/{pid}/fd and resolve symlinks
    fn read_fd_list(pid: u32) -> (Vec<FdEntry>, usize) {
        let fd_dir = format!("/proc/{}/fd", pid);
        let entries = match std::fs::read_dir(&fd_dir) {
            Ok(e) => e,
            Err(_) => return (Vec::new(), 0),
        };

        let mut fds: Vec<FdEntry> = Vec::with_capacity(64);
        let mut total = 0usize;

        for entry in entries {
            total += 1;
            if fds.len() >= 256 {
                continue; // Count but don't store beyond 256
            }

            if let Ok(entry) = entry {
                let fd_num: u32 = match entry.file_name().to_string_lossy().parse() {
                    Ok(n) => n,
                    Err(_) => continue,
                };

                let link_path = format!("/proc/{}/fd/{}", pid, fd_num);
                let target = match std::fs::read_link(&link_path) {
                    Ok(p) => p.to_string_lossy().to_string(),
                    Err(_) => continue,
                };

                let (fd_type, path) = Self::classify_fd(&target, pid);
                fds.push(FdEntry {
                    fd: fd_num,
                    fd_type,
                    path,
                });
            }
        }

        fds.sort_by_key(|f| f.fd);
        (fds, total)
    }

    /// Classify an fd target into type and enhanced path
    fn classify_fd(target: &str, pid: u32) -> (String, String) {
        if target.starts_with("socket:[") {
            // Try to resolve socket info
            let inode = target.trim_start_matches("socket:[").trim_end_matches(']');
            let socket_info = Self::resolve_socket(pid, inode);
            ("sock".to_string(), format!("{} {}", target, socket_info))
        } else if target.starts_with("pipe:[") {
            ("fifo".to_string(), target.to_string())
        } else if target.starts_with("anon_inode:") {
            ("anon".to_string(), target.to_string())
        } else if target.starts_with("/dev/") {
            ("chr".to_string(), target.to_string())
        } else if target.ends_with('/') || std::path::Path::new(target).is_dir() {
            ("dir".to_string(), target.to_string())
        } else {
            ("reg".to_string(), target.to_string())
        }
    }

    /// Try to resolve socket inode to connection info from /proc/{pid}/net/tcp*
    fn resolve_socket(pid: u32, inode: &str) -> String {
        // Try TCP first, then TCP6
        for proto_file in &["net/tcp", "net/tcp6"] {
            let path = format!("/proc/{}/{}", pid, proto_file);
            if let Ok(content) = std::fs::read_to_string(&path) {
                for line in content.lines().skip(1) {
                    let fields: Vec<&str> = line.split_whitespace().collect();
                    if fields.len() >= 10 {
                        // Field 9 is the inode
                        if fields[9] == inode {
                            // Fields 1 and 2 are local:port and remote:port (hex)
                            let local = Self::parse_hex_addr(fields[1]);
                            let remote = Self::parse_hex_addr(fields[2]);
                            let proto = if proto_file.contains('6') {
                                "TCP6"
                            } else {
                                "TCP"
                            };
                            return format!("({} {} → {})", proto, local, remote);
                        }
                    }
                }
            }
        }
        String::new()
    }

    /// Parse hex-encoded IP:port from /proc/net/tcp (e.g., "0100007F:0050")
    fn parse_hex_addr(hex: &str) -> String {
        let parts: Vec<&str> = hex.split(':').collect();
        if parts.len() != 2 {
            return hex.to_string();
        }
        let port = u16::from_str_radix(parts[1], 16).unwrap_or(0);

        if parts[0].len() == 8 {
            // IPv4
            let ip = u32::from_str_radix(parts[0], 16).unwrap_or(0);
            let a = ip & 0xFF;
            let b = (ip >> 8) & 0xFF;
            let c = (ip >> 16) & 0xFF;
            let d = (ip >> 24) & 0xFF;
            format!("{}.{}.{}.{}:{}", a, b, c, d, port)
        } else {
            // IPv6 - show abbreviated
            format!("[::...]:{}", port)
        }
    }
}

// ============================================================================
// Shared detail controller (homepage and CPU drill-down)
// ============================================================================

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProcessDetailAction {
    Back,
    Redraw,
    None,
    Quit,
}

fn visible_hotspot_rows(detail: &ProcessDetailView) -> usize {
    fn count_entry(entry: &HotspotEntry, path: &[usize], expanded: &HashSet<Vec<usize>>) -> usize {
        let mut count = 1;
        if expanded.contains(&path.to_vec()) {
            for (ci, child) in entry.children.iter().enumerate() {
                let mut child_path = path.to_vec();
                child_path.push(ci);
                count += count_entry(child, &child_path, expanded);
            }
        }
        count
    }

    let mut total = 0;
    for (idx, entry) in detail.hotspots.iter().enumerate() {
        total += count_entry(entry, &[idx], &detail.expanded_entries);
    }
    total
}

/// Shared key handling for the process detail page. The caller owns what
/// `Back` and `Quit` mean for its page stack.
pub fn handle_process_detail_key(
    detail: &mut ProcessDetailView,
    key: KeyEvent,
) -> ProcessDetailAction {
    // Help is the innermost overlay: Esc closes it instead of leaving the page.
    match key.code {
        KeyCode::Esc | KeyCode::Backspace if detail.show_help => {
            detail.show_help = false;
            return ProcessDetailAction::Redraw;
        }
        KeyCode::Char('h') | KeyCode::Char('H') => {
            detail.show_help = !detail.show_help;
            return ProcessDetailAction::Redraw;
        }
        _ => {}
    }

    match key.code {
        KeyCode::Esc | KeyCode::Backspace => ProcessDetailAction::Back,
        KeyCode::Char('q') | KeyCode::Char('Q') => ProcessDetailAction::Quit,
        KeyCode::Up | KeyCode::Char('k') => {
            if detail.fd_expanded {
                detail.fd_scroll = detail.fd_scroll.saturating_sub(1);
            } else {
                detail.hotspot_selected = detail.hotspot_selected.saturating_sub(1);
            }
            ProcessDetailAction::Redraw
        }
        KeyCode::Down | KeyCode::Char('j') => {
            if detail.fd_expanded {
                let max = detail.fd_list.len().saturating_sub(1);
                detail.fd_scroll = (detail.fd_scroll + 1).min(max);
            } else {
                let max = visible_hotspot_rows(detail).saturating_sub(1);
                detail.hotspot_selected = (detail.hotspot_selected + 1).min(max);
            }
            ProcessDetailAction::Redraw
        }
        KeyCode::PageUp => {
            if detail.fd_expanded {
                detail.fd_scroll = detail.fd_scroll.saturating_sub(20);
            } else {
                detail.hotspot_selected = detail.hotspot_selected.saturating_sub(20);
            }
            ProcessDetailAction::Redraw
        }
        KeyCode::PageDown => {
            if detail.fd_expanded {
                let max = detail.fd_list.len().saturating_sub(1);
                detail.fd_scroll = (detail.fd_scroll + 20).min(max);
            } else {
                let max = visible_hotspot_rows(detail).saturating_sub(1);
                detail.hotspot_selected = (detail.hotspot_selected + 20).min(max);
            }
            ProcessDetailAction::Redraw
        }
        KeyCode::Char('g') => {
            if detail.fd_expanded {
                detail.fd_scroll = 0;
            } else {
                detail.hotspot_selected = 0;
            }
            ProcessDetailAction::Redraw
        }
        KeyCode::Char('G') => {
            if detail.fd_expanded {
                detail.fd_scroll = detail.fd_list.len().saturating_sub(1);
            } else {
                detail.hotspot_selected = visible_hotspot_rows(detail).saturating_sub(1);
            }
            ProcessDetailAction::Redraw
        }
        KeyCode::Char('f') | KeyCode::Char('F') => {
            detail.fd_expanded = !detail.fd_expanded;
            detail.fd_scroll = 0;
            ProcessDetailAction::Redraw
        }
        KeyCode::Enter | KeyCode::Right => {
            detail.toggle_expand_selected();
            ProcessDetailAction::Redraw
        }
        KeyCode::Left => {
            detail.collapse_selected();
            ProcessDetailAction::Redraw
        }
        KeyCode::Char('r') | KeyCode::Char('R') => {
            detail.refresh();
            ProcessDetailAction::Redraw
        }
        KeyCode::Char('s') | KeyCode::Char('S') => {
            detail.reset_samples();
            ProcessDetailAction::Redraw
        }
        _ => ProcessDetailAction::None,
    }
}

struct SampleState {
    at: Instant,
    starttime: u64,
    utime: u64,
    stime: u64,
    guest_time: u64,
    io_read: u64,
    io_write: u64,
}

struct SingleProcessSampler {
    pid: u32,
    tick_hz: f64,
    page_size_kb: u64,
    total_mem_kb: u64,
    previous: Option<SampleState>,
}

impl SingleProcessSampler {
    fn new(pid: u32) -> Self {
        let clock = unsafe { libc::sysconf(libc::_SC_CLK_TCK) };
        let page = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
        let total_mem_kb = std::fs::read_to_string("/proc/meminfo")
            .ok()
            .and_then(|s| {
                s.lines().find_map(|line| {
                    let rest = line.strip_prefix("MemTotal:")?;
                    rest.split_whitespace().next()?.parse::<u64>().ok()
                })
            })
            .unwrap_or(0);
        Self {
            pid,
            tick_hz: if clock > 0 { clock as f64 } else { 100.0 },
            page_size_kb: if page > 0 { page as u64 / 1024 } else { 4 },
            total_mem_kb,
            previous: None,
        }
    }

    fn sample(&mut self, view: &ProcessDetailView) -> Option<ProcessInfo> {
        let stat: ProcStat = read_proc_pid_stat(self.pid)?;
        let (io_read, io_write) = read_proc_io(self.pid);
        let now = Instant::now();

        let (cpu_pct, cpu_user_pct, cpu_sys_pct, cpu_guest_pct, io_r, io_w) = match &self.previous {
            Some(prev) if prev.starttime == stat.starttime => {
                let elapsed = now.duration_since(prev.at).as_secs_f64();
                if elapsed > 0.0
                    && stat.utime >= prev.utime
                    && stat.stime >= prev.stime
                    && stat.guest_time >= prev.guest_time
                {
                    let utime = stat.utime - prev.utime;
                    let stime = stat.stime - prev.stime;
                    let guest = (stat.guest_time - prev.guest_time).min(utime);
                    let scale = 100.0 / (elapsed * self.tick_hz);
                    (
                        (utime + stime) as f64 * scale,
                        utime.saturating_sub(guest) as f64 * scale,
                        stime as f64 * scale,
                        guest as f64 * scale,
                        (io_read.saturating_sub(prev.io_read) as f64 / elapsed) as u64,
                        (io_write.saturating_sub(prev.io_write) as f64 / elapsed) as u64,
                    )
                } else {
                    (0.0, 0.0, 0.0, 0.0, 0, 0)
                }
            }
            _ => (0.0, 0.0, 0.0, 0.0, 0, 0),
        };

        self.previous = Some(SampleState {
            at: now,
            starttime: stat.starttime,
            utime: stat.utime,
            stime: stat.stime,
            guest_time: stat.guest_time,
            io_read,
            io_write,
        });

        let rss_kb = stat.rss.saturating_mul(self.page_size_kb);
        let virt_kb = stat.vsize / 1024;
        let mem_pct = if self.total_mem_kb > 0 {
            rss_kb as f64 * 100.0 / self.total_mem_kb as f64
        } else {
            0.0
        };
        Some(ProcessInfo {
            pid: self.pid,
            tgid: self.pid,
            user: view.user.clone(),
            cpu_pct,
            cpu_user_pct,
            cpu_sys_pct,
            cpu_guest_pct,
            mem_pct,
            rss_kb,
            virt_kb,
            state: stat.state,
            nice: stat.nice,
            command: view.command.clone(),
            io_read_bytes: io_r,
            io_write_bytes: io_w,
            threads: stat.num_threads,
            processor: stat.processor,
        })
    }
}

fn read_proc_io(pid: u32) -> (u64, u64) {
    let Ok(content) = std::fs::read_to_string(format!("/proc/{pid}/io")) else {
        return (0, 0);
    };
    let mut read = 0;
    let mut write = 0;
    for line in content.lines() {
        if let Some(value) = line.strip_prefix("read_bytes:") {
            read = value.trim().parse().unwrap_or(0);
        } else if let Some(value) = line.strip_prefix("write_bytes:") {
            write = value.trim().parse().unwrap_or(0);
        }
    }
    (read, write)
}

/// Owns one process detail page, including optional live process summary
/// sampling when there is no surrounding process-list snapshot.
pub struct ProcessDetailController {
    pub view: ProcessDetailView,
    sampler: Option<SingleProcessSampler>,
    owned_info: Option<ProcessInfo>,
}

impl ProcessDetailController {
    pub fn new(pid: u32, tgid: u32, user: &str, command: &str, sample_own_info: bool) -> Self {
        Self {
            view: ProcessDetailView::new(pid, tgid, user, command),
            sampler: sample_own_info.then(|| SingleProcessSampler::new(pid)),
            owned_info: None,
        }
    }

    pub fn handle_key(&mut self, key: KeyEvent) -> ProcessDetailAction {
        handle_process_detail_key(&mut self.view, key)
    }

    pub fn tick(&mut self) {
        self.view.tick();
        if self.sampler.is_none() {
            return;
        }
        if let Some(sampler) = self.sampler.as_mut()
            && let Some(info) = sampler.sample(&self.view)
        {
            self.owned_info = Some(info);
        } else if !std::path::Path::new(&format!("/proc/{}", self.view.pid)).exists() {
            self.view.process_exited = true;
        }
    }

    pub fn render(
        &self,
        frame: &mut Frame,
        area: Rect,
        external_info: Option<&ProcessInfo>,
        ctx: RenderCtx,
    ) {
        let info = external_info.or(self.owned_info.as_ref());
        render_process_detail(frame, area, &self.view, info, ctx);
    }
}

// ============================================================================
// Rendering
// ============================================================================

/// Render the process detail view (full-screen overlay)
pub fn render_process_detail(
    frame: &mut Frame,
    area: Rect,
    detail: &ProcessDetailView,
    proc_info: Option<&super::collector::ProcessInfo>,
    ctx: RenderCtx,
) {
    // Outer border with title
    let title = if detail.is_thread {
        format!(
            " Thread Detail — TID: {} (of PID: {}) — {} ",
            detail.pid, detail.tgid, detail.command
        )
    } else {
        format!(
            " Process Detail — PID: {} — {} ",
            detail.pid, detail.command
        )
    };

    let outer_block = Block::default().borders(Borders::ALL).title(title);
    let inner = outer_block.inner(area);
    frame.render_widget(outer_block, area);

    let min_height = if detail.fd_expanded { 18 } else { 14 };
    if inner.height < min_height || inner.width < 50 {
        frame.render_widget(Paragraph::new("Terminal too small"), inner);
        return;
    }

    // Layout: info area + open-files panel + hotspot panel + optional help bar.
    // The footer belongs to either this view or the outer shell, never both.
    let info_height: u16 = 7;
    let help_height: u16 = u16::from(ctx.paint_footer);

    let fd_height: u16 = if detail.fd_expanded {
        // Expanded: up to 1/3 of the page, while keeping room for the
        // hotspot panel (borders included in each panel's height).
        let desired = (inner.height / 3).max(6);
        let max_for_fd = inner.height.saturating_sub(info_height + help_height + 4);
        desired.min(max_for_fd)
    } else {
        2 // Bordered title bar; content appears when expanded
    };

    let hotspot_height = inner
        .height
        .saturating_sub(info_height + fd_height + help_height);

    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(info_height),
            Constraint::Length(fd_height),
            Constraint::Length(hotspot_height),
            Constraint::Length(help_height),
        ])
        .split(inner);

    // Process exited overlay
    if detail.process_exited {
        render_process_info_exited(frame, chunks[0], detail, proc_info);
    } else {
        render_process_info(frame, chunks[0], detail, proc_info);
    }

    render_fd_area(frame, chunks[1], detail);
    render_hotspot_area(frame, chunks[2], detail);
    if ctx.paint_footer {
        render_detail_help_bar(frame, chunks[3]);
    }

    if detail.show_help {
        render_detail_help_overlay(frame, area);
    }
}

fn render_process_info(
    frame: &mut Frame,
    area: Rect,
    detail: &ProcessDetailView,
    proc_info: Option<&super::collector::ProcessInfo>,
) {
    let label = Style::default().fg(Color::DarkGray);
    let val_w = Style::default().fg(Color::White);
    let val_c = Style::default().fg(Color::Cyan);

    let mut lines: Vec<Line<'static>> = Vec::with_capacity(8);

    if let Some(p) = proc_info {
        let state_color = match p.state {
            'R' => Color::Green,
            'D' => Color::Red,
            'Z' => Color::LightRed,
            'T' => Color::Yellow,
            _ => Color::White,
        };
        let state_name = match p.state {
            'R' => "R (running)",
            'S' => "S (sleeping)",
            'D' => "D (disk sleep)",
            'Z' => "Z (zombie)",
            'T' => "T (stopped)",
            'I' => "I (idle)",
            _ => "?",
        };

        // Line 1: PID, TGID, USER, STATE
        lines.push(Line::from(vec![
            Span::styled("  PID: ", label),
            Span::styled(format!("{:<8}", p.pid), val_c),
            Span::styled("TGID: ", label),
            Span::styled(format!("{:<8}", p.tgid), val_w),
            Span::styled("USER: ", label),
            Span::styled(format!("{:<12}", detail.user), val_c),
            Span::styled("STATE: ", label),
            Span::styled(
                state_name.to_string(),
                Style::default()
                    .fg(state_color)
                    .add_modifier(Modifier::BOLD),
            ),
        ]));

        // Line 2: CPU%, SYS%, USR%, GUEST%, CPUNR
        lines.push(Line::from(vec![
            Span::styled("  CPU%: ", label),
            Span::styled(
                format!("{:<8.1}", p.cpu_pct),
                Style::default().fg(usage_color(p.cpu_pct)),
            ),
            Span::styled("SYS: ", label),
            Span::styled(format!("{:<8.1}%", p.cpu_sys_pct), val_w),
            Span::styled("USR: ", label),
            Span::styled(format!("{:<8.1}%", p.cpu_user_pct), val_w),
            Span::styled("GUEST: ", label),
            Span::styled(
                format!("{:<8.1}%", p.cpu_guest_pct),
                Style::default().fg(if p.cpu_guest_pct > 0.0 {
                    Color::Cyan
                } else {
                    Color::DarkGray
                }),
            ),
            Span::styled("CPUNR: ", label),
            Span::styled(format!("{}", p.processor), val_w),
        ]));

        // Line 3: RSS, VIRT, MEM%, NICE, THREADS
        lines.push(Line::from(vec![
            Span::styled("  RSS: ", label),
            Span::styled(format!("{:<9}", format_bytes(p.rss_kb * 1024)), val_w),
            Span::styled("VIRT: ", label),
            Span::styled(format!("{:<9}", format_bytes(p.virt_kb * 1024)), val_w),
            Span::styled("MEM%: ", label),
            Span::styled(
                format!("{:<8.1}", p.mem_pct),
                Style::default().fg(usage_color(p.mem_pct)),
            ),
            Span::styled("NICE: ", label),
            Span::styled(format!("{:<6}", p.nice), val_w),
            Span::styled("THREADS: ", label),
            Span::styled(
                format!("{}", p.threads),
                Style::default().fg(if p.threads > 100 {
                    Color::Yellow
                } else {
                    Color::White
                }),
            ),
        ]));

        // Line 4: IO_R, IO_W
        lines.push(Line::from(vec![
            Span::styled("  IO_R: ", label),
            Span::styled(
                format!("{}/s   ", format_bytes(p.io_read_bytes)),
                Style::default().fg(if p.io_read_bytes > 0 {
                    Color::Green
                } else {
                    Color::DarkGray
                }),
            ),
            Span::styled("IO_W: ", label),
            Span::styled(
                format!("{}/s", format_bytes(p.io_write_bytes)),
                Style::default().fg(if p.io_write_bytes > 0 {
                    Color::Yellow
                } else {
                    Color::DarkGray
                }),
            ),
        ]));
    } else {
        lines.push(Line::from(vec![Span::styled(
            format!("  PID: {}  (no live data)", detail.pid),
            Style::default().fg(Color::DarkGray),
        )]));
        // Pad to maintain layout
        for _ in 0..3 {
            lines.push(Line::from(""));
        }
    }

    // Line 5: CMD (full command line)
    let cmd_width = area.width.saturating_sub(8) as usize;
    let cmdline_display = if detail.cmdline.len() > cmd_width {
        format!("{}...", &detail.cmdline[..cmd_width.saturating_sub(3)])
    } else {
        detail.cmdline.clone()
    };
    lines.push(Line::from(vec![
        Span::styled("  CMD: ", Style::default().fg(Color::DarkGray)),
        Span::styled(cmdline_display, Style::default().fg(Color::White)),
    ]));

    // Line 6: CGROUP
    let cg_width = area.width.saturating_sub(10) as usize;
    let cg_display = if detail.cgroup.len() > cg_width {
        format!(
            "...{}",
            &detail.cgroup[detail.cgroup.len().saturating_sub(cg_width - 3)..]
        )
    } else {
        detail.cgroup.clone()
    };
    lines.push(Line::from(vec![
        Span::styled("  CGROUP: ", Style::default().fg(Color::DarkGray)),
        Span::styled(cg_display, Style::default().fg(Color::DarkGray)),
    ]));

    // Line 7: WCHAN, SCHED
    lines.push(Line::from(vec![
        Span::styled("  WCHAN: ", Style::default().fg(Color::DarkGray)),
        Span::styled(
            format!("{:<20}", detail.wchan),
            Style::default().fg(Color::White),
        ),
        Span::styled("SCHED: ", Style::default().fg(Color::DarkGray)),
        Span::styled(
            detail.sched_policy.clone(),
            Style::default().fg(Color::White),
        ),
    ]));

    frame.render_widget(Paragraph::new(lines), area);
}

fn render_process_info_exited(
    frame: &mut Frame,
    area: Rect,
    detail: &ProcessDetailView,
    proc_info: Option<&super::collector::ProcessInfo>,
) {
    let mut lines: Vec<Line<'static>> = Vec::with_capacity(8);

    lines.push(Line::from(vec![Span::styled(
        format!("  Process {} has exited", detail.pid),
        Style::default().fg(Color::Red).add_modifier(Modifier::BOLD),
    )]));
    lines.push(Line::from(vec![Span::styled(
        "  (showing stale data)",
        Style::default().fg(Color::DarkGray),
    )]));

    // Show last known info if available
    if let Some(p) = proc_info {
        lines.push(Line::from(vec![
            Span::styled("  Last CPU%: ", Style::default().fg(Color::DarkGray)),
            Span::styled(
                format!("{:.1}", p.cpu_pct),
                Style::default().fg(Color::DarkGray),
            ),
            Span::styled("  MEM%: ", Style::default().fg(Color::DarkGray)),
            Span::styled(
                format!("{:.1}", p.mem_pct),
                Style::default().fg(Color::DarkGray),
            ),
        ]));
    }

    // Pad to maintain layout
    while lines.len() < area.height as usize {
        lines.push(Line::from(""));
    }

    frame.render_widget(Paragraph::new(lines), area);
}

fn panel_title_style() -> Style {
    Style::default()
        .fg(Color::Cyan)
        .add_modifier(Modifier::BOLD)
}

fn table_header_style() -> Style {
    Style::default()
        .fg(Color::Black)
        .bg(Color::Gray)
        .add_modifier(Modifier::BOLD)
}

fn truncate_chars(s: &str, max_chars: usize) -> String {
    if max_chars == 0 {
        return String::new();
    }
    if s.chars().count() <= max_chars {
        return s.to_string();
    }
    if max_chars <= 3 {
        return s.chars().take(max_chars).collect();
    }
    let mut out: String = s.chars().take(max_chars - 3).collect();
    out.push_str("...");
    out
}

fn render_fd_area(frame: &mut Frame, area: Rect, detail: &ProcessDetailView) {
    if area.height < 2 {
        return;
    }

    let title = if detail.fd_expanded {
        format!(" Open Files · {} fds · f: collapse ", detail.fd_total)
    } else {
        format!(" Open Files · {} fds · f: expand ", detail.fd_total)
    };
    let block = Block::default()
        .borders(Borders::ALL)
        .title(Line::from(Span::styled(title, panel_title_style())));

    if !detail.fd_expanded {
        // Bordered title bar; the list opens with `f`.
        frame.render_widget(block, area);
        return;
    }

    let inner = block.inner(area);
    frame.render_widget(block, area);
    if inner.height == 0 || inner.width == 0 {
        return;
    }

    let total = detail.fd_list.len();
    let note_needed = detail.fd_total > total;
    let rows_for_entries = (inner.height as usize)
        .saturating_sub(1) // table header bar
        .saturating_sub(usize::from(note_needed));
    let max_entries = rows_for_entries.min(total);
    let start = if max_entries == 0 {
        0
    } else {
        detail.fd_scroll.min(total.saturating_sub(max_entries))
    };
    let show_scrollbar = total > max_entries;
    let content_w = inner.width.saturating_sub(u16::from(show_scrollbar));
    let header_path_w = inner.width.saturating_sub(17) as usize;
    let path_w = content_w.saturating_sub(17) as usize;

    let mut lines: Vec<Line<'static>> = Vec::with_capacity(inner.height as usize);
    lines.push(Line::from(Span::styled(
        format!(
            "  {:>5}  {:<6}  {:<path_w$}",
            "FD",
            "TYPE",
            "PATH",
            path_w = header_path_w
        ),
        table_header_style(),
    )));

    for fd in detail.fd_list.iter().skip(start).take(max_entries) {
        let type_color = match fd.fd_type.as_str() {
            "sock" => Color::Cyan,
            "fifo" => Color::Yellow,
            "chr" => Color::Magenta,
            "anon" => Color::DarkGray,
            _ => Color::White,
        };
        let path_display = truncate_chars(&fd.path, path_w);

        lines.push(Line::from(vec![
            Span::styled(format!("  {:>5}", fd.fd), Style::default().fg(Color::Cyan)),
            Span::styled("  ", Style::default()),
            Span::styled(
                format!("{:<6}", fd.fd_type),
                Style::default().fg(type_color),
            ),
            Span::styled("  ", Style::default()),
            Span::styled(path_display, Style::default().fg(Color::White)),
        ]));
    }

    if note_needed && lines.len() < inner.height as usize {
        lines.push(Line::from(Span::styled(
            format!("  ... and {} more (max 256 shown)", detail.fd_total - total),
            Style::default().fg(Color::DarkGray),
        )));
    }

    frame.render_widget(Paragraph::new(lines), inner);

    if show_scrollbar && inner.height > 1 {
        let scroll_area = Rect {
            x: inner.x + inner.width - 1,
            y: inner.y + 1,
            width: 1,
            height: inner.height - 1,
        };
        let mut scrollbar_state =
            ScrollbarState::new(total.saturating_sub(max_entries)).position(start);
        let scrollbar = Scrollbar::new(ScrollbarOrientation::VerticalRight)
            .begin_symbol(Some("↑"))
            .end_symbol(Some("↓"));
        frame.render_stateful_widget(scrollbar, scroll_area, &mut scrollbar_state);
    }
}

fn render_hotspot_area(frame: &mut Frame, area: Rect, detail: &ProcessDetailView) {
    if area.height < 3 {
        return;
    }

    let block = Block::default()
        .borders(Borders::ALL)
        .title(Line::from(Span::styled(
            " CPU Hotspots ",
            panel_title_style(),
        )));
    let inner = block.inner(area);
    frame.render_widget(block, area);
    if inner.height == 0 || inner.width == 0 {
        return;
    }
    let area = inner;

    let mut lines: Vec<Line<'static>> = Vec::with_capacity(area.height as usize);
    let status = &detail.profiler_status;

    // ---- perf-top style header (1 line) ----
    if detail.profiler.available {
        let event_str = &status.event_name;
        let pmu_type = if status.is_hardware {
            "hardware"
        } else {
            "software"
        };
        let total_display = if status.total_samples >= 1_000_000.0 {
            format!("{:.1}M", status.total_samples / 1_000_000.0)
        } else if status.total_samples >= 1_000.0 {
            format!("{:.1}K", status.total_samples / 1_000.0)
        } else {
            format!("{:.0}", status.total_samples)
        };
        let drain_str = if status.last_drain_samples > 0 {
            format!("+{}", status.last_drain_samples)
        } else {
            String::new()
        };

        let stale_marker = if detail.process_exited {
            Span::styled(
                " (stale data)",
                Style::default().fg(Color::Red).add_modifier(Modifier::BOLD),
            )
        } else {
            Span::raw("")
        };

        lines.push(Line::from(vec![
            Span::styled(
                " PerfTop: ",
                Style::default()
                    .fg(Color::Cyan)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(
                format!("{} samples/tick  ", status.last_drain_samples),
                Style::default().fg(Color::White),
            ),
            Span::styled("event: ", Style::default().fg(Color::DarkGray)),
            Span::styled(
                format!("{}  ", event_str),
                Style::default().fg(Color::Green),
            ),
            Span::styled("[", Style::default().fg(Color::DarkGray)),
            Span::styled(pmu_type, Style::default().fg(Color::Yellow)),
            Span::styled("]  ", Style::default().fg(Color::DarkGray)),
            Span::styled("freq: ", Style::default().fg(Color::DarkGray)),
            Span::styled(
                format!("{}Hz  ", status.sample_freq),
                Style::default().fg(Color::White),
            ),
            Span::styled("total: ", Style::default().fg(Color::DarkGray)),
            Span::styled(
                format!("{} {}", total_display, drain_str),
                Style::default().fg(Color::Cyan),
            ),
            stale_marker,
        ]));
    } else {
        // Profiling unavailable header
        lines.push(Line::from(vec![
            Span::styled(
                " PerfTop: ",
                Style::default()
                    .fg(Color::Cyan)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(
                detail.profiler.error_msg.to_string(),
                Style::default().fg(Color::Yellow),
            ),
        ]));
        while lines.len() < area.height as usize {
            lines.push(Line::from(""));
        }
        frame.render_widget(Paragraph::new(lines), area);
        return;
    }

    if detail.hotspots.is_empty() {
        lines.push(Line::from(Span::styled(
            "  Collecting samples...",
            Style::default().fg(Color::DarkGray),
        )));
        while lines.len() < area.height as usize {
            lines.push(Line::from(""));
        }
        frame.render_widget(Paragraph::new(lines), area);
        return;
    }

    // Column header — dynamically fill width (leave one column for the
    // scrollbar when the list needs one).
    // Layout: "  XXXX.XX%  <symbol>  <module>"
    // overhead = 10 chars, gaps = 4 chars, so remaining = width - 14
    let max_rows = (area.height as usize).saturating_sub(2); // header + column header
    let total_visible = visible_hotspot_rows(detail);
    let show_scrollbar = total_visible > max_rows;
    let content_w = area.width.saturating_sub(u16::from(show_scrollbar));
    let remaining = content_w.saturating_sub(14) as usize;
    // Give module 25% of remaining space (min 15), symbol gets the rest
    let mod_w = (remaining / 4).max(15).min(remaining.saturating_sub(20));
    let sym_w = remaining.saturating_sub(mod_w);
    let header_max_w = area.width.saturating_sub(14) as usize;
    let header_mod_w = (header_max_w / 4)
        .max(15)
        .min(header_max_w.saturating_sub(20));
    let header_sym_w = header_max_w.saturating_sub(header_mod_w);
    let col_header = format!(
        "  {:>8}  {:<sym_w$}  {:<mod_w$}",
        "Overhead",
        "Symbol",
        "Module",
        sym_w = header_sym_w,
        mod_w = header_mod_w,
    );
    lines.push(Line::from(Span::styled(col_header, table_header_style())));

    // Build visible rows list (flattened with tree structure)
    let visible_rows = build_visible_rows(detail, sym_w, mod_w);

    // Auto-scroll to keep the selected entry visible.
    // Find the row index of the selected hotspot entry in the flattened list.
    let selected_row = find_selected_row_index(detail);
    let start = if max_rows == 0 {
        0
    } else if selected_row < max_rows / 2 {
        0
    } else if selected_row + max_rows / 2 >= total_visible {
        total_visible.saturating_sub(max_rows)
    } else {
        selected_row.saturating_sub(max_rows / 2)
    };

    for i in start..total_visible.min(start + max_rows) {
        lines.push(visible_rows[i].clone());
    }

    // Pad remaining area
    while lines.len() < area.height as usize {
        lines.push(Line::from(""));
    }

    frame.render_widget(Paragraph::new(lines), area);

    // Scrollbar
    if show_scrollbar {
        let scroll_area = Rect {
            x: area.x + area.width - 1,
            y: area.y + 2,
            width: 1,
            height: area.height.saturating_sub(2),
        };
        let mut scrollbar_state =
            ScrollbarState::new(total_visible.saturating_sub(max_rows)).position(start);
        let scrollbar = Scrollbar::new(ScrollbarOrientation::VerticalRight)
            .begin_symbol(Some("↑"))
            .end_symbol(Some("↓"));
        frame.render_stateful_widget(scrollbar, scroll_area, &mut scrollbar_state);
    }
}

/// Build the flattened list of visible rows, including recursively expanded callchain children.
/// Supports multi-level expansion like `perf top -g`.
fn build_visible_rows<'a>(detail: &ProcessDetailView, sym_w: usize, mod_w: usize) -> Vec<Line<'a>> {
    let mut rows: Vec<Line<'a>> = Vec::with_capacity(detail.hotspots.len() * 3);
    let is_stale = detail.process_exited;
    let mut flat_row: usize = 0;

    for (idx, entry) in detail.hotspots.iter().enumerate() {
        let path = vec![idx];
        build_entry_row(
            entry,
            &path,
            0,
            false,
            true,
            detail,
            sym_w,
            mod_w,
            is_stale,
            &mut flat_row,
            &mut rows,
        );
    }

    rows
}

/// Recursively build rows for a hotspot entry and its children.
/// `depth` is the nesting level (0 = top-level), used for indentation.
/// `is_last` indicates if this is the last sibling at its level.
/// `is_top_level` indicates whether this is a root entry (not a child).
fn build_entry_row<'a>(
    entry: &HotspotEntry,
    path: &[usize],
    depth: usize,
    is_last: bool,
    is_top_level: bool,
    detail: &ProcessDetailView,
    sym_w: usize,
    mod_w: usize,
    is_stale: bool,
    flat_row: &mut usize,
    rows: &mut Vec<Line<'a>>,
) {
    let current_row = *flat_row;
    let is_selected = current_row == detail.hotspot_selected;
    let is_expanded = detail.expanded_entries.contains(&path.to_vec());
    let has_children = !entry.children.is_empty();

    // Build the overhead color
    let overhead_color = if is_stale {
        Color::DarkGray
    } else if is_top_level {
        if entry.overhead_pct >= 20.0 {
            Color::Red
        } else if entry.overhead_pct >= 10.0 {
            Color::Yellow
        } else if entry.overhead_pct >= 5.0 {
            Color::White
        } else {
            Color::DarkGray
        }
    } else if entry.overhead_pct >= 50.0 {
        Color::Red
    } else if entry.overhead_pct >= 25.0 {
        Color::Yellow
    } else {
        Color::DarkGray
    };

    // Build indent prefix based on depth
    let indent = if is_top_level {
        // Top-level: tree indicator for expand/collapse
        if is_expanded {
            "▼ ".to_string()
        } else if has_children {
            "▶ ".to_string()
        } else {
            "  ".to_string()
        }
    } else {
        // Child: tree connector with depth-based indentation
        let mut prefix = String::new();
        // Add depth-1 levels of spacing (each level = 3 chars)
        for _ in 0..depth.saturating_sub(1) {
            prefix.push_str("│  ");
        }
        // Add connector for this level
        let connector = if is_last { "└─" } else { "├─" };
        if is_expanded {
            prefix.push_str(&format!("{} ▼ ", connector));
        } else if has_children {
            prefix.push_str(&format!("{} ▶ ", connector));
        } else {
            prefix.push_str(&format!("{} ", connector));
        }
        prefix
    };

    // Symbol display
    let sym_display = {
        let full = format!("{}{}", indent, entry.symbol);
        if full.len() > sym_w {
            format!("{}...", &full[..sym_w.saturating_sub(3)])
        } else {
            full
        }
    };
    let mod_display = if entry.module.len() > mod_w {
        format!("{}...", &entry.module[..mod_w.saturating_sub(3)])
    } else {
        entry.module.clone()
    };

    // Colors and styles
    let sym_fg = if is_stale {
        Color::DarkGray
    } else if is_selected {
        Color::Yellow
    } else if is_top_level {
        Color::White
    } else {
        Color::Green
    };
    let row_bg = if is_selected && !is_stale {
        Some(Color::DarkGray)
    } else {
        None
    };
    let mut sym_style = Style::default().fg(sym_fg);
    if let Some(bg) = row_bg {
        sym_style = sym_style.bg(bg);
    }

    rows.push(Line::from(vec![
        Span::styled(
            format!("  {:>7.2}%", entry.overhead_pct),
            Style::default().fg(overhead_color),
        ),
        Span::styled("  ", Style::default()),
        Span::styled(format!("{:<width$}", sym_display, width = sym_w), sym_style),
        Span::styled("  ", Style::default()),
        Span::styled(
            format!("{:<width$}", mod_display, width = mod_w),
            Style::default().fg(if is_stale {
                Color::DarkGray
            } else {
                Color::Cyan
            }),
        ),
    ]));
    *flat_row += 1;

    // If expanded, recursively render children
    if is_expanded {
        let child_count = entry.children.len();
        for (ci, child) in entry.children.iter().enumerate() {
            let mut child_path = path.to_vec();
            child_path.push(ci);
            let child_is_last = ci == child_count - 1;
            build_entry_row(
                child,
                &child_path,
                depth + 1,
                child_is_last,
                false,
                detail,
                sym_w,
                mod_w,
                is_stale,
                flat_row,
                rows,
            );
        }
    }
}

/// Find the row index in the flattened visible rows list that corresponds to
/// the selected hotspot entry. With recursive expansion, just return hotspot_selected directly
/// since it already tracks the flattened row index.
fn find_selected_row_index(detail: &ProcessDetailView) -> usize {
    detail.hotspot_selected
}

/// The footprint of a module footer: same single line the AppRunner renders,
/// so the detail view still advertises `h` even though homepage mode draws no
/// global hint bar.
fn render_detail_help_bar(frame: &mut Frame, area: Rect) {
    let hints = keymap::hint_line(
        keymap::HintContext::for_module(1, Some("Process detail")),
        area.width as usize,
    );
    frame.render_widget(Paragraph::new(hints), area);
}

/// `h` overlay: the keys this view implements, plus what every field above
/// actually means.
fn render_detail_help_overlay(frame: &mut Frame, area: Rect) {
    crate::framework::widgets::draw_help_overlay_sized(
        frame,
        area,
        " Help - Process Detail ",
        detail_help_lines(),
        72,
        90,
    );
}

/// Body of the `h` overlay. Split out so a test can check it still fits.
fn detail_help_lines() -> Vec<Line<'static>> {
    let ks = Style::default().fg(Color::Yellow);
    let ds = Style::default().fg(Color::White);
    let hs = Style::default()
        .fg(Color::Cyan)
        .add_modifier(Modifier::BOLD);

    let row = |keys: &str, desc: &str| {
        Line::from(vec![
            Span::styled(format!("  {:<14}", keys), ks),
            Span::styled(desc.to_string(), ds),
        ])
    };

    let mut lines: Vec<Line> = vec![Line::from(vec![Span::styled("  Shortcuts:", hs)])];
    // Keys come from the shared registry (doc/zh/keybindings.md) so this overlay
    // can never drift from the actual bindings.
    for (keys, desc) in keymap::module_help_rows("Process detail") {
        lines.push(row(keys, desc));
    }

    lines.extend([
        Line::from(""),
        Line::from(vec![Span::styled("  Process Fields:", hs)]),
        row("STATE", "R=run S=sleep D=disk-sleep Z=zombie T=stopped"),
        row("CPU%", "total; SYS/USR/GUEST split it by kernel/user/vCPU"),
        row("CPUNR", "last CPU this task ran on"),
        row("RSS / VIRT", "resident / virtual size; MEM% = RSS/MemTotal"),
        row("NICE/THREADS", "nice (-20 high .. 19 low) / thread count"),
        row("IO_R / IO_W", "bytes read/written per interval"),
        row("WCHAN", "kernel function it blocks in; '-' = runnable"),
        row("SCHED/CGROUP", "scheduling policy / cgroup path"),
        Line::from(""),
        Line::from(vec![Span::styled("  Hotspot Table:", hs)]),
        row("PerfTop", "sampling event, frequency, total samples"),
        row("Overhead", "share of samples (decays each tick)"),
        row("Symbol/Module", "function / its binary; ▶▼ = expandable"),
    ]);

    lines
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::buffer::Buffer;

    fn text_of(buf: &Buffer, area: Rect) -> String {
        (0..area.height)
            .map(|y| {
                (0..area.width)
                    .map(|x| buf[(x, y)].symbol())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    /// `h` content: the shortcut rows come from the registry and the field
    /// glossary explains the columns the view actually shows.
    #[test]
    fn help_overlay_lists_shortcuts_and_field_meanings() {
        let (w, h) = (120u16, 44u16);
        let area = Rect::new(0, 0, w, h);
        let mut terminal =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(w, h)).unwrap();
        terminal
            .draw(|f| render_detail_help_overlay(f, area))
            .unwrap();
        let buf = terminal.backend().buffer().clone();

        let text = text_of(&buf, area);
        assert!(text.contains("Help - Process Detail"), "got: {text}");
        // Shortcuts, including the keys this view overrides.
        for key in ["Enter/\u{2192}", "f", "s", "h"] {
            assert!(text.contains(key), "missing key {key}: {text}");
        }
        // CPUNR was the field users could not decode from the UI alone.
        assert!(text.contains("CPUNR"), "got: {text}");
        assert!(text.contains("last CPU this task ran on"), "got: {text}");
        assert!(text.contains("MEM%"), "got: {text}");
        assert!(text.contains("Overhead"), "got: {text}");
    }

    /// `Paragraph` clips silently, so an overlay that outgrows its popup would
    /// drop the tail of the glossary without any warning.
    #[test]
    fn help_overlay_body_fits_a_normal_terminal() {
        let body = detail_help_lines().len() as u16;
        // The popup keeps 90% of the height, minus the two border rows.
        let needed = ((body + 2) as f32 / 0.90).ceil() as u16;
        assert!(
            needed <= 32,
            "overlay needs a {needed}-row terminal ({body} body lines)"
        );
    }
}

#[cfg(test)]
mod shared_controller_tests {
    use super::*;
    use crossterm::event::{KeyCode, KeyModifiers};

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    fn controller() -> ProcessDetailController {
        let pid = std::process::id();
        ProcessDetailController::new(pid, pid, "tester", "worker", false)
    }

    #[test]
    fn help_is_innermost_then_escape_goes_back() {
        let mut detail = controller();
        assert_eq!(
            detail.handle_key(key(KeyCode::Char('h'))),
            ProcessDetailAction::Redraw
        );
        assert!(detail.view.show_help);
        assert_eq!(
            detail.handle_key(key(KeyCode::Esc)),
            ProcessDetailAction::Redraw
        );
        assert!(!detail.view.show_help);
        assert_eq!(
            detail.handle_key(key(KeyCode::Esc)),
            ProcessDetailAction::Back
        );
    }

    #[test]
    fn f_toggles_the_fd_list_and_q_quits() {
        let mut detail = controller();
        detail.handle_key(key(KeyCode::Char('f')));
        assert!(detail.view.fd_expanded);
        assert_eq!(
            detail.handle_key(key(KeyCode::Char('q'))),
            ProcessDetailAction::Quit
        );
    }
}

#[cfg(test)]
mod open_files_ui_tests {
    use super::*;
    use ratatui::{Terminal, backend::TestBackend};

    fn detail_for_ui() -> ProcessDetailView {
        let pid = std::process::id();
        let mut detail = ProcessDetailView::new(pid, pid, "tester", "demo");
        detail.hotspots.clear();
        detail
    }

    fn render_text(detail: &ProcessDetailView, w: u16, h: u16) -> String {
        render_text_ctx(detail, w, h, RenderCtx::VIEW_OWNS_FOOTER)
    }

    fn render_text_ctx(detail: &ProcessDetailView, w: u16, h: u16, ctx: RenderCtx) -> String {
        let area = Rect::new(0, 0, w, h);
        let mut terminal = Terminal::new(TestBackend::new(w, h)).unwrap();
        terminal
            .draw(|frame| render_process_detail(frame, area, detail, None, ctx))
            .unwrap();
        let buf = terminal.backend().buffer();
        (0..h)
            .map(|y| (0..w).map(|x| buf[(x, y)].symbol()).collect::<String>())
            .collect::<Vec<_>>()
            .join("\n")
    }

    fn fd(fd: u32, fd_type: &str, path: &str) -> FdEntry {
        FdEntry {
            fd,
            fd_type: fd_type.to_string(),
            path: path.to_string(),
        }
    }

    #[test]
    fn collapsed_open_files_is_a_titled_panel_matching_hotspots() {
        let mut detail = detail_for_ui();
        detail.fd_expanded = false;
        detail.fd_list = vec![fd(0, "chr", "/dev/null")];
        detail.fd_total = 3;

        let text = render_text(&detail, 120, 36);
        assert!(text.contains("Open Files · 3 fds · f: expand"), "{text}");
        assert!(text.contains("CPU Hotspots"), "{text}");
        assert!(!text.contains("├─ Open Files"), "{text}");
        assert!(!text.contains("/dev/null"), "{text}");
    }

    #[test]
    fn expanded_open_files_has_table_header_entries_and_overflow_note() {
        let mut detail = detail_for_ui();
        detail.fd_expanded = true;
        detail.fd_list = vec![
            fd(0, "chr", "/dev/null"),
            fd(8, "sock", "socket:[12345] (TCP 127.0.0.1:8080)"),
            fd(9, "reg", "/tmp/很长的中文文件路径-that-is-truncated-safely"),
        ];
        detail.fd_total = 300;

        let text = render_text(&detail, 120, 40);
        assert!(
            text.contains("Open Files · 300 fds · f: collapse"),
            "{text}"
        );
        assert!(text.contains("FD"), "{text}");
        assert!(text.contains("TYPE"), "{text}");
        assert!(text.contains("PATH"), "{text}");
        assert!(text.contains("/dev/null"), "{text}");
        assert!(text.contains("socket:[12345]"), "{text}");
        assert!(text.contains("and 297 more (max 256 shown)"), "{text}");
        assert!(text.contains("CPU Hotspots"), "{text}");
    }

    #[test]
    fn fd_scroll_is_clamped_to_the_last_page() {
        let mut detail = detail_for_ui();
        detail.fd_expanded = true;
        detail.fd_list = (0..20)
            .map(|i| fd(i, "reg", &format!("/tmp/fd-{i}")))
            .collect();
        detail.fd_total = 20;
        detail.fd_scroll = usize::MAX;

        let text = render_text(&detail, 110, 32);
        assert!(text.contains("/tmp/fd-19"), "{text}");
        assert!(!text.contains("/tmp/fd-0"), "{text}");
    }

    #[test]
    fn footer_is_painted_by_exactly_one_owner() {
        let detail = detail_for_ui();

        let view_owned = render_text_ctx(&detail, 120, 34, RenderCtx::VIEW_OWNS_FOOTER);
        assert_eq!(
            view_owned.matches("h:Help").count(),
            1,
            "view-owned render must paint one footer: {view_owned}"
        );

        let host_owned = render_text_ctx(&detail, 120, 34, RenderCtx::HOST_OWNS_FOOTER);
        assert_eq!(
            host_owned.matches("h:Help").count(),
            0,
            "host-owned render must not paint a footer inside the page: {host_owned}"
        );
        assert!(host_owned.contains("Open Files"), "{host_owned}");
        assert!(host_owned.contains("CPU Hotspots"), "{host_owned}");
    }

    #[test]
    fn truncate_chars_is_utf8_safe() {
        assert_eq!(truncate_chars("abc", 5), "abc");
        assert_eq!(truncate_chars("abcdef", 5), "ab...");
        assert_eq!(truncate_chars("中文路径很长", 5), "中文...");
        assert_eq!(truncate_chars("abcdef", 0), "");
    }
}
