// CPU MSR / PMC monitoring - view rendering
//
// Two view modes:
//   1. Overview: system-wide PMC summary + key metrics
//   2. PerCpuDetail: per-CPU PMC table

use ratatui::{
    Frame,
    layout::{Constraint, Direction, Layout, Rect},
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::{Block, Borders, Cell, Paragraph, Row, Table},
};

use super::collector::{MsrSnapshot, PmcAvailability};
use crate::framework::keymap;

/// Render a metric only when its perf event was actually opened. Showing a
/// measured-looking `0.00%` for a counter the PMU never provided is worse
/// than admitting the data is unavailable.
fn metric_or_na(available: bool, value: String) -> String {
    if available { value } else { "N/A".to_string() }
}

/// Color for a metric that may be unavailable.
fn metric_color(available: bool, color: Color) -> Color {
    if available { color } else { Color::DarkGray }
}

/// View modes for the MSR module
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MsrViewMode {
    Overview,
    PerCpuDetail,
}

/// Sort field for per-CPU table
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MsrSortBy {
    CpuId,
    Ipc,
    LlcMissRate,
    BranchMissRate,
    StalledPct,
}

impl MsrSortBy {
    pub fn next(&self) -> Self {
        match self {
            MsrSortBy::CpuId => MsrSortBy::Ipc,
            MsrSortBy::Ipc => MsrSortBy::LlcMissRate,
            MsrSortBy::LlcMissRate => MsrSortBy::BranchMissRate,
            MsrSortBy::BranchMissRate => MsrSortBy::StalledPct,
            MsrSortBy::StalledPct => MsrSortBy::CpuId,
        }
    }

    pub fn label(&self) -> &str {
        match self {
            MsrSortBy::CpuId => "CPU#",
            MsrSortBy::Ipc => "IPC",
            MsrSortBy::LlcMissRate => "Cache Miss%",
            MsrSortBy::BranchMissRate => "Branch Miss%",
            MsrSortBy::StalledPct => "Stalled%",
        }
    }
}

/// MSR view state
pub struct MsrView {
    pub mode: MsrViewMode,
    pub sort_by: MsrSortBy,
    pub selected_row: usize,
    pub scroll_offset: usize,
    pub show_help: bool,
}

impl Default for MsrView {
    fn default() -> Self {
        Self::new()
    }
}

impl MsrView {
    pub fn new() -> Self {
        Self {
            mode: MsrViewMode::Overview,
            sort_by: MsrSortBy::CpuId,
            selected_row: 0,
            scroll_offset: 0,
            show_help: false,
        }
    }

    /// Main render entry point
    pub fn render(&self, frame: &mut Frame, area: Rect, snap: &MsrSnapshot) {
        let chunks = Layout::default()
            .direction(Direction::Vertical)
            .constraints([Constraint::Length(3), Constraint::Min(0)])
            .split(area);
        let selected = usize::from(matches!(self.mode, MsrViewMode::PerCpuDetail));
        crate::framework::widgets::render_view_tabs(
            frame,
            chunks[0],
            " MSR Monitor ",
            &["Overview", "Per-CPU"],
            selected,
        );

        match self.mode {
            MsrViewMode::Overview => self.render_overview(frame, chunks[1], snap),
            MsrViewMode::PerCpuDetail => self.render_per_cpu(frame, chunks[1], snap),
        }

        // Help overlay
        if self.show_help {
            self.render_help_overlay(frame, area);
        }
    }

    // ========================================================================
    // Overview Mode
    // ========================================================================

    fn render_overview(&self, frame: &mut Frame, area: Rect, snap: &MsrSnapshot) {
        let block = Block::default()
            .borders(Borders::ALL)
            .title(" CPU Performance Counters - Overview ");
        let inner = block.inner(area);
        frame.render_widget(block, area);

        if inner.height < 5 || inner.width < 40 {
            frame.render_widget(Paragraph::new("Terminal too small"), inner);
            return;
        }

        // Layout: info bar + summary + sparklines
        let chunks = Layout::default()
            .direction(Direction::Vertical)
            .constraints([
                Constraint::Length(3),  // CPU info + source + warning
                Constraint::Length(12), // Key metrics panel
                Constraint::Min(12),    // Sparklines (expanded)
            ])
            .split(inner);

        self.render_info_bar(frame, chunks[0], snap);
        self.render_key_metrics(frame, chunks[1], snap);
        self.render_sparklines(frame, chunks[2], snap);
    }

