// Common reusable widgets for monitoring modules
//
// Provides sparkline history bar, colored progress bar, and other visual
// components used across multiple modules.

use ratatui::{
    Frame,
    buffer::Buffer,
    layout::Rect,
    style::{Color, Modifier, Style},
    text::{Line, Span, Text},
    widgets::{Block, Borders, Clear, Paragraph, Tabs, Widget},
};

// ============================================================================
// SparklineHistory - displays a mini sparkline of historical values
// ============================================================================

/// Sparkline history widget that shows recent values as a mini bar chart.
///
/// Useful for showing network bandwidth or IO throughput trends.
pub struct SparklineHistory<'a> {
    data: &'a [f64],
    max_value: Option<f64>,
    style: Style,
}

impl<'a> SparklineHistory<'a> {
    pub fn new(data: &'a [f64]) -> Self {
        Self {
            data,
            max_value: None,
            style: Style::default().fg(Color::Cyan),
        }
    }

    pub fn max_value(mut self, max: f64) -> Self {
        self.max_value = Some(max);
        self
    }

    pub fn style(mut self, style: Style) -> Self {
        self.style = style;
        self
    }
}

impl<'a> Widget for SparklineHistory<'a> {
    fn render(self, area: Rect, buf: &mut Buffer) {
        if area.width == 0 || area.height == 0 || self.data.is_empty() {
            return;
        }

        let width = area.width as usize;
        let blocks = ['▁', '▂', '▃', '▄', '▅', '▆', '▇', '█'];

        // Use only the most recent `width` data points
        let start = if self.data.len() > width {
            self.data.len() - width
        } else {
            0
        };
        let visible_data = &self.data[start..];

        let max = self
            .max_value
            .unwrap_or_else(|| visible_data.iter().cloned().fold(0.0_f64, f64::max))
            .max(0.001); // Avoid division by zero

        for (i, &val) in visible_data.iter().enumerate() {
            let x = area.x + i as u16;
            if x >= area.x + area.width {
                break;
            }

            let normalized = (val / max).clamp(0.0, 1.0);
            let block_idx = (normalized * (blocks.len() - 1) as f64).round() as usize;
            let ch = blocks[block_idx.min(blocks.len() - 1)];

            buf.set_string(x, area.y, ch.to_string(), self.style);
        }
    }
}

/// Render a sparkline as block characters for use inside text widgets.
///
/// `min_scale` bounds the value range from below; a larger value keeps small
/// samples visually flat.
pub fn sparkline_str(data: &[f64], max_width: usize, min_scale: f64) -> String {
    const BLOCKS: [char; 8] = ['▁', '▂', '▃', '▄', '▅', '▆', '▇', '█'];
    if data.is_empty() {
        return String::new();
    }
    let start = data.len().saturating_sub(max_width);
    let visible = &data[start..];
    let max_val = visible
        .iter()
        .cloned()
        .fold(0.0_f64, f64::max)
        .max(min_scale);

    visible
        .iter()
        .map(|&v| {
            let idx = ((v / max_val) * (BLOCKS.len() - 1) as f64).round() as usize;
            BLOCKS[idx.min(BLOCKS.len() - 1)]
        })
        .collect()
}

// ============================================================================
// ColoredProgressBar - a progress bar with color gradient
// ============================================================================

/// A progress bar that changes color based on the value.
///
/// Green for low, yellow for medium, red for high utilization.
pub struct ColoredProgressBar {
    value: f64,
    max: f64,
    label: Option<String>,
}

impl ColoredProgressBar {
    pub fn new(value: f64, max: f64) -> Self {
        Self {
            value,
            max,
            label: None,
        }
    }

    pub fn label(mut self, label: impl Into<String>) -> Self {
        self.label = Some(label.into());
        self
    }
}

