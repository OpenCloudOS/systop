// IRQ monitoring - view rendering
//
// Provides IRQ list with CPU distribution heatmap and
// affinity vs effective affinity comparison.

use ratatui::{
    Frame,
    layout::{Constraint, Direction, Layout, Rect},
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::{
        Block, Borders, Cell, Paragraph, Row, Scrollbar, ScrollbarOrientation, ScrollbarState,
        Table,
    },
};

use super::collector::{IrqData, SoftIrqData};
use crate::framework::keymap;
use crate::framework::widgets::centered_rect;

/// Data rows visible inside a bordered `Table` whose header has a bottom
/// margin: 2 border lines + 1 header + 1 margin. The CPU-filter input bar
/// occupies the last row of the table area when it is open.
fn list_visible_rows(area_height: u16, text_input: bool) -> usize {
    let mut n = area_height.saturating_sub(4) as usize;
    if text_input {
        n = n.saturating_sub(1);
    }
    n.max(1)
}

/// First row of the viewport. Keeps the selected row visible and roughly
/// centred, which is also what the scrollbar thumb reports.
fn list_offset(total: usize, visible: usize, selected: usize) -> usize {
    let max_offset = total.saturating_sub(visible);
    selected.saturating_sub(visible / 2).min(max_offset)
}

/// Sort order for IRQ view
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IrqSortBy {
    Irq,
    Delta,
    Affinity,
    EffectiveAffinity,
    Device,
}

impl IrqSortBy {
    pub fn next(&self) -> Self {
        match self {
            IrqSortBy::Irq => IrqSortBy::Delta,
            IrqSortBy::Delta => IrqSortBy::Affinity,
            IrqSortBy::Affinity => IrqSortBy::EffectiveAffinity,
            IrqSortBy::EffectiveAffinity => IrqSortBy::Device,
            IrqSortBy::Device => IrqSortBy::Irq,
        }
    }

    pub fn label(&self) -> &str {
        match self {
            IrqSortBy::Irq => "IRQ",
            IrqSortBy::Delta => "Delta",
            IrqSortBy::Affinity => "Affinity",
            IrqSortBy::EffectiveAffinity => "Eff.Affinity",
            IrqSortBy::Device => "Device",
        }
    }
}

/// Sort order for SoftIRQ view
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SoftIrqSortBy {
    Name,
    Delta,
}

impl SoftIrqSortBy {
    pub fn next(&self) -> Self {
        match self {
            SoftIrqSortBy::Name => SoftIrqSortBy::Delta,
            SoftIrqSortBy::Delta => SoftIrqSortBy::Name,
        }
    }

    pub fn label(&self) -> &str {
        match self {
            SoftIrqSortBy::Name => "Name",
            SoftIrqSortBy::Delta => "Delta",
        }
    }
}

/// Layout of the per-CPU detail table.
///
/// Each CPU occupies a `(CPU<id>, Δ)` column pair. The number of pairs is
/// derived from the terminal width instead of being fixed, so a wide terminal
/// shows all CPUs without scrolling while a narrow one degrades to one pair.
struct PerCpuLayout {
    columns: usize,
    cpu_width: u16,
    delta_width: u16,
}

fn decimal_digits(n: u64) -> usize {
    n.checked_ilog10().map_or(1, |exp| exp as usize + 1)
}

impl PerCpuLayout {
    /// Column widths are derived only from the terminal size and CPU count,
    /// never from the sampled values: deriving them from `max_delta` would
    /// make the whole grid shift every refresh as counters grow.
    fn new(area_width: u16, total_cpus: usize) -> Self {
        // Table renders with `.block(Borders::ALL)` (2 border columns) and a
        // one-cell layout spacing between every column. With n pairs there
        // are 2n columns and 2n-1 spacers, so the required width is
        // n * (cpu + delta + 2) - 1.
        let inner = area_width.saturating_sub(2) as usize;

        // "CPU" + decimal id + one padding column.
        let max_cpu_id = total_cpus.saturating_sub(1) as u64;
        let cpu_width = (3 + decimal_digits(max_cpu_id) + 1) as u16;
        // Fixed delta width keeps the grid stable; shrink it only on a very
        // narrow terminal so at least one pair fits instead of being clipped.
        const DELTA_WIDTH: usize = 10;
        let max_delta_width = inner.saturating_sub(cpu_width as usize + 1).max(1);
        let delta_width = DELTA_WIDTH.min(max_delta_width) as u16;

        let pair_width = cpu_width as usize + delta_width as usize + 2;
        let columns = ((inner + 1) / pair_width.max(1)).clamp(1, total_cpus.max(1));

        Self {
            columns,
            cpu_width,
            delta_width,
        }
    }

    fn total_rows(&self, total_cpus: usize) -> usize {
        total_cpus.div_ceil(self.columns.max(1))
    }

    fn constraints(&self) -> Vec<Constraint> {
        (0..self.columns)
            .flat_map(|_| {
                [
                    Constraint::Length(self.cpu_width),
                    Constraint::Length(self.delta_width),
                ]
            })
            .collect()
    }

