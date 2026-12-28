// Network monitoring - view rendering
//
// Provides:
// - Interface overview with bandwidth + packet rates + sparkline
// - Interface detail view with full counters
// - TCP/UDP protocol statistics panel
// - Socket statistics panel
// - Softnet: per-CPU receive path (backlog, squeeze, RPS, ksoftirqd, NAPI)

use ratatui::{
    Frame,
    layout::{Constraint, Direction, Layout, Rect},
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::{Block, Borders, Cell, Paragraph, Row, Table},
};

use super::collector::{InterfaceType, NetInterface, NetSnapshot};
use super::qdisc::{QdiscInfo, handle_str};
use super::softnet::{FindingLevel, SoftnetCpu, SoftnetStats};
use crate::framework::keymap;
use crate::framework::widgets::{
    SparklineHistory, UseBand, UseCell, UseLevel, format_bytes, format_count, format_rate,
    render_use_band, sparkline_str, use_level,
};

// ============================================================================
// View mode & state
// ============================================================================

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NetViewMode {
    Overview,
    InterfaceDetail,
    ProtocolStats,
    Softnet,
}

impl NetViewMode {
    /// Tab order of the list-level views.
    pub fn next_tab(self) -> Self {
        match self {
            NetViewMode::Overview => NetViewMode::ProtocolStats,
            NetViewMode::ProtocolStats => NetViewMode::Softnet,
            _ => NetViewMode::Overview,
        }
    }