impl Widget for ColoredProgressBar {
    fn render(self, area: Rect, buf: &mut Buffer) {
        if area.width == 0 || area.height == 0 {
            return;
        }

        let pct = if self.max > 0.0 {
            (self.value / self.max).clamp(0.0, 1.0)
        } else {
            0.0
        };

        let color = usage_color(pct * 100.0);

        // Render label if present
        let bar_start_x;
        if let Some(ref label) = self.label {
            let label_width = label.len().min(area.width as usize);
            buf.set_string(area.x, area.y, label, Style::default());
            bar_start_x = area.x + label_width as u16 + 1;
        } else {
            bar_start_x = area.x;
        }

        let bar_width = area.width.saturating_sub(bar_start_x - area.x);
        let filled = (pct * bar_width as f64).round() as u16;

        // Draw filled portion
        for x in 0..filled {
            if bar_start_x + x < area.x + area.width {
                buf.set_string(bar_start_x + x, area.y, "█", Style::default().fg(color));
            }
        }

        // Draw empty portion
        for x in filled..bar_width {
            if bar_start_x + x < area.x + area.width {
                buf.set_string(
                    bar_start_x + x,
                    area.y,
                    "░",
                    Style::default().fg(Color::DarkGray),
                );
            }
        }
    }
}

// ============================================================================
// Utility functions
// ============================================================================

/// Get a color for a usage percentage (0-100)
pub fn usage_color(pct: f64) -> Color {
    match pct {
        p if p < 25.0 => Color::Green,
        p if p < 50.0 => Color::LightGreen,
        p if p < 75.0 => Color::Yellow,
        p if p < 90.0 => Color::LightRed,
        _ => Color::Red,
    }
}

/// Format bytes into human-readable string (KB, MB, GB, TB)
pub fn format_bytes(bytes: u64) -> String {
    const KB: u64 = 1024;
    const MB: u64 = 1024 * KB;
    const GB: u64 = 1024 * MB;
    const TB: u64 = 1024 * GB;

    if bytes >= TB {
        format!("{:.1} TB", bytes as f64 / TB as f64)
    } else if bytes >= GB {
        format!("{:.1} GB", bytes as f64 / GB as f64)
    } else if bytes >= MB {
        format!("{:.1} MB", bytes as f64 / MB as f64)
    } else if bytes >= KB {
        format!("{:.1} KB", bytes as f64 / KB as f64)
    } else {
        format!("{} B", bytes)
    }
}

/// Format bytes per second into human-readable rate string
pub fn format_rate(bytes_per_sec: f64) -> String {
    const KB: f64 = 1024.0;
    const MB: f64 = 1024.0 * KB;
    const GB: f64 = 1024.0 * MB;

    if bytes_per_sec >= GB {
        format!("{:.1} GB/s", bytes_per_sec / GB)
    } else if bytes_per_sec >= MB {
        format!("{:.1} MB/s", bytes_per_sec / MB)
    } else if bytes_per_sec >= KB {
        format!("{:.1} KB/s", bytes_per_sec / KB)
    } else {
        format!("{:.0} B/s", bytes_per_sec)
    }
}

/// Format bytes into compact human-readable string without spaces (e.g. "1.5G", "256K")
///
/// Used in process lists and other space-constrained contexts.
pub fn format_bytes_short(bytes: u64) -> String {
    const KB: u64 = 1024;
    const MB: u64 = 1024 * KB;
    const GB: u64 = 1024 * MB;
    const TB: u64 = 1024 * GB;

    if bytes >= TB {
        format!("{:.1}T", bytes as f64 / TB as f64)
    } else if bytes >= GB {
        format!("{:.1}G", bytes as f64 / GB as f64)
    } else if bytes >= MB {
        format!("{:.1}M", bytes as f64 / MB as f64)
    } else if bytes >= KB {
        format!("{}K", bytes / KB)
    } else {
        format!("{}B", bytes)
    }
}

/// Format a large counter with decimal K/M/G suffixes (no unit suffix).
pub fn format_count(n: u64) -> String {
    if n >= 1_000_000_000 {
        format!("{:.1}G", n as f64 / 1_000_000_000.0)
    } else if n >= 1_000_000 {
        format!("{:.1}M", n as f64 / 1_000_000.0)
    } else if n >= 10_000 {
        format!("{:.1}K", n as f64 / 1_000.0)
    } else {
        format!("{n}")
    }
}

// ============================================================================
// USE band - Utilization / Saturation / Errors rows for a resource
// ============================================================================

/// Severity of one USE metric; drives its colour.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UseLevel {
    Normal,
    Warn,
    Crit,
    /// Not observable: kernel does not expose it, or we are replaying.
    Unavailable,
}

