// Daemon-mode process collector
//
// Wraps home::ProcessCollector into a MonitorModule for daemon integration.
// Uses eBPF backend when available to reduce /proc scanning overhead by
// maintaining an active PID set via sched tracepoints (fork/exit/switch).
//
// Data is serialized with bincode for daemon recording/replay.

use anyhow::Result;
use crossterm::event::KeyEvent;
use ratatui::layout::Rect;
use ratatui::style::{Color, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;
use serde::{Deserialize, Serialize};

use crate::collector::process_backend::BackendPreference;
use crate::framework::{ModuleAction, MonitorModule, RenderCtx};
use crate::top::home::process::{ProcessCollector, ProcessInfo, ProcessSortField};
use crate::top::home::view::{build_proc_header, build_proc_row};

/// Per-process data for daemon recording (compact, serializable).
/// Contains raw counters and pre-computed percentages for replay rendering.
#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct DaemonProcessInfo {
    pub pid: u32,
    pub uid: u32,
    pub cpu_utime_ticks: u64,
    pub cpu_stime_ticks: u64,
    pub guest_time_ticks: u64,
    pub rss_pages: u64,
    pub vsize_bytes: u64,
    pub io_read_bytes: u64,
    pub io_write_bytes: u64,
    pub state: u8, // char as u8 for compact serialization
    pub nice: i32,
    pub threads: u32,
    pub processor: u32,
    pub starttime: u64,
    pub comm: String,
    // Pre-computed percentages for replay rendering.
    // These fields are appended at the end for forward-compatible deserialization.
    #[serde(default)]
    pub cpu_pct: f64,
    #[serde(default)]
    pub cpu_user_pct: f64,
    #[serde(default)]
    pub cpu_sys_pct: f64,
    #[serde(default)]
    pub cpu_guest_pct: f64,
    #[serde(default)]
    pub mem_pct: f64,
    #[serde(default)]
    pub user: String,
}

/// Snapshot container for daemon recording
#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct DaemonProcessSnapshot {
    pub processes: Vec<DaemonProcessInfo>,
    pub total_count: u32,
    pub running_count: u32,
}

/// Daemon-mode process collector.
///
/// Wraps ProcessCollector with MonitorModule trait for daemon Pub-Sub integration.
/// Automatically selects eBPF backend when available to reduce /proc scanning.
pub struct DaemonProcessCollector {
    /// Inner process collector (uses ProcessBackend trait with auto fallback)
    collector: ProcessCollector,
    /// Cached snapshot for daemon recording
    last_snapshot: Option<DaemonProcessSnapshot>,
    /// Display-ready process list for TUI rendering (populated by restore())
    display_processes: Vec<ProcessInfo>,
    /// Total process count for display
    display_total: u32,
    /// Running process count for display
    display_running: u32,
    /// Scroll offset for the process list
    scroll_offset: usize,
    /// Current sort field
    sort_field: ProcessSortField,
}

impl DaemonProcessCollector {
    /// Create a new DaemonProcessCollector.
    /// Uses Auto backend preference: task_iter > eBPF > procfs.
    pub fn new() -> Self {
        Self {
            collector: ProcessCollector::with_preference(BackendPreference::Auto),
            last_snapshot: None,
            display_processes: Vec::new(),
            display_total: 0,
            display_running: 0,
            scroll_offset: 0,
            sort_field: ProcessSortField::Cpu,
        }
    }