    pub fn prev_tab(self) -> Self {
        match self {
            NetViewMode::Overview => NetViewMode::Softnet,
            NetViewMode::Softnet => NetViewMode::ProtocolStats,
            _ => NetViewMode::Overview,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SoftnetSort {
    Processed,
    Dropped,
    Squeeze,
    SoftirqPct,
    Cpu,
}

impl SoftnetSort {
    pub fn next(self) -> Self {
        match self {
            SoftnetSort::Processed => SoftnetSort::Dropped,
            SoftnetSort::Dropped => SoftnetSort::Squeeze,
            SoftnetSort::Squeeze => SoftnetSort::SoftirqPct,
            SoftnetSort::SoftirqPct => SoftnetSort::Cpu,
            SoftnetSort::Cpu => SoftnetSort::Processed,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            SoftnetSort::Processed => "proc/s",
            SoftnetSort::Dropped => "drop/s",
            SoftnetSort::Squeeze => "squeeze/s",
            SoftnetSort::SoftirqPct => "si%",
            SoftnetSort::Cpu => "CPU",
        }
    }
}

/// Per-CPU rows in display order.
pub fn sorted_softnet(stats: &SoftnetStats, sort: SoftnetSort) -> Vec<&SoftnetCpu> {
    let mut rows: Vec<&SoftnetCpu> = stats.per_cpu.iter().collect();
    let key = |c: &SoftnetCpu| match sort {
        SoftnetSort::Processed => c.processed,
        SoftnetSort::Dropped => c.dropped,
        SoftnetSort::Squeeze => c.time_squeeze,
        SoftnetSort::SoftirqPct => c.si_pct.unwrap_or(-1.0),
        SoftnetSort::Cpu => 0.0,
    };
    rows.sort_by(|a, b| key(b).total_cmp(&key(a)).then(a.cpu.cmp(&b.cpu)));
    rows
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NetSortBy {
    Name,
    RxRate,
    TxRate,
}

impl NetSortBy {
    pub fn next(&self) -> Self {
        match self {
            NetSortBy::Name => NetSortBy::RxRate,
            NetSortBy::RxRate => NetSortBy::TxRate,
            NetSortBy::TxRate => NetSortBy::Name,
        }
    }

    pub fn label(&self) -> &str {
        match self {
            NetSortBy::Name => "Name",
            NetSortBy::RxRate => "RX Rate",
            NetSortBy::TxRate => "TX Rate",
        }
    }
}

/// Zero rates render as a dash so an idle counter never looks busy.
fn rate_cell(label: &str, v: f64, thresholds: (f64, f64)) -> UseCell {
    if v <= 0.0 {
        UseCell::na(label)
    } else {
        UseCell::new(label, format!("{:.1}/s", v), use_level(v, thresholds))
    }
}

/// USE band for the network: throughput measured against link speed is
/// utilization, retransmits / backlog drops / timeouts are saturation, and
/// interface or protocol errors are errors.
fn use_band(snap: &NetSnapshot) -> UseBand {
    // Busiest interface relative to its link speed; virtual devices and
    // loopback report no speed, so they cannot contribute.
    let link_pct = snap
        .interfaces
        .iter()
        .filter(|i| i.speed_mbps > 0)
        .map(|i| {
            let bits = (i.rates.rx_bytes_per_sec + i.rates.tx_bytes_per_sec) * 8.0;
            bits / (i.speed_mbps as f64 * 1_000_000.0) * 100.0
        })
        .fold(0.0, f64::max);

    let mut util = vec![
        UseCell::new(
            "ifaces",
            snap.interfaces.len().to_string(),
            UseLevel::Normal,
        ),
        UseCell::new(
            "rx",
            format!(
                "{} {:.0}Kpps",
                format_rate(snap.total_rx_bytes_per_sec),
                snap.total_rx_pkts_per_sec / 1000.0
            ),
            UseLevel::Normal,
        ),
        UseCell::new(
            "tx",
            format!(
                "{} {:.0}Kpps",
                format_rate(snap.total_tx_bytes_per_sec),
                snap.total_tx_pkts_per_sec / 1000.0
            ),
            UseLevel::Normal,
        ),
    ];
    if link_pct > 0.0 {
        util.push(UseCell::pct("link", link_pct, (50.0, 80.0)));
    }

    let tcp = &snap.tcp_stats;
    let ext = &snap.tcp_ext_stats;
    let ss = &snap.sock_stats;
    let mut sat = vec![
        rate_cell("retrans", tcp.retrans_rate, (10.0, 100.0)),
        rate_cell("listen-drop", ext.listen_drops_rate, (0.01, 1.0)),
        rate_cell("timeout", ext.tcp_timeouts_rate, (0.01, 10.0)),
        UseCell::new(
            "orphan",
            ss.tcp_orphan.to_string(),
            use_level(ss.tcp_orphan as f64, (100.0, 1000.0)),
        ),
        UseCell::new(
            "tw",
            ss.tcp_tw.to_string(),
            use_level(ss.tcp_tw as f64, (1000.0, 10000.0)),
        ),
    ];

    let err_rate: f64 = snap
        .interfaces
        .iter()
        .map(|i| i.rates.rx_errors_per_sec + i.rates.tx_errors_per_sec)
        .sum();
    let drop_rate: f64 = snap
        .interfaces
        .iter()
        .map(|i| i.rates.rx_dropped_per_sec + i.rates.tx_dropped_per_sec)
        .sum();
    let sn = &snap.softnet;
    if sn.available {
        sat.insert(
            0,
            rate_cell("squeeze", sn.total.time_squeeze, (0.01, 100.0)),
        );
    }
    let mut err = vec![
        rate_cell("err", err_rate, (0.01, 1.0)),
        rate_cell("drop", drop_rate, (0.01, 10.0)),
        rate_cell("tcp-inerr", tcp.in_errs_rate, (0.01, 1.0)),
        rate_cell("udp-inerr", snap.udp_stats.in_errors_rate, (0.01, 1.0)),
    ];
    if sn.available {
        err.insert(0, rate_cell("backlog-drop", sn.total.dropped, (0.01, 1.0)));
    }

    UseBand::new(util, sat, err)
}

pub struct NetView {
    pub mode: NetViewMode,
    pub selected_row: usize,
    pub sort_by: NetSortBy,
    pub show_help: bool,
    pub show_virtual: bool, // Whether to show virtual interfaces
    pub detail_iface_name: Option<String>,
    pub detail_scroll: usize,
    #[allow(dead_code)] // Reserved for future use
    pub scroll_offset: usize,
    pub softnet_sort: SoftnetSort,
    pub softnet_scroll: usize,
}

impl Default for NetView {
    fn default() -> Self {
        Self::new()
    }
}

impl NetView {
    pub fn new() -> Self {
        Self {
            mode: NetViewMode::Overview,
            selected_row: 0,
            sort_by: NetSortBy::RxRate,
            show_help: false,
            show_virtual: true,
            detail_iface_name: None,
            detail_scroll: 0,
            scroll_offset: 0,
            softnet_sort: SoftnetSort::Processed,
            softnet_scroll: 0,
        }
    }

    // ========================================================================
    // Main render dispatch
    // ========================================================================

    pub fn render(&self, frame: &mut Frame, area: Rect, snap: &NetSnapshot) {
        // Tab bar on the two list-level views; the interface detail is a
        // drill-down and keeps the full area.
        let area = match self.mode {
            NetViewMode::Overview | NetViewMode::ProtocolStats | NetViewMode::Softnet => {
                let chunks = Layout::default()
                    .direction(Direction::Vertical)
                    .constraints([Constraint::Length(3), Constraint::Min(0)])
                    .split(area);
                let selected = match self.mode {
                    NetViewMode::ProtocolStats => 1,
                    NetViewMode::Softnet => 2,
                    _ => 0,
                };
                crate::framework::widgets::render_view_tabs(
                    frame,
                    chunks[0],
                    " Network ",
                    &["Overview", "Protocols", "Softnet"],
                    selected,
                );
                chunks[1]
            }
            NetViewMode::InterfaceDetail => area,
        };

        match self.mode {
            NetViewMode::Overview => self.render_overview(frame, area, snap),
            NetViewMode::InterfaceDetail => self.render_detail(frame, area, snap),
            NetViewMode::ProtocolStats => self.render_protocol(frame, area, snap),
            NetViewMode::Softnet => self.render_softnet(frame, area, &snap.softnet),
        }

        if self.show_help {
            self.render_help_overlay(frame, area);
        }
    }

    // ========================================================================
    // Overview mode
    // ========================================================================

    fn selected_interface_style() -> Style {
        Style::default()
            .bg(Color::Blue)
            .fg(Color::White)
            .add_modifier(Modifier::BOLD)
    }

    fn render_overview(&self, frame: &mut Frame, area: Rect, snap: &NetSnapshot) {
        let chunks = Layout::default()
            .direction(Direction::Vertical)
            .constraints([
                Constraint::Length(UseBand::HEIGHT), // USE band
                Constraint::Min(5),                  // Interface table
            ])
            .split(area);

        render_use_band(frame, chunks[0], &use_band(snap));
        self.render_interface_table(frame, chunks[1], snap);
    }

    fn render_interface_table(&self, frame: &mut Frame, area: Rect, snap: &NetSnapshot) {
        let header_cells = [
            "Interface",
            "Type",
            "State",
            "Speed",
            "RX Rate",
            "RX pps",
            "TX Rate",
            "TX pps",
            "RX Err",
            "TX Err",
            "RX Drop",
            "TX Drop",
            "Sparkline",
        ]
        .iter()
        .map(|h| {
            Cell::from(*h).style(
                Style::default()
                    .fg(Color::Cyan)
                    .add_modifier(Modifier::BOLD),
            )
        });

        let header = Row::new(header_cells).height(1);

        let visible_ifaces: Vec<&NetInterface> = if self.show_virtual {
            snap.interfaces.iter().collect()
        } else {
            snap.interfaces
                .iter()
                .filter(|i| {
                    matches!(
                        i.iface_type,
                        InterfaceType::Physical | InterfaceType::Bond | InterfaceType::Loopback
                    )
                })
                .collect()
        };

        let rows: Vec<Row> = visible_ifaces
            .iter()
            .enumerate()
            .map(|(idx, iface)| {
                let selected = idx == self.selected_row;
                let row_style = if selected {
                    Self::selected_interface_style()
                } else {
                    Style::default().fg(Color::White)
                };
                let cell_style = |fg: Color| {
                    if selected {
                        Self::selected_interface_style()
                    } else {
                        Style::default().fg(fg)
                    }
                };

                let state_color = match iface.oper_state.as_str() {
                    "up" => Color::Green,
                    "down" => Color::Red,
                    _ => Color::DarkGray,
                };

                let speed_str = if iface.speed_mbps > 0 {
                    if iface.speed_mbps >= 1000 {
                        format!("{}G", iface.speed_mbps / 1000)
                    } else {
                        format!("{}M", iface.speed_mbps)
                    }
                } else {
                    "-".to_string()
                };

                let type_color = match iface.iface_type {
                    InterfaceType::Physical => Color::Green,
                    InterfaceType::Loopback => Color::DarkGray,
                    InterfaceType::Bridge => Color::Magenta,
                    InterfaceType::Bond => Color::Cyan,
                    _ => Color::Yellow,
                };

                // Build sparkline string from recent history (last 16 points)
                let history: Vec<f64> = iface.rx_history.iter().copied().collect();
                let spark = sparkline_str(&history, 16, 1.0);

                let err_style = |v: f64| -> Style {
                    if selected {
                        Self::selected_interface_style()
                    } else if v > 0.0 {
                        Style::default().fg(Color::Red)
                    } else {
                        row_style
                    }
                };

                Row::new(vec![
                    Cell::from(iface.name.clone()).style(row_style),
                    Cell::from(iface.iface_type.label()).style(cell_style(type_color)),
                    Cell::from(iface.oper_state.clone()).style(cell_style(state_color)),
                    Cell::from(speed_str).style(row_style),
                    Cell::from(format_rate(iface.rates.rx_bytes_per_sec))
                        .style(cell_style(rate_color(iface.rates.rx_bytes_per_sec))),
                    Cell::from(format!("{:.0}", iface.rates.rx_packets_per_sec)).style(row_style),
                    Cell::from(format_rate(iface.rates.tx_bytes_per_sec))
                        .style(cell_style(rate_color(iface.rates.tx_bytes_per_sec))),
                    Cell::from(format!("{:.0}", iface.rates.tx_packets_per_sec)).style(row_style),
                    Cell::from(format!("{:.0}", iface.rates.rx_errors_per_sec))
                        .style(err_style(iface.rates.rx_errors_per_sec)),
                    Cell::from(format!("{:.0}", iface.rates.tx_errors_per_sec))
                        .style(err_style(iface.rates.tx_errors_per_sec)),
                    Cell::from(format!("{:.0}", iface.rates.rx_dropped_per_sec))
                        .style(err_style(iface.rates.rx_dropped_per_sec)),
                    Cell::from(format!("{:.0}", iface.rates.tx_dropped_per_sec))
                        .style(err_style(iface.rates.tx_dropped_per_sec)),
                    Cell::from(spark).style(cell_style(Color::Cyan)),
                ])
                .style(if selected {
                    Self::selected_interface_style()
                } else {
                    Style::default()
                })
            })
            .collect();

        let widths = [
            Constraint::Length(12), // Interface
            Constraint::Length(5),  // Type
            Constraint::Length(7),  // State
            Constraint::Length(6),  // Speed
            Constraint::Length(10), // RX Rate
            Constraint::Length(8),  // RX pps
            Constraint::Length(10), // TX Rate
            Constraint::Length(8),  // TX pps
            Constraint::Length(6),  // RX Err
            Constraint::Length(6),  // TX Err
            Constraint::Length(7),  // RX Drop
            Constraint::Length(7),  // TX Drop
            Constraint::Min(8),     // Sparkline
        ];

        let table = Table::new(rows, widths)
            .header(header)
            .block(
                Block::default()
                    .title(format!(
                        " Interfaces (sort: {}) [Tab: sort, v: toggle virtual] ",
                        self.sort_by.label()
                    ))
                    .borders(Borders::ALL)
                    .border_style(Style::default().fg(Color::DarkGray)),
            )
            .row_highlight_style(Style::default().fg(Color::Yellow));

        frame.render_widget(table, area);
    }

    // ========================================================================
    // Interface detail mode
    // ========================================================================

    fn render_detail(&self, frame: &mut Frame, area: Rect, snap: &NetSnapshot) {
        let iface = match &self.detail_iface_name {
            Some(name) => snap.interfaces.iter().find(|i| &i.name == name),
            None => None,
        };
        let iface = match iface {
            Some(i) => i,
            None => {
                let msg = Paragraph::new("Interface not found. Press Esc to go back.")
                    .style(Style::default().fg(Color::Red));
                frame.render_widget(msg, area);
                return;
            }
        };

        let chunks = Layout::default()
            .direction(Direction::Vertical)
            .constraints([
                Constraint::Length(5),  // Header info
                Constraint::Length(3),  // Sparkline RX
                Constraint::Length(3),  // Sparkline TX
                Constraint::Length(11), // Counter table: border + header + 8 rows
                Constraint::Min(0),     // Qdisc
            ])
            .split(area);

        // Header
        {
            let block = Block::default()
                .title(format!(" {} - Detail ", iface.name))
                .borders(Borders::ALL)
                .border_style(Style::default().fg(Color::Cyan));
            let inner = block.inner(chunks[0]);
            frame.render_widget(block, chunks[0]);

            let speed_str = if iface.speed_mbps > 0 {
                if iface.speed_mbps >= 1000 {
                    format!("{} Gbps", iface.speed_mbps / 1000)
                } else {
                    format!("{} Mbps", iface.speed_mbps)
                }
            } else {
                "N/A".to_string()
            };

            let lines = vec![
                Line::from(vec![
                    Span::styled("  Type: ", Style::default().fg(Color::DarkGray)),
                    Span::styled(iface.iface_type.label(), Style::default().fg(Color::White)),
                    Span::styled("  State: ", Style::default().fg(Color::DarkGray)),
                    Span::styled(
                        &iface.oper_state,
                        Style::default().fg(if iface.oper_state == "up" {
                            Color::Green
                        } else {
                            Color::Red
                        }),
                    ),
                    Span::styled("  Speed: ", Style::default().fg(Color::DarkGray)),
                    Span::styled(speed_str, Style::default().fg(Color::White)),
                ]),
                Line::from(vec![
                    Span::styled("  RX: ", Style::default().fg(Color::Green)),
                    Span::styled(
                        format!(
                            "{}/s ({:.0} pps)  Total: {}",
                            format_rate(iface.rates.rx_bytes_per_sec),
                            iface.rates.rx_packets_per_sec,
                            format_bytes(iface.counters.rx_bytes),
                        ),
                        Style::default().fg(Color::White),
                    ),
                    Span::styled("  TX: ", Style::default().fg(Color::Blue)),
                    Span::styled(
                        format!(
                            "{}/s ({:.0} pps)  Total: {}",
                            format_rate(iface.rates.tx_bytes_per_sec),
                            iface.rates.tx_packets_per_sec,
                            format_bytes(iface.counters.tx_bytes),
                        ),
                        Style::default().fg(Color::White),
                    ),
                ]),
            ];
            frame.render_widget(Paragraph::new(lines), inner);
        }

        // RX Sparkline
        {
            let block = Block::default()
                .title(" RX Bandwidth ")
                .borders(Borders::ALL)
                .border_style(Style::default().fg(Color::Green));
            let inner = block.inner(chunks[1]);
            frame.render_widget(block, chunks[1]);

            let data: Vec<f64> = iface.rx_history.iter().copied().collect();
            let spark = SparklineHistory::new(&data).style(Style::default().fg(Color::Green));
            frame.render_widget(spark, inner);
        }

        // TX Sparkline
        {
            let block = Block::default()
                .title(" TX Bandwidth ")
                .borders(Borders::ALL)
                .border_style(Style::default().fg(Color::Blue));
            let inner = block.inner(chunks[2]);
            frame.render_widget(block, chunks[2]);

            let data: Vec<f64> = iface.tx_history.iter().copied().collect();
            let spark = SparklineHistory::new(&data).style(Style::default().fg(Color::Blue));
            frame.render_widget(spark, inner);
        }

        // Counter table
        {
            let block = Block::default()
                .title(" Counters ")
                .borders(Borders::ALL)
                .border_style(Style::default().fg(Color::DarkGray));
            let inner = block.inner(chunks[3]);
            frame.render_widget(block, chunks[3]);

            let ct = &iface.counters;
            let rows = vec![
                counter_row("Bytes", ct.rx_bytes, ct.tx_bytes),
                counter_row("Packets", ct.rx_packets, ct.tx_packets),
                counter_row("Errors", ct.rx_errors, ct.tx_errors),
                counter_row("Dropped", ct.rx_dropped, ct.tx_dropped),
                counter_row("FIFO Errors", ct.rx_fifo, ct.tx_fifo),
                counter_row("Frame/Carrier", ct.rx_frame, ct.tx_carrier),
                counter_row("Compressed", ct.rx_compressed, ct.tx_compressed),
                counter_row("Multicast/Colls", ct.rx_multicast, ct.tx_colls),
            ];

            let widths = [
                Constraint::Length(18),
                Constraint::Length(18),
                Constraint::Length(18),
            ];
            let header = Row::new(vec![
                Cell::from("Counter").style(
                    Style::default()
                        .fg(Color::Cyan)
                        .add_modifier(Modifier::BOLD),
                ),
                Cell::from("RX").style(
                    Style::default()
                        .fg(Color::Green)
                        .add_modifier(Modifier::BOLD),
                ),
                Cell::from("TX").style(
                    Style::default()
                        .fg(Color::Blue)
                        .add_modifier(Modifier::BOLD),
                ),
            ]);

            let table = Table::new(rows, widths).header(header);
            frame.render_widget(table, inner);
        }

        // Qdisc
        {
            let qs = &snap.qdisc;
            let block = Block::default()
                .title(format!(" Qdisc of {} [j/k: scroll] ", iface.name))
                .borders(Borders::ALL)
                .border_style(Style::default().fg(Color::DarkGray));
            let inner = block.inner(chunks[4]);
            frame.render_widget(block, chunks[4]);

            let mut lines: Vec<Line> = Vec::new();
            if qs.dev != iface.name {
                lines.push(Line::from(Span::styled(
                    "  qdisc data unavailable (live-only; waiting or replay)",
                    Style::default().fg(Color::DarkGray),
                )));
            } else if let Some(e) = &qs.error {
                lines.push(Line::from(Span::styled(
                    format!("  qdisc dump failed: {e}"),
                    Style::default().fg(Color::Red),
                )));
            } else if qs.qdiscs.is_empty() {
                lines.push(Line::from(Span::styled(
                    "  no qdisc reported",
                    Style::default().fg(Color::DarkGray),
                )));
            } else {
                for q in &qs.qdiscs {
                    lines.push(qdisc_line(q));
                }
            }
            let h = inner.height as usize;
            let scroll = self.detail_scroll.min(lines.len().saturating_sub(h));
            let visible: Vec<Line> = lines.into_iter().skip(scroll).take(h).collect();
            frame.render_widget(Paragraph::new(visible), inner);
        }
    }

    // ========================================================================
    // Protocol stats mode
    // ========================================================================

    fn render_protocol(&self, frame: &mut Frame, area: Rect, snap: &NetSnapshot) {
        let chunks = Layout::default()
            .direction(Direction::Vertical)
            .constraints([
                Constraint::Length(12), // TCP stats
                Constraint::Length(8),  // UDP stats
                Constraint::Length(8),  // TcpExt stats
                Constraint::Min(5),     // Socket stats
            ])
            .split(area);

        // TCP panel
        {
            let block = Block::default()
                .title(" TCP Statistics ")
                .borders(Borders::ALL)
                .border_style(Style::default().fg(Color::Cyan));
            let inner = block.inner(chunks[0]);
            frame.render_widget(block, chunks[0]);

            let tcp = &snap.tcp_stats;
            let retrans_color = if tcp.retrans_rate > 100.0 {
                Color::Red
            } else if tcp.retrans_rate > 10.0 {
                Color::Yellow
            } else {
                Color::Green
            };

            let lines = vec![
                kv_line(&[
                    ("CurrEstab", format!("{}", tcp.curr_estab), Color::White),
                    (
                        "ActiveOpens",
                        format!("{:.0}/s", tcp.active_opens_rate),
                        Color::Green,
                    ),
                    (
                        "PassiveOpens",
                        format!("{:.0}/s", tcp.passive_opens_rate),
                        Color::Green,
                    ),
                    (
                        "AttemptFails",
                        format!("{}", tcp.attempt_fails),
                        Color::Yellow,
                    ),
                ]),
                kv_line(&[
                    ("InSegs", format!("{:.0}/s", tcp.in_segs_rate), Color::White),
                    (
                        "OutSegs",
                        format!("{:.0}/s", tcp.out_segs_rate),
                        Color::White,
                    ),
                    (
                        "RetransSegs",
                        format!("{:.0}/s", tcp.retrans_rate),
                        retrans_color,
                    ),
                    (
                        "EstabResets",
                        format!("{}", tcp.estab_resets),
                        Color::Yellow,
                    ),
                ]),
                kv_line(&[
                    (
                        "InErrs",
                        format!("{:.0}/s", tcp.in_errs_rate),
                        if tcp.in_errs_rate > 0.0 {
                            Color::Red
                        } else {
                            Color::White
                        },
                    ),
                    (
                        "OutRsts",
                        format!("{:.0}/s", tcp.out_rsts_rate),
                        Color::White,
                    ),
                    ("", "".to_string(), Color::White),
                    ("", "".to_string(), Color::White),
                ]),
                Line::from(vec![
                    Span::styled("  Cumulative: ", Style::default().fg(Color::DarkGray)),
                    Span::styled(
                        format!(
                            "InSegs={} OutSegs={} Retrans={} InErrs={} OutRsts={}",
                            format_count(tcp.in_segs),
                            format_count(tcp.out_segs),
                            format_count(tcp.retrans_segs),
                            format_count(tcp.in_errs),
                            format_count(tcp.out_rsts),
                        ),
                        Style::default().fg(Color::DarkGray),
                    ),
                ]),
            ];
            frame.render_widget(Paragraph::new(lines), inner);
        }

        // UDP panel
        {
            let block = Block::default()
                .title(" UDP Statistics ")
                .borders(Borders::ALL)
                .border_style(Style::default().fg(Color::Cyan));
            let inner = block.inner(chunks[1]);
            frame.render_widget(block, chunks[1]);

            let udp = &snap.udp_stats;
            let lines = vec![
                kv_line(&[
                    ("InDatagrams", format!("{:.0}/s", udp.in_rate), Color::White),
                    (
                        "OutDatagrams",
                        format!("{:.0}/s", udp.out_rate),
                        Color::White,
                    ),
                    (
                        "InErrors",
                        format!("{:.0}/s", udp.in_errors_rate),
                        if udp.in_errors_rate > 0.0 {
                            Color::Red
                        } else {
                            Color::White
                        },
                    ),
                    ("NoPorts", format!("{}", udp.no_ports), Color::DarkGray),
                ]),
                kv_line(&[
                    (
                        "RcvbufErrors",
                        format!("{}", udp.rcvbuf_errors),
                        if udp.rcvbuf_errors > 0 {
                            Color::Red
                        } else {
                            Color::White
                        },
                    ),
                    (
                        "SndbufErrors",
                        format!("{}", udp.sndbuf_errors),
                        if udp.sndbuf_errors > 0 {
                            Color::Red
                        } else {
                            Color::White
                        },
                    ),
                    ("", "".to_string(), Color::White),
                    ("", "".to_string(), Color::White),
                ]),
            ];
            frame.render_widget(Paragraph::new(lines), inner);
        }

        // TcpExt panel
        {
            let block = Block::default()
                .title(" TCP Extended ")
                .borders(Borders::ALL)
                .border_style(Style::default().fg(Color::Cyan));
            let inner = block.inner(chunks[2]);
            frame.render_widget(block, chunks[2]);

            let ext = &snap.tcp_ext_stats;
            let lines = vec![
                kv_line(&[
                    (
                        "ListenOverflows",
                        format!("{:.0}/s", ext.listen_overflows_rate),
                        if ext.listen_overflows_rate > 0.0 {
                            Color::Red
                        } else {
                            Color::White
                        },
                    ),
                    (
                        "ListenDrops",
                        format!("{:.0}/s", ext.listen_drops_rate),
                        if ext.listen_drops_rate > 0.0 {
                            Color::Red
                        } else {
                            Color::White
                        },
                    ),
                    (
                        "TCPTimeouts",
                        format!("{:.0}/s", ext.tcp_timeouts_rate),
                        if ext.tcp_timeouts_rate > 0.0 {
                            Color::Yellow
                        } else {
                            Color::White
                        },
                    ),
                    ("", "".to_string(), Color::White),
                ]),
                kv_line(&[
                    (
                        "FastRetrans",
                        format!("{}", ext.tcp_fast_retrans),
                        Color::DarkGray,
                    ),
                    (
                        "SlowStartRetrans",
                        format!("{}", ext.tcp_slow_start_retrans),
                        Color::DarkGray,
                    ),
                    (
                        "OFOQueue",
                        format!("{}", ext.tcp_ofo_queue),
                        Color::DarkGray,
                    ),
                    ("", "".to_string(), Color::White),
                ]),
            ];
            frame.render_widget(Paragraph::new(lines), inner);
        }

        // Socket stats panel
        {
            let block = Block::default()
                .title(" Socket Statistics ")
                .borders(Borders::ALL)
                .border_style(Style::default().fg(Color::Cyan));
            let inner = block.inner(chunks[3]);
            frame.render_widget(block, chunks[3]);

            let ss = &snap.sock_stats;
            let lines = vec![
                kv_line(&[
                    ("Sockets Used", format!("{}", ss.sockets_used), Color::White),
                    ("TCP inuse", format!("{}", ss.tcp_inuse), Color::White),
                    (
                        "TCP orphan",
                        format!("{}", ss.tcp_orphan),
                        if ss.tcp_orphan > 100 {
                            Color::Yellow
                        } else {
                            Color::White
                        },
                    ),
                    (
                        "TCP tw",
                        format!("{}", ss.tcp_tw),
                        if ss.tcp_tw > 1000 {
                            Color::Yellow
                        } else {
                            Color::White
                        },
                    ),
                ]),
                kv_line(&[
                    ("TCP alloc", format!("{}", ss.tcp_alloc), Color::White),
                    (
                        "TCP mem(pages)",
                        format!("{}", ss.tcp_mem_pages),
                        Color::White,
                    ),
                    ("UDP inuse", format!("{}", ss.udp_inuse), Color::White),
                    (
                        "UDP mem(pages)",
                        format!("{}", ss.udp_mem_pages),
                        Color::White,
                    ),
                ]),
                kv_line(&[
                    ("RAW inuse", format!("{}", ss.raw_inuse), Color::White),
                    ("FRAG inuse", format!("{}", ss.frag_inuse), Color::White),
                    ("FRAG memory", format!("{}", ss.frag_memory), Color::White),
                    ("", "".to_string(), Color::White),
                ]),
            ];
            frame.render_widget(Paragraph::new(lines), inner);
        }
    }

    // ========================================================================
    // Softnet mode
    // ========================================================================

    fn render_softnet(&self, frame: &mut Frame, area: Rect, sn: &SoftnetStats) {
        let block = |title: String| {
            Block::default()
                .title(title)
                .borders(Borders::ALL)
                .border_style(Style::default().fg(Color::DarkGray))
        };
        if !sn.available {
            frame.render_widget(
                Paragraph::new("  /proc/net/softnet_stat is not available")
                    .style(Style::default().fg(Color::DarkGray))
                    .block(block(" Softnet ".to_string())),
                area,
            );
            return;
        }

        let napi_lines = softnet_napi_lines(sn);
        let findings_h = sn.findings.len().clamp(1, 5) as u16 + 2;
        let napi_h = (napi_lines.len().clamp(1, 8)) as u16 + 2;
        let chunks = Layout::default()
            .direction(Direction::Vertical)
            .constraints([
                Constraint::Length(4),
                Constraint::Length(findings_h),
                Constraint::Min(5),
                Constraint::Length(napi_h),
            ])
            .split(area);

        let t = &sn.total;
        let warn = |v: f64, c: Color| if v > 0.0 { c } else { Color::White };
        let na = |v: Option<u64>| v.map_or_else(|| "n/a".to_string(), |v| v.to_string());
        let backlog = if sn.has_backlog_len() {
            t.backlog_len.unwrap_or(0).to_string()
        } else {
            "n/a".to_string()
        };
        let sys = &sn.sysctl;
        let summary = vec![
            kv_line(&[
                ("proc", format!("{:.0}/s", t.processed), Color::White),
                (
                    "drop",
                    format!("{:.0}/s", t.dropped),
                    warn(t.dropped, Color::Red),
                ),
                (
                    "squeeze",
                    format!("{:.0}/s", t.time_squeeze),
                    warn(t.time_squeeze, Color::Yellow),
                ),
                ("rps_ipi", format!("{:.0}/s", t.received_rps), Color::White),
                (
                    "flowlim",
                    format!("{:.0}/s", t.flow_limit),
                    warn(t.flow_limit, Color::Yellow),
                ),
                ("backlog", backlog, Color::White),
                ("NET_RX", format!("{:.0}/s", t.net_rx), Color::White),
                (
                    "active CPUs",
                    format!("{}/{}", sn.per_cpu.len(), sn.online_cpus),
                    Color::White,
                ),
            ]),
            kv_line(&[
                ("budget", na(sys.netdev_budget), Color::Cyan),
                ("budget_usecs", na(sys.netdev_budget_usecs), Color::Cyan),
                ("max_backlog", na(sys.netdev_max_backlog), Color::Cyan),
                ("dev_weight", na(sys.dev_weight), Color::Cyan),
                (
                    "flow_limit_table_len",
                    na(sys.flow_limit_table_len),
                    Color::Cyan,
                ),
                (
                    "rps_sock_flow_entries",
                    na(sys.rps_sock_flow_entries),
                    Color::Cyan,
                ),
            ]),
        ];
        frame.render_widget(
            Paragraph::new(summary)
                .block(block(format!(" Softnet summary ({} cols) ", sn.columns))),
            chunks[0],
        );

        let findings: Vec<Line> = if sn.findings.is_empty() {
            vec![Line::from(Span::styled(
                "  no receive-path issue detected",
                Style::default().fg(Color::Green),
            ))]
        } else {
            sn.findings
                .iter()
                .map(|f| {
                    let (tag, color) = match f.level {
                        FindingLevel::Crit => ("CRIT", Color::Red),
                        FindingLevel::Warn => ("WARN", Color::Yellow),
                    };
                    Line::from(vec![
                        Span::styled(
                            format!("  {tag} "),
                            Style::default().fg(color).add_modifier(Modifier::BOLD),
                        ),
                        Span::styled(f.message.clone(), Style::default().fg(color)),
                    ])
                })
                .collect()
        };
        frame.render_widget(
            Paragraph::new(findings).block(block(" Findings ".to_string())),
            chunks[1],
        );

        self.render_softnet_table(frame, chunks[2], sn);

        frame.render_widget(
            Paragraph::new(napi_lines).block(block(" NAPI / RPS ".to_string())),
            chunks[3],
        );
    }

    fn render_softnet_table(&self, frame: &mut Frame, area: Rect, sn: &SoftnetStats) {
        let headers = [
            "CPU",
            "proc/s",
            "drop/s",
            "squeeze/s",
            "rps_ipi/s",
            "flowlim/s",
            "backlog",
            "NET_RX/s",
            "si%",
            "ksoftirqd%",
        ];
        let header = Row::new(headers.iter().map(|h| {
            Cell::from(*h).style(
                Style::default()
                    .fg(Color::Cyan)
                    .add_modifier(Modifier::BOLD),
            )
        }));
        let rows_all = sorted_softnet(sn, self.softnet_sort);
        let visible = area.height.saturating_sub(3) as usize;
        let max_scroll = rows_all.len().saturating_sub(visible);
        let scroll = self.softnet_scroll.min(max_scroll);
        let white = Style::default().fg(Color::White);
        let hl = |v: f64, c: Color| {
            if v > 0.0 {
                Style::default().fg(c).add_modifier(Modifier::BOLD)
            } else {
                white
            }
        };
        let pct = |v: Option<f64>| v.map_or_else(|| "-".to_string(), |v| format!("{v:.1}"));
        let pct_style = |v: Option<f64>| match v {
            Some(v) if v >= 90.0 => Style::default().fg(Color::Red),
            Some(v) if v >= 50.0 => Style::default().fg(Color::Yellow),
            _ => white,
        };
        let rows: Vec<Row> = rows_all
            .iter()
            .skip(scroll)
            .take(visible)
            .map(|c| {
                Row::new(vec![
                    Cell::from(c.cpu.to_string()).style(white),
                    Cell::from(format!("{:.0}", c.processed)).style(white),
                    Cell::from(format!("{:.0}", c.dropped)).style(hl(c.dropped, Color::Red)),
                    Cell::from(format!("{:.0}", c.time_squeeze))
                        .style(hl(c.time_squeeze, Color::Yellow)),
                    Cell::from(if sn.has_rps() {
                        format!("{:.0}", c.received_rps)
                    } else {
                        "n/a".to_string()
                    })
                    .style(white),
                    Cell::from(if sn.has_flow_limit() {
                        format!("{:.0}", c.flow_limit)
                    } else {
                        "n/a".to_string()
                    })
                    .style(hl(c.flow_limit, Color::Yellow)),
                    Cell::from(
                        c.backlog_len
                            .map_or_else(|| "n/a".to_string(), |b| b.to_string()),
                    )
                    .style(white),
                    Cell::from(format!("{:.0}", c.net_rx)).style(white),
                    Cell::from(pct(c.si_pct)).style(pct_style(c.si_pct)),
                    Cell::from(pct(c.ksoftirqd_pct)).style(pct_style(c.ksoftirqd_pct)),
                ])
            })
            .collect();
        let widths = [
            Constraint::Length(5),
            Constraint::Length(10),
            Constraint::Length(8),
            Constraint::Length(10),
            Constraint::Length(9),
            Constraint::Length(10),
            Constraint::Length(8),
            Constraint::Length(10),
            Constraint::Length(6),
            Constraint::Min(10),
        ];
        let title = format!(
            " Per-CPU ({} active, sort: {}) [s: sort, j/k: scroll] ",
            rows_all.len(),
            self.softnet_sort.label()
        );
        frame.render_widget(
            Table::new(rows, widths).header(header).block(
                Block::default()
                    .title(title)
                    .borders(Borders::ALL)
                    .border_style(Style::default().fg(Color::DarkGray)),
            ),
            area,
        );
    }

    // ========================================================================
    // Help overlay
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
        for (keys, desc) in keymap::module_help_rows("Network") {
            lines.push(Line::from(vec![
                Span::styled(format!("  {:<13}", keys), ks),
                Span::styled(desc, ds),
            ]));
        }
        lines.extend(vec![
            Line::from(""),
            Line::from(vec![Span::styled("  Interface Metrics:", hs)]),
            Line::from(vec![
                Span::styled("  RX/TX       ", ks),
                Span::styled("Receive/transmit bytes per second", ds),
            ]),
            Line::from(vec![
                Span::styled("  RX_P/TX_P   ", ks),
                Span::styled("Receive/transmit packets per second", ds),
            ]),
            Line::from(vec![
                Span::styled("  Errors      ", ks),
                Span::styled("Interface errors (RX + TX)", ds),
            ]),
            Line::from(vec![
                Span::styled("  Drops       ", ks),
                Span::styled("Packets dropped at interface level", ds),
            ]),
            Line::from(vec![
                Span::styled("  MTU         ", ks),
                Span::styled("Maximum transmission unit (bytes)", ds),
            ]),
            Line::from(vec![
                Span::styled("  Speed       ", ks),
                Span::styled("Link speed (Mbps)", ds),
            ]),
            Line::from(vec![
                Span::styled("  Sparkline   ", ks),
                Span::styled("Mini bandwidth history graph", ds),
            ]),
            Line::from(""),
            Line::from(vec![Span::styled("  Interface detail / Qdisc:", hs)]),
            Line::from(vec![
                Span::styled("  qdisc       ", ks),
                Span::styled("Queuing algorithm (mq, fq_codel, noqueue, ...)", ds),
            ]),
            Line::from(vec![
                Span::styled("  parent      ", ks),
                Span::styled("Parent handle; root / clsact or major:minor", ds),
            ]),
            Line::from(vec![
                Span::styled("  sent/packets", ks),
                Span::styled("Bytes and packets enqueued (cumulative)", ds),
            ]),
            Line::from(vec![
                Span::styled("  drops       ", ks),
                Span::styled("Packets dropped for lack of resources", ds),
            ]),
            Line::from(vec![
                Span::styled("  overlimits  ", ks),
                Span::styled("Enqueues over the configured limit", ds),
            ]),
            Line::from(vec![
                Span::styled("  requeues    ", ks),
                Span::styled("Packets re-queued after a failed dequeue", ds),
            ]),
            Line::from(vec![
                Span::styled("  qlen/backlog", ks),
                Span::styled("Current queue length and backlog bytes", ds),
            ]),
            Line::from(vec![
                Span::styled("  j/k         ", ks),
                Span::styled("Scroll the qdisc list", ds),
            ]),
            Line::from(""),
            Line::from(vec![Span::styled("  Protocol Stats:", hs)]),
            Line::from(vec![
                Span::styled("  TCP Estab   ", ks),
                Span::styled("Current established TCP connections", ds),
            ]),
            Line::from(vec![
                Span::styled("  Retransmit  ", ks),
                Span::styled("TCP segment retransmissions/s (high=congestion)", ds),
            ]),
            Line::from(vec![
                Span::styled("  InSegs/Out  ", ks),
                Span::styled("TCP segments received/sent per second", ds),
            ]),
            Line::from(vec![
                Span::styled("  UDP In/Out  ", ks),
                Span::styled("UDP datagrams received/sent per second", ds),
            ]),
            Line::from(""),
            Line::from(vec![Span::styled(
                "  Softnet (/proc/net/softnet_stat):",
                hs,
            )]),
            Line::from(vec![
                Span::styled("  proc/s      ", ks),
                Span::styled("Packets processed by net_rx_action / backlog", ds),
            ]),
            Line::from(vec![
                Span::styled("  drop/s      ", ks),
                Span::styled("Backlog full (netdev_max_backlog): RPS/tun/veth drops", ds),
            ]),
            Line::from(vec![
                Span::styled("  squeeze/s   ", ks),
                Span::styled("RX softirq left work (netdev_budget / budget_usecs)", ds),
            ]),
            Line::from(vec![
                Span::styled("  rps_ipi/s   ", ks),
                Span::styled("RPS IPI / backlog wakeups (not packet count)", ds),
            ]),
            Line::from(vec![
                Span::styled("  flowlim/s   ", ks),
                Span::styled("Packets dropped by per-flow limit", ds),
            ]),
            Line::from(vec![
                Span::styled("  si% / ksirq ", ks),
                Span::styled("Softirq CPU time; ksoftirqd thread CPU (deferred)", ds),
            ]),
            Line::from(vec![
                Span::styled("  rps_queues  ", ks),
                Span::styled("RX queues with a non-zero RPS mask / total queues", ds),
            ]),
            Line::from(vec![
                Span::styled("  CPUs        ", ks),
                Span::styled("Only CPUs with receive activity are listed", ds),
            ]),
            Line::from(""),
            Line::from(vec![Span::styled("  USE band:", hs)]),
            Line::from(vec![
                Span::styled("  U           ", ks),
                Span::styled("Utilization: rx/tx rates and busiest link %", ds),
            ]),
            Line::from(vec![
                Span::styled("  S           ", ks),
                Span::styled(
                    "Saturation: retrans, listen drops, timeouts, sockets, squeeze",
                    ds,
                ),
            ]),
            Line::from(vec![
                Span::styled("  E           ", ks),
                Span::styled(
                    "Errors: interface err/drop, TCP/UDP input errors, backlog drop",
                    ds,
                ),
            ]),
            Line::from(""),
        ]);
        crate::framework::widgets::draw_help_overlay(
            frame,
            area,
            " Help - Network Monitor ",
            lines,
        );
    }

    // ========================================================================
    // Sorting
    // ========================================================================
}

// ============================================================================
// Helper functions
// ============================================================================

/// Color for network rate values
fn rate_color(bytes_per_sec: f64) -> Color {
    const MB: f64 = 1024.0 * 1024.0;
    const GB: f64 = 1024.0 * MB;
    if bytes_per_sec >= GB {
        Color::Red
    } else if bytes_per_sec >= 100.0 * MB {
        Color::LightRed
    } else if bytes_per_sec >= 10.0 * MB {
        Color::Yellow
    } else if bytes_per_sec >= MB {
        Color::LightGreen
    } else if bytes_per_sec >= 1024.0 {
        Color::Green
    } else {
        Color::DarkGray
    }
}

fn softnet_napi_lines(sn: &SoftnetStats) -> Vec<Line<'static>> {
    let mut lines = Vec::new();
    for n in &sn.napi {
        let threaded = match n.threaded {
            None => "n/a",
            Some(0) => "off",
            Some(1) => "on",
            Some(2) => "busy-poll",
            Some(_) => "?",
        };
        let na = |v: Option<u64>| v.map_or_else(|| "n/a".to_string(), |v| v.to_string());
        let rps_color = if n.rps_queues > 0 {
            Color::Green
        } else {
            Color::White
        };
        lines.push(kv_line(&[
            ("dev", n.name.clone(), Color::Cyan),
            ("rx_queues", n.rx_queues.to_string(), Color::White),
            (
                "rps_queues",
                format!("{}/{}", n.rps_queues, n.rx_queues),
                rps_color,
            ),
            ("threaded", threaded.to_string(), Color::White),
            ("defer_hard_irqs", na(n.defer_hard_irqs), Color::White),
            (
                "gro_flush_timeout",
                na(n.gro_flush_timeout_ns),
                Color::White,
            ),
        ]));
    }
    for t in sn.napi_threads.iter().take(5) {
        let color = if t.cpu_pct >= 90.0 {
            Color::Red
        } else if t.cpu_pct >= 50.0 {
            Color::Yellow
        } else {
            Color::White
        };
        lines.push(kv_line(&[
            ("thread", t.name.clone(), Color::Cyan),
            ("pid", t.pid.to_string(), Color::White),
            (
                "cpu",
                t.last_cpu
                    .map_or_else(|| "-".to_string(), |c| c.to_string()),
                Color::White,
            ),
            ("util", format!("{:.1}%", t.cpu_pct), color),
        ]));
    }
    if sn.napi_threads.len() > 5 {
        lines.push(Line::from(Span::styled(
            format!("  ... {} more NAPI threads", sn.napi_threads.len() - 5),
            Style::default().fg(Color::DarkGray),
        )));
    }
    if lines.is_empty() {
        lines.push(Line::from(Span::styled(
            "  no physical NIC detected",
            Style::default().fg(Color::DarkGray),
        )));
    }
    lines
}

fn qdisc_line(q: &QdiscInfo) -> Line<'static> {
    let opt = |v: Option<u32>| v.map_or_else(|| "n/a".to_string(), |v| format_count(v as u64));
    let color = |v: Option<u32>, c: Color| {
        if v.unwrap_or(0) > 0 { c } else { Color::White }
    };
    kv_line(&[
        ("qdisc", q.kind.clone(), Color::Cyan),
        ("parent", handle_str(q.parent), Color::DarkGray),
        ("handle", handle_str(q.handle), Color::DarkGray),
        (
            "sent",
            q.bytes.map_or_else(|| "n/a".to_string(), format_bytes),
            Color::White,
        ),
        (
            "packets",
            q.packets.map_or_else(|| "n/a".to_string(), format_count),
            Color::White,
        ),
        ("drops", opt(q.drops), color(q.drops, Color::Red)),
        (
            "overlimits",
            opt(q.overlimits),
            color(q.overlimits, Color::Red),
        ),
        (
            "requeues",
            opt(q.requeues),
            color(q.requeues, Color::Yellow),
        ),
        ("qlen", opt(q.qlen), Color::White),
        ("backlog", opt(q.backlog), Color::White),
    ])
}

/// Create a counter row for RX/TX table
fn counter_row<'a>(label: &'a str, rx: u64, tx: u64) -> Row<'a> {
    let err_style = |v: u64| -> Style {
        if v > 0 && (label.contains("Error") || label.contains("Drop") || label.contains("FIFO")) {
            Style::default().fg(Color::Red)
        } else {
            Style::default().fg(Color::White)
        }
    };
    Row::new(vec![
        Cell::from(label).style(Style::default().fg(Color::DarkGray)),
        Cell::from(format_count(rx)).style(err_style(rx)),
        Cell::from(format_count(tx)).style(err_style(tx)),
    ])
}

