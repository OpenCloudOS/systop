// NUMA monitoring - view rendering
//
// Three views:
// 1. Overview: topology + per-node memory + NUMA access stats
// 2. Hugepages: per-node hugepage distribution
// 3. Processes: top-N process NUMA memory distribution

use ratatui::{
    Frame,
    layout::{Constraint, Direction, Layout, Rect},
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::{Block, Borders, Cell, Paragraph, Row, Table},
};

use super::background::NumaSnapshot;
use crate::framework::widgets::{format_bytes, render_view_tabs, usage_color};

/// View mode for NUMA module
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NumaView {
    Overview,
    Hugepages,
    Processes,
}

impl NumaView {
    pub fn label(&self) -> &str {
        match self {
            NumaView::Overview => "Overview",
            NumaView::Hugepages => "Hugepages",
            NumaView::Processes => "Processes",
        }
    }

    pub fn next(&self) -> Self {
        match self {
            NumaView::Overview => NumaView::Hugepages,
            NumaView::Hugepages => NumaView::Processes,
            NumaView::Processes => NumaView::Overview,
        }
    }

    /// Index into the shared view tab bar.
    pub fn index(&self) -> usize {
        match self {
            NumaView::Overview => 0,
            NumaView::Hugepages => 1,
            NumaView::Processes => 2,
        }
    }

    pub fn all() -> &'static [NumaView] {
        &[NumaView::Overview, NumaView::Hugepages, NumaView::Processes]
    }
}

/// Render the NUMA module
pub fn render_numa(
    frame: &mut Frame,
    area: Rect,
    snap: &NumaSnapshot,
    view: NumaView,
    selected_proc: usize,
    proc_scroll: usize,
    show_help: bool,
) {
    // 3 lines for the tab bar + at least 3 lines of content.
    if area.height < 6 || area.width < 40 {
        let msg = Paragraph::new("Terminal too small for NUMA view")
            .style(Style::default().fg(Color::Red));
        frame.render_widget(msg, area);
        return;
    }

    // Same 3-line bordered tab bar as the IRQ / MSR / IO / Network modules.
    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(3), // Tab bar
            Constraint::Min(3),    // Content
        ])
        .split(area);

    render_header(frame, chunks[0], snap, view);

    match view {
        NumaView::Overview => render_overview(frame, chunks[1], snap),
        NumaView::Hugepages => render_hugepages(frame, chunks[1], snap),
        NumaView::Processes => {
            render_processes(frame, chunks[1], snap, selected_proc, proc_scroll);
        }
    }

    if show_help {
        render_help_overlay(frame, area);
    }
}

fn render_header(frame: &mut Frame, area: Rect, snap: &NumaSnapshot, view: NumaView) {
    if area.height < 3 {
        return;
    }

    // The summary used to share the tab row; keep it in the block title so
    // the tab bar itself matches the other modules exactly.
    let title = format!(
        " NUMA Monitor │ {} nodes, {} source, local {:.0}% ",
        snap.topology.num_nodes,
        snap.bw_source.label(),
        snap.summary.local_pct,
    );
    let labels: Vec<&str> = NumaView::all().iter().map(NumaView::label).collect();
    render_view_tabs(frame, area, &title, &labels, view.index());
}

// ============================================================================
// Overview view
// ============================================================================

fn render_overview(frame: &mut Frame, area: Rect, snap: &NumaSnapshot) {
    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(topology_height(snap)), // Topology info
            Constraint::Length(node_mem_height(snap)), // Node memory table
            Constraint::Min(3),                        // NUMA access stats
        ])
        .split(area);

    render_topology(frame, chunks[0], snap);
    render_node_memory(frame, chunks[1], snap);
    render_numa_stats(frame, chunks[2], snap);
}

fn topology_height(snap: &NumaSnapshot) -> u16 {
    // 2 for border + 1 for node info + 1 for distance header + num_nodes rows
    let dm_rows = snap.topology.distance_matrix.len();
    (3 + dm_rows).min(12) as u16
}

fn node_mem_height(snap: &NumaSnapshot) -> u16 {
    (3 + snap.node_mem.len()).min(20) as u16
}

