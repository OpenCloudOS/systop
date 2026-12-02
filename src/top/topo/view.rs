// CPU topology - view rendering
//
// Renders the static hardware-topology tree (Socket -> NUMA -> Die -> CCX ->
// Core -> Thread) as an indented box-drawing tree, annotates each node with its
// caches, and optionally overlays live per-CPU utilization as a heat colour.

use ratatui::{
    Frame,
    layout::{Constraint, Direction, Layout, Rect},
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::{Block, Borders, Paragraph},
};

use super::background::TopoSnapshot;
use super::collector::{TopoLevel, TopoNode};
use crate::collector::sysfs::{CacheKind, CpuCacheInfo};
use crate::framework::widgets::usage_color;

/// Colour used for a level's label.
fn level_color(level: TopoLevel) -> Color {
    match level {
        TopoLevel::Socket => Color::Yellow,
        TopoLevel::Numa => Color::Magenta,
        TopoLevel::Die => Color::Cyan,
        TopoLevel::Ccx => Color::Green,
        TopoLevel::Core => Color::Blue,
        TopoLevel::Thread => Color::Gray,
    }
}

/// Format a cache size given in KiB as a compact human string.
fn format_size_kb(kb: u64) -> String {
    if kb >= 1024 && kb.is_multiple_of(1024) {
        format!("{}M", kb / 1024)
    } else if kb >= 1024 {
        format!("{:.1}M", kb as f64 / 1024.0)
    } else {
        format!("{}K", kb)
    }
}

/// One-line summary of a cache: e.g. "L1d 32K", "L3 16M/8cpu".
fn cache_label(c: &CpuCacheInfo) -> String {
    let kind = match c.kind {
        CacheKind::Data | CacheKind::Instruction => c.kind.suffix(),
        _ => "",
    };
    let shared = c.shared_cpus.len();
    if c.level >= 3 && shared > 1 {
        format!(
            "L{}{} {}/{}cpu",
            c.level,
            kind,
            format_size_kb(c.size_kb),
            shared
        )
    } else {
        format!("L{}{} {}", c.level, kind, format_size_kb(c.size_kb))
    }
}

/// Append the display line for `node` and recurse into its children.
fn push_node_lines(
    node: &TopoNode,
    depth: usize,
    snap: &TopoSnapshot,
    show_util: bool,
    lines: &mut Vec<Line<'static>>,
) {
    let indent = "  ".repeat(depth);
    let mut spans: Vec<Span> = Vec::new();

    spans.push(Span::raw(indent));
    spans.push(Span::styled(
        node.label.clone(),
        Style::default()
            .fg(level_color(node.level))
            .add_modifier(Modifier::BOLD),
    ));

    // Caches attached to this node's sharing domain.
    if !node.caches.is_empty() {
        let cache_str = node
            .caches
            .iter()
            .map(cache_label)
            .collect::<Vec<_>>()
            .join(" ");
        spans.push(Span::styled(
            format!("  [{}]", cache_str),
            Style::default().fg(Color::DarkGray),
        ));
    }

    // Live utilization overlay.
    if show_util {
        let util = snap.avg_util(&node.cpus);
        let is_leaf = node.children.is_empty();
        let tag = if is_leaf { "" } else { "avg " };
        spans.push(Span::styled(
            format!("  {}{:.1}%", tag, util),
            Style::default()
                .fg(usage_color(util))
                .add_modifier(Modifier::BOLD),
        ));
    }

    lines.push(Line::from(spans));

    for child in &node.children {
        push_node_lines(child, depth + 1, snap, show_util, lines);
    }
}

/// Render the whole topology view.
pub fn render_topo(
    frame: &mut Frame,
    area: Rect,
    snap: &TopoSnapshot,
    scroll: usize,
    show_util: bool,
    show_help: bool,
) {
    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(3), // Overview bar
            Constraint::Min(3),    // Tree
        ])
        .split(area);

    render_overview(frame, chunks[0], snap, show_util);
    render_tree(frame, chunks[1], snap, scroll, show_util);

    if show_help {
        render_help_overlay(frame, area);
    }
}

