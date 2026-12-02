// TUI rendering for pmu ps.
//
// Renders the process tree table, title bar, help bar, mmap panel, and help popup.

use ratatui::{
    Frame,
    layout::{Constraint, Direction, Layout, Rect},
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::{Block, Borders, Cell, Clear, Paragraph, Row, Table},
};

use super::app::{AppState, SortField};
use super::process::ProcessStatus;
use crate::framework::widgets::centered_rect;

/// Main render entry point.
pub fn render(frame: &mut Frame, state: &mut AppState) {
    let size = frame.area();

    // Main layout: title(3) + table(rest) + help_bar(1)
    let has_mmap = state.view.show_mmap_panel.is_some();
    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(3), // Title bar
            Constraint::Min(5),    // Process table (or split with mmap)
            Constraint::Length(1), // Help bar
        ])
        .split(size);

    render_title_bar(frame, chunks[0], state);

    if has_mmap {
        // Split the middle area: left = process table, right = mmap panel
        let mid_chunks = Layout::default()
            .direction(Direction::Horizontal)
            .constraints([Constraint::Percentage(50), Constraint::Percentage(50)])
            .split(chunks[1]);
        render_process_table(frame, mid_chunks[0], state);
        render_mmap_panel(frame, mid_chunks[1], state);
    } else {
        render_process_table(frame, chunks[1], state);
    }

    render_help_bar(frame, chunks[2], state);

    // Overlay: help popup
    if state.view.show_help {
        render_help_popup(frame, size);
    }
}

/// Render the title bar with file info, counts, sort status.
fn render_title_bar(frame: &mut Frame, area: Rect, state: &AppState) {
    let time_range = format_time_range(state.summary.time_start, state.summary.time_end);

    let sort_dir = if state.view.sort_ascending {
        "↑"
    } else {
        "↓"
    };

    let mut title_parts = vec![
        Span::styled(
            format!(" {} ", state.summary.input_filename),
            Style::default()
                .fg(Color::Cyan)
                .add_modifier(Modifier::BOLD),
        ),
        Span::styled("│ ", Style::default().fg(Color::DarkGray)),
        Span::styled(time_range, Style::default().fg(Color::White)),
        Span::styled(" │ ", Style::default().fg(Color::DarkGray)),
    ];

    // Process count (with search filter info)
    let row_count = state.cached_rows.len();
    if !state.view.search_query.is_empty() {
        title_parts.push(Span::styled(
            format!("{}/{} processes", row_count, state.summary.process_count),
            Style::default().fg(Color::Yellow),
        ));
    } else {
        title_parts.push(Span::styled(
            format!("{} processes", state.summary.process_count),
            Style::default().fg(Color::White),
        ));
    }

    title_parts.push(Span::styled(
        format!(", {} samples", state.summary.sample_count),
        Style::default().fg(Color::White),
    ));

    title_parts.push(Span::styled(" │ ", Style::default().fg(Color::DarkGray)));
    title_parts.push(Span::styled(
        format!("sort: {} {}", state.view.sort_field.name(), sort_dir),
        Style::default().fg(Color::Green),
    ));

    let title_line = Line::from(title_parts);
    let block = Block::default()
        .borders(Borders::ALL)
        .title(" PMU Process Analysis ")
        .border_style(Style::default().fg(Color::DarkGray));
    let para = Paragraph::new(title_line).block(block);
    frame.render_widget(para, area);
}

