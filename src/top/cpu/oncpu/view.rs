// Rendering and row selection for the eBPF per-CPU process list.

use std::cell::{Cell, RefCell};

use crossterm::event::{KeyCode, KeyEvent};
use ratatui::{
    Frame,
    layout::{Constraint, Direction, Layout, Rect},
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::{Block, Borders, Cell as WidgetCell, Paragraph, Row, Table},
};

use crate::framework::RenderCtx;
use crate::framework::keymap;
use crate::framework::widgets::{draw_help_overlay_sized, usage_color};

use super::super::background::CpuSnapshot;
use super::super::view::selected_row_style;
use super::model::{OnCpuProcess, OnCpuSnapshot};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProcessKey {
    pub tgid: u32,
    pub starttime: u64,
}

impl ProcessKey {
    pub fn of(process: &OnCpuProcess) -> Self {
        Self {
            tgid: process.tgid,
            starttime: process.starttime,
        }
    }

    pub fn matches(self, process: &OnCpuProcess) -> bool {
        self.tgid == process.tgid && self.starttime == process.starttime
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OnCpuListAction {
    None,
    Redraw,
    Back,
    OpenProcess(ProcessKey),
}

#[derive(Debug, Default)]
struct Selection {
    key: Option<ProcessKey>,
    index: usize,
    scroll: usize,
}

pub struct OnCpuListView {
    pub cpu_id: usize,
    pub generation: u64,
    selection: RefCell<Selection>,
    viewport_rows: Cell<usize>,
    pub show_help: bool,
}

impl OnCpuListView {
    pub fn new(cpu_id: usize, generation: u64) -> Self {
        Self {
            cpu_id,
            generation,
            selection: RefCell::new(Selection::default()),
            viewport_rows: Cell::new(1),
            show_help: false,
        }
    }

    /// Keep the selected process identity across re-sorting. When it leaves
    /// the list, the row at the same position takes over.
    fn sync_selection(&self, rows: &[OnCpuProcess]) -> usize {
        let mut selection = self.selection.borrow_mut();
        if rows.is_empty() {
            selection.key = None;
            selection.index = 0;
            selection.scroll = 0;
            return 0;
        }
        if let Some(index) = selection
            .key
            .and_then(|key| rows.iter().position(|row| key.matches(row)))
        {
            selection.index = index;
        } else {
            selection.index = selection.index.min(rows.len() - 1);
            selection.key = Some(ProcessKey::of(&rows[selection.index]));
        }

        let viewport = self.viewport_rows.get().max(1);
        if selection.index < selection.scroll {
            selection.scroll = selection.index;
        } else if selection.index >= selection.scroll + viewport {
            selection.scroll = selection.index + 1 - viewport;
        }
        let max_scroll = rows.len().saturating_sub(viewport);
        selection.scroll = selection.scroll.min(max_scroll);
        selection.index
    }

    pub fn selected_process<'a>(&self, rows: &'a [OnCpuProcess]) -> Option<&'a OnCpuProcess> {
        if rows.is_empty() {
            return None;
        }
        let index = self.sync_selection(rows);
        rows.get(index)
    }

    fn move_selection(&mut self, rows: &[OnCpuProcess], delta: isize) {
        if rows.is_empty() {
            return;
        }
        let current = self.sync_selection(rows) as isize;
        let next = (current + delta).clamp(0, rows.len().saturating_sub(1) as isize) as usize;
        {
            let mut selection = self.selection.borrow_mut();
            selection.index = next;
            selection.key = Some(ProcessKey::of(&rows[next]));
        }
        self.sync_selection(rows);
    }

    fn move_page(&mut self, rows: &[OnCpuProcess], delta: isize) {
        let page = self.viewport_rows.get().max(1) as isize;
        self.move_selection(rows, page * delta);
    }

    fn select_edge(&mut self, rows: &[OnCpuProcess], last: bool) {
        if rows.is_empty() {
            return;
        }
        let index = if last { rows.len() - 1 } else { 0 };
        {
            let mut selection = self.selection.borrow_mut();
            selection.index = index;
            selection.key = Some(ProcessKey::of(&rows[index]));
        }
        self.sync_selection(rows);
    }

