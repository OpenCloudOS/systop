// Latency distribution view — renders bio + runq histograms as sparklines
// with p50/p99/max annotations.

use ratatui::{
    Frame,
    layout::Rect,
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::{Block, Borders, Paragraph},
};

use super::hist::{HistSeries, format_latency_us};
use super::source::SourceState;

/// Color a p99 latency (microseconds) for block IO.
fn io_p99_color(us: u64) -> Color {
    if us >= 50_000 {
        Color::Red
    } else if us >= 10_000 {
        Color::Yellow
    } else {
        Color::Green
    }
}

/// Color a p99 latency (microseconds) for run queue.
fn runq_p99_color(us: u64) -> Color {
    if us >= 20_000 {
        Color::Red
    } else if us >= 5_000 {
        Color::Yellow
    } else {
        Color::Green
    }
}

pub struct LatViewData<'a> {
    pub bio_state: SourceState,
    pub runq_state: SourceState,
    pub bio: &'a [HistSeries],
    pub runq: &'a [HistSeries],
}

pub fn render_lat(frame: &mut Frame, area: Rect, data: &LatViewData) {
    let block = Block::default()
        .borders(Borders::ALL)
        .title(" Latency Distributions ── bio + runq ");
    let inner = block.inner(area);
    frame.render_widget(block, area);

    let mut lines: Vec<Line<'static>> = Vec::new();
    let hdr = Style::default()
        .fg(Color::Cyan)
        .add_modifier(Modifier::BOLD);
    let dim = Style::default().fg(Color::DarkGray);

    // Block IO section
    lines.push(Line::from(Span::styled(
        "── Block IO latency (by device) ──",
        hdr,
    )));
    match data.bio_state {
        SourceState::Active => {
            if data.bio.is_empty() {
                lines.push(Line::from(Span::styled("  (no IO in last interval)", dim)));
            } else {
                for s in data.bio {
                    push_hist_line(&mut lines, s, io_p99_color);
                }
            }
        }
        SourceState::Unavailable => {
            lines.push(Line::from(Span::styled(
                "  eBPF unavailable (need root/CAP_BPF)",
                Style::default().fg(Color::Red),
            )));
        }
        SourceState::Uninit => {}
    }

    lines.push(Line::from(""));

    // Run queue section
    lines.push(Line::from(Span::styled("── Run queue latency ──", hdr)));
    match data.runq_state {
        SourceState::Active => {
            if data.runq.is_empty() {
                lines.push(Line::from(Span::styled(
                    "  (no scheduling in last interval)",
                    dim,
                )));
            } else {
                for s in data.runq {
                    push_hist_line(&mut lines, s, runq_p99_color);
                }
            }
        }
        SourceState::Unavailable => {
            lines.push(Line::from(Span::styled(
                "  eBPF unavailable (need root/CAP_BPF)",
                Style::default().fg(Color::Red),
            )));
        }
        SourceState::Uninit => {}
    }

    lines.push(Line::from(""));
    lines.push(Line::from(Span::styled(
        " r:refresh  Esc:home  q:quit    buckets: log2 µs (left=fast, right=slow)",
        dim,
    )));

    frame.render_widget(Paragraph::new(lines), inner);
}

fn push_hist_line(lines: &mut Vec<Line<'static>>, s: &HistSeries, p99_color: fn(u64) -> Color) {
    let p50 = s.percentile_us(50.0);
    let p99 = s.percentile_us(99.0);
    let max = s.max_us();
    let count = s.count();
    let spark = s.sparkline();

    let label = format!("{:<14}", truncate(&s.label, 14));
    lines.push(Line::from(vec![
        Span::styled(format!("  {}", label), Style::default().fg(Color::White)),
        Span::styled("│", Style::default().fg(Color::DarkGray)),
        Span::styled(spark, Style::default().fg(Color::Cyan)),
        Span::styled("│ ", Style::default().fg(Color::DarkGray)),
        Span::styled(
            format!("p50={} ", format_latency_us(p50)),
            Style::default().fg(Color::Green),
        ),
        Span::styled(
            format!("p99={} ", format_latency_us(p99)),
            Style::default().fg(p99_color(p99)),
        ),
        Span::styled(
            format!("max={} ", format_latency_us(max)),
            Style::default().fg(Color::DarkGray),
        ),
        Span::styled(format!("({})", count), Style::default().fg(Color::DarkGray)),
    ]));
}

fn truncate(s: &str, max: usize) -> String {
    if s.chars().count() > max {
        s.chars().take(max).collect()
    } else {
        s.to_string()
    }
}