/// Render the process table.
fn render_process_table(frame: &mut Frame, area: Rect, state: &mut AppState) {
    let inner_height = area.height.saturating_sub(3) as usize; // borders + header
    state.adjust_scroll(inner_height);
    state.ensure_rows_fresh();

    if state.cached_rows.is_empty() {
        let msg = if state.view.search_query.is_empty() {
            "No processes found"
        } else {
            "No matching processes"
        };
        let block = Block::default()
            .borders(Borders::ALL)
            .title(" Processes ")
            .border_style(Style::default().fg(Color::DarkGray));
        let para = Paragraph::new(Line::from(Span::styled(
            format!("  {}", msg),
            Style::default().fg(Color::DarkGray),
        )))
        .block(block);
        frame.render_widget(para, area);
        return;
    }

    let total_samples = state.summary.sample_count.max(1) as f64;
    let sort_field = state.view.sort_field;
    let scroll = state.view.scroll_offset;
    let selected = state.view.selected_index;
    let row_count = state.cached_rows.len();
    let end = (scroll + inner_height).min(row_count);

    // Build header with sort indicator
    let header_cells = build_header_cells(sort_field);
    let header = Row::new(header_cells)
        .style(
            Style::default()
                .fg(Color::Yellow)
                .add_modifier(Modifier::BOLD),
        )
        .height(1);

    // Build visible rows
    let table_rows: Vec<Row> = (scroll..end)
        .enumerate()
        .map(|(i, row_idx)| {
            let row = &state.cached_rows[row_idx];
            let abs_idx = scroll + i;
            let is_selected = abs_idx == selected;

            let info = state.tree.get(row.pid);
            let comm = info.map(|p| p.comm.as_str()).unwrap_or("???");
            let comm = if comm.is_empty() { "<unknown>" } else { comm };
            let ppid = info.map(|p| p.ppid).unwrap_or(0);
            let status = info.map(|p| p.status).unwrap_or(ProcessStatus::Alive);
            let sample_count = info.map(|p| p.sample_count).unwrap_or(0);
            let children_count = state.tree.children_of(row.pid).len();
            let sample_pct = (sample_count as f64 / total_samples) * 100.0;

            // Build tree prefix
            let tree_prefix =
                build_tree_prefix(row.depth, row.is_last_sibling, &row.ancestors_has_next);

            // Expand indicator
            let has_children = children_count > 0;
            let is_expanded = state.view.expanded_pids.contains(&row.pid);
            let expand_char = if has_children {
                if is_expanded { "▼ " } else { "▶ " }
            } else {
                "  "
            };

            let status_str = match status {
                ProcessStatus::Alive => "alive",
                ProcessStatus::Exited => "exit",
            };
            let status_color = match status {
                ProcessStatus::Alive => Color::Green,
                ProcessStatus::Exited => Color::DarkGray,
            };

            let row_style = if is_selected {
                Style::default().fg(Color::Black).bg(Color::Yellow)
            } else {
                Style::default()
            };

            let fork_time = info.map(|p| p.fork_time).unwrap_or(0);
            let exit_time = info.map(|p| p.exit_time).unwrap_or(0);
            let daemon_start = state.summary.daemon_start_ns;

            let start_str = format_event_time(fork_time, daemon_start);
            let exit_str = if status == ProcessStatus::Exited {
                format_event_time(exit_time, daemon_start)
            } else {
                "-".to_string()
            };

            Row::new(vec![
                Cell::from(format!("{}{}{}", tree_prefix, expand_char, row.pid)),
                Cell::from(ppid.to_string()),
                Cell::from(comm.to_string()),
                Cell::from(start_str),
                Cell::from(exit_str),
                Cell::from(Span::styled(status_str, Style::default().fg(status_color))),
                Cell::from(children_count.to_string()),
                Cell::from(sample_count.to_string()),
                Cell::from(format!("{:.1}%", sample_pct)),
            ])
            .style(row_style)
        })
        .collect();

    let widths = [
        Constraint::Length(20), // PID (with tree prefix)
        Constraint::Length(8),  // PPID
        Constraint::Min(12),    // COMM
        Constraint::Length(20), // START
        Constraint::Length(20), // EXIT
        Constraint::Length(6),  // Status
        Constraint::Length(8),  // Children
        Constraint::Length(10), // Samples
        Constraint::Length(8),  // %
    ];

    let table = Table::new(table_rows, widths).header(header).block(
        Block::default()
            .borders(Borders::ALL)
            .title(format!(" Processes [{}/{}] ", selected + 1, row_count))
            .border_style(Style::default().fg(Color::DarkGray)),
    );

    frame.render_widget(table, area);
}

/// Build header cells with sort indicator.
fn build_header_cells(sort_field: SortField) -> Vec<Cell<'static>> {
    let fields = [
        ("PID", SortField::Pid),
        ("PPID", SortField::Pid), // PPID doesn't have its own sort
        ("COMM", SortField::Comm),
        ("START", SortField::Pid),
        ("EXIT", SortField::Pid),
        ("Status", SortField::Pid), // Status doesn't have its own sort
        ("Children", SortField::Children),
        ("Samples", SortField::Samples),
        ("%", SortField::Samples),
    ];

    fields
        .iter()
        .map(|(name, field)| {
            let is_active = *field == sort_field
                && *name != "PPID"
                && *name != "Status"
                && *name != "%"
                && *name != "START"
                && *name != "EXIT";
            if is_active {
                Cell::from(format!("{}*", name)).style(
                    Style::default()
                        .fg(Color::Cyan)
                        .add_modifier(Modifier::BOLD),
                )
            } else {
                Cell::from(*name)
            }
        })
        .collect()
}