    fn render_info_bar(&self, frame: &mut Frame, area: Rect, snap: &MsrSnapshot) {
        let mut lines = Vec::new();

        // Line 1: CPU model
        lines.push(Line::from(vec![
            Span::styled(" CPU: ", Style::default().fg(Color::DarkGray)),
            Span::styled(
                snap.cpu_info.model_name.clone(),
                Style::default()
                    .fg(Color::White)
                    .add_modifier(Modifier::BOLD),
            ),
        ]));

        // Line 2: platform identity + source. The platform decides whether
        // these are x86 family/model/stepping or ARM variant/part/revision.
        let vendor_str = match snap.cpu_info.vendor {
            crate::collector::msr::CpuVendor::Intel => "Intel",
            crate::collector::msr::CpuVendor::Amd => "AMD",
            crate::collector::msr::CpuVendor::Arm => "ARM",
            crate::collector::msr::CpuVendor::Unknown => "Unknown",
        };
        let ids = match snap.platform.cpu_id_format {
            super::platform::CpuIdFormat::Arm => format!(
                " {} Variant 0x{:x} Part 0x{:x} Rev {} │ ",
                vendor_str, snap.cpu_info.family, snap.cpu_info.model, snap.cpu_info.stepping
            ),
            super::platform::CpuIdFormat::X86 => format!(
                " {} Family {} Model {} Stepping {} │ ",
                vendor_str, snap.cpu_info.family, snap.cpu_info.model, snap.cpu_info.stepping
            ),
        };
        let note = if snap.platform.note.is_empty() {
            String::new()
        } else {
            format!(" │ {}", snap.platform.note)
        };
        lines.push(Line::from(vec![
            Span::styled(ids, Style::default().fg(Color::DarkGray)),
            Span::styled(
                format!(
                    "{} CPUs │ {} ({}){note}",
                    snap.cpu_count,
                    snap.source.label(),
                    snap.platform.name
                ),
                Style::default().fg(Color::Cyan),
            ),
        ]));

        // Line 3: Warning if any
        if let Some(ref warn) = snap.init_warning {
            lines.push(Line::from(vec![
                Span::styled(" ⚠ ", Style::default().fg(Color::Yellow)),
                Span::styled(warn.clone(), Style::default().fg(Color::Yellow)),
            ]));
        } else {
            lines.push(Line::from(vec![Span::styled(
                format!(
                    " Active: {}/{} CPUs",
                    snap.summary.active_cpus, snap.summary.total_cpus
                ),
                Style::default().fg(Color::Green),
            )]));
        }

        frame.render_widget(Paragraph::new(lines), area);
    }