impl UseLevel {
    pub fn color(self) -> Color {
        match self {
            Self::Normal => Color::Green,
            Self::Warn => Color::Yellow,
            Self::Crit => Color::Red,
            Self::Unavailable => Color::DarkGray,
        }
    }
}

/// PSI avg10 thresholds `(warn, crit)`, kept identical to the homepage panel
/// so a value has one colour everywhere.
pub const PSI_CPU_SOME: (f64, f64) = (10.0, 30.0);
pub const PSI_MEM_SOME: (f64, f64) = (5.0, 15.0);
pub const PSI_MEM_FULL: (f64, f64) = (0.01, 10.0);
pub const PSI_IO_SOME: (f64, f64) = (10.0, 30.0);
pub const PSI_IO_FULL: (f64, f64) = (5.0, 20.0);

/// Classify `val` against `(warn, crit)` thresholds.
pub fn use_level(val: f64, thresholds: (f64, f64)) -> UseLevel {
    let (warn, crit) = thresholds;
    if val >= crit {
        UseLevel::Crit
    } else if val >= warn {
        UseLevel::Warn
    } else {
        UseLevel::Normal
    }
}

/// One metric inside a USE band.
pub struct UseCell {
    pub label: String,
    /// `None` renders as a dash so an unread metric never looks like a zero.
    pub value: Option<String>,
    pub level: UseLevel,
}

impl UseCell {
    pub fn new(label: &str, value: impl Into<String>, level: UseLevel) -> Self {
        Self {
            label: label.to_string(),
            value: Some(value.into()),
            level,
        }
    }

    /// Percentage metric classified by `(warn, crit)`.
    pub fn pct(label: &str, val: f64, thresholds: (f64, f64)) -> Self {
        Self::new(label, format!("{:.1}%", val), use_level(val, thresholds))
    }

    /// Not observable, no reason given: renders `—`.
    pub fn na(label: &str) -> Self {
        Self {
            label: label.to_string(),
            value: None,
            level: UseLevel::Unavailable,
        }
    }

    /// Not observable with a reason, e.g. `replay` or `not exposed`.
    pub fn na_note(label: &str, note: &str) -> Self {
        Self {
            label: label.to_string(),
            value: Some(format!("— ({})", note)),
            level: UseLevel::Unavailable,
        }
    }
}

/// PSI metric: unreadable on kernels without PSI, absent while replaying.
pub fn psi_cell(
    label: &str,
    val: f32,
    available: bool,
    replay: bool,
    thresholds: (f64, f64),
) -> UseCell {
    if replay {
        UseCell::na_note(label, "replay")
    } else if !available {
        UseCell::na(label)
    } else {
        UseCell::pct(label, val as f64, thresholds)
    }
}

/// The three USE rows of one resource. Saturation is the decision row, so it
/// keeps its cells longest when the terminal is narrow.
pub struct UseBand {
    pub util: Vec<UseCell>,
    pub sat: Vec<UseCell>,
    pub err: Vec<UseCell>,
}

impl UseBand {
    pub fn new(util: Vec<UseCell>, sat: Vec<UseCell>, err: Vec<UseCell>) -> Self {
        Self { util, sat, err }
    }

    /// Rows are always rendered in Utilization → Saturation → Errors order.
    /// The framed band adds one border row above and below the three rows.
    pub const HEIGHT: u16 = 5;

    /// Render the three rows, dropping the least important cells until they
    /// fit `width` columns.
    pub fn lines(&self, width: usize) -> Vec<Line<'static>> {
        let mut err = self.err.as_slice();
        let mut util = self.util.as_slice();
        let mut sat = self.sat.as_slice();

        while band_width(util, sat, err) > width {
            // Drop order: error detail, then utilization detail, saturation last.
            if !err.is_empty() {
                err = &err[..err.len() - 1];
            } else if !util.is_empty() {
                util = &util[..util.len() - 1];
            } else if !sat.is_empty() {
                sat = &sat[..sat.len() - 1];
            } else {
                break;
            }
        }

        [util, sat, err]
            .iter()
            .zip(USE_ROWS)
            .map(|(cells, (tag, color))| band_row(tag, color, cells))
            .collect()
    }
}

