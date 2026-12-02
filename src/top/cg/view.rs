// cgroup / container monitoring — view rendering
//
// Two views:
//   List   — one row per active cgroup/container (CPU%, throttle, RSS, pids, OOM)
//   Detail — selected cgroup's CPU/throttle/memory/pids + throttle sparkline

use ratatui::{
    Frame,
    layout::{Constraint, Direction, Layout, Rect},
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::{Block, Borders, Paragraph, Row, Table},
};

use crate::framework::widgets::format_bytes;

use super::collector::{CgSnapshot, CgroupSort, CgroupStat};

/// Which cgroup view is active.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CgView {
    List,
    Detail,
}

const SPARK_BARS: [char; 8] = ['▁', '▂', '▃', '▄', '▅', '▆', '▇', '█'];

/// Color a throttle percentage.
fn throttle_color(pct: f64) -> Color {
    if pct >= 10.0 {
        Color::Red
    } else if pct > 0.0 {
        Color::Yellow
    } else {
        Color::DarkGray
    }
}

/// Color a CPU percentage (relative to one core).
fn cpu_color(pct: f64) -> Color {
    if pct >= 100.0 {
        Color::Red
    } else if pct >= 50.0 {
        Color::Yellow
    } else {
        Color::Green
    }
}

pub fn render_cg(
    frame: &mut Frame,
    area: Rect,
    snap: &CgSnapshot,
    view: CgView,
    selected: usize,
    scroll: usize,
) {
    if !snap.available {
        let block = Block::default()
            .borders(Borders::ALL)
            .title(" Cgroups / Containers ");
        let inner = block.inner(area);
        frame.render_widget(block, area);
        frame.render_widget(
            Paragraph::new("cgroup hierarchy unavailable on this system"),
            inner,
        );
        return;
    }

    match view {
        CgView::List => render_list(frame, area, snap, selected, scroll),
        CgView::Detail => render_detail(frame, area, snap, selected),
    }
}

fn render_list(frame: &mut Frame, area: Rect, snap: &CgSnapshot, selected: usize, scroll: usize) {
    let title = format!(
        " Cgroups / Containers ── mode: {} ── {} active ── sort: {} ",
        snap.mode.label(),
        snap.cgroups.len(),
        snap.sort.label(),
    );
    let block = Block::default().borders(Borders::ALL).title(title);
    let inner = block.inner(area);
    frame.render_widget(block, area);

    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Min(3), Constraint::Length(1)])
        .split(inner);
    let table_area = chunks[0];
    let help_area = chunks[1];

    let header = Row::new(vec![
        "NAME", "RUNTIME", "PROC", "CPU%", "THrtl%", "RSS", "MEMmax", "PIDS", "OOM",
    ])
    .style(
        Style::default()
            .fg(Color::Cyan)
            .add_modifier(Modifier::BOLD),
    );

    let visible = table_area.height.saturating_sub(1) as usize;
    let rows: Vec<Row> = snap
        .cgroups
        .iter()
        .enumerate()
        .skip(scroll)
        .take(visible)
        .map(|(i, s)| cg_row(i, s, i == selected))
        .collect();

    let widths = [
        Constraint::Min(20),
        Constraint::Length(11),
        Constraint::Length(5),
        Constraint::Length(8),
        Constraint::Length(7),
        Constraint::Length(9),
        Constraint::Length(9),
        Constraint::Length(6),
        Constraint::Length(4),
    ];
    let table = Table::new(rows, widths).header(header);
    frame.render_widget(table, table_area);

    let help = Line::from(vec![Span::styled(
        " Tab/Enter:detail  s:sort  ↑↓:select  r:refresh  Esc:home  q:quit",
        Style::default().fg(Color::DarkGray),
    )]);
    frame.render_widget(Paragraph::new(help), help_area);
}

fn cg_row(_idx: usize, s: &CgroupStat, selected: bool) -> Row<'static> {
    let name = {
        let n = if s.path == "/" {
            "[root]".to_string()
        } else {
            s.container.display_name.clone()
        };
        if n.len() > 20 {
            format!("{}…", &n[..19])
        } else {
            n
        }
    };
    let runtime = s
        .container
        .runtime
        .map(|r| r.label())
        .unwrap_or("-")
        .to_string();

    let rss = format_bytes(s.mem_current_bytes);
    let memmax = match s.mem_max_bytes {
        Some(m) => format_bytes(m),
        None => "max".to_string(),
    };
    let pids = if let Some(max) = s.pids_max {
        format!("{}/{}", s.pids_current, max)
    } else {
        format!("{}", s.pids_current)
    };
    let oom = if s.mem_oom_kill > 0 {
        s.mem_oom_kill.to_string()
    } else {
        "0".to_string()
    };

    let oom_color = if s.mem_oom_kill > 0 {
        Color::Red
    } else {
        Color::DarkGray
    };
    let mem_color = match s.mem_ratio() {
        Some(r) if r >= 0.95 => Color::Red,
        Some(r) if r >= 0.80 => Color::Yellow,
        _ => Color::White,
    };

    let name_style = if selected {
        Style::default()
            .fg(Color::Black)
            .bg(Color::Cyan)
            .add_modifier(Modifier::BOLD)
    } else {
        Style::default().fg(Color::White)
    };

    Row::new(vec![
        Span::styled(name, name_style),
        Span::styled(runtime, Style::default().fg(Color::Blue)),
        Span::styled(
            format!("{}", s.proc_count),
            Style::default().fg(Color::White),
        ),
        Span::styled(
            format!("{:.1}", s.cpu_pct),
            Style::default().fg(cpu_color(s.cpu_pct)),
        ),
        Span::styled(
            format!("{:.1}", s.throttle_pct),
            Style::default().fg(throttle_color(s.throttle_pct)),
        ),
        Span::styled(rss, Style::default().fg(mem_color)),
        Span::styled(memmax, Style::default().fg(Color::DarkGray)),
        Span::styled(pids, Style::default().fg(Color::White)),
        Span::styled(oom, Style::default().fg(oom_color)),
    ])
}