fn render_overview(frame: &mut Frame, area: Rect, snap: &TopoSnapshot, show_util: bool) {
    let s = &snap.tree.summary;
    let mut spans = vec![
        Span::styled(
            format!(" {} Sockets ", s.sockets),
            Style::default()
                .fg(Color::Yellow)
                .add_modifier(Modifier::BOLD),
        ),
        Span::styled("│ ", Style::default().fg(Color::DarkGray)),
        Span::styled(
            format!("{} NUMA ", s.numa_nodes),
            Style::default().fg(Color::Magenta),
        ),
        Span::styled("│ ", Style::default().fg(Color::DarkGray)),
        Span::styled(
            format!("{} Dies ", s.dies),
            Style::default().fg(Color::Cyan),
        ),
        Span::styled("│ ", Style::default().fg(Color::DarkGray)),
        Span::styled(format!("{} CCX ", s.ccx), Style::default().fg(Color::Green)),
        Span::styled("│ ", Style::default().fg(Color::DarkGray)),
        Span::styled(
            format!("{} Cores ", s.cores),
            Style::default().fg(Color::Blue),
        ),
        Span::styled("│ ", Style::default().fg(Color::DarkGray)),
        Span::styled(
            format!("{} CPUs ", s.threads),
            Style::default().fg(Color::Gray),
        ),
        Span::styled("│ ", Style::default().fg(Color::DarkGray)),
        Span::styled(
            if show_util {
                "mode: live"
            } else {
                "mode: static"
            },
            Style::default().fg(Color::White),
        ),
    ];
    if show_util {
        let avg = if snap.usages.is_empty() {
            0.0
        } else {
            snap.usages.iter().map(|u| u.total).sum::<f64>() / snap.usages.len() as f64
        };
        spans.push(Span::styled(
            format!(" ({:.1}% avg)", avg),
            Style::default().fg(usage_color(avg)),
        ));
    }

    let widget = Paragraph::new(Line::from(spans)).block(
        Block::default()
            .borders(Borders::ALL)
            .title(" CPU Topology "),
    );
    frame.render_widget(widget, area);
}

fn render_tree(frame: &mut Frame, area: Rect, snap: &TopoSnapshot, scroll: usize, show_util: bool) {
    let mut lines: Vec<Line> = Vec::new();
    for root in &snap.tree.roots {
        push_node_lines(root, 0, snap, show_util, &mut lines);
    }

    let block = Block::default()
        .borders(Borders::ALL)
        .title(" Socket → NUMA → Die → CCX → Core → Thread ");
    let inner_h = block.inner(area).height as usize;

    let total = lines.len();
    let max_scroll = total.saturating_sub(inner_h);
    let start = scroll.min(max_scroll);
    let end = (start + inner_h).min(total);
    let visible: Vec<Line> = lines[start..end].to_vec();

    frame.render_widget(Paragraph::new(visible).block(block), area);
}

fn render_help_overlay(frame: &mut Frame, area: Rect) {
    let ks = Style::default().fg(Color::Yellow);
    let ds = Style::default().fg(Color::White);
    let hs = Style::default()
        .fg(Color::Cyan)
        .add_modifier(Modifier::BOLD);

    let lines = vec![
        Line::from(""),
        Line::from(vec![Span::styled("  Keys:", hs)]),
        Line::from(vec![
            Span::styled("  t          ", ks),
            Span::styled("Toggle static / live-utilization overlay", ds),
        ]),
        Line::from(vec![
            Span::styled("  ↑/↓ j/k    ", ks),
            Span::styled("Scroll the tree", ds),
        ]),
        Line::from(vec![
            Span::styled("  PgUp/PgDn  ", ks),
            Span::styled("Scroll a page", ds),
        ]),
        Line::from(vec![
            Span::styled("  Esc        ", ks),
            Span::styled("Back to homepage", ds),
        ]),
        Line::from(vec![
            Span::styled("  q          ", ks),
            Span::styled("Quit", ds),
        ]),
        Line::from(""),
        Line::from(vec![Span::styled("  Levels:", hs)]),
        Line::from(vec![
            Span::styled("  Socket     ", ks),
            Span::styled("Physical package (physical_package_id)", ds),
        ]),
        Line::from(vec![
            Span::styled("  NUMA       ", ks),
            Span::styled("NUMA node", ds),
        ]),
        Line::from(vec![
            Span::styled("  Die        ", ks),
            Span::styled("die_id (≈ CCD when the kernel exposes it)", ds),
        ]),
        Line::from(vec![
            Span::styled("  CCX        ", ks),
            Span::styled("L3 cache sharing domain (derived)", ds),
        ]),
        Line::from(vec![
            Span::styled("  Core       ", ks),
            Span::styled("Physical core (may host SMT threads)", ds),
        ]),
        Line::from(vec![
            Span::styled("  CPU        ", ks),
            Span::styled("Logical CPU / hardware thread", ds),
        ]),
        Line::from(""),
        Line::from(vec![Span::styled(
            "  Levels that do not subdivide this machine are hidden.",
            ds,
        )]),
        Line::from(vec![Span::styled(
            "  Cache in [..] is shared by that node's CPU set.",
            ds,
        )]),
    ];
    crate::framework::widgets::draw_help_overlay_sized(
        frame,
        area,
        " Help - CPU Topology ",
        lines,
        64,
        70,
    );
}