    fn header(&self) -> Row<'static> {
        let cells = (0..self.columns)
            .flat_map(|_| [Cell::from("CPU"), Cell::from("Δ")])
            .collect::<Vec<_>>();
        Row::new(cells)
            .style(
                Style::default()
                    .fg(Color::Yellow)
                    .add_modifier(Modifier::BOLD),
            )
            .bottom_margin(1)
    }

    /// Build one screen of rows. `scroll` is measured in rows, not CPUs.
    fn rows(&self, per_cpu: &[u64], scroll: usize, visible_rows: usize) -> Vec<Row<'static>> {
        let total = per_cpu.len();
        let mut rows = Vec::with_capacity(visible_rows);
        for row_idx in 0..visible_rows {
            let start = (scroll + row_idx) * self.columns;
            if start >= total {
                break;
            }
            let mut cells = Vec::with_capacity(self.columns * 2);
            for col in 0..self.columns {
                let cpu_idx = start + col;
                if cpu_idx < total {
                    let delta = per_cpu[cpu_idx];
                    let style = if delta > 0 {
                        Style::default().fg(Color::Yellow)
                    } else {
                        Style::default().fg(Color::DarkGray)
                    };
                    cells.push(Cell::from(format!("CPU{cpu_idx}")));
                    cells.push(Cell::from(delta.to_string()).style(style));
                } else {
                    cells.push(Cell::from(""));
                    cells.push(Cell::from(""));
                }
            }
            rows.push(Row::new(cells));
        }
        rows
    }
}

/// IRQ view state
pub struct IrqView {
    pub selected_row: usize,
    /// Stable identity of the highlighted IRQ. `deltas` is re-sorted every
    /// tick, so a bare row index would silently point at a different IRQ
    /// after any refresh.
    pub selected_irq: Option<String>,
    pub sort_by: IrqSortBy,
    pub show_detail: bool,
    pub detail_irq_name: Option<String>,
    pub detail_scroll: usize,
    pub show_help: bool,
    pub cpu_filter: Option<Vec<usize>>,
    /// Whether the CPU filter input bar is active
    pub cpu_input_mode: bool,
    /// Current text being typed in the CPU filter input bar
    pub cpu_input: String,
}

impl IrqView {
    pub fn new(cpu_filter: Option<Vec<usize>>) -> Self {
        Self {
            selected_row: 0,
            selected_irq: None,
            sort_by: IrqSortBy::Delta,
            show_detail: false,
            detail_irq_name: None,
            detail_scroll: 0,
            show_help: false,
            cpu_filter,
            cpu_input_mode: false,
            cpu_input: String::new(),
        }
    }

    /// Resolve the cursor against the current (possibly re-sorted) list.
    /// Falls back to the numeric row when the IRQ disappeared, clamping to
    /// the shortened list.
    pub fn resolved_row(&self, deltas: &[(String, u64)]) -> usize {
        if deltas.is_empty() {
            return 0;
        }
        let row = self
            .selected_irq
            .as_ref()
            .and_then(|id| deltas.iter().position(|(name, _)| name == id))
            .unwrap_or(self.selected_row);
        row.min(deltas.len() - 1)
    }

    /// Remember which IRQ the cursor points at after a move.
    pub fn set_row(&mut self, row: usize, deltas: &[(String, u64)]) {
        if deltas.is_empty() {
            self.selected_row = 0;
            self.selected_irq = None;
            return;
        }
        self.selected_row = row.min(deltas.len() - 1);
        self.selected_irq = deltas.get(self.selected_row).map(|(name, _)| name.clone());
    }

    /// Sort the deltas in the collector according to current sort order
    pub fn render(&self, frame: &mut Frame, area: Rect, data: &IrqData) {
        if self.show_help {
            self.render_help(frame, area);
            return;
        }

        if self.show_detail {
            self.render_irq_detail(frame, area, data);
            return;
        }

        // List-level tab bar (mirrors the CPU module's metric tabs) so the
        // IRQ / SoftIRQ switch is visible instead of hidden behind `r`.
        let chunks = Layout::default()
            .direction(Direction::Vertical)
            .constraints([Constraint::Length(3), Constraint::Min(0)])
            .split(area);
        crate::framework::widgets::render_view_tabs(
            frame,
            chunks[0],
            " IRQ Monitor ",
            &["IRQ", "SoftIRQ"],
            0,
        );
        self.render_irq_list(frame, chunks[1], data);
    }