/// The three rows in render order, spelled out: single letters were unreadable.
const USE_ROWS: [(&str, Color); 3] = [
    ("Utilization", Color::Blue),
    ("Saturation", Color::Yellow),
    ("Errors", Color::LightRed),
];

/// Columns reserved for the row tag: the longest tag plus the space after it.
/// Every row is padded to this so its cells start at the same column.
fn use_tag_width() -> usize {
    USE_ROWS.iter().map(|(tag, _)| tag.len()).max().unwrap_or(0) + 1
}

/// Draw a framed USE band into `area` (needs `UseBand::HEIGHT` rows).
pub fn render_use_band(frame: &mut Frame, area: Rect, band: &UseBand) {
    let block = Block::default().borders(Borders::ALL).title(" USE ");
    let inner = block.inner(area);
    frame.render_widget(block, area);
    if inner.height == 0 || inner.width == 0 {
        return;
    }
    let lines = band.lines(inner.width as usize);
    frame.render_widget(Paragraph::new(lines), inner);
}

fn band_row(tag: &str, color: Color, cells: &[UseCell]) -> Line<'static> {
    let sep = Style::default().fg(Color::DarkGray);
    let mut spans = vec![Span::styled(
        format!("{:<width$}", tag, width = use_tag_width()),
        Style::default().fg(color).add_modifier(Modifier::BOLD),
    )];

    if cells.is_empty() {
        spans.push(Span::styled("—", sep));
        return Line::from(spans);
    }

    for (i, c) in cells.iter().enumerate() {
        if i > 0 {
            spans.push(Span::styled(" │ ", sep));
        }
        spans.push(Span::styled(
            format!("{} ", c.label),
            Style::default().fg(Color::DarkGray),
        ));
        let text = c.value.clone().unwrap_or_else(|| "—".to_string());
        spans.push(Span::styled(text, Style::default().fg(c.level.color())));
    }
    Line::from(spans)
}

fn band_width(util: &[UseCell], sat: &[UseCell], err: &[UseCell]) -> usize {
    // Row tag + cells + 3-char separators; the widest row wins.
    [util, sat, err]
        .iter()
        .map(|row| row_width(row))
        .max()
        .unwrap_or(0)
}

fn row_width(row: &[UseCell]) -> usize {
    let tag = use_tag_width();
    if row.is_empty() {
        return tag + 1;
    }
    let cells: usize = row
        .iter()
        .map(|c| c.label.len() + 1 + c.value.as_ref().map_or(1, |v| v.len()))
        .sum();
    tag + cells + 3 * row.len().saturating_sub(1)
}

/// Center a rect within another rect
pub fn centered_rect(percent_x: u16, percent_y: u16, r: Rect) -> Rect {
    use ratatui::layout::{Constraint, Direction, Layout};

    let popup_layout = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Percentage((100 - percent_y) / 2),
            Constraint::Percentage(percent_y),
            Constraint::Percentage((100 - percent_y) / 2),
        ])
        .split(r);

    Layout::default()
        .direction(Direction::Horizontal)
        .constraints([
            Constraint::Percentage((100 - percent_x) / 2),
            Constraint::Percentage(percent_x),
            Constraint::Percentage((100 - percent_x) / 2),
        ])
        .split(popup_layout[1])[1]
}

/// Draw the shared help popup: a centered, cleared, yellow-bordered panel.
///
/// Views keep their own `render_help_overlay` wrapper and only supply the
/// title and rows, so callers and keyboard handling stay unchanged.
pub fn draw_help_overlay(
    frame: &mut Frame<'_>,
    area: Rect,
    title: impl Into<Line<'static>>,
    rows: impl Into<Text<'static>>,
) {
    draw_help_overlay_sized(frame, area, title, rows, 60, 75);
}