fn render_detail(frame: &mut Frame, area: Rect, snap: &CgSnapshot, selected: usize) {
    let s = match snap.cgroups.get(selected) {
        Some(s) => s,
        None => {
            let block = Block::default()
                .borders(Borders::ALL)
                .title(" Cgroup Detail ");
            frame.render_widget(block, area);
            return;
        }
    };

    let title = format!(
        " Cgroup Detail ── {} ({}) ",
        s.container.display_name,
        s.container.runtime.map(|r| r.label()).unwrap_or("-"),
    );
    let block = Block::default().borders(Borders::ALL).title(title);
    let inner = block.inner(area);
    frame.render_widget(block, area);

    let mut lines: Vec<Line<'static>> = Vec::new();
    let sep = Style::default().fg(Color::DarkGray);
    let key = Style::default().fg(Color::Cyan);

    lines.push(Line::from(vec![
        Span::styled("Path:    ", sep),
        Span::styled(s.path.clone(), Style::default().fg(Color::White)),
    ]));

    // Container / QoS line (k8s pods carry a QoS class).
    if s.container.pod_uid.is_some() || s.container.qos_class.is_some() {
        let qos = s.container.qos_class.map(|q| q.label()).unwrap_or("-");
        let pod = s
            .container
            .pod_uid
            .clone()
            .unwrap_or_else(|| "-".to_string());
        lines.push(Line::from(vec![
            Span::styled("Pod:     ", key),
            Span::styled(
                format!("uid {}   qos {}", pod, qos),
                Style::default().fg(Color::White),
            ),
        ]));
    }

    // CPU line
    let quota_str = match (s.cpu_quota_us, s.cpu_period_us) {
        (Some(q), p) if p > 0 => format!("{}/{} ({:.2} core)", q, p, q as f64 / p as f64),
        _ => "unlimited".to_string(),
    };
    lines.push(Line::from(vec![
        Span::styled("CPU:     ", key),
        Span::styled(
            format!(
                "usage {:.1}%   quota {}   nr_periods {}",
                s.cpu_pct, quota_str, s.nr_periods
            ),
            Style::default().fg(Color::White),
        ),
    ]));

    // Throttle line
    lines.push(Line::from(vec![
        Span::styled("Throttle:", key),
        Span::styled(
            format!(
                " nr_throttled {}   {:.3}ms/interval   ",
                s.nr_throttled,
                s.throttled_delta_us as f64 / 1000.0
            ),
            Style::default().fg(Color::White),
        ),
        Span::styled(
            format!("{:.1}%", s.throttle_pct),
            Style::default().fg(throttle_color(s.throttle_pct)),
        ),
    ]));

    // Memory line
    let mem_str = match s.mem_max_bytes {
        Some(m) => format!(
            "{} / {} ({:.0}%)",
            format_bytes(s.mem_current_bytes),
            format_bytes(m),
            s.mem_ratio().unwrap_or(0.0) * 100.0
        ),
        None => format!("{} / max", format_bytes(s.mem_current_bytes)),
    };
    lines.push(Line::from(vec![
        Span::styled("Memory:  ", key),
        Span::styled(mem_str, Style::default().fg(Color::White)),
        Span::styled(
            format!("   oom_kill {}", s.mem_oom_kill),
            Style::default().fg(if s.mem_oom_kill > 0 {
                Color::Red
            } else {
                Color::DarkGray
            }),
        ),
    ]));

    // Pids line
    let pids_str = match s.pids_max {
        Some(m) => format!("{} / {}", s.pids_current, m),
        None => format!("{} / max", s.pids_current),
    };
    lines.push(Line::from(vec![
        Span::styled("Pids:    ", key),
        Span::styled(pids_str, Style::default().fg(Color::White)),
    ]));

    // Throttle sparkline
    lines.push(Line::from(""));
    lines.push(Line::from(vec![Span::styled(
        "Throttle history (throttled µs/interval, 60 ticks):",
        sep,
    )]));
    let spark = render_sparkline(snap.throttle_history.get(&s.path));
    lines.push(Line::from(vec![Span::styled(
        spark,
        Style::default().fg(Color::Yellow),
    )]));

    lines.push(Line::from(""));
    lines.push(Line::from(vec![Span::styled(
        "Esc/Tab/Backspace: back to list   q: quit",
        sep,
    )]));

    frame.render_widget(Paragraph::new(lines), inner);
}

/// Render a VecDeque of throttle values as a Unicode sparkline (log-scaled).
fn render_sparkline(hist: Option<&std::collections::VecDeque<u64>>) -> String {
    let hist = match hist {
        Some(h) if !h.is_empty() => h,
        _ => return "(no data yet)".to_string(),
    };
    let max = hist.iter().copied().max().unwrap_or(0);
    if max == 0 {
        return SPARK_BARS[0].to_string().repeat(hist.len());
    }
    let max_log = ((max + 1) as f64).ln();
    hist.iter()
        .map(|&v| {
            if v == 0 {
                SPARK_BARS[0]
            } else {
                let frac = ((v + 1) as f64).ln() / max_log;
                let idx = ((frac * (SPARK_BARS.len() - 1) as f64).round() as usize)
                    .min(SPARK_BARS.len() - 1);
                SPARK_BARS[idx]
            }
        })
        .collect()
}

/// Expose sort cycling for the module's key handler.
pub fn next_sort(cur: CgroupSort) -> CgroupSort {
    cur.next()
}