    fn render_irq_list(&self, frame: &mut Frame, area: Rect, data: &IrqData) {
        let chunks = Layout::default()
            .direction(Direction::Vertical)
            .constraints([Constraint::Length(3), Constraint::Min(0)])
            .split(area);

        // Header
        let cpu_filter_info = match &self.cpu_filter {
            Some(cpus) => format!(" | CPUs: {}", format_cpu_list(cpus)),
            None => String::new(),
        };
        let header = Paragraph::new(format!(
            " IRQ Monitor | Sort: {} | {} IRQs{} ",
            self.sort_by.label(),
            data.deltas.len(),
            cpu_filter_info,
        ))
        .style(Style::default().fg(Color::Cyan))
        .block(Block::default().borders(Borders::ALL));
        frame.render_widget(header, chunks[0]);

        // Table
        let selected_style = Style::default().add_modifier(Modifier::REVERSED);
        let normal_style = Style::default();

        let header_cells = vec![
            Cell::from("IRQ"),
            Cell::from("Δ/s"),
            Cell::from("Affinity"),
            Cell::from("Eff.Affinity"),
            Cell::from("Device"),
        ];
        let table_header = Row::new(header_cells)
            .style(
                Style::default()
                    .fg(Color::Yellow)
                    .add_modifier(Modifier::BOLD),
            )
            .height(1)
            .bottom_margin(1);

        // The cursor is an IRQ identity, not a row number: `deltas` is
        // re-sorted on every tick, so resolve it against this frame first.
        let selected = self.resolved_row(&data.deltas);
        let visible = list_visible_rows(chunks[1].height, self.cpu_input_mode);
        let offset = list_offset(data.deltas.len(), visible, selected);

        let default_str = "N/A";
        let rows: Vec<Row> = data
            .deltas
            .iter()
            .enumerate()
            .skip(offset)
            .take(visible)
            .map(|(i, (irq, delta))| {
                let stats = data.irq_data.get(irq);
                let affinity = data
                    .affinity_map
                    .get(irq)
                    .map(|s| s.as_str())
                    .unwrap_or(default_str);
                let eff_affinity = data
                    .effective_affinity_map
                    .get(irq)
                    .map(|s| s.as_str())
                    .unwrap_or(default_str);
                let device_name = stats.map(|s| s.name.as_str()).unwrap_or("");

                let cells = vec![
                    Cell::from(irq.as_str()),
                    Cell::from(delta.to_string()),
                    Cell::from(affinity),
                    Cell::from(eff_affinity),
                    Cell::from(device_name),
                ];

                let style = if i == selected {
                    selected_style
                } else {
                    normal_style
                };
                Row::new(cells).style(style)
            })
            .collect();

        let table = Table::new(
            rows,
            [
                Constraint::Length(8),
                Constraint::Length(12),
                Constraint::Length(14),
                Constraint::Length(16),
                Constraint::Min(20),
            ],
        )
        .header(table_header)
        .block(Block::default().borders(Borders::ALL).title(format!(
            " IRQ {}/{} ",
            selected + 1,
            data.deltas.len()
        )));

        frame.render_widget(table, chunks[1]);

        // The scrollbar now reports the real viewport offset.
        if data.deltas.len() > visible {
            let mut scrollbar_state =
                ScrollbarState::new(data.deltas.len().saturating_sub(visible)).position(offset);
            let scrollbar = Scrollbar::new(ScrollbarOrientation::VerticalRight)
                .begin_symbol(Some("↑"))
                .end_symbol(Some("↓"));
            frame.render_stateful_widget(scrollbar, chunks[1], &mut scrollbar_state);
        }

        // The CPU filter input takes over the last row of the table area; there
        // is no footer of its own (the hint bar lives in AppRunner).
        if self.cpu_input_mode {
            let bar = Rect {
                y: chunks[1].y + chunks[1].height.saturating_sub(1),
                height: 1,
                ..chunks[1]
            };
            render_cpu_input_bar(frame, bar, &self.cpu_input);
        }
    }

    fn render_irq_detail(&self, frame: &mut Frame, area: Rect, data: &IrqData) {
        let irq_name = match &self.detail_irq_name {
            Some(name) => name,
            None => return,
        };

        let stats = match data.irq_data.get(irq_name) {
            Some(s) => s,
            None => return,
        };

        let delta_value = data
            .deltas
            .iter()
            .find(|(name, _)| name == irq_name)
            .map(|(_, d)| *d)
            .unwrap_or(0);

        let chunks = Layout::default()
            .direction(Direction::Vertical)
            .constraints([
                Constraint::Length(3),
                Constraint::Length(3), // Affinity masks
                Constraint::Min(0),    // Per-CPU table
            ])
            .split(area);

        // Header
        let cpu_filter_info = match &self.cpu_filter {
            Some(cpus) => format!(" | Filter: CPU {}", format_cpu_list(cpus)),
            None => String::new(),
        };
        let header = Paragraph::new(format!(
            " IRQ {} ({}) | Total Δ: {} | CPUs: {}{} | [Esc] back ",
            irq_name,
            stats.name,
            delta_value,
            stats.counts.len(),
            cpu_filter_info
        ))
        .style(Style::default().fg(Color::Cyan))
        .block(Block::default().borders(Borders::ALL));
        frame.render_widget(header, chunks[0]);

        let per_cpu = data.per_cpu_deltas.get(irq_name).unwrap_or(&stats.counts);

        let affinity = data
            .affinity_map
            .get(irq_name)
            .map(|s| s.as_str())
            .unwrap_or("N/A");
        let eff_affinity = data
            .effective_affinity_map
            .get(irq_name)
            .map(|s| s.as_str())
            .unwrap_or("N/A");

        let affinity_widget = Paragraph::new(vec![Line::from(vec![
            Span::styled("Affinity: ", Style::default().fg(Color::Yellow)),
            Span::raw(affinity),
            Span::raw("  "),
            Span::styled("Effective: ", Style::default().fg(Color::Yellow)),
            Span::raw(eff_affinity),
        ])])
        .block(Block::default().borders(Borders::ALL).title(" Affinity "));
        frame.render_widget(affinity_widget, chunks[1]);

        // Per-CPU table: columns adapt to the terminal width.
        let total_cpus = per_cpu.len();
        let layout = PerCpuLayout::new(chunks[2].width, total_cpus);
        let total_rows = layout.total_rows(total_cpus);
        // Block borders (2) + header row (1) + header bottom_margin (1).
        let available_height = chunks[2].height.saturating_sub(4) as usize;
        let visible_rows = available_height.min(total_rows);
        let max_scroll = total_rows.saturating_sub(visible_rows);
        let scroll = self.detail_scroll.min(max_scroll);

        let rows = layout.rows(per_cpu, scroll, visible_rows);
        let first_cpu = (scroll * layout.columns).min(total_cpus);
        let last_cpu = ((scroll + visible_rows) * layout.columns).min(total_cpus);
        let last_cpu = last_cpu.saturating_sub(1);
        let title = if total_cpus == 0 {
            " Per-CPU Counts (no data) ".to_string()
        } else {
            format!(
                " Per-CPU Counts (CPU {first_cpu}-{last_cpu} of {total_cpus}, {} cols) ",
                layout.columns
            )
        };

        let table = Table::new(rows, layout.constraints())
            .header(layout.header())
            .block(Block::default().borders(Borders::ALL).title(title));

        frame.render_widget(table, chunks[2]);
    }

