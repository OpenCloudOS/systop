// Network monitoring - view rendering
//
// Provides:
// - Interface overview with bandwidth + packet rates + sparkline
// - Interface detail view with full counters
// - TCP/UDP protocol statistics panel
// - Socket statistics panel

use ratatui::{
    Frame,
    layout::{Constraint, Direction, Layout, Rect},
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::{Block, Borders, Cell, Paragraph, Row, Table},
};

use super::collector::{InterfaceType, NetInterface, NetSnapshot};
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
    let sat = vec![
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
    let err = vec![
        rate_cell("err", err_rate, (0.01, 1.0)),
        rate_cell("drop", drop_rate, (0.01, 10.0)),
        rate_cell("tcp-inerr", tcp.in_errs_rate, (0.01, 1.0)),
        rate_cell("udp-inerr", snap.udp_stats.in_errors_rate, (0.01, 1.0)),
    ];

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
        }
    }

    // ========================================================================
    // Main render dispatch
    // ========================================================================

    pub fn render(&self, frame: &mut Frame, area: Rect, snap: &NetSnapshot) {
        // Tab bar on the two list-level views; the interface detail is a
        // drill-down and keeps the full area.
        let area = match self.mode {
            NetViewMode::Overview | NetViewMode::ProtocolStats => {
                let chunks = Layout::default()
                    .direction(Direction::Vertical)
                    .constraints([Constraint::Length(3), Constraint::Min(0)])
                    .split(area);
                let selected = usize::from(matches!(self.mode, NetViewMode::ProtocolStats));
                crate::framework::widgets::render_view_tabs(
                    frame,
                    chunks[0],
                    " Network ",
                    &["Overview", "Protocols"],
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
        }

        if self.show_help {
            self.render_help_overlay(frame, area);
        }
    }

    // ========================================================================
    // Overview mode
    // ========================================================================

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
                    Style::default()
                        .fg(Color::Yellow)
                        .add_modifier(Modifier::BOLD)
                } else {
                    Style::default().fg(Color::White)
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
                    if v > 0.0 {
                        Style::default().fg(Color::Red)
                    } else {
                        row_style
                    }
                };

                Row::new(vec![
                    Cell::from(iface.name.clone()).style(row_style),
                    Cell::from(iface.iface_type.label()).style(Style::default().fg(type_color)),
                    Cell::from(iface.oper_state.clone()).style(Style::default().fg(state_color)),
                    Cell::from(speed_str).style(row_style),
                    Cell::from(format_rate(iface.rates.rx_bytes_per_sec))
                        .style(Style::default().fg(rate_color(iface.rates.rx_bytes_per_sec))),
                    Cell::from(format!("{:.0}", iface.rates.rx_packets_per_sec)).style(row_style),
                    Cell::from(format_rate(iface.rates.tx_bytes_per_sec))
                        .style(Style::default().fg(rate_color(iface.rates.tx_bytes_per_sec))),
                    Cell::from(format!("{:.0}", iface.rates.tx_packets_per_sec)).style(row_style),
                    Cell::from(format!("{:.0}", iface.rates.rx_errors_per_sec))
                        .style(err_style(iface.rates.rx_errors_per_sec)),
                    Cell::from(format!("{:.0}", iface.rates.tx_errors_per_sec))
                        .style(err_style(iface.rates.tx_errors_per_sec)),
                    Cell::from(format!("{:.0}", iface.rates.rx_dropped_per_sec))
                        .style(err_style(iface.rates.rx_dropped_per_sec)),
                    Cell::from(format!("{:.0}", iface.rates.tx_dropped_per_sec))
                        .style(err_style(iface.rates.tx_dropped_per_sec)),
                    Cell::from(spark).style(Style::default().fg(Color::Cyan)),
                ])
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
                Constraint::Length(5), // Header info
                Constraint::Length(3), // Sparkline RX
                Constraint::Length(3), // Sparkline TX
                Constraint::Min(10),   // Counter table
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
            Line::from(vec![Span::styled("  USE band:", hs)]),
            Line::from(vec![
                Span::styled("  U           ", ks),
                Span::styled("Utilization: rx/tx rates and busiest link %", ds),
            ]),
            Line::from(vec![
                Span::styled("  S           ", ks),
                Span::styled("Saturation: retrans, listen drops, timeouts, sockets", ds),
            ]),
            Line::from(vec![
                Span::styled("  E           ", ks),
                Span::styled("Errors: interface err/drop, TCP/UDP input errors", ds),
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