    fn render_key_metrics(&self, frame: &mut Frame, area: Rect, snap: &MsrSnapshot) {
        let s = &snap.summary;
        let a: PmcAvailability = snap.availability;
        let usable = snap.source.is_available() && a.any();

        // Two columns layout
        let cols = Layout::default()
            .direction(Direction::Horizontal)
            .constraints([Constraint::Percentage(50), Constraint::Percentage(50)])
            .split(area);

        // Left column: Pipeline metrics
        let left_block = Block::default()
            .borders(Borders::ALL)
            .title(" Pipeline ")
            .border_style(Style::default().fg(Color::DarkGray));
        let left_inner = left_block.inner(cols[0]);
        frame.render_widget(left_block, cols[0]);

        let pipe = usable && a.pipeline();
        let stalled = s.stalled_supported && (a.stalled() || a.has(12) || a.has(15));
        let left_lines = vec![
            kv_line(
                "IPC",
                &metric_or_na(pipe, format!("{:.3}", s.avg_ipc)),
                metric_color(pipe, ipc_color(s.avg_ipc)),
            ),
            kv_line(
                "Instructions/s",
                &metric_or_na(pipe, fmt_count(s.total_instructions_per_sec)),
                metric_color(pipe, Color::White),
            ),
            kv_line(
                "Cycles/s",
                &metric_or_na(pipe, fmt_count(s.total_cycles_per_sec)),
                metric_color(pipe, Color::White),
            ),
            kv_line(
                &snap.platform.labels.stall_fe,
                &stalled_pct_disp(stalled, s.avg_stalled_frontend_pct),
                stalled_pct_color(stalled, s.avg_stalled_frontend_pct),
            ),
            kv_line(
                &snap.platform.labels.stall_be,
                &stalled_pct_disp(stalled, s.avg_stalled_backend_pct),
                stalled_pct_color(stalled, s.avg_stalled_backend_pct),
            ),
        ];
        frame.render_widget(Paragraph::new(left_lines), left_inner);

        // Right column: Cache & Branch metrics
        let right_block = Block::default()
            .borders(Borders::ALL)
            .title(" Cache & Branch ")
            .border_style(Style::default().fg(Color::DarkGray));
        let right_inner = right_block.inner(cols[1]);
        frame.render_widget(right_block, cols[1]);

        // The percentage needs a trustworthy ref/miss pair; the absolute
        // event rate is valid whenever the counters were opened.
        let ll_events = usable && a.ll();
        let ll_ratio = ll_events && snap.platform.labels.ll_ratio_valid;
        let branch = usable && a.branch();
        let l = &snap.platform.labels;
        let right_lines = vec![
            kv_line(
                &l.ll_rate,
                &metric_or_na(ll_ratio, format!("{:.2}%", s.avg_llc_miss_rate)),
                metric_color(ll_ratio, miss_rate_color(s.avg_llc_miss_rate)),
            ),
            kv_line(
                &l.ll_misses,
                &metric_or_na(ll_events, fmt_count(s.total_llc_miss_per_sec)),
                metric_color(ll_events, Color::White),
            ),
            kv_line(
                &l.branch_rate,
                &metric_or_na(branch, format!("{:.2}%", s.avg_branch_miss_rate)),
                metric_color(branch, miss_rate_color(s.avg_branch_miss_rate * 5.0)),
            ),
            kv_line(
                &l.l1d,
                &metric_or_na(usable && a.l1d(), fmt_count(s.avg_l1d_miss_per_sec)),
                metric_color(usable && a.l1d(), Color::White),
            ),
            kv_line(
                &l.dtlb,
                &metric_or_na(usable && a.dtlb(), fmt_count(s.avg_dtlb_miss_per_sec)),
                metric_color(usable && a.dtlb(), Color::White),
            ),
            kv_line(
                &l.itlb,
                &metric_or_na(usable && a.itlb(), fmt_count(s.avg_itlb_miss_per_sec)),
                metric_color(usable && a.itlb(), Color::White),
            ),
        ];
        frame.render_widget(Paragraph::new(right_lines), right_inner);
    }