    fn render_help(&self, frame: &mut Frame, area: Rect) {
        // Key rows come from the shared registry (doc/zh/keybindings.md) so this
        // overlay can never drift from the actual bindings.
        let mut help_text: Vec<Line> = vec![
            Line::from(""),
            Line::from(Span::styled(
                "  Shortcuts:",
                Style::default()
                    .fg(Color::Cyan)
                    .add_modifier(Modifier::BOLD),
            )),
        ];
        for (keys, desc) in keymap::module_help_rows("IRQ") {
            help_text.push(Line::from(format!("  {:<12}{}", keys, desc)));
        }
        help_text.extend(vec![
            Line::from(""),
            Line::from(Span::styled(
                "  Metrics:",
                Style::default()
                    .fg(Color::Cyan)
                    .add_modifier(Modifier::BOLD),
            )),
            Line::from("  IRQ#       Hardware interrupt number"),
            Line::from("  Delta      Interrupt count change per interval"),
            Line::from("  Device     Device(s) associated with this IRQ"),
            Line::from("  Affinity   Configured CPU affinity mask"),
            Line::from("  Effective  Actual effective CPU affinity"),
            Line::from("  CPU Heat   Per-CPU interrupt distribution heatmap"),
            Line::from(""),
        ]);

        let popup_area = centered_rect(60, 60, area);
        let help = Paragraph::new(help_text)
            .style(Style::default().fg(Color::White))
            .block(
                Block::default()
                    .title(" Help - IRQ Monitor ")
                    .borders(Borders::ALL)
                    .style(Style::default().fg(Color::Yellow)),
            );
        frame.render_widget(help, popup_area);
    }
}

/// SoftIRQ view state
pub struct SoftIrqView {
    pub selected_row: usize,
    /// Stable identity of the highlighted SoftIRQ (see `IrqView`).
    pub selected_name: Option<String>,
    pub sort_by: SoftIrqSortBy,
    pub show_detail: bool,
    pub detail_name: Option<String>,
    pub detail_scroll: usize,
    pub show_help: bool,
    pub cpu_filter: Option<Vec<usize>>,
    /// Whether the CPU filter input bar is active
    pub cpu_input_mode: bool,
    /// Current text being typed in the CPU filter input bar
    pub cpu_input: String,
}

impl SoftIrqView {
    pub fn new(cpu_filter: Option<Vec<usize>>) -> Self {
        Self {
            selected_row: 0,
            selected_name: None,
            sort_by: SoftIrqSortBy::Delta,
            show_detail: false,
            detail_name: None,
            detail_scroll: 0,
            show_help: false,
            cpu_filter,
            cpu_input_mode: false,
            cpu_input: String::new(),
        }
    }

    /// Resolve the cursor against the current (possibly re-sorted) list.
    pub fn resolved_row(&self, deltas: &[(String, u64)]) -> usize {
        if deltas.is_empty() {
            return 0;
        }
        let row = self
            .selected_name
            .as_ref()
            .and_then(|id| deltas.iter().position(|(name, _)| name == id))
            .unwrap_or(self.selected_row);
        row.min(deltas.len() - 1)
    }

    /// Remember which SoftIRQ the cursor points at after a move.
    pub fn set_row(&mut self, row: usize, deltas: &[(String, u64)]) {
        if deltas.is_empty() {
            self.selected_row = 0;
            self.selected_name = None;
            return;
        }
        self.selected_row = row.min(deltas.len() - 1);
        self.selected_name = deltas.get(self.selected_row).map(|(name, _)| name.clone());
    }