    pub fn handle_key(&mut self, rows: &[OnCpuProcess], key: KeyEvent) -> OnCpuListAction {
        if self.show_help {
            match key.code {
                KeyCode::Esc | KeyCode::Backspace | KeyCode::Char('h') | KeyCode::Char('H') => {
                    self.show_help = false;
                    return OnCpuListAction::Redraw;
                }
                _ => {}
            }
        }

        match key.code {
            KeyCode::Esc | KeyCode::Backspace => OnCpuListAction::Back,
            KeyCode::Char('h') | KeyCode::Char('H') => {
                self.show_help = true;
                OnCpuListAction::Redraw
            }
            KeyCode::Up | KeyCode::Char('k') => {
                self.move_selection(rows, -1);
                OnCpuListAction::Redraw
            }
            KeyCode::Down | KeyCode::Char('j') => {
                self.move_selection(rows, 1);
                OnCpuListAction::Redraw
            }
            KeyCode::PageUp => {
                self.move_page(rows, -1);
                OnCpuListAction::Redraw
            }
            KeyCode::PageDown => {
                self.move_page(rows, 1);
                OnCpuListAction::Redraw
            }
            KeyCode::Char('g') => {
                self.select_edge(rows, false);
                OnCpuListAction::Redraw
            }
            KeyCode::Char('G') => {
                self.select_edge(rows, true);
                OnCpuListAction::Redraw
            }
            KeyCode::Enter => match self.selected_process(rows) {
                Some(process) => OnCpuListAction::OpenProcess(ProcessKey::of(process)),
                None => OnCpuListAction::None,
            },
            _ => OnCpuListAction::None,
        }
    }

    pub fn render(
        &self,
        frame: &mut Frame,
        area: Rect,
        cpu_snap: &CpuSnapshot,
        snapshot: Option<&OnCpuSnapshot>,
        ctx: RenderCtx,
    ) {
        // The outer shell owns the footer in module layouts. Only homepage
        // mode delegates that row to this view, so nesting never draws two
        // shortcut bars.
        let footer_height = u16::from(ctx.paint_footer);
        let chunks = Layout::default()
            .direction(Direction::Vertical)
            .constraints([
                Constraint::Length(3),
                Constraint::Length(1),
                Constraint::Min(4),
                Constraint::Length(footer_height),
            ])
            .split(area);

        let cpu_usage = cpu_snap
            .usages
            .iter()
            .find(|usage| usage.cpu_id == self.cpu_id);
        self.render_header(frame, chunks[0], cpu_usage, snapshot);

        let rows = snapshot.map(|s| s.rows.as_slice()).unwrap_or(&[]);
        let (notice, notice_color) = notice(cpu_snap, self.cpu_id, snapshot);

        let table_inner_height = chunks[2].height.saturating_sub(4) as usize;
        self.viewport_rows.set(table_inner_height.max(1));
        let selected_index = self.sync_selection(rows);
        let scroll = self.selection.borrow().scroll;

        frame.render_widget(
            Paragraph::new(notice).style(Style::default().fg(notice_color)),
            chunks[1],
        );
        self.render_table(
            frame,
            chunks[2],
            rows,
            selected_index,
            scroll,
            table_inner_height,
        );
        if ctx.paint_footer {
            frame.render_widget(
                Paragraph::new(
                    " Enter: detail   Esc: CPU overview   Up/Down: select   PgUp/PgDn: page",
                )
                .style(Style::default().fg(Color::DarkGray)),
                chunks[3],
            );
        }

        if self.show_help {
            self.render_help(frame, area);
        }
    }