/// Build a key-value line: "  key1: val1  key2: val2 ..."
fn kv_line<'a>(items: &[(&str, String, Color)]) -> Line<'a> {
    let mut spans = Vec::new();
    spans.push(Span::raw("  "));
    for (key, val, color) in items {
        if key.is_empty() {
            continue;
        }
        spans.push(Span::styled(
            format!("{}: ", key),
            Style::default().fg(Color::DarkGray),
        ));
        spans.push(Span::styled(
            format!("{}  ", val),
            Style::default().fg(*color),
        ));
    }
    Line::from(spans)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::framework::background::Collector;
    use crate::top::net::background::NetCollectorBg;
    use crate::top::net::collector::{IpStats, SockStats, TcpExtStats, TcpStats, UdpStats};
    use crate::top::net::softnet::{
        FindingKind, FindingLevel, NetFinding, SoftnetCpu, SoftnetStats,
    };
    use ratatui::{Terminal, backend::TestBackend, buffer::Buffer};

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

    fn snapshot(softnet: SoftnetStats) -> NetSnapshot {
        NetSnapshot {
            interfaces: Vec::new(),
            tcp_stats: TcpStats::default(),
            udp_stats: UdpStats::default(),
            ip_stats: IpStats::default(),
            sock_stats: SockStats::default(),
            tcp_ext_stats: TcpExtStats::default(),
            total_rx_bytes_per_sec: 0.0,
            total_tx_bytes_per_sec: 0.0,
            total_rx_pkts_per_sec: 0.0,
            total_tx_pkts_per_sec: 0.0,
            softnet,
            qdisc: crate::top::net::qdisc::QdiscSnapshot::default(),
        }
    }

    fn render(softnet: SoftnetStats) -> String {
        let (w, h) = (140u16, 40u16);
        let area = Rect::new(0, 0, w, h);
        let view = NetView {
            mode: NetViewMode::Softnet,
            ..NetView::new()
        };
        let mut terminal = Terminal::new(TestBackend::new(w, h)).unwrap();
        terminal
            .draw(|f| view.render(f, area, &snapshot(softnet)))
            .unwrap();
        text_of(terminal.backend().buffer(), area)
    }

    #[test]
    fn softnet_sort_by_rate_is_descending() {
        let stats = SoftnetStats {
            per_cpu: vec![
                SoftnetCpu {
                    cpu: 0,
                    processed: 10.0,
                    ..Default::default()
                },
                SoftnetCpu {
                    cpu: 1,
                    processed: 90.0,
                    ..Default::default()
                },
                SoftnetCpu {
                    cpu: 2,
                    processed: 0.0,
                    ..Default::default()
                },
            ],
            ..Default::default()
        };
        let rows = sorted_softnet(&stats, SoftnetSort::Processed);
        assert_eq!(
            rows.iter().map(|c| c.cpu).collect::<Vec<_>>(),
            vec![1, 0, 2]
        );
        let rows = sorted_softnet(&stats, SoftnetSort::Cpu);
        assert_eq!(
            rows.iter().map(|c| c.cpu).collect::<Vec<_>>(),
            vec![0, 1, 2]
        );
    }

    #[test]
    fn live_collect_renders_the_softnet_view() {
        let mut bg = NetCollectorBg::new();
        let Ok(_) = bg.collect() else { return };
        let Ok(snap) = bg.collect() else { return };
        if !snap.softnet.available {
            return;
        }
        let (w, h) = (160u16, 45u16);
        let area = Rect::new(0, 0, w, h);
        let view = NetView {
            mode: NetViewMode::Softnet,
            ..NetView::new()
        };
        let mut terminal = Terminal::new(TestBackend::new(w, h)).unwrap();
        terminal.draw(|f| view.render(f, area, &snap)).unwrap();
        let text = text_of(terminal.backend().buffer(), area);
        assert!(text.contains("Softnet summary"), "summary missing: {text}");
        assert!(text.contains("Per-CPU"), "table missing: {text}");
        assert!(text.contains("NAPI / RPS"), "NAPI panel missing: {text}");
        assert!(text.contains("Findings"), "findings missing: {text}");
        println!("live softnet view: {} chars rendered", text.len());
    }

    #[test]
    fn detail_shows_qdisc_algorithm_and_requeues() {
        use crate::top::net::collector::{NetDevCounters, NetDevRates};
        use crate::top::net::qdisc::{QdiscInfo, QdiscSnapshot};
        use std::collections::VecDeque;

        let mut snap = snapshot(SoftnetStats::default());
        snap.interfaces = vec![NetInterface {
            name: "eth0".to_string(),
            counters: NetDevCounters::default(),
            rates: NetDevRates::default(),
            iface_type: InterfaceType::Physical,
            speed_mbps: 1000,
            oper_state: "up".to_string(),
            rx_history: VecDeque::new(),
            tx_history: VecDeque::new(),
        }];
        snap.qdisc = QdiscSnapshot {
            dev: "eth0".to_string(),
            qdiscs: vec![QdiscInfo {
                kind: "fq_codel".to_string(),
                parent: 0xFFFF_FFFF,
                handle: 0,
                requeues: Some(7),
                ..Default::default()
            }],
            error: None,
        };
        let mut v = NetView::new();
        v.mode = NetViewMode::InterfaceDetail;
        v.detail_iface_name = Some("eth0".to_string());
        let (w, h) = (160u16, 45u16);
        let area = Rect::new(0, 0, w, h);
        let mut terminal = Terminal::new(TestBackend::new(w, h)).unwrap();
        terminal.draw(|f| v.render(f, area, &snap)).unwrap();
        let text = text_of(terminal.backend().buffer(), area);
        assert!(text.contains("Qdisc of eth0"), "panel missing: {text}");
        assert!(text.contains("fq_codel"), "algorithm missing: {text}");
        assert!(text.contains("requeues"), "requeues missing: {text}");
        assert!(text.contains("parent"), "parent missing: {text}");
    }

    #[test]
    fn detail_counters_height_matches_content() {
        use crate::top::net::collector::{NetDevCounters, NetDevRates};
        use std::collections::VecDeque;

        let mut snap = snapshot(SoftnetStats::default());
        snap.interfaces = vec![NetInterface {
            name: "eth0".to_string(),
            counters: NetDevCounters::default(),
            rates: NetDevRates::default(),
            iface_type: InterfaceType::Physical,
            speed_mbps: 1000,
            oper_state: "up".to_string(),
            rx_history: VecDeque::new(),
            tx_history: VecDeque::new(),
        }];
        let mut v = NetView::new();
        v.mode = NetViewMode::InterfaceDetail;
        v.detail_iface_name = Some("eth0".to_string());
        v.show_virtual = true;
        let (w, h) = (140u16, 45u16);
        let area = Rect::new(0, 0, w, h);
        let mut terminal = Terminal::new(TestBackend::new(w, h)).unwrap();
        terminal.draw(|f| v.render(f, area, &snap)).unwrap();
        let buf = terminal.backend().buffer();
        let line_text = |y: u16| (0..w).map(|x| buf[(x, y)].symbol()).collect::<String>();
        let last_counter = (0..h)
            .find(|&y| line_text(y).contains("Multicast/Colls"))
            .expect("last counter row missing");
        let qdisc = (0..h)
            .find(|&y| line_text(y).contains("Qdisc of eth0"))
            .expect("qdisc panel missing");
        assert!(
            qdisc.saturating_sub(last_counter) <= 3,
            "Counters panel wastes space: last row y={last_counter}, qdisc y={qdisc}"
        );
    }

    #[test]
    fn overview_selected_interface_has_background() {
        use crate::top::net::collector::{NetDevCounters, NetDevRates};
        use std::collections::VecDeque;

        let iface = |name: &str| NetInterface {
            name: name.to_string(),
            counters: NetDevCounters::default(),
            rates: NetDevRates::default(),
            iface_type: InterfaceType::Physical,
            speed_mbps: 1000,
            oper_state: "up".to_string(),
            rx_history: VecDeque::new(),
            tx_history: VecDeque::new(),
        };
        let mut snap = snapshot(SoftnetStats::default());
        snap.interfaces = vec![iface("eth0"), iface("eth1")];
        let mut v = NetView::new();
        v.selected_row = 1;
        let (w, h) = (140u16, 20u16);
        let area = Rect::new(0, 0, w, h);
        let mut terminal = Terminal::new(TestBackend::new(w, h)).unwrap();
        terminal.draw(|f| v.render(f, area, &snap)).unwrap();
        let buf = terminal.backend().buffer();
        let row_y = (0..h)
            .find(|&y| {
                (0..w)
                    .map(|x| buf[(x, y)].symbol())
                    .collect::<String>()
                    .contains("eth1")
            })
            .expect("eth1 row missing");
        let blue_cells = (0..w)
            .filter(|&x| buf[(x, row_y)].bg == Color::Blue)
            .count();
        assert!(
            blue_cells > 10,
            "selected row has no background: {blue_cells} cells"
        );
        let other_y = (0..h)
            .find(|&y| {
                (0..w)
                    .map(|x| buf[(x, y)].symbol())
                    .collect::<String>()
                    .contains("eth0")
            })
            .expect("eth0 row missing");
        assert!((0..w).all(|x| buf[(x, other_y)].bg != Color::Blue));
    }

    #[test]
    fn overview_does_not_show_a_softnet_strip() {
        let softnet = SoftnetStats {
            available: true,
            columns: 11,
            online_cpus: 32,
            total: SoftnetCpu {
                cpu: u32::MAX,
                processed: 151.0,
                dropped: 3.0,
                time_squeeze: 2.0,
                ..Default::default()
            },
            per_cpu: vec![SoftnetCpu {
                cpu: 3,
                processed: 151.0,
                ..Default::default()
            }],
            ..Default::default()
        };
        let snap = snapshot(softnet);
        let (w, h) = (80u16, 24u16);
        let area = Rect::new(0, 0, w, h);
        let mut terminal = Terminal::new(TestBackend::new(w, h)).unwrap();
        terminal
            .draw(|f| NetView::new().render(f, area, &snap))
            .unwrap();
        let text = text_of(terminal.backend().buffer(), area);
        assert!(
            !text.contains("softnet [n]"),
            "strip must be removed: {text}"
        );
        assert!(
            !text.contains("proc 151/s"),
            "strip must be removed: {text}"
        );
        assert!(
            !text.contains("NET_RX 0/s"),
            "strip must be removed: {text}"
        );
        assert!(
            text.contains("Softnet"),
            "Softnet view tab must remain: {text}"
        );
    }

    #[test]
    fn softnet_view_renders_summary_findings_and_table() {
        let softnet = SoftnetStats {
            available: true,
            columns: 13,
            online_cpus: 8,
            total: SoftnetCpu {
                cpu: u32::MAX,
                processed: 1000.0,
                dropped: 5.0,
                time_squeeze: 2.0,
                ..Default::default()
            },
            per_cpu: vec![SoftnetCpu {
                cpu: 3,
                processed: 1000.0,
                dropped: 5.0,
                time_squeeze: 2.0,
                si_pct: Some(25.0),
                ..Default::default()
            }],
            findings: vec![NetFinding {
                level: FindingLevel::Crit,
                kind: FindingKind::BacklogDrop,
                message: "backlog drop 5/s on CPU 3".to_string(),
            }],
            ..Default::default()
        };
        let text = render(softnet);
        assert!(text.contains("Softnet"), "summary block missing: {text}");
        assert!(text.contains("CRIT"), "finding missing: {text}");
        assert!(text.contains("Per-CPU"), "table missing: {text}");
        assert!(text.contains("NAPI / RPS"), "NAPI panel missing: {text}");
        assert!(
            text.contains("n/a"),
            "absent sysfs knobs must say n/a: {text}"
        );
    }

    #[test]
    fn softnet_labels_name_rps_ipi_wakeups_not_packets() {
        let softnet = SoftnetStats {
            available: true,
            columns: 11,
            online_cpus: 4,
            total: SoftnetCpu {
                cpu: u32::MAX,
                received_rps: 42.0,
                ..Default::default()
            },
            per_cpu: vec![SoftnetCpu {
                cpu: 0,
                received_rps: 42.0,
                ..Default::default()
            }],
            ..Default::default()
        };
        let text = render(softnet);
        assert!(text.contains("rps_ipi"), "summary label missing: {text}");
        assert!(text.contains("rps_ipi/s"), "table header missing: {text}");
        assert!(
            !text.contains("rps/s"),
            "old ambiguous label remains: {text}"
        );
    }

    #[test]
    fn softnet_view_reports_unavailable_source() {
        let text = render(SoftnetStats::default());
        assert!(text.contains("not available"), "got: {text}");
    }

    #[test]
    fn tab_order_has_three_list_views() {
        assert_eq!(NetViewMode::Overview.next_tab(), NetViewMode::ProtocolStats);
        assert_eq!(NetViewMode::ProtocolStats.next_tab(), NetViewMode::Softnet);
        assert_eq!(NetViewMode::Softnet.next_tab(), NetViewMode::Overview);
        assert_eq!(NetViewMode::Overview.prev_tab(), NetViewMode::Softnet);
    }
}