    pub fn render(&self, frame: &mut Frame, area: Rect, data: &SoftIrqData) {
        if self.show_help {
            self.render_help(frame, area);
            return;
        }

        if self.show_detail {
            self.render_detail(frame, area, data);
            return;
        }

        let chunks = Layout::default()
            .direction(Direction::Vertical)
            .constraints([Constraint::Length(3), Constraint::Min(0)])
            .split(area);
        crate::framework::widgets::render_view_tabs(
            frame,
            chunks[0],
            " SoftIRQ Monitor ",
            &["IRQ", "SoftIRQ"],
            1,
        );
        self.render_list(frame, chunks[1], data);
    }

    fn render_list(&self, frame: &mut Frame, area: Rect, data: &SoftIrqData) {
        let chunks = Layout::default()
            .direction(Direction::Vertical)
            .constraints([Constraint::Length(3), Constraint::Min(0)])
            .split(area);

        let cpu_filter_info = match &self.cpu_filter {
            Some(cpus) => format!(" | CPUs: {}", format_cpu_list(cpus)),
            None => String::new(),
        };
        let header = Paragraph::new(format!(
            " SoftIRQ Monitor | Sort: {}{} ",
            self.sort_by.label(),
            cpu_filter_info,
        ))
        .style(Style::default().fg(Color::Cyan))
        .block(Block::default().borders(Borders::ALL));
        frame.render_widget(header, chunks[0]);

        let selected_style = Style::default().add_modifier(Modifier::REVERSED);
        let normal_style = Style::default();

        let header_cells = vec![Cell::from("SoftIRQ"), Cell::from("Δ/s")];
        let table_header = Row::new(header_cells)
            .style(
                Style::default()
                    .fg(Color::Yellow)
                    .add_modifier(Modifier::BOLD),
            )
            .bottom_margin(1);

        // Same identity-based viewport as the hard-IRQ list.
        let selected = self.resolved_row(&data.deltas);
        let visible = list_visible_rows(chunks[1].height, self.cpu_input_mode);
        let offset = list_offset(data.deltas.len(), visible, selected);

        let rows: Vec<Row> = data
            .deltas
            .iter()
            .enumerate()
            .skip(offset)
            .take(visible)
            .map(|(i, (name, delta))| {
                let cells = vec![Cell::from(name.as_str()), Cell::from(delta.to_string())];
                let style = if i == selected {
                    selected_style
                } else {
                    normal_style
                };
                Row::new(cells).style(style)
            })
            .collect();

        let table = Table::new(rows, [Constraint::Length(20), Constraint::Length(15)])
            .header(table_header)
            .block(Block::default().borders(Borders::ALL).title(format!(
                " SoftIRQ {}/{} ",
                selected + 1,
                data.deltas.len()
            )));
        frame.render_widget(table, chunks[1]);

        if data.deltas.len() > visible {
            let mut scrollbar_state =
                ScrollbarState::new(data.deltas.len().saturating_sub(visible)).position(offset);
            let scrollbar = Scrollbar::new(ScrollbarOrientation::VerticalRight)
                .begin_symbol(Some("↑"))
                .end_symbol(Some("↓"));
            frame.render_stateful_widget(scrollbar, chunks[1], &mut scrollbar_state);
        }

        // The CPU filter input takes over the last row of the table area; there
        // is no footer of its own (the hint bar lives in AppRunner).
        if self.cpu_input_mode {
            let bar = Rect {
                y: chunks[1].y + chunks[1].height.saturating_sub(1),
                height: 1,
                ..chunks[1]
            };
            render_cpu_input_bar(frame, bar, &self.cpu_input);
        }
    }

    fn render_detail(&self, frame: &mut Frame, area: Rect, data: &SoftIrqData) {
        let softirq_name = match &self.detail_name {
            Some(name) => name,
            None => return,
        };

        let stats = match data.softirq_data.get(softirq_name) {
            Some(s) => s,
            None => return,
        };

        let delta_value = data
            .deltas
            .iter()
            .find(|(name, _)| name == softirq_name)
            .map(|(_, d)| *d)
            .unwrap_or(0);

        let per_cpu = data
            .per_cpu_deltas
            .get(softirq_name)
            .unwrap_or(&stats.counts);

        let chunks = Layout::default()
            .direction(Direction::Vertical)
            .constraints([Constraint::Length(3), Constraint::Min(0)])
            .split(area);

        let cpu_filter_info = match &self.cpu_filter {
            Some(cpus) => format!(" | Filter: CPU {}", format_cpu_list(cpus)),
            None => String::new(),
        };
        let header = Paragraph::new(format!(
            " SoftIRQ: {} | Total Δ: {} | CPUs: {}{} | [Esc] back ",
            softirq_name,
            delta_value,
            stats.counts.len(),
            cpu_filter_info
        ))
        .style(Style::default().fg(Color::Cyan))
        .block(Block::default().borders(Borders::ALL));
        frame.render_widget(header, chunks[0]);

        // Per-CPU table: columns adapt to the terminal width.
        let total_cpus = per_cpu.len();
        let layout = PerCpuLayout::new(chunks[1].width, total_cpus);
        let total_rows = layout.total_rows(total_cpus);
        // Block borders (2) + header row (1) + header bottom_margin (1).
        let avail = chunks[1].height.saturating_sub(4) as usize;
        let visible = avail.min(total_rows);
        let max_scroll = total_rows.saturating_sub(visible);
        let scroll = self.detail_scroll.min(max_scroll);

        let rows = layout.rows(per_cpu, scroll, visible);
        let first_cpu = (scroll * layout.columns).min(total_cpus);
        let last_cpu = ((scroll + visible) * layout.columns).min(total_cpus);
        let last_cpu = last_cpu.saturating_sub(1);
        let title = if total_cpus == 0 {
            " Per-CPU Counts (no data) ".to_string()
        } else {
            format!(
                " Per-CPU Counts (CPU {first_cpu}-{last_cpu} of {total_cpus}, {} cols) ",
                layout.columns
            )
        };

        let table = Table::new(rows, layout.constraints())
            .header(layout.header())
            .block(Block::default().borders(Borders::ALL).title(title));
        frame.render_widget(table, chunks[1]);
    }