    fn render_header(
        &self,
        frame: &mut Frame,
        area: Rect,
        usage: Option<&super::super::collector::CpuUsage>,
        snapshot: Option<&OnCpuSnapshot>,
    ) {
        // mpstat-style state percentages over the same sampling window.
        let (user, nice, sys, irq, softirq, iowait, idle) = snapshot
            .map(|s| {
                (
                    s.user_pct,
                    s.nice_pct,
                    s.system_pct,
                    s.irq_pct,
                    s.softirq_pct,
                    s.iowait_pct,
                    s.idle_pct,
                )
            })
            .or_else(|| {
                usage.map(|u| (u.user, u.nice, u.system, u.irq, u.softirq, u.iowait, u.idle))
            })
            .unwrap_or_default();
        let line = Line::from(vec![
            Span::styled(
                format!(" CPU {}  ", self.cpu_id),
                Style::default()
                    .fg(Color::Yellow)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(
                format!(
                    "user {user:.2}%  nice {nice:.2}%  sys {sys:.2}%  irq {irq:.2}%  softirq {softirq:.2}%  iowait {iowait:.2}%  idle {idle:.2}%"
                ),
                Style::default().fg(Color::Gray),
            ),
        ]);
        let block = Block::default()
            .borders(Borders::ALL)
            .title(format!(" CPU {} - Processes using this CPU ", self.cpu_id));
        frame.render_widget(Paragraph::new(line).block(block), area);
    }

    fn render_table(
        &self,
        frame: &mut Frame,
        area: Rect,
        rows: &[OnCpuProcess],
        selected_index: usize,
        scroll: usize,
        viewport: usize,
    ) {
        let header = Row::new(vec![
            "PID".to_string(),
            "PPID".to_string(),
            "USER".to_string(),
            "COMMAND".to_string(),
            "STATE".to_string(),
            "NICE".to_string(),
            "RUN/TOTAL".to_string(),
            format!("{:>6}", "CPU%"),
        ])
        .style(
            Style::default()
                .fg(Color::Yellow)
                .add_modifier(Modifier::BOLD),
        )
        .bottom_margin(1);

        let visible: Vec<Row> = rows
            .iter()
            .enumerate()
            .skip(scroll)
            .take(viewport)
            .map(|(index, process)| {
                let is_selected = index == selected_index;
                let threads = format!("{}/{}", process.running_threads, process.total_threads);
                let row_style = if is_selected {
                    selected_row_style()
                } else {
                    Style::default()
                };
                let pid_style = if is_selected {
                    selected_row_style()
                } else {
                    Style::default().fg(Color::Cyan)
                };
                let pct_style = if is_selected {
                    selected_row_style()
                } else {
                    Style::default().fg(usage_color(process.cpu_pct))
                };
                Row::new(vec![
                    WidgetCell::from(process.tgid.to_string()).style(pid_style),
                    WidgetCell::from(process.ppid.to_string()),
                    WidgetCell::from(process.user.clone()),
                    WidgetCell::from(process.command.clone()),
                    WidgetCell::from(process.state.to_string()),
                    WidgetCell::from(process.nice.to_string()),
                    WidgetCell::from(threads),
                    WidgetCell::from(format!("{:>6.2}", process.cpu_pct)).style(pct_style),
                ])
                .style(row_style)
            })
            .collect();

        let table = Table::new(
            visible,
            [
                Constraint::Length(6),
                Constraint::Length(6),
                Constraint::Length(8),
                Constraint::Min(8),
                Constraint::Length(6),
                Constraint::Length(5),
                Constraint::Length(11),
                Constraint::Length(8),
            ],
        )
        .header(header)
        .block(
            Block::default()
                .borders(Borders::ALL)
                .title(" Processes | ordered by CPU% "),
        );
        frame.render_widget(table, area);
    }

    fn render_help(&self, frame: &mut Frame, area: Rect) {
        let mut lines = vec![Line::from("")];
        for (keys, desc) in keymap::module_help_rows("CPU pinned process") {
            lines.push(Line::from(format!("  {keys:<14} {desc}")));
        }
        lines.push(Line::from(""));
        lines.push(Line::from(
            "  Rows are TIDs that ran on the selected CPU in the last second.",
        ));
        lines.push(Line::from(
            "  CPU% is exact on-CPU runtime from sched_switch BPF accounting.",
        ));
        lines.push(Line::from(
            "  Header states come from /proc/stat over the same sample window.",
        ));
        lines.push(Line::from(
            "  RUN/TOTAL = TIDs seen in the interval / process thread count.",
        ));
        lines.push(Line::from(
            "  Requires permission to attach BPF tracepoints; no usr/sys split.",
        ));
        draw_help_overlay_sized(frame, area, " Help - CPU Processes ", lines, 72, 60);
    }
}

fn notice(
    cpu_snap: &CpuSnapshot,
    cpu_id: usize,
    snapshot: Option<&OnCpuSnapshot>,
) -> (String, Color) {
    let online = cpu_snap.usages.iter().any(|usage| usage.cpu_id == cpu_id);
    if let Some(snapshot) = snapshot {
        if let Some(error) = &snapshot.error {
            return (format!(" eBPF query unavailable: {error}"), Color::Red);
        }
        if !online {
            return (
                format!(" CPU {cpu_id} is no longer online; data may be stale."),
                Color::Red,
            );
        }
        if !snapshot.sampled {
            return (
                " Attaching sched_switch BPF and establishing a runtime baseline...".to_string(),
                Color::Cyan,
            );
        }
        if snapshot.rows.is_empty() {
            return (
                format!(" No process ran on CPU {cpu_id} during the last second."),
                Color::Gray,
            );
        }
        return (String::new(), Color::Reset);
    }

    if !online {
        return (
            format!(" CPU {cpu_id} is not present in the current CPU snapshot."),
            Color::Red,
        );
    }
    (
        " Attaching sched_switch BPF and establishing a runtime baseline...".to_string(),
        Color::Cyan,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::top::cpu::background::CpuSnapshot;
    use crate::top::cpu::collector::CpuUsage;
    use crossterm::event::KeyModifiers;
    use ratatui::{Terminal, backend::TestBackend};

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    fn process(tgid: u32) -> OnCpuProcess {
        OnCpuProcess {
            tgid,
            ppid: 7,
            starttime: u64::from(tgid) * 10,
            user: "alice".into(),
            command: format!("proc-{tgid}"),
            state: 'R',
            nice: -2,
            running_threads: 2,
            total_threads: 8,
            cpu_pct: 25.0,
        }
    }

    fn active_snapshot(rows: Vec<OnCpuProcess>, error: Option<String>) -> OnCpuSnapshot {
        let tasks_pct = rows.iter().map(|row| row.cpu_pct).sum();
        OnCpuSnapshot {
            cpu_id: 0,
            generation: 1,
            rows,
            sampled: true,
            total_pct: Some(62.5),
            tasks_pct,
            usr_pct: 20.0,
            sys_pct: 5.0,
            user_pct: 18.0,
            nice_pct: 2.0,
            system_pct: 4.0,
            irq_pct: 0.5,
            softirq_pct: 0.5,
            idle_pct: 37.5,
            iowait_pct: 12.5,
            steal_pct: 0.0,
            error,
        }
    }

    fn cpu_snapshot() -> CpuSnapshot {
        CpuSnapshot {
            usages: vec![CpuUsage {
                cpu_id: 0,
                total: 62.5,
                ..Default::default()
            }],
            ..Default::default()
        }
    }

    fn render_text(
        view: &OnCpuListView,
        snapshot: Option<&OnCpuSnapshot>,
        ctx: RenderCtx,
        w: u16,
        h: u16,
    ) -> String {
        let mut terminal = Terminal::new(TestBackend::new(w, h)).unwrap();
        terminal
            .draw(|f| view.render(f, Rect::new(0, 0, w, h), &cpu_snapshot(), snapshot, ctx))
            .unwrap();
        let buf = terminal.backend().buffer();
        (0..h)
            .map(|y| (0..w).map(|x| buf[(x, y)].symbol()).collect::<String>())
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[test]
    fn selection_follows_process_identity_when_rows_reorder() {
        let mut view = OnCpuListView::new(0, 1);
        view.viewport_rows.set(5);
        let mut rows = vec![process(100), process(200)];
        assert_eq!(view.selected_process(&rows).unwrap().tgid, 100);

        view.handle_key(&rows, key(KeyCode::Down));
        assert_eq!(view.selected_process(&rows).unwrap().tgid, 200);

        rows.reverse();
        assert_eq!(
            view.selected_process(&rows).unwrap().tgid,
            200,
            "the selected process must stay selected after re-sorting"
        );
    }

    #[test]
    fn lost_selection_takes_the_row_at_the_same_position() {
        let mut view = OnCpuListView::new(0, 1);
        view.viewport_rows.set(5);
        let rows = vec![process(100), process(200), process(300)];
        view.handle_key(&rows, key(KeyCode::Down));
        assert_eq!(view.selected_process(&rows).unwrap().tgid, 200);

        let remaining = vec![process(100), process(300)];
        assert_eq!(view.selected_process(&remaining).unwrap().tgid, 300);
    }

    #[test]
    fn paging_and_enter_use_the_selected_row() {
        let mut view = OnCpuListView::new(0, 1);
        view.viewport_rows.set(2);
        let rows: Vec<OnCpuProcess> = (1..=5).map(process).collect();

        assert_eq!(
            view.handle_key(&rows, key(KeyCode::PageDown)),
            OnCpuListAction::Redraw
        );
        assert_eq!(view.selected_process(&rows).unwrap().tgid, 3);
        assert_eq!(
            view.handle_key(&rows, key(KeyCode::Enter)),
            OnCpuListAction::OpenProcess(ProcessKey::of(&rows[2]))
        );
    }

    #[test]
    fn list_renders_runtime_columns_and_full_headers() {
        let view = OnCpuListView::new(0, 1);
        let active = active_snapshot(vec![process(100)], None);
        let text = render_text(&view, Some(&active), RenderCtx::VIEW_OWNS_FOOTER, 120, 24);
        for header in [
            "PID",
            "PPID",
            "USER",
            "COMMAND",
            "STATE",
            "NICE",
            "RUN/TOTAL",
            "CPU%",
        ] {
            assert!(text.contains(header), "missing header {header}: {text}");
        }
        assert!(text.contains("proc-100"), "{text}");
        assert!(text.contains("2/8"), "{text}");
        assert!(text.contains("25.00"), "{text}");
        for phrase in [
            "user 18.00%",
            "nice 2.00%",
            "sys 4.00%",
            "irq 0.50%",
            "softirq 0.50%",
            "iowait 12.50%",
            "idle 37.50%",
        ] {
            assert!(text.contains(phrase), "missing {phrase:?}: {text}");
        }
        assert!(!text.contains("OTHER"), "{text}");
        assert!(!text.contains("GAP"), "{text}");
        assert!(!text.contains("TOTAL ="), "{text}");
        assert!(!text.contains(">100"), "{text}");
        assert!(!text.contains("AFFINITY"), "{text}");
    }

    #[test]
    fn cpu_percent_header_and_values_are_right_aligned() {
        let view = OnCpuListView::new(0, 1);
        let active = active_snapshot(vec![process(100)], None);
        let text = render_text(&view, Some(&active), RenderCtx::HOST_OWNS_FOOTER, 120, 24);
        let lines: Vec<&str> = text.lines().collect();
        let header = lines
            .iter()
            .find(|line| line.contains("RUN/TOTAL") && line.contains("CPU%"))
            .expect("CPU% header missing");
        let data = lines
            .iter()
            .find(|line| line.contains("25.00"))
            .expect("CPU% value missing");
        let header_end = header.find("CPU%").unwrap() + "CPU%".len();
        let value_end = data.find("25.00").unwrap() + "25.00".len();
        assert_eq!(
            header_end, value_end,
            "CPU% header and value must share the same right edge:\n{header}\n{data}"
        );
    }

    #[test]
    fn host_owned_footer_is_not_drawn_twice() {
        let view = OnCpuListView::new(0, 1);
        let active = active_snapshot(vec![process(100)], None);
        let host_owned = render_text(&view, Some(&active), RenderCtx::HOST_OWNS_FOOTER, 100, 20);
        assert!(
            !host_owned.contains("Enter: detail"),
            "the module must not paint a footer when the shell owns it: {host_owned}"
        );
        let view_owned = render_text(&view, Some(&active), RenderCtx::VIEW_OWNS_FOOTER, 100, 20);
        assert!(view_owned.contains("Enter: detail"), "{view_owned}");
    }

    #[test]
    fn bpf_error_is_shown_instead_of_an_affinity_fallback() {
        let view = OnCpuListView::new(0, 1);
        let active = active_snapshot(
            Vec::new(),
            Some("failed to attach sched/sched_switch: permission denied".into()),
        );
        let text = render_text(&view, Some(&active), RenderCtx::VIEW_OWNS_FOOTER, 100, 20);
        assert!(text.contains("eBPF query unavailable"), "{text}");
        assert!(text.contains("permission denied"), "{text}");
    }
}