/// Draw the shared help popup with explicit popup percentages.
///
/// Different views need different heights: the process-detail panel uses
/// 72/90, home uses 65/80, and the smaller monitors use 60/70 or 64/70.
pub fn draw_help_overlay_sized(
    frame: &mut Frame<'_>,
    area: Rect,
    title: impl Into<Line<'static>>,
    rows: impl Into<Text<'static>>,
    percent_x: u16,
    percent_y: u16,
) {
    let popup = centered_rect(percent_x, percent_y, area);
    frame.render_widget(Clear, popup);
    let block = Block::default()
        .borders(Borders::ALL)
        .title(title)
        .border_style(Style::default().fg(Color::Yellow));
    let inner = block.inner(popup);
    frame.render_widget(block, popup);
    frame.render_widget(Paragraph::new(rows), inner);
}

/// One-line tab bar for modules offering several list-level views,
/// mirroring the metric tabs of the CPU module so that the switch between
/// views is visible on screen instead of hidden behind a key.
pub fn render_view_tabs(
    frame: &mut Frame,
    area: Rect,
    block_title: &str,
    views: &[&str],
    selected: usize,
) {
    let titles: Vec<Line> = views
        .iter()
        .map(|v| Line::from(format!(" {} ", v)))
        .collect();
    let tabs = Tabs::new(titles)
        .block(Block::default().borders(Borders::ALL).title(block_title))
        .select(selected.min(views.len().saturating_sub(1)))
        .style(Style::default().fg(Color::Gray))
        .highlight_style(
            Style::default()
                .fg(Color::Yellow)
                .add_modifier(Modifier::BOLD),
        )
        .divider(Span::raw("│"));
    frame.render_widget(tabs, area);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_format_bytes() {
        assert_eq!(format_bytes(0), "0 B");
        assert_eq!(format_bytes(512), "512 B");
        assert_eq!(format_bytes(1024), "1.0 KB");
        assert_eq!(format_bytes(1024 * 1024), "1.0 MB");
        assert_eq!(format_bytes(1024 * 1024 * 1024), "1.0 GB");
        assert_eq!(format_bytes(1024 * 1024 * 1024 * 1024), "1.0 TB");
    }

    #[test]
    fn test_use_level() {
        assert_eq!(use_level(0.0, PSI_IO_FULL), UseLevel::Normal);
        assert_eq!(use_level(5.0, PSI_IO_FULL), UseLevel::Warn);
        assert_eq!(use_level(20.0, PSI_IO_FULL), UseLevel::Crit);
    }

    #[test]
    fn use_band_renders_a_border_and_three_rows() {
        use ratatui::{Terminal, backend::TestBackend};

        let band = UseBand::new(
            vec![UseCell::new("cpus", "4", UseLevel::Normal)],
            vec![UseCell::na("load")],
            vec![UseCell::na("freq")],
        );
        let area = Rect::new(0, 0, 70, UseBand::HEIGHT);
        let mut terminal = Terminal::new(TestBackend::new(70, UseBand::HEIGHT)).unwrap();
        terminal
            .draw(|frame| render_use_band(frame, area, &band))
            .unwrap();
        let buf = terminal.backend().buffer();
        let text = (0..70u16).map(|x| buf[(x, 0)].symbol()).collect::<String>();
        assert!(text.contains(" USE "), "{text}");
        assert!(text.starts_with('┌') && text.contains('┐'), "{text}");
        let body = (1..UseBand::HEIGHT - 1)
            .map(|y| (0..70u16).map(|x| buf[(x, y)].symbol()).collect::<String>())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(body.contains("Utilization"), "{body}");
        assert!(body.contains("Saturation"), "{body}");
        assert!(body.contains("Errors"), "{body}");
    }

    #[test]
    fn test_use_band_fits_width() {
        let band = UseBand::new(
            vec![UseCell::new("devs", "6", UseLevel::Normal)],
            vec![UseCell::pct("aqu-sz", 14.2, PSI_IO_FULL)],
            vec![UseCell::na("errors")],
        );
        // Narrow terminals must not push cells past the right edge.
        assert!(band_width(&band.util, &band.sat, &band.err) <= 60);
        assert_eq!(band.lines(20).len(), 3);
    }

    #[test]
    fn test_usage_color() {
        assert_eq!(usage_color(10.0), Color::Green);
        assert_eq!(usage_color(30.0), Color::LightGreen);
        assert_eq!(usage_color(60.0), Color::Yellow);
        assert_eq!(usage_color(85.0), Color::LightRed);
        assert_eq!(usage_color(95.0), Color::Red);
    }
}