    fn render_help(&self, frame: &mut Frame, area: Rect) {
        // Key rows come from the shared registry (doc/zh/keybindings.md).
        let mut help_text: Vec<Line> = vec![
            Line::from(""),
            Line::from(Span::styled(
                "  Shortcuts:",
                Style::default()
                    .fg(Color::Cyan)
                    .add_modifier(Modifier::BOLD),
            )),
        ];
        for (keys, desc) in keymap::module_help_rows("IRQ") {
            help_text.push(Line::from(format!("  {:<12}{}", keys, desc)));
        }
        help_text.extend(vec![
            Line::from(""),
            Line::from(Span::styled(
                "  SoftIRQ Types:",
                Style::default()
                    .fg(Color::Cyan)
                    .add_modifier(Modifier::BOLD),
            )),
            Line::from("  HI         High-priority tasklets"),
            Line::from("  TIMER      Timer interrupts"),
            Line::from("  NET_TX     Network transmit completion"),
            Line::from("  NET_RX     Network receive processing"),
            Line::from("  BLOCK      Block device I/O completion"),
            Line::from("  IRQ_POLL   IRQ polling"),
            Line::from("  TASKLET    General purpose tasklets"),
            Line::from("  SCHED      Scheduler inter-processor interrupts"),
            Line::from("  HRTIMER    High-resolution timer"),
            Line::from("  RCU        Read-Copy-Update callbacks"),
            Line::from(""),
        ]);
        let popup_area = centered_rect(60, 60, area);
        let help = Paragraph::new(help_text).block(
            Block::default()
                .title(" Help - SoftIRQ ")
                .borders(Borders::ALL)
                .style(Style::default().fg(Color::Yellow)),
        );
        frame.render_widget(help, popup_area);
    }
}

/// Public wrapper for format_cpu_list (used by mod.rs for pre-filling input)
pub fn format_cpu_list_public(cpus: &[usize]) -> String {
    format_cpu_list(cpus)
}

/// Render the CPU filter input bar at the bottom of the screen
fn render_cpu_input_bar(frame: &mut Frame, area: Rect, input: &str) {
    let line = Line::from(vec![
        Span::styled(
            " CPU filter (e.g. 0-7,16,32-34): ",
            Style::default()
                .fg(Color::Cyan)
                .add_modifier(Modifier::BOLD),
        ),
        Span::styled(input.to_string(), Style::default().fg(Color::White)),
        Span::styled("█", Style::default().fg(Color::White)),
        Span::styled(
            "  (Enter: apply, Esc: cancel)",
            Style::default().fg(Color::DarkGray),
        ),
    ]);
    frame.render_widget(Paragraph::new(line), area);
}