    fn render_sparklines(&self, frame: &mut Frame, area: Rect, snap: &MsrSnapshot) {
        let a = snap.availability;
        let usable = snap.source.is_available() && a.any();
        let ll_events = usable && a.ll();
        let ll_ratio = ll_events && snap.platform.labels.ll_ratio_valid;
        let spark_block = Block::default()
            .borders(Borders::ALL)
            .title(" Trends ")
            .border_style(Style::default().fg(Color::DarkGray));
        let spark_inner = spark_block.inner(area);
        frame.render_widget(spark_block, area);

        if spark_inner.height < 4 || spark_inner.width < 20 {
            return;
        }

        // Each metric: 1 line label + N lines sparkline (dynamically sized)
        // 4 metrics: IPC, LLC Miss, Branch Miss, Stalled
        let num_metrics = 4u16;
        let label_lines = num_metrics; // 1 label line per metric
        let spark_total_height = spark_inner.height.saturating_sub(label_lines);
        // Distribute sparkline height evenly, minimum 2 lines each
        let spark_h = (spark_total_height / num_metrics).max(2);

        let mut constraints: Vec<Constraint> = Vec::new();
        for _ in 0..num_metrics {
            constraints.push(Constraint::Length(1)); // label
            constraints.push(Constraint::Length(spark_h)); // sparkline
        }
        // Add a flexible remainder to absorb leftover space
        constraints.push(Constraint::Min(0));

        let rows = Layout::default()
            .direction(Direction::Vertical)
            .constraints(constraints)
            .split(spark_inner);

        // Helper to render a sparkline in a given area
        let render_spark =
            |frame: &mut Frame, area: Rect, data: &[f64], max_val: f64, style: Style| {
                if data.is_empty() || area.height == 0 {
                    return;
                }
                let spark_area = Rect {
                    x: area.x + 1,
                    width: area.width.saturating_sub(2),
                    ..area
                };
                // Use ratatui's built-in Sparkline which supports multi-line height
                let bar_data: Vec<u64> = {
                    let max = if max_val > 0.0 { max_val } else { 1.0 };
                    let height_scale = (area.height as f64) * 8.0; // 8 levels per row
                    let width = spark_area.width as usize;
                    let start = if data.len() > width {
                        data.len() - width
                    } else {
                        0
                    };
                    data[start..]
                        .iter()
                        .map(|&v| ((v / max).clamp(0.0, 1.0) * height_scale) as u64)
                        .collect()
                };
                let max_bar = bar_data.iter().copied().max().unwrap_or(1).max(1);
                frame.render_widget(
                    ratatui::widgets::Sparkline::default()
                        .data(&bar_data)
                        .max(max_bar)
                        .style(style),
                    spark_area,
                );
            };

        // 1. IPC sparkline
        frame.render_widget(
            Paragraph::new(Line::from(vec![
                Span::styled(" IPC: ", Style::default().fg(Color::DarkGray)),
                Span::styled(
                    metric_or_na(
                        usable && a.pipeline(),
                        format!("{:.3}", snap.summary.avg_ipc),
                    ),
                    Style::default().fg(metric_color(
                        usable && a.pipeline(),
                        ipc_color(snap.summary.avg_ipc),
                    )),
                ),
                Span::styled("  (max 4.0)", Style::default().fg(Color::DarkGray)),
            ])),
            rows[0],
        );
        let ipc_data: Vec<f64> = snap.ipc_history.iter().cloned().collect();
        render_spark(
            frame,
            rows[1],
            &ipc_data,
            4.0,
            Style::default().fg(Color::Green),
        );

        // 2. LLC Miss Rate sparkline
        frame.render_widget(
            Paragraph::new(Line::from(vec![
                Span::styled(
                    format!(" {}: ", snap.platform.labels.ll_rate),
                    Style::default().fg(Color::DarkGray),
                ),
                Span::styled(
                    metric_or_na(ll_ratio, format!("{:.2}%", snap.summary.avg_llc_miss_rate)),
                    Style::default().fg(metric_color(
                        ll_ratio,
                        miss_rate_color(snap.summary.avg_llc_miss_rate),
                    )),
                ),
            ])),
            rows[2],
        );
        let llc_data: Vec<f64> = if ll_ratio {
            snap.llc_miss_history.iter().cloned().collect()
        } else {
            Vec::new()
        };
        render_spark(
            frame,
            rows[3],
            &llc_data,
            100.0,
            Style::default().fg(Color::Red),
        );

        // 3. Branch Miss Rate sparkline
        frame.render_widget(
            Paragraph::new(Line::from(vec![
                Span::styled(
                    format!(" {}: ", snap.platform.labels.branch_rate),
                    Style::default().fg(Color::DarkGray),
                ),
                Span::styled(
                    metric_or_na(
                        usable && a.branch(),
                        format!("{:.2}%", snap.summary.avg_branch_miss_rate),
                    ),
                    Style::default().fg(metric_color(
                        usable && a.branch(),
                        miss_rate_color(snap.summary.avg_branch_miss_rate * 5.0),
                    )),
                ),
            ])),
            rows[4],
        );
        let branch_data: Vec<f64> = snap.branch_miss_history.iter().cloned().collect();
        render_spark(
            frame,
            rows[5],
            &branch_data,
            20.0,
            Style::default().fg(Color::Yellow),
        );

        // 4. Stalled Cycles sparkline
        let stalled_avg =
            snap.summary.avg_stalled_frontend_pct + snap.summary.avg_stalled_backend_pct;
        let stalled_disp = if snap.summary.stalled_supported {
            format!("{:.1}%", stalled_avg)
        } else {
            "N/A".to_string()
        };
        frame.render_widget(
            Paragraph::new(Line::from(vec![
                Span::styled(" Stalled: ", Style::default().fg(Color::DarkGray)),
                Span::styled(
                    stalled_disp,
                    Style::default().fg(stalled_pct_color(
                        snap.summary.stalled_supported,
                        stalled_avg,
                    )),
                ),
                Span::styled(
                    if snap.summary.stalled_supported {
                        format!(
                            "  (FE:{:.1}% BE:{:.1}%)",
                            snap.summary.avg_stalled_frontend_pct,
                            snap.summary.avg_stalled_backend_pct
                        )
                    } else {
                        "  (unsupported on this CPU)".to_string()
                    },
                    Style::default().fg(Color::DarkGray),
                ),
            ])),
            rows[6],
        );
        let stalled_data: Vec<f64> = snap.stalled_history.iter().cloned().collect();
        render_spark(
            frame,
            rows[7],
            &stalled_data,
            100.0,
            Style::default().fg(Color::Magenta),
        );
    }