/// Build tree prefix string for a given depth.
fn build_tree_prefix(depth: usize, is_last: bool, ancestors_has_next: &[bool]) -> String {
    if depth == 0 {
        return String::new();
    }

    let mut prefix = String::new();
    // Draw ancestor connectors
    for i in 0..depth - 1 {
        if i < ancestors_has_next.len() && ancestors_has_next[i] {
            prefix.push_str("│ ");
        } else {
            prefix.push_str("  ");
        }
    }
    // Draw current level connector
    if is_last {
        prefix.push_str("└─");
    } else {
        prefix.push_str("├─");
    }
    prefix
}

/// Render the help bar at the bottom.
fn render_help_bar(frame: &mut Frame, area: Rect, state: &AppState) {
    if state.view.search_mode {
        // Search input mode
        let search_line = Line::from(vec![
            Span::styled(
                " /",
                Style::default()
                    .fg(Color::Yellow)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(&state.view.search_query, Style::default().fg(Color::White)),
            Span::styled("█", Style::default().fg(Color::Yellow)), // cursor
            Span::styled(
                "  (Enter: confirm, Esc: cancel)",
                Style::default().fg(Color::DarkGray),
            ),
        ]);
        frame.render_widget(Paragraph::new(search_line), area);
    } else {
        let ys = Style::default().fg(Color::Yellow);
        let gs = Style::default().fg(Color::DarkGray);
        let help_line = Line::from(vec![
            Span::styled(" ↑↓", ys),
            Span::styled(":Nav ", gs),
            Span::styled("Enter", ys),
            Span::styled(":Expand ", gs),
            Span::styled("/", ys),
            Span::styled(":Search ", gs),
            Span::styled("s", ys),
            Span::styled(":Sort ", gs),
            Span::styled("S", ys),
            Span::styled(":Dir ", gs),
            Span::styled("m", ys),
            Span::styled(":Maps ", gs),
            Span::styled("h", ys),
            Span::styled(":Help ", gs),
            Span::styled("q", ys),
            Span::styled(":Quit", gs),
        ]);
        frame.render_widget(Paragraph::new(help_line), area);
    }
}

/// Render the memory mapping detail panel.
fn render_mmap_panel(frame: &mut Frame, area: Rect, state: &AppState) {
    let pid = match state.view.show_mmap_panel {
        Some(pid) => pid,
        None => return,
    };

    let info = state.tree.get(pid);
    let mmaps = info.map(|p| &p.mmaps[..]).unwrap_or(&[]);

    let block = Block::default()
        .borders(Borders::ALL)
        .title(format!(" Memory Maps (PID {}) ", pid))
        .border_style(Style::default().fg(Color::DarkGray));

    if mmaps.is_empty() {
        let msg = format!("  No memory mappings recorded for PID {}", pid);
        let para = Paragraph::new(Line::from(Span::styled(
            msg,
            Style::default().fg(Color::DarkGray),
        )))
        .block(block);
        frame.render_widget(para, area);
        return;
    }

    let inner_height = area.height.saturating_sub(4) as usize; // borders + header
    let scroll = state.view.mmap_scroll.min(mmaps.len().saturating_sub(1));
    let end = (scroll + inner_height).min(mmaps.len());

    // Header
    let header = Row::new(vec![
        Cell::from("Address").style(
            Style::default()
                .fg(Color::Yellow)
                .add_modifier(Modifier::BOLD),
        ),
        Cell::from("Size").style(
            Style::default()
                .fg(Color::Yellow)
                .add_modifier(Modifier::BOLD),
        ),
        Cell::from("Offset").style(
            Style::default()
                .fg(Color::Yellow)
                .add_modifier(Modifier::BOLD),
        ),
        Cell::from("Exec").style(
            Style::default()
                .fg(Color::Yellow)
                .add_modifier(Modifier::BOLD),
        ),
        Cell::from("File").style(
            Style::default()
                .fg(Color::Yellow)
                .add_modifier(Modifier::BOLD),
        ),
    ])
    .height(1);

    let rows: Vec<Row> = mmaps[scroll..end]
        .iter()
        .map(|m| {
            let exec_str = if m.is_exec { "x" } else { "-" };
            Row::new(vec![
                Cell::from(format!("0x{:x}", m.addr)),
                Cell::from(format_size(m.len)),
                Cell::from(format!("0x{:x}", m.pgoff)),
                Cell::from(exec_str),
                Cell::from(m.filename.clone()),
            ])
        })
        .collect();

    let widths = [
        Constraint::Length(14), // Address
        Constraint::Length(8),  // Size
        Constraint::Length(12), // Offset
        Constraint::Length(5),  // Exec
        Constraint::Min(10),    // File
    ];

    let table = Table::new(rows, widths).header(header).block(block);

    frame.render_widget(table, area);
}

/// Render the help popup overlay.
fn render_help_popup(frame: &mut Frame, area: Rect) {
    let popup_area = centered_rect(60, 70, area);
    frame.render_widget(Clear, popup_area);

    let help_text = vec![
        Line::from(""),
        Line::from(Span::styled(
            "  PMU Process Analysis — Keyboard Shortcuts",
            Style::default()
                .fg(Color::Cyan)
                .add_modifier(Modifier::BOLD),
        )),
        Line::from(""),
        help_line("  ↑/↓ or j/k", "Navigate up/down"),
        help_line("  PageUp/PageDown", "Page up/down"),
        help_line("  Home/End", "Jump to first/last"),
        Line::from(""),
        help_line("  Enter or →/l", "Expand/collapse children"),
        help_line("  ← or x", "Collapse or jump to parent"),
        Line::from(""),
        help_line("  /", "Search by PID or COMM"),
        help_line("  Esc", "Clear search / close panel"),
        Line::from(""),
        help_line("  s", "Cycle sort field (PID→Samples→COMM→Children)"),
        help_line("  S", "Toggle sort direction (asc/desc)"),
        Line::from(""),
        help_line("  m", "Show/hide memory mappings panel"),
        help_line("  h", "Show/hide this help"),
        help_line("  q / Ctrl+C", "Quit"),
        Line::from(""),
    ];

    let block = Block::default()
        .borders(Borders::ALL)
        .title(" Help ")
        .border_style(Style::default().fg(Color::Cyan));
    let para = Paragraph::new(help_text).block(block);
    frame.render_widget(para, popup_area);
}

/// Build a help line with key and description.
fn help_line<'a>(key: &'a str, desc: &'a str) -> Line<'a> {
    Line::from(vec![
        Span::styled(format!("{:<20}", key), Style::default().fg(Color::Yellow)),
        Span::styled(desc, Style::default().fg(Color::White)),
    ])
}

/// Format a byte size to human-readable string.
fn format_size(bytes: u64) -> String {
    if bytes >= 1024 * 1024 * 1024 {
        format!("{:.1}G", bytes as f64 / (1024.0 * 1024.0 * 1024.0))
    } else if bytes >= 1024 * 1024 {
        format!("{:.1}M", bytes as f64 / (1024.0 * 1024.0))
    } else if bytes >= 1024 {
        format!("{:.1}K", bytes as f64 / 1024.0)
    } else {
        format!("{}B", bytes)
    }
}

/// Format a process event time (fork/exit), stored as wall-clock ns.
/// If the event happened before daemon start, show "before daemon".
/// If time is 0, show "-".
fn format_event_time(realtime_ns: u64, daemon_start_ns: u64) -> String {
    if realtime_ns == 0 {
        return "before daemon".to_string();
    }
    if daemon_start_ns > 0 && realtime_ns < daemon_start_ns {
        return "before daemon".to_string();
    }
    let secs = (realtime_ns / 1_000_000_000) as i64;
    chrono::DateTime::from_timestamp(secs, (realtime_ns % 1_000_000_000) as u32)
        .map(|dt| {
            use chrono::TimeZone;
            chrono::Local
                .from_utc_datetime(&dt.naive_utc())
                .format("%m-%d %H:%M:%S")
                .to_string()
        })
        .unwrap_or_else(|| "-".to_string())
}

/// Format a wall-clock time range to human-readable.
fn format_time_range(start_ns: u64, end_ns: u64) -> String {
    if start_ns == 0 && end_ns == 0 {
        return "no samples".to_string();
    }

    let duration_s = (end_ns.saturating_sub(start_ns)) as f64 / 1_000_000_000.0;
    let start_secs = (start_ns / 1_000_000_000) as i64;
    let end_secs = (end_ns / 1_000_000_000) as i64;

    let start_dt = chrono::DateTime::from_timestamp(start_secs, 0)
        .map(|dt| dt.format("%H:%M:%S").to_string())
        .unwrap_or_else(|| "?".to_string());
    let end_dt = chrono::DateTime::from_timestamp(end_secs, 0)
        .map(|dt| dt.format("%H:%M:%S").to_string())
        .unwrap_or_else(|| "?".to_string());

    format!("{} → {} ({:.1}s)", start_dt, end_dt, duration_s)
}