    /// Build a DaemonProcessSnapshot from the current collector state.
    fn build_snapshot(&self) -> DaemonProcessSnapshot {
        // The full collection: this path never sorts, so `processes` (the
        // display list) is only populated by the homepage's sort pass.
        let processes = self
            .collector
            .all
            .iter()
            .map(|p| DaemonProcessInfo {
                pid: p.pid,
                uid: 0,
                cpu_utime_ticks: 0,
                cpu_stime_ticks: 0,
                guest_time_ticks: 0,
                rss_pages: p.rss_kb * 1024 / 4096,
                vsize_bytes: p.virt_kb * 1024,
                io_read_bytes: p.io_read_bytes,
                io_write_bytes: p.io_write_bytes,
                state: p.state as u8,
                nice: p.nice,
                threads: p.threads,
                processor: p.processor,
                starttime: 0,
                comm: p.command.clone(),
                // Save pre-computed percentages
                cpu_pct: p.cpu_pct,
                cpu_user_pct: p.cpu_user_pct,
                cpu_sys_pct: p.cpu_sys_pct,
                cpu_guest_pct: p.cpu_guest_pct,
                mem_pct: p.mem_pct,
                user: p.user.clone(),
            })
            .collect();

        DaemonProcessSnapshot {
            processes,
            total_count: self.collector.task_total,
            running_count: self.collector.task_running,
        }
    }

    /// Convert a DaemonProcessSnapshot into display-ready ProcessInfo list.
    fn snapshot_to_display(snapshot: &DaemonProcessSnapshot) -> Vec<ProcessInfo> {
        snapshot
            .processes
            .iter()
            .map(|p| ProcessInfo {
                pid: p.pid,
                tgid: p.pid,
                user: if p.user.is_empty() {
                    format!("{}", p.uid)
                } else {
                    p.user.clone()
                },
                cpu_pct: p.cpu_pct,
                cpu_user_pct: p.cpu_user_pct,
                cpu_sys_pct: p.cpu_sys_pct,
                cpu_guest_pct: p.cpu_guest_pct,
                mem_pct: p.mem_pct,
                rss_kb: p.rss_pages * 4096 / 1024,
                virt_kb: p.vsize_bytes / 1024,
                state: char::from(p.state),
                nice: p.nice,
                command: p.comm.clone(),
                io_read_bytes: p.io_read_bytes,
                io_write_bytes: p.io_write_bytes,
                threads: p.threads,
                processor: p.processor,
            })
            .collect()
    }
}

impl MonitorModule for DaemonProcessCollector {
    fn name(&self) -> &str {
        "process"
    }

    fn collect(&mut self) -> Result<()> {
        self.collector.collect();
        self.last_snapshot = Some(self.build_snapshot());
        Ok(())
    }

    fn collect_cooperative(&mut self, yield_fn: &mut dyn FnMut()) -> Result<()> {
        // Phase 1: collect raw process data with periodic yields (every 100 PIDs)
        self.collector.collect_cooperative(yield_fn);
        // Yield between collection and snapshot building
        yield_fn();
        // Phase 2: build serializable snapshot
        self.last_snapshot = Some(self.build_snapshot());
        Ok(())
    }

    fn render(&self, frame: &mut ratatui::Frame, area: Rect, _ctx: RenderCtx) {
        if area.height < 3 {
            return;
        }

        let procs = &self.display_processes;

        // Title line (1 line)
        let sort_label = self.sort_field.label();
        let title_parts = format!(
            " ─── Process Top (sort: {}) ──── {} tasks, {} running ────",
            sort_label, self.display_total, self.display_running
        );
        let sep_line = Line::from(Span::styled(
            title_parts,
            Style::default().fg(Color::DarkGray),
        ));
        let sep_area = Rect { height: 1, ..area };
        frame.render_widget(Paragraph::new(sep_line), sep_area);

        if area.height < 3 {
            return;
        }

        // Table header (1 line)
        let header_y = area.y + 1;
        let header_line = build_proc_header(
            area.width,
            &self.sort_field,
            self.sort_field.descending(false),
            false,
        );
        let header_area = Rect {
            y: header_y,
            height: 1,
            ..area
        };
        frame.render_widget(Paragraph::new(header_line), header_area);

        // Process rows (remaining height)
        let rows_start_y = area.y + 2;
        let max_rows = area.height.saturating_sub(2) as usize;
        if max_rows == 0 {
            return;
        }

        let total = procs.len();
        let start = self.scroll_offset.min(total.saturating_sub(1));

        let mut row_lines: Vec<Line<'static>> = Vec::with_capacity(max_rows);
        for i in start..total.min(start + max_rows) {
            let p = &procs[i];
            let mut line = build_proc_row(p, area.width, false);
            if i == start {
                line = line.style(Style::default().bg(Color::DarkGray));
            }
            row_lines.push(line);
        }

        // Fill empty rows if process list is short
        while row_lines.len() < max_rows {
            row_lines.push(Line::from(""));
        }

        let rows_area = Rect {
            y: rows_start_y,
            height: max_rows as u16,
            ..area
        };
        frame.render_widget(Paragraph::new(row_lines), rows_area);
    }