    // ========================================================================
    // Per-CPU Detail Mode
    // ========================================================================

    fn render_per_cpu(&self, frame: &mut Frame, area: Rect, snap: &MsrSnapshot) {
        let block = Block::default().borders(Borders::ALL).title(format!(
            " CPU Performance Counters - Per-CPU (sort: {}) ",
            self.sort_by.label()
        ));
        let inner = block.inner(area);
        frame.render_widget(block, area);

        if inner.height < 3 || inner.width < 60 {
            frame.render_widget(Paragraph::new("Terminal too small"), inner);
            return;
        }

        let chunks = Layout::default()
            .direction(Direction::Vertical)
            .constraints([Constraint::Min(3), Constraint::Length(1)])
            .split(inner);

        // Table
        let header_style = Style::default()
            .fg(Color::Black)
            .bg(Color::Gray)
            .add_modifier(Modifier::BOLD);

        let sort_style = Style::default()
            .fg(Color::Black)
            .bg(Color::Cyan)
            .add_modifier(Modifier::BOLD);

        let l = &snap.platform.labels;
        let header_cells: Vec<(String, MsrSortBy)> = vec![
            ("CPU".to_string(), MsrSortBy::CpuId),
            ("IPC".to_string(), MsrSortBy::Ipc),
            ("Insn/s".to_string(), MsrSortBy::CpuId),
            ("LL Ratio".to_string(), MsrSortBy::LlcMissRate),
            ("Refills/s".to_string(), MsrSortBy::LlcMissRate),
            ("Br Miss%".to_string(), MsrSortBy::BranchMissRate),
            (l.l1d.clone(), MsrSortBy::CpuId),
            (l.dtlb.clone(), MsrSortBy::CpuId),
            ("Stalled%".to_string(), MsrSortBy::StalledPct),
            ("FE%".to_string(), MsrSortBy::StalledPct),
            ("BE%".to_string(), MsrSortBy::StalledPct),
        ];

        let header = Row::new(header_cells.iter().map(|(name, sb)| {
            let style = if *sb == self.sort_by && *sb != MsrSortBy::CpuId
                || (*sb == MsrSortBy::CpuId && self.sort_by == MsrSortBy::CpuId && name == "CPU")
            {
                sort_style
            } else {
                header_style
            };
            Cell::from(name.clone()).style(style)
        }))
        .height(1);

        let a = snap.availability;
        let usable = snap.source.is_available() && a.any();
        let pipe = usable && a.pipeline();
        let ll_events = usable && a.ll();
        let ll_ratio = ll_events && snap.platform.labels.ll_ratio_valid;
        let branch = usable && a.branch();
        let l1d = usable && a.l1d();
        let dtlb = usable && a.dtlb();
        let stall_total_valid = snap.platform.labels.stall_total_valid;
        let stalled_ok = |m_stalled: bool| m_stalled && (a.stalled() || a.has(12) || a.has(15));

        let visible_rows = chunks[0].height.saturating_sub(1) as usize; // Minus header
        let indices = &snap.sorted_indices;
        let start = self.scroll_offset.min(indices.len().saturating_sub(1));
        let end = (start + visible_rows).min(indices.len());

        let rows: Vec<Row> = indices[start..end]
            .iter()
            .enumerate()
            .map(|(row_idx, &cpu_idx)| {
                let m = &snap.metrics[cpu_idx];
                let is_selected = row_idx + start == self.selected_row;
                let base_style = if is_selected {
                    Style::default().bg(Color::DarkGray)
                } else {
                    Style::default()
                };

                let total_stalled = if m.stalled_supported {
                    m.stalled_frontend_pct + m.stalled_backend_pct
                } else {
                    0.0
                };

                let st = stalled_ok(m.stalled_supported);
                Row::new(vec![
                    Cell::from(format!("{:>4}", m.cpu_id)).style(base_style.fg(Color::Cyan)),
                    Cell::from(metric_or_na(pipe, format!("{:.3}", m.ipc)))
                        .style(base_style.fg(metric_color(pipe, ipc_color(m.ipc)))),
                    Cell::from(metric_or_na(pipe, fmt_count(m.instructions_per_sec)))
                        .style(base_style.fg(metric_color(pipe, Color::White))),
                    Cell::from(metric_or_na(ll_ratio, format!("{:.2}%", m.llc_miss_rate))).style(
                        base_style.fg(metric_color(ll_ratio, miss_rate_color(m.llc_miss_rate))),
                    ),
                    Cell::from(metric_or_na(ll_events, fmt_count(m.llc_miss_per_sec)))
                        .style(base_style.fg(metric_color(ll_events, Color::White))),
                    Cell::from(metric_or_na(branch, format!("{:.2}%", m.branch_miss_rate))).style(
                        base_style.fg(metric_color(
                            branch,
                            miss_rate_color(m.branch_miss_rate * 5.0),
                        )),
                    ),
                    Cell::from(metric_or_na(l1d, fmt_count(m.l1d_miss_per_sec)))
                        .style(base_style.fg(metric_color(l1d, Color::White))),
                    Cell::from(metric_or_na(dtlb, fmt_count(m.dtlb_miss_per_sec)))
                        .style(base_style.fg(metric_color(dtlb, Color::White))),
                    Cell::from(metric_or_na(
                        stall_total_valid,
                        stalled_pct_disp(st, total_stalled),
                    ))
                    .style(base_style.fg(metric_color(
                        stall_total_valid,
                        stalled_pct_color(st, total_stalled),
                    ))),
                    Cell::from(stalled_pct_disp(st, m.stalled_frontend_pct))
                        .style(base_style.fg(stalled_pct_color(st, m.stalled_frontend_pct))),
                    Cell::from(stalled_pct_disp(st, m.stalled_backend_pct))
                        .style(base_style.fg(stalled_pct_color(st, m.stalled_backend_pct))),
                ])
            })
            .collect();

        let widths = [
            Constraint::Length(5),  // CPU
            Constraint::Length(7),  // IPC
            Constraint::Length(10), // Insn/s
            Constraint::Length(9),  // LLC Miss%
            Constraint::Length(10), // LLC Miss/s
            Constraint::Length(9),  // Br Miss%
            Constraint::Length(10), // L1D Miss/s
            Constraint::Length(10), // DTLB Miss/s
            Constraint::Length(9),  // Stalled%
            Constraint::Length(6),  // FE%
            Constraint::Length(6),  // BE%
        ];

        let table = Table::new(rows, widths).header(header);

        frame.render_widget(table, chunks[0]);

        // Status bar
        let ys = Style::default().fg(Color::Yellow);
        let gs = Style::default().fg(Color::DarkGray);
        let status = Line::from(vec![
            Span::styled(" Tab", ys),
            Span::styled(": sort │ ", gs),
            Span::styled("↑↓", ys),
            Span::styled(": navigate │ ", gs),
            Span::styled("Esc", ys),
            Span::styled(": back │ ", gs),
            Span::styled(
                format!(
                    "{}/{} CPUs",
                    snap.summary.active_cpus, snap.summary.total_cpus
                ),
                Style::default().fg(Color::Cyan),
            ),
        ]);
        frame.render_widget(Paragraph::new(status), chunks[1]);
    }