/// Format a CPU list into a compact human-readable string (e.g. "0-3,5,7-9")
fn format_cpu_list(cpus: &[usize]) -> String {
    if cpus.is_empty() {
        return String::new();
    }
    let mut parts = Vec::new();
    let mut i = 0;
    while i < cpus.len() {
        let start = cpus[i];
        let mut end = start;
        while i + 1 < cpus.len() && cpus[i + 1] == end + 1 {
            end = cpus[i + 1];
            i += 1;
        }
        if start == end {
            parts.push(format!("{}", start));
        } else {
            parts.push(format!("{}-{}", start, end));
        }
        i += 1;
    }
    parts.join(",")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::top::irq::stats::{IrqStats, SoftIrqStats};
    use ratatui::{Terminal, backend::TestBackend, buffer::Buffer};
    use std::collections::HashMap;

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

    fn list_data(n: usize) -> IrqData {
        IrqData {
            deltas: (0..n).map(|i| (format!("irq{i}"), i as u64)).collect(),
            per_cpu_deltas: HashMap::new(),
            affinity_map: HashMap::new(),
            effective_affinity_map: HashMap::new(),
            irq_data: HashMap::new(),
        }
    }

    fn soft_list_data(n: usize) -> SoftIrqData {
        SoftIrqData {
            deltas: (0..n).map(|i| (format!("SOFT{i}"), i as u64)).collect(),
            per_cpu_deltas: HashMap::new(),
            softirq_data: HashMap::new(),
        }
    }

    #[test]
    fn viewport_offset_keeps_the_selected_row_visible() {
        // 100 rows, 10 visible: cursor near the end must scroll the window.
        assert_eq!(list_offset(100, 10, 0), 0);
        assert_eq!(list_offset(100, 10, 4), 0);
        assert_eq!(list_offset(100, 10, 20), 15);
        assert_eq!(list_offset(100, 10, 99), 90);
        assert_eq!(list_offset(5, 10, 3), 0, "short list never scrolls");
        assert_eq!(list_offset(0, 10, 0), 0);
        assert_eq!(list_visible_rows(20, true), 15);
        assert_eq!(list_visible_rows(20, false), 16);
    }

    #[test]
    fn irq_list_renders_rows_beyond_the_first_screen() {
        let (w, h) = (120u16, 24u16);
        let area = Rect::new(0, 0, w, h);
        let data = list_data(100);
        let mut v = IrqView::new(None);
        v.set_row(80, &data.deltas);
        assert_eq!(v.selected_irq.as_deref(), Some("irq80"));

        let mut terminal = Terminal::new(TestBackend::new(w, h)).unwrap();
        terminal.draw(|f| v.render(f, area, &data)).unwrap();
        let text = text_of(terminal.backend().buffer(), area);
        assert!(
            text.contains("irq80"),
            "selected row past the first screen must be visible: {text}"
        );
        assert!(
            !text.contains("irq0\n"),
            "viewport should have scrolled past the first rows"
        );
        assert!(text.contains("IRQ 81/100"), "title shows cursor position");
    }

    #[test]
    fn softirq_list_also_scrolls_to_the_cursor() {
        let (w, h) = (120u16, 20u16);
        let area = Rect::new(0, 0, w, h);
        let data = soft_list_data(60);
        let mut v = SoftIrqView::new(None);
        v.set_row(50, &data.deltas);
        let mut terminal = Terminal::new(TestBackend::new(w, h)).unwrap();
        terminal.draw(|f| v.render(f, area, &data)).unwrap();
        let text = text_of(terminal.backend().buffer(), area);
        assert!(text.contains("SOFT50"), "cursor must be visible: {text}");
        assert!(text.contains("SoftIRQ 51/60"));
    }

    #[test]
    fn resolved_row_follows_identity_and_clamps_when_it_disappears() {
        let original = list_data(10).deltas;
        let mut v = IrqView::new(None);
        v.set_row(7, &original);
        assert_eq!(v.selected_irq.as_deref(), Some("irq7"));

        // Re-sorted frame: same IRQ, different index.
        let mut moved = original.clone();
        moved.reverse();
        assert_eq!(v.resolved_row(&moved), 2);

        // IRQ gone (e.g. CPU filter shortened the list): clamp, do not panic.
        v.selected_irq = Some("irq7".to_string());
        let shorter = list_data(3).deltas;
        assert_eq!(v.resolved_row(&shorter), 2);
        assert_eq!(v.resolved_row(&[]), 0);
    }

    fn irq_data_with_cpus(n: usize) -> IrqData {
        let counts = vec![1u64; n];
        let mut irq_data = HashMap::new();
        irq_data.insert(
            "42".to_string(),
            IrqStats {
                counts: counts.clone(),
                name: "eth0".to_string(),
            },
        );
        let mut per_cpu_deltas = HashMap::new();
        per_cpu_deltas.insert("42".to_string(), counts);
        IrqData {
            deltas: vec![("42".to_string(), n as u64)],
            per_cpu_deltas,
            affinity_map: HashMap::new(),
            effective_affinity_map: HashMap::new(),
            irq_data,
        }
    }

    fn softirq_data_with_cpus(n: usize) -> SoftIrqData {
        let counts = vec![1u64; n];
        let mut softirq_data = HashMap::new();
        softirq_data.insert(
            "NET_RX".to_string(),
            SoftIrqStats {
                counts: counts.clone(),
            },
        );
        let mut per_cpu_deltas = HashMap::new();
        per_cpu_deltas.insert("NET_RX".to_string(), counts);
        SoftIrqData {
            deltas: vec![("NET_RX".to_string(), n as u64)],
            per_cpu_deltas,
            softirq_data,
        }
    }

    #[test]
    fn decimal_digits_handles_zero_and_powers_of_ten() {
        assert_eq!(decimal_digits(0), 1);
        assert_eq!(decimal_digits(9), 1);
        assert_eq!(decimal_digits(10), 2);
        assert_eq!(decimal_digits(383), 3);
        assert_eq!(decimal_digits(u64::MAX), 20);
    }

    /// Extract `CPU<id>` labels from rendered buffer text.
    fn cpu_labels(text: &str) -> Vec<usize> {
        let bytes = text.as_bytes();
        let mut out = Vec::new();
        let mut i = 0;
        while i + 3 < bytes.len() {
            if &bytes[i..i + 3] == b"CPU" {
                let start = i + 3;
                let mut j = start;
                while j < bytes.len() && bytes[j].is_ascii_digit() {
                    j += 1;
                }
                if j > start {
                    out.push(text[start..j].parse().unwrap());
                    i = j;
                    continue;
                }
            }
            i += 1;
        }
        out
    }

    #[test]
    fn columns_scale_with_terminal_width() {
        let narrow = PerCpuLayout::new(60, 384);
        let wide = PerCpuLayout::new(240, 384);
        assert!(
            wide.columns > narrow.columns,
            "wide terminal must fit more CPU columns"
        );
        assert!(narrow.columns >= 1);
        assert_eq!(narrow.constraints().len(), narrow.columns * 2);
        assert_eq!(wide.constraints().len(), wide.columns * 2);
    }

    #[test]
    fn columns_fit_inside_the_available_width() {
        // 2n columns + (2n-1) layout spacers must fit in area_width minus the
        // two border columns; otherwise ratatui clips the rightmost CPUs.
        for width in [20u16, 40, 60, 80, 120, 160, 200, 240, 320, 500] {
            let layout = PerCpuLayout::new(width, 384);
            let inner = width.saturating_sub(2) as usize;
            let columns = layout.columns;
            let needed = columns * (layout.cpu_width as usize + layout.delta_width as usize)
                + (2 * columns).saturating_sub(1);
            assert!(
                needed <= inner,
                "width={width} columns={columns} needed={needed} inner={inner}"
            );
        }
    }

    #[test]
    fn columns_never_exceed_cpu_count_or_drop_to_zero() {
        for width in [0u16, 1, 3, 20, 80, 200, 400, 1000] {
            let layout = PerCpuLayout::new(width, 8);
            assert!(layout.columns >= 1 && layout.columns <= 8, "width={width}");
        }
        let empty = PerCpuLayout::new(200, 0);
        assert_eq!(empty.total_rows(0), 0);
        assert_eq!(empty.rows(&[], 0, 10).len(), 0);
    }

    #[test]
    fn wide_terminal_shows_all_384_cpus_without_scrolling() {
        // Regression: a 384-CPU host previously rendered only CPU0..379 on
        // the first screen because the column count was hardcoded to 4.
        let (w, h) = (240u16, 50u16);
        let area = Rect::new(0, 0, w, h);
        let data = irq_data_with_cpus(384);
        let mut view = IrqView::new(None);
        view.show_detail = true;
        view.detail_irq_name = Some("42".to_string());

        let mut terminal = Terminal::new(TestBackend::new(w, h)).unwrap();
        terminal.draw(|f| view.render(f, area, &data)).unwrap();
        let text = text_of(terminal.backend().buffer(), area);

        assert!(text.contains("CPU0"), "CPU0 missing: {text}");
        assert!(text.contains("CPU383"), "last CPU missing: {text}");
        assert!(text.contains("of 384"), "total CPU count missing: {text}");
    }

    #[test]
    fn softirq_detail_also_shows_all_384_cpus() {
        let (w, h) = (240u16, 50u16);
        let area = Rect::new(0, 0, w, h);
        let data = softirq_data_with_cpus(384);
        let mut view = SoftIrqView::new(None);
        view.show_detail = true;
        view.detail_name = Some("NET_RX".to_string());

        let mut terminal = Terminal::new(TestBackend::new(w, h)).unwrap();
        terminal.draw(|f| view.render(f, area, &data)).unwrap();
        let text = text_of(terminal.backend().buffer(), area);

        assert!(text.contains("CPU0"), "CPU0 missing: {text}");
        assert!(text.contains("CPU383"), "last CPU missing: {text}");
    }

    #[test]
    fn scrolling_covers_every_cpu_exactly_once() {
        // A narrow terminal still needs scrolling; verify no CPU is skipped
        // or duplicated across all pages of the per-CPU table.
        let (w, h) = (80u16, 20u16);
        let area = Rect::new(0, 0, w, h);
        let data = irq_data_with_cpus(384);
        let mut view = IrqView::new(None);
        view.show_detail = true;
        view.detail_irq_name = Some("42".to_string());
        let layout = PerCpuLayout::new(w, 384);
        let total_rows = layout.total_rows(384);
        let visible_rows = area.height.saturating_sub(9) as usize;

        let mut seen = Vec::new();
        for scroll in 0..total_rows {
            let rows = layout.rows(&data.per_cpu_deltas["42"], scroll, 1);
            let mut terminal = Terminal::new(TestBackend::new(w, 4)).unwrap();
            let table = Table::new(rows, layout.constraints());
            terminal
                .draw(|f| f.render_widget(&table, f.area()))
                .unwrap();
            let rendered = terminal.backend().buffer().clone();
            let text = text_of(&rendered, Rect::new(0, 0, w, 4));
            seen.extend(cpu_labels(&text));
        }
        assert!(visible_rows > 0);
        assert_eq!(seen.len(), 384, "each CPU must appear exactly once");
        assert_eq!(seen, (0..384).collect::<Vec<_>>());
    }
}