    /// Key handling follows the shared standard (doc/zh/keybindings.md): L3
    /// common scroll keys plus L4 process-private sort keys.
    fn handle_key(&mut self, key: KeyEvent) -> ModuleAction {
        use crossterm::event::KeyCode;
        match key.code {
            // L3 — common interaction.
            KeyCode::Up | KeyCode::Char('k') => {
                self.scroll_offset = self.scroll_offset.saturating_sub(1);
            }
            KeyCode::Down | KeyCode::Char('j') => {
                if self.scroll_offset + 1 < self.display_processes.len() {
                    self.scroll_offset += 1;
                }
            }
            KeyCode::PageUp => {
                self.scroll_offset = self.scroll_offset.saturating_sub(20);
            }
            KeyCode::PageDown => {
                let max = self.display_processes.len().saturating_sub(1);
                self.scroll_offset = (self.scroll_offset + 20).min(max);
            }
            // `g`/`G` replace Home/End, which replay owns for time navigation.
            KeyCode::Char('g') => {
                self.scroll_offset = 0;
            }
            KeyCode::Char('G') => {
                self.scroll_offset = self.display_processes.len().saturating_sub(1);
            }
            // L4 — process-private sort keys (htop-style).
            KeyCode::Char('c') | KeyCode::Char('C') => {
                self.sort_field = ProcessSortField::Cpu;
                self.sort_display_processes();
            }
            KeyCode::Char('m') | KeyCode::Char('M') => {
                self.sort_field = ProcessSortField::Mem;
                self.sort_display_processes();
            }
            KeyCode::Char('i') | KeyCode::Char('I') => {
                self.sort_field = ProcessSortField::Io;
                self.sort_display_processes();
            }
            _ => {}
        }
        ModuleAction::None
    }

    fn snapshot(&self) -> Option<Vec<u8>> {
        self.last_snapshot
            .as_ref()
            .and_then(|s| bincode::serialize(s).ok())
    }

    fn restore(&mut self, data: &[u8]) -> Result<()> {
        let snapshot: DaemonProcessSnapshot = bincode::deserialize(data)
            .map_err(|e| anyhow::anyhow!("process snapshot deserialize error: {}", e))?;
        self.display_total = snapshot.total_count;
        self.display_running = snapshot.running_count;
        self.display_processes = Self::snapshot_to_display(&snapshot);
        self.sort_display_processes();
        self.last_snapshot = Some(snapshot);
        Ok(())
    }
}

impl DaemonProcessCollector {
    /// Sort display_processes by current sort field. Only `c` / `m` / `i` are
    /// reachable here, and all three run largest-first.
    fn sort_display_processes(&mut self) {
        match self.sort_field {
            ProcessSortField::Cpu => {
                self.display_processes.sort_by(|a, b| {
                    b.cpu_pct
                        .partial_cmp(&a.cpu_pct)
                        .unwrap_or(std::cmp::Ordering::Equal)
                });
            }
            ProcessSortField::Mem => {
                self.display_processes.sort_by(|a, b| {
                    b.mem_pct
                        .partial_cmp(&a.mem_pct)
                        .unwrap_or(std::cmp::Ordering::Equal)
                });
            }
            ProcessSortField::Io => {
                self.display_processes.sort_by(|a, b| {
                    (b.io_read_bytes + b.io_write_bytes).cmp(&(a.io_read_bytes + a.io_write_bytes))
                });
            }
            // The remaining columns belong to the homepage's `s` cycle; this
            // module only ever sets the three above.
            _ => {}
        }
    }
}