    // ========================================================================
    // Help Overlay
    // ========================================================================

    fn render_help_overlay(&self, frame: &mut Frame, area: Rect) {
        let ks = Style::default().fg(Color::Yellow);
        let ds = Style::default().fg(Color::White);
        let hs = Style::default()
            .fg(Color::Cyan)
            .add_modifier(Modifier::BOLD);

        // Key rows come from the shared registry (doc/zh/keybindings.md) so this
        // overlay can never drift from the actual bindings.
        let mut lines: Vec<Line> = vec![
            Line::from(""),
            Line::from(vec![Span::styled("  Shortcuts:", hs)]),
        ];
        for (keys, desc) in keymap::module_help_rows("MSR/PMC") {
            lines.push(Line::from(vec![
                Span::styled(format!("  {:<13}", keys), ks),
                Span::styled(desc, ds),
            ]));
        }
        lines.extend(vec![
            Line::from(""),
            Line::from(vec![Span::styled("  Performance Counter Metrics:", hs)]),
            Line::from(vec![
                Span::styled("  IPC         ", ks),
                Span::styled("Instructions per cycle (higher=better, >1.5 good)", ds),
            ]),
            Line::from(vec![
                Span::styled("  CPI         ", ks),
                Span::styled("Cycles per instruction (inverse of IPC)", ds),
            ]),
            Line::from(vec![
                Span::styled("  LLC Miss%   ", ks),
                Span::styled("Last-level cache miss rate (>10% = high)", ds),
            ]),
            Line::from(vec![
                Span::styled("  Branch Miss%", ks),
                Span::styled("Branch misprediction rate (>5% = high)", ds),
            ]),
            Line::from(vec![
                Span::styled("  Stall FE%   ", ks),
                Span::styled("Frontend stall: instruction fetch bottleneck", ds),
            ]),
            Line::from(vec![
                Span::styled("  Stall BE%   ", ks),
                Span::styled("Backend stall: execution/memory bottleneck", ds),
            ]),
            Line::from(vec![
                Span::styled("  Freq(MHz)   ", ks),
                Span::styled("Actual CPU operating frequency", ds),
            ]),
            Line::from(vec![
                Span::styled("  INST        ", ks),
                Span::styled("Instructions retired per second", ds),
            ]),
            Line::from(vec![
                Span::styled("  CYCLES      ", ks),
                Span::styled("CPU cycles consumed per second", ds),
            ]),
            Line::from(""),
            Line::from(vec![Span::styled(
                "  PMC data via perf_event_open (user-space only)",
                Style::default().fg(Color::DarkGray),
            )]),
            Line::from(vec![Span::styled(
                "  Needs perf_event_paranoid <= 1 or root",
                Style::default().fg(Color::DarkGray),
            )]),
        ]);

        crate::framework::widgets::draw_help_overlay(frame, area, " Help - MSR Monitor ", lines);
    }
}