fn render_topology(frame: &mut Frame, area: Rect, snap: &NumaSnapshot) {
    let topo = &snap.topology;
    let mut lines: Vec<Line> = Vec::new();

    // Node -> CPUs mapping
    for (nid, cpus) in &topo.node_cpus {
        let cpu_str = if cpus.len() > 16 {
            format!(
                "{}-{} ({} CPUs)",
                cpus.first().unwrap_or(&0),
                cpus.last().unwrap_or(&0),
                cpus.len()
            )
        } else {
            cpus.iter()
                .map(|c| c.to_string())
                .collect::<Vec<_>>()
                .join(",")
        };
        lines.push(Line::from(vec![
            Span::styled(
                format!("  Node {}: ", nid),
                Style::default()
                    .fg(Color::Cyan)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(cpu_str, Style::default().fg(Color::White)),
        ]));
    }

    // Distance matrix
    if !topo.distance_matrix.is_empty() && topo.distance_matrix.len() > 1 {
        lines.push(Line::from(""));
        let header_spans: Vec<Span> = std::iter::once(Span::styled(
            "  Distance  ",
            Style::default()
                .fg(Color::Yellow)
                .add_modifier(Modifier::BOLD),
        ))
        .chain(
            (0..topo.num_nodes)
                .map(|n| Span::styled(format!(" N{:<3}", n), Style::default().fg(Color::Yellow))),
        )
        .collect();
        lines.push(Line::from(header_spans));

        for (i, row) in topo.distance_matrix.iter().enumerate() {
            let mut spans = vec![Span::styled(
                format!("  Node {:<5}", i),
                Style::default().fg(Color::Cyan),
            )];
            for &d in row {
                let color = if d <= 10 {
                    Color::Green
                } else if d <= 20 {
                    Color::Yellow
                } else {
                    Color::Red
                };
                spans.push(Span::styled(
                    format!(" {:<3}", d),
                    Style::default().fg(color),
                ));
            }
            lines.push(Line::from(spans));
        }
    }

    let block = Block::default()
        .borders(Borders::ALL)
        .title(" NUMA Topology ")
        .border_style(Style::default().fg(Color::DarkGray));
    let para = Paragraph::new(lines).block(block);
    frame.render_widget(para, area);
}

fn render_node_memory(frame: &mut Frame, area: Rect, snap: &NumaSnapshot) {
    let header = Row::new(vec![
        Cell::from("Node").style(
            Style::default()
                .fg(Color::Yellow)
                .add_modifier(Modifier::BOLD),
        ),
        Cell::from("Total").style(
            Style::default()
                .fg(Color::Yellow)
                .add_modifier(Modifier::BOLD),
        ),
        Cell::from("Used").style(
            Style::default()
                .fg(Color::Yellow)
                .add_modifier(Modifier::BOLD),
        ),
        Cell::from("Free").style(
            Style::default()
                .fg(Color::Yellow)
                .add_modifier(Modifier::BOLD),
        ),
        Cell::from("Active").style(
            Style::default()
                .fg(Color::Yellow)
                .add_modifier(Modifier::BOLD),
        ),
        Cell::from("Inactive").style(
            Style::default()
                .fg(Color::Yellow)
                .add_modifier(Modifier::BOLD),
        ),
        Cell::from("Slab").style(
            Style::default()
                .fg(Color::Yellow)
                .add_modifier(Modifier::BOLD),
        ),
        Cell::from("Dirty").style(
            Style::default()
                .fg(Color::Yellow)
                .add_modifier(Modifier::BOLD),
        ),
        Cell::from("Usage").style(
            Style::default()
                .fg(Color::Yellow)
                .add_modifier(Modifier::BOLD),
        ),
    ])
    .height(1);

    let rows: Vec<Row> = snap
        .node_mem
        .iter()
        .map(|nm| {
            let pct = nm.usage_pct();
            let color = usage_color(pct);
            let bar_len = 10;
            let filled = ((pct / 100.0) * bar_len as f64).round() as usize;
            let bar = format!(
                "{}{} {:.0}%",
                "█".repeat(filled.min(bar_len)),
                "░".repeat(bar_len.saturating_sub(filled)),
                pct
            );
            Row::new(vec![
                Cell::from(format!("N{}", nm.node_id)).style(Style::default().fg(Color::Cyan)),
                Cell::from(format_bytes(nm.mem_total_kb * 1024)),
                Cell::from(format_bytes(nm.mem_used_kb * 1024)),
                Cell::from(format_bytes(nm.mem_free_kb * 1024)),
                Cell::from(format_bytes(nm.active_kb * 1024)),
                Cell::from(format_bytes(nm.inactive_kb * 1024)),
                Cell::from(format_bytes(nm.slab_kb * 1024)),
                Cell::from(format_bytes(nm.dirty_kb * 1024)),
                Cell::from(bar).style(Style::default().fg(color)),
            ])
        })
        .collect();

    let widths = [
        Constraint::Length(5),
        Constraint::Length(10),
        Constraint::Length(10),
        Constraint::Length(10),
        Constraint::Length(10),
        Constraint::Length(10),
        Constraint::Length(10),
        Constraint::Length(10),
        Constraint::Length(18),
    ];

    let table = Table::new(rows, widths).header(header).block(
        Block::default()
            .borders(Borders::ALL)
            .title(" Node Memory ")
            .border_style(Style::default().fg(Color::DarkGray)),
    );
    frame.render_widget(table, area);
}

fn render_numa_stats(frame: &mut Frame, area: Rect, snap: &NumaSnapshot) {
    let header = Row::new(vec![
        Cell::from("Node").style(
            Style::default()
                .fg(Color::Yellow)
                .add_modifier(Modifier::BOLD),
        ),
        Cell::from("Hit/s").style(
            Style::default()
                .fg(Color::Yellow)
                .add_modifier(Modifier::BOLD),
        ),
        Cell::from("Miss/s").style(
            Style::default()
                .fg(Color::Yellow)
                .add_modifier(Modifier::BOLD),
        ),
        Cell::from("Foreign/s").style(
            Style::default()
                .fg(Color::Yellow)
                .add_modifier(Modifier::BOLD),
        ),
        Cell::from("Local/s").style(
            Style::default()
                .fg(Color::Yellow)
                .add_modifier(Modifier::BOLD),
        ),
        Cell::from("Other/s").style(
            Style::default()
                .fg(Color::Yellow)
                .add_modifier(Modifier::BOLD),
        ),
        Cell::from("Local%").style(
            Style::default()
                .fg(Color::Yellow)
                .add_modifier(Modifier::BOLD),
        ),
    ])
    .height(1);

    let rows: Vec<Row> = snap
        .node_rates
        .iter()
        .map(|nr| {
            let local_color = if nr.local_pct >= 95.0 {
                Color::Green
            } else if nr.local_pct >= 80.0 {
                Color::Yellow
            } else {
                Color::Red
            };
            Row::new(vec![
                Cell::from(format!("N{}", nr.node_id)).style(Style::default().fg(Color::Cyan)),
                Cell::from(format_rate(nr.hit_per_sec)),
                Cell::from(format_rate(nr.miss_per_sec)).style(Style::default().fg(
                    if nr.miss_per_sec > 0.0 {
                        Color::Red
                    } else {
                        Color::White
                    },
                )),
                Cell::from(format_rate(nr.foreign_per_sec)),
                Cell::from(format_rate(nr.local_per_sec)),
                Cell::from(format_rate(nr.other_per_sec)).style(Style::default().fg(
                    if nr.other_per_sec > 0.0 {
                        Color::Yellow
                    } else {
                        Color::White
                    },
                )),
                Cell::from(format!("{:.1}%", nr.local_pct)).style(Style::default().fg(local_color)),
            ])
        })
        .collect();

    let widths = [
        Constraint::Length(5),
        Constraint::Length(12),
        Constraint::Length(12),
        Constraint::Length(12),
        Constraint::Length(12),
        Constraint::Length(12),
        Constraint::Length(10),
    ];

    let title = format!(" NUMA Access Statistics ({}) ", snap.bw_source.label());
    let table = Table::new(rows, widths).header(header).block(
        Block::default()
            .borders(Borders::ALL)
            .title(title)
            .border_style(Style::default().fg(Color::DarkGray)),
    );
    frame.render_widget(table, area);
}

// ============================================================================
// Hugepages view
// ============================================================================

fn render_hugepages(frame: &mut Frame, area: Rect, snap: &NumaSnapshot) {
    // Collect all unique hugepage sizes
    let mut all_sizes: Vec<u64> = Vec::new();
    for node_hps in &snap.node_hugepages {
        for hp in node_hps {
            if !all_sizes.contains(&hp.size_kb) {
                all_sizes.push(hp.size_kb);
            }
        }
    }
    all_sizes.sort();

    if all_sizes.is_empty() {
        let msg = Paragraph::new("  No hugepages configured on this system")
            .style(Style::default().fg(Color::DarkGray))
            .block(Block::default().borders(Borders::ALL).title(" Hugepages "));
        frame.render_widget(msg, area);
        return;
    }

    // Split area for each hugepage size
    let num_sizes = all_sizes.len();
    let constraints: Vec<Constraint> = (0..num_sizes).map(|_| Constraint::Min(5)).collect();
    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints(constraints)
        .split(area);

    for (i, &size_kb) in all_sizes.iter().enumerate() {
        let size_str = if size_kb >= 1048576 {
            format!("{}GB", size_kb / 1048576)
        } else if size_kb >= 1024 {
            format!("{}MB", size_kb / 1024)
        } else {
            format!("{}KB", size_kb)
        };

        let header = Row::new(vec![
            Cell::from("Node").style(
                Style::default()
                    .fg(Color::Yellow)
                    .add_modifier(Modifier::BOLD),
            ),
            Cell::from("Total").style(
                Style::default()
                    .fg(Color::Yellow)
                    .add_modifier(Modifier::BOLD),
            ),
            Cell::from("Used").style(
                Style::default()
                    .fg(Color::Yellow)
                    .add_modifier(Modifier::BOLD),
            ),
            Cell::from("Free").style(
                Style::default()
                    .fg(Color::Yellow)
                    .add_modifier(Modifier::BOLD),
            ),
            Cell::from("Surplus").style(
                Style::default()
                    .fg(Color::Yellow)
                    .add_modifier(Modifier::BOLD),
            ),
            Cell::from("Usage").style(
                Style::default()
                    .fg(Color::Yellow)
                    .add_modifier(Modifier::BOLD),
            ),
        ])
        .height(1);

        let mut rows: Vec<Row> = Vec::new();
        let mut total_total: u64 = 0;
        let mut total_used: u64 = 0;
        let mut total_free: u64 = 0;

        for node_hps in &snap.node_hugepages {
            for hp in node_hps {
                if hp.size_kb != size_kb {
                    continue;
                }
                let pct = hp.usage_pct();
                let color = usage_color(pct);
                let bar_len = 15;
                let filled = ((pct / 100.0) * bar_len as f64).round() as usize;
                let bar = format!(
                    "{}{} {:.0}%",
                    "█".repeat(filled.min(bar_len)),
                    "░".repeat(bar_len.saturating_sub(filled)),
                    pct
                );
                rows.push(Row::new(vec![
                    Cell::from(format!("N{}", hp.node_id)).style(Style::default().fg(Color::Cyan)),
                    Cell::from(format!("{}", hp.total)),
                    Cell::from(format!("{}", hp.used())),
                    Cell::from(format!("{}", hp.free)),
                    Cell::from(format!("{}", hp.surplus)),
                    Cell::from(bar).style(Style::default().fg(color)),
                ]));
                total_total += hp.total;
                total_used += hp.used();
                total_free += hp.free;
            }
        }

        // Summary row
        if snap.topology.num_nodes > 1 && !rows.is_empty() {
            let total_pct = if total_total > 0 {
                total_used as f64 / total_total as f64 * 100.0
            } else {
                0.0
            };
            rows.push(Row::new(vec![
                Cell::from("Sum").style(
                    Style::default()
                        .fg(Color::White)
                        .add_modifier(Modifier::BOLD),
                ),
                Cell::from(format!("{}", total_total))
                    .style(Style::default().add_modifier(Modifier::BOLD)),
                Cell::from(format!("{}", total_used))
                    .style(Style::default().add_modifier(Modifier::BOLD)),
                Cell::from(format!("{}", total_free))
                    .style(Style::default().add_modifier(Modifier::BOLD)),
                Cell::from(""),
                Cell::from(format!("{:.0}%", total_pct)).style(
                    Style::default()
                        .fg(usage_color(total_pct))
                        .add_modifier(Modifier::BOLD),
                ),
            ]));
        }

        let widths = [
            Constraint::Length(5),
            Constraint::Length(10),
            Constraint::Length(10),
            Constraint::Length(10),
            Constraint::Length(10),
            Constraint::Length(22),
        ];

        let table = Table::new(rows, widths).header(header).block(
            Block::default()
                .borders(Borders::ALL)
                .title(format!(" Hugepages {} ", size_str))
                .border_style(Style::default().fg(Color::DarkGray)),
        );
        frame.render_widget(table, chunks[i]);
    }
}

// ============================================================================
// Processes view
// ============================================================================

fn render_processes(
    frame: &mut Frame,
    area: Rect,
    snap: &NumaSnapshot,
    selected: usize,
    scroll: usize,
) {
    let num_nodes = snap.topology.num_nodes;

    // Build dynamic header with N0/N1/N2... columns
    let mut header_cells = vec![
        Cell::from("PID").style(
            Style::default()
                .fg(Color::Yellow)
                .add_modifier(Modifier::BOLD),
        ),
        Cell::from("COMMAND").style(
            Style::default()
                .fg(Color::Yellow)
                .add_modifier(Modifier::BOLD),
        ),
        Cell::from("RSS").style(
            Style::default()
                .fg(Color::Yellow)
                .add_modifier(Modifier::BOLD),
        ),
        Cell::from("Policy").style(
            Style::default()
                .fg(Color::Yellow)
                .add_modifier(Modifier::BOLD),
        ),
    ];
    for i in 0..num_nodes {
        header_cells.push(
            Cell::from(format!("N{}", i)).style(
                Style::default()
                    .fg(Color::Yellow)
                    .add_modifier(Modifier::BOLD),
            ),
        );
    }
    header_cells.push(
        Cell::from("Local%").style(
            Style::default()
                .fg(Color::Yellow)
                .add_modifier(Modifier::BOLD),
        ),
    );
    let header = Row::new(header_cells).height(1);

    // Visible rows based on scroll
    let visible_height = area.height.saturating_sub(4) as usize; // borders + header + title
    let procs = &snap.proc_numa;
    let total = procs.len();
    let start = scroll.min(total.saturating_sub(1));
    let end = (start + visible_height).min(total);

    let rows: Vec<Row> = procs[start..end]
        .iter()
        .enumerate()
        .map(|(i, p)| {
            let row_idx = start + i;
            let is_selected = row_idx == selected;
            let style = if is_selected {
                Style::default().bg(Color::DarkGray).fg(Color::White)
            } else {
                Style::default()
            };

            let mut cells = vec![
                Cell::from(format!("{}", p.pid)),
                Cell::from(truncate_str(&p.comm, 16)),
                Cell::from(format_bytes(p.rss_kb * 1024)),
                Cell::from(p.policy.clone()),
            ];

            // Per-node pages (show as percentage of total)
            for nid in 0..num_nodes {
                let pages = p
                    .node_pages
                    .iter()
                    .find(|(n, _)| *n == nid)
                    .map(|(_, pg)| *pg)
                    .unwrap_or(0);
                let pct = if p.total_pages > 0 {
                    pages as f64 / p.total_pages as f64 * 100.0
                } else {
                    0.0
                };
                let color = if pct >= 50.0 {
                    Color::Green
                } else if pct > 0.0 {
                    Color::Yellow
                } else {
                    Color::DarkGray
                };
                cells.push(Cell::from(format!("{:.0}%", pct)).style(Style::default().fg(color)));
            }

            // Local%
            let local_color = if p.local_ratio >= 95.0 {
                Color::Green
            } else if p.local_ratio >= 80.0 {
                Color::Yellow
            } else {
                Color::Red
            };
            cells.push(
                Cell::from(format!("{:.0}%", p.local_ratio))
                    .style(Style::default().fg(local_color)),
            );

            Row::new(cells).style(style)
        })
        .collect();

    // Dynamic widths
    let mut widths = vec![
        Constraint::Length(8),  // PID
        Constraint::Length(18), // COMMAND
        Constraint::Length(10), // RSS
        Constraint::Length(10), // Policy
    ];
    for _ in 0..num_nodes {
        widths.push(Constraint::Length(8)); // N0, N1, ...
    }
    widths.push(Constraint::Length(8)); // Local%

    let title = format!(
        " Process NUMA Distribution (top {} by RSS, scroll {}/{}) ",
        snap.top_n,
        start + 1,
        total
    );
    let table = Table::new(rows, widths).header(header).block(
        Block::default()
            .borders(Borders::ALL)
            .title(title)
            .border_style(Style::default().fg(Color::DarkGray)),
    );
    frame.render_widget(table, area);
}

// ============================================================================
// Help overlay
// ============================================================================

fn render_help_overlay(frame: &mut Frame, area: Rect) {
    let ks = Style::default().fg(Color::Yellow);
    let ds = Style::default().fg(Color::White);
    let hs = Style::default()
        .fg(Color::Cyan)
        .add_modifier(Modifier::BOLD);

    let lines = vec![
        Line::from(""),
        Line::from(vec![Span::styled("  Shortcuts:", hs)]),
        Line::from(vec![
            Span::styled("  Tab         ", ks),
            Span::styled("Cycle views (Overview → Hugepages → Processes)", ds),
        ]),
        Line::from(vec![
            Span::styled("  1/2/3       ", ks),
            Span::styled("Jump to Overview / Hugepages / Processes view", ds),
        ]),
        Line::from(vec![
            Span::styled("  ↑↓/j/k     ", ks),
            Span::styled("Select process (in Processes view)", ds),
        ]),
        Line::from(vec![
            Span::styled("  PgUp/PgDn   ", ks),
            Span::styled("Fast scroll (10 lines)", ds),
        ]),
        Line::from(vec![
            Span::styled("  Home/End    ", ks),
            Span::styled("Jump to first/last process", ds),
        ]),
        Line::from(vec![
            Span::styled("  r           ", ks),
            Span::styled("Refresh data", ds),
        ]),
        Line::from(vec![
            Span::styled("  h           ", ks),
            Span::styled("Toggle this help", ds),
        ]),
        Line::from(vec![
            Span::styled("  Esc         ", ks),
            Span::styled("Back to homepage", ds),
        ]),
        Line::from(vec![
            Span::styled("  q           ", ks),
            Span::styled("Quit", ds),
        ]),
        Line::from(""),
        Line::from(vec![Span::styled("  Overview - Node Memory:", hs)]),
        Line::from(vec![
            Span::styled("  Total       ", ks),
            Span::styled("Total physical memory on the node", ds),
        ]),
        Line::from(vec![
            Span::styled("  Used        ", ks),
            Span::styled("Memory in active use (Total - Free - Buffers)", ds),
        ]),
        Line::from(vec![
            Span::styled("  Active      ", ks),
            Span::styled("Recently accessed pages (not easily reclaimable)", ds),
        ]),
        Line::from(vec![
            Span::styled("  Inactive    ", ks),
            Span::styled("Pages not recently used (candidates for reclaim)", ds),
        ]),
        Line::from(vec![
            Span::styled("  Slab        ", ks),
            Span::styled("Kernel slab allocator memory", ds),
        ]),
        Line::from(vec![
            Span::styled("  Dirty       ", ks),
            Span::styled("Pages waiting to be written to disk", ds),
        ]),
        Line::from(""),
        Line::from(vec![Span::styled("  NUMA Access Statistics:", hs)]),
        Line::from(vec![
            Span::styled("  Hit/s       ", ks),
            Span::styled("Allocations satisfied from the requested node", ds),
        ]),
        Line::from(vec![
            Span::styled("  Miss/s      ", ks),
            Span::styled("Allocations NOT from requested node (cross-node)", ds),
        ]),
        Line::from(vec![
            Span::styled("  Foreign/s   ", ks),
            Span::styled("Allocations on this node by other nodes' requests", ds),
        ]),
        Line::from(vec![
            Span::styled("  Local/s     ", ks),
            Span::styled("Allocations by CPUs local to this node", ds),
        ]),
        Line::from(vec![
            Span::styled("  Other/s     ", ks),
            Span::styled("Allocations by CPUs remote to this node", ds),
        ]),
        Line::from(vec![
            Span::styled("  Local%      ", ks),
            Span::styled("Locality ratio: higher is better (>95% ideal)", ds),
        ]),
        Line::from(""),
        Line::from(vec![Span::styled("  Processes:", hs)]),
        Line::from(vec![
            Span::styled("  N0/N1/...   ", ks),
            Span::styled("% of RSS pages on each NUMA node", ds),
        ]),
        Line::from(vec![
            Span::styled("  Local%      ", ks),
            Span::styled("Pages on the process's preferred NUMA node", ds),
        ]),
        Line::from(vec![
            Span::styled("  Policy      ", ks),
            Span::styled("NUMA memory policy (default/bind/interleave)", ds),
        ]),
        Line::from(""),
    ];
    crate::framework::widgets::draw_help_overlay_sized(
        frame,
        area,
        " Help - NUMA Monitor ",
        lines,
        62,
        75,
    );
}

// ============================================================================
// Helpers
// ============================================================================

fn format_rate(value: f64) -> String {
    if value >= 1_000_000.0 {
        format!("{:.1}M", value / 1_000_000.0)
    } else if value >= 1_000.0 {
        format!("{:.1}K", value / 1_000.0)
    } else {
        format!("{:.0}", value)
    }
}

fn truncate_str(s: &str, max_len: usize) -> String {
    if s.len() <= max_len {
        s.to_string()
    } else {
        format!("{}…", &s[..max_len - 1])
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::top::numa::collector::{
        BandwidthSource, NodeMemInfo, NodeNumaRate, NumaSummary, NumaTopology,
    };
    use ratatui::{Terminal, backend::TestBackend, buffer::Buffer};

    fn snapshot() -> NumaSnapshot {
        NumaSnapshot {
            topology: NumaTopology {
                num_nodes: 2,
                node_cpus: vec![(0, vec![0, 1]), (1, vec![2, 3])],
                distance_matrix: vec![vec![10, 21], vec![21, 10]],
            },
            node_mem: vec![NodeMemInfo::default(), NodeMemInfo::default()],
            node_rates: vec![NodeNumaRate::default(), NodeNumaRate::default()],
            node_hugepages: vec![vec![], vec![]],
            proc_numa: vec![],
            summary: NumaSummary {
                local_pct: 87.0,
                ..Default::default()
            },
            bw_source: BandwidthSource::Numastat,
            top_n: 10,
        }
    }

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

    fn render(view: NumaView) -> (Buffer, Rect) {
        let (w, h) = (120u16, 40u16);
        let area = Rect::new(0, 0, w, h);
        let mut terminal = Terminal::new(TestBackend::new(w, h)).unwrap();
        terminal
            .draw(|f| render_numa(f, area, &snapshot(), view, 0, 0, false))
            .unwrap();
        (terminal.backend().buffer().clone(), area)
    }

    #[test]
    fn view_tabs_match_the_shared_bordered_style() {
        let (buf, area) = render(NumaView::Overview);
        let text = text_of(&buf, area);
        let header = text.lines().take(3).collect::<Vec<_>>().join("\n");

        // Same box + divider as IRQ / MSR / IO / Network.
        assert!(header.contains('┌'), "missing top border: {header}");
        assert!(header.contains('└'), "missing bottom border: {header}");
        assert!(header.contains('│'), "missing column divider: {header}");
        for label in NumaView::all().iter().map(NumaView::label) {
            assert!(header.contains(label), "missing tab {label}: {header}");
        }
        // The old bracketed cyan tabs must be gone.
        assert!(!text.contains("[Overview]"), "legacy tab style remains");

        // The summary is preserved in the block title.
        assert!(
            compact(&header).contains("2nodes,numastatsource,local87%"),
            "summary missing from title: {header}"
        );
    }

    fn compact(s: &str) -> String {
        s.chars().filter(|c| !c.is_whitespace()).collect()
    }

    #[test]
    fn selected_tab_is_highlighted_like_other_modules() {
        for view in NumaView::all() {
            let (buf, area) = render(*view);
            // Reconstruct the yellow + bold run: it must spell the selected
            // tab's label, and must not include any other tab label.
            let mut highlighted = String::new();
            for y in 0..3 {
                for x in 0..area.width {
                    let cell = &buf[(x, y)];
                    if cell.fg == Color::Yellow && cell.modifier.contains(Modifier::BOLD) {
                        highlighted.push_str(cell.symbol());
                    }
                }
            }
            let marked = compact(&highlighted);
            assert_eq!(
                marked,
                compact(view.label()),
                "wrong tab highlighted for {view:?}: {marked:?}"
            );
        }
    }

    #[test]
    fn index_matches_the_tab_order() {
        let expected: Vec<&str> = NumaView::all().iter().map(NumaView::label).collect();
        assert_eq!(expected, vec!["Overview", "Hugepages", "Processes"]);
        for (i, v) in NumaView::all().iter().enumerate() {
            assert_eq!(v.index(), i);
        }
    }

    #[test]
    fn tiny_terminal_still_renders_without_panic() {
        let (w, h) = (30u16, 4u16);
        let area = Rect::new(0, 0, w, h);
        let mut terminal = Terminal::new(TestBackend::new(w, h)).unwrap();
        terminal
            .draw(|f| render_numa(f, area, &snapshot(), NumaView::Overview, 0, 0, false))
            .unwrap();
        let text = text_of(terminal.backend().buffer(), area);
        assert!(text.contains("Terminal too small"));
    }
}