// ============================================================================
// Utility functions
// ============================================================================

/// Build a key-value line for the metrics panel
fn kv_line(key: &str, value: &str, color: Color) -> Line<'static> {
    Line::from(vec![
        Span::styled(
            format!(" {:<20}", key),
            Style::default().fg(Color::DarkGray),
        ),
        Span::styled(value.to_string(), Style::default().fg(color)),
    ])
}

/// Format large counter values with K/M/G/T suffix
fn fmt_count(v: f64) -> String {
    if v >= 1e12 {
        format!("{:.1}T", v / 1e12)
    } else if v >= 1e9 {
        format!("{:.1}G", v / 1e9)
    } else if v >= 1e6 {
        format!("{:.1}M", v / 1e6)
    } else if v >= 1e3 {
        format!("{:.1}K", v / 1e3)
    } else {
        format!("{:.0}", v)
    }
}

/// Color for IPC value (higher is better)
fn ipc_color(ipc: f64) -> Color {
    if ipc >= 2.0 {
        Color::Green
    } else if ipc >= 1.0 {
        Color::LightGreen
    } else if ipc >= 0.5 {
        Color::Yellow
    } else if ipc >= 0.2 {
        Color::LightRed
    } else {
        Color::Red
    }
}

/// Color for miss rate (lower is better)
fn miss_rate_color(rate: f64) -> Color {
    if rate < 1.0 {
        Color::Green
    } else if rate < 5.0 {
        Color::LightGreen
    } else if rate < 15.0 {
        Color::Yellow
    } else if rate < 30.0 {
        Color::LightRed
    } else {
        Color::Red
    }
}

/// Color for stalled cycles percentage (lower is better)
fn stalled_color(pct: f64) -> Color {
    if pct < 10.0 {
        Color::Green
    } else if pct < 25.0 {
        Color::LightGreen
    } else if pct < 50.0 {
        Color::Yellow
    } else if pct < 75.0 {
        Color::LightRed
    } else {
        Color::Red
    }
}

/// Format a stalled-cycle percentage, or "N/A" when unsupported on this CPU.
fn stalled_pct_disp(supported: bool, pct: f64) -> String {
    if supported {
        format!("{:.1}%", pct)
    } else {
        "N/A".to_string()
    }
}

/// Color for a stalled-cycle percentage, grayed out when unsupported.
fn stalled_pct_color(supported: bool, pct: f64) -> Color {
    if supported {
        stalled_color(pct)
    } else {
        Color::DarkGray
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::collector::msr::{CpuModelInfo, CpuVendor};
    use crate::top::msr::collector::{CpuPmcMetrics, PmcAvailability, PmcSource, PmcSummary};
    use ratatui::{Terminal, backend::TestBackend, buffer::Buffer};
    use std::collections::VecDeque;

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

    /// IPC available, cache / branch / TLB counters absent (the arm64 case).
    fn snapshot_with(availability: PmcAvailability, ratio_valid: bool) -> MsrSnapshot {
        MsrSnapshot {
            cpu_info: CpuModelInfo {
                vendor: CpuVendor::Arm,
                family: 1,
                model: 0xd01,
                stepping: 0,
                model_name: "Kunpeng-920".to_string(),
            },
            source: PmcSource::PerfEvent,
            cpu_count: 1,
            metrics: vec![CpuPmcMetrics {
                cpu_id: 0,
                valid: true,
                ipc: 1.25,
                stalled_supported: true,
                ..Default::default()
            }],
            summary: PmcSummary {
                total_cpus: 1,
                active_cpus: 1,
                avg_ipc: 1.25,
                stalled_supported: true,
                ..Default::default()
            },
            availability,
            platform: {
                let mut p = super::super::platform::PlatformInfo::from(
                    &super::super::platform::generic::spec(),
                );
                p.labels.ll_ratio_valid = ratio_valid;
                p
            },
            ipc_history: VecDeque::new(),
            llc_miss_history: VecDeque::new(),
            branch_miss_history: VecDeque::new(),
            stalled_history: VecDeque::new(),
            init_warning: None,
            sorted_indices: vec![0],
        }
    }

    fn snapshot(availability: PmcAvailability) -> MsrSnapshot {
        snapshot_with(availability, false)
    }

    fn render(snap: &MsrSnapshot) -> String {
        let (w, h) = (140u16, 40u16);
        let area = Rect::new(0, 0, w, h);
        let mut terminal = Terminal::new(TestBackend::new(w, h)).unwrap();
        terminal
            .draw(|f| MsrView::new().render(f, area, snap))
            .unwrap();
        text_of(terminal.backend().buffer(), area)
    }

    #[test]
    fn unsupported_metrics_show_na_not_zero() {
        let mut a = PmcAvailability::default();
        a.mark(0); // cycles
        a.mark(1); // instructions
        let text = render(&snapshot(a));

        assert!(text.contains("IPC"), "pipeline panel missing: {text}");
        // The pipeline metric is real; cache/branch/TLB are not measured.
        assert!(text.contains("1.250"), "IPC value missing: {text}");
        assert!(
            text.contains("Cache Refill Rate") && text.contains("N/A"),
            "unavailable metrics must say N/A: {text}"
        );
        assert!(
            !text.contains("0.00%"),
            "unmeasured rates must not render as 0.00%: {text}"
        );
        assert!(!text.contains("0.000"), "no fake IPC zeros: {text}");
    }

    #[test]
    fn fully_available_snapshot_prints_real_values() {
        // x86 generic cache events form a valid ref/miss pair.
        let text = render(&snapshot_with(PmcAvailability::legacy(), true));
        assert!(text.contains("0.00%"), "real zero rates are still shown");
        assert!(!text.contains("N/A"), "nothing should be unavailable");
    }

    #[test]
    fn unreliable_platform_ratio_shows_na_but_keeps_absolute_rates() {
        let text = render(&snapshot(PmcAvailability::legacy()));
        assert!(text.contains("N/A"), "unreliable ratio must be hidden");
        assert!(
            text.contains("Cache Refills/s"),
            "absolute rate must remain"
        );
    }
}
