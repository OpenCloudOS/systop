// IO monitoring - view rendering
//
// Provides:
// - Device overview table (iostat-like) with IOPS/throughput/latency/util
// - Device detail view with sparkline history
// - Process IO TOP sorted list

use ratatui::{
    Frame,
    layout::{Constraint, Direction, Layout, Rect},
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::{Block, Borders, Cell, Paragraph, Row, Table},
};

use super::collector::{BlockDevice, DeviceType, IoSnapshot, ProcessIo};
use crate::framework::keymap;
use crate::framework::widgets::{
    PSI_IO_FULL, PSI_IO_SOME, SparklineHistory, UseBand, UseCell, UseLevel, format_bytes,
    format_count, format_rate, psi_cell, render_use_band, sparkline_str, usage_color, use_level,
};

// ============================================================================
// View mode & state
// ============================================================================

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IoViewMode {
    Overview,
    DeviceDetail,
    ProcessIoTop,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IoSortBy {
    Name,
    Iops,
    Throughput,
    Util,
    Latency,
}

impl IoSortBy {
    pub fn next(&self) -> Self {
        match self {
            IoSortBy::Name => IoSortBy::Iops,
            IoSortBy::Iops => IoSortBy::Throughput,
            IoSortBy::Throughput => IoSortBy::Util,
            IoSortBy::Util => IoSortBy::Latency,
            IoSortBy::Latency => IoSortBy::Name,
        }
    }

    pub fn label(&self) -> &str {
        match self {
            IoSortBy::Name => "Name",
            IoSortBy::Iops => "IOPS",
            IoSortBy::Throughput => "Throughput",
            IoSortBy::Util => "Util%",
            IoSortBy::Latency => "Latency",
        }
    }
}

/// Compact count for a rate: thousands get a `K` suffix.
fn compact_count(v: f64) -> String {
    if v >= 1000.0 {
        format!("{:.1}K", v / 1000.0)
    } else {
        format!("{:.0}", v)
    }
}

/// USE band for block IO: rates and %util are utilization, queue depth and
/// await are saturation. The kernel exposes no per-device error counter, so the
/// error row says so instead of showing a misleading zero.
fn use_band(snap: &IoSnapshot) -> UseBand {
    let devs = snap.visible_devices();
    let top_util = devs.iter().map(|d| d.metrics.util_pct).fold(0.0, f64::max);
    let max_aqu = devs.iter().map(|d| d.metrics.aqu_sz).fold(0.0, f64::max);
    let max_await = devs
        .iter()
        .map(|d| d.metrics.r_await.max(d.metrics.w_await))
        .fold(0.0, f64::max);
    let inflight: u64 = devs.iter().map(|d| d.counters.in_flight).sum();

    let util = vec![
        UseCell::new("devs", devs.len().to_string(), UseLevel::Normal),
        UseCell::new("r-iops", compact_count(snap.total_r_iops), UseLevel::Normal),
        UseCell::new(
            "r-bw",
            format_rate(snap.total_r_bytes_per_sec),
            UseLevel::Normal,
        ),
        UseCell::new("w-iops", compact_count(snap.total_w_iops), UseLevel::Normal),
        UseCell::new(
            "w-bw",
            format_rate(snap.total_w_bytes_per_sec),
            UseLevel::Normal,
        ),
        UseCell::pct("util", top_util, (80.0, 95.0)),
    ];

    let sat = vec![
        UseCell::new(
            "aqu-sz",
            format!("{:.1}", max_aqu),
            use_level(max_aqu, (1.0, 8.0)),
        ),
        UseCell::new(
            "await",
            format!("{:.1}ms", max_await),
            use_level(max_await, (10.0, 50.0)),
        ),
        UseCell::new("inflight", inflight.to_string(), UseLevel::Normal),
        psi_cell(
            "psi-io",
            snap.psi.io_some,
            snap.psi.available,
            snap.replay,
            PSI_IO_SOME,
        ),
        psi_cell(
            "psi-ifull",
            snap.psi.io_full,
            snap.psi.available,
            snap.replay,
            PSI_IO_FULL,
        ),
    ];

    // /proc/diskstats has no error/timeout counter, so there is nothing to
    // report here rather than a misleading zero.
    let err = vec![UseCell::na_note("errors", "not exposed")];

    UseBand::new(util, sat, err)
}

pub struct IoView {
    pub mode: IoViewMode,
    pub selected_row: usize,
    pub sort_by: IoSortBy,
    pub show_help: bool,
    pub detail_dev_name: Option<String>,
    pub proc_scroll: usize,
}

impl Default for IoView {
    fn default() -> Self {
        Self::new()
    }
}

impl IoView {
    pub fn new() -> Self {
        Self {
            mode: IoViewMode::Overview,
            selected_row: 0,
            sort_by: IoSortBy::Util,
            show_help: false,
            detail_dev_name: None,
            proc_scroll: 0,
        }
    }

    // ========================================================================
    // Main render dispatch
    // ========================================================================

    pub fn render(&self, frame: &mut Frame, area: Rect, snap: &IoSnapshot) {
        // Tab bar on the two list-level views; the device detail is a
        // drill-down and keeps the full area.
        let area = match self.mode {
            IoViewMode::Overview | IoViewMode::ProcessIoTop => {
                let chunks = Layout::default()
                    .direction(Direction::Vertical)
                    .constraints([Constraint::Length(3), Constraint::Min(0)])
                    .split(area);
                let selected = usize::from(matches!(self.mode, IoViewMode::ProcessIoTop));
                crate::framework::widgets::render_view_tabs(
                    frame,
                    chunks[0],
                    " IO Monitor ",
                    &["Devices", "Processes"],
                    selected,
                );
                chunks[1]
            }
            IoViewMode::DeviceDetail => area,
        };

        match self.mode {
            IoViewMode::Overview => self.render_overview(frame, area, snap),
            IoViewMode::DeviceDetail => self.render_detail(frame, area, snap),
            IoViewMode::ProcessIoTop => self.render_proc_io(frame, area, snap),
        }

        if self.show_help {
            self.render_help_overlay(frame, area);
        }
    }

    // ========================================================================
    // Overview mode
    // ========================================================================

    fn render_overview(&self, frame: &mut Frame, area: Rect, snap: &IoSnapshot) {
        let chunks = Layout::default()
            .direction(Direction::Vertical)
            .constraints([
                Constraint::Length(UseBand::HEIGHT), // USE band
                Constraint::Min(5),                  // Device table
            ])
            .split(area);

        render_use_band(frame, chunks[0], &use_band(snap));
        self.render_device_table(frame, chunks[1], snap);
    }

    fn render_device_table(&self, frame: &mut Frame, area: Rect, snap: &IoSnapshot) {
        let header_cells = [
            "Device",
            "Type",
            "Size",
            "r/s",
            "w/s",
            "rMB/s",
            "wMB/s",
            "r_await",
            "w_await",
            "aqu-sz",
            "%util",
            "Sched",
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

        let visible: Vec<&BlockDevice> = snap.visible_devices();

        let rows: Vec<Row> = visible
            .iter()
            .enumerate()
            .map(|(idx, dev)| {
                let selected = idx == self.selected_row;
                let row_style = if selected {
                    Style::default()
                        .fg(Color::Yellow)
                        .add_modifier(Modifier::BOLD)
                } else {
                    Style::default().fg(Color::White)
                };

                let type_color = match dev.dev_type {
                    DeviceType::Disk if !dev.is_partition => Color::Green,
                    DeviceType::Disk => Color::DarkGray,
                    DeviceType::DeviceMapper => Color::Magenta,
                    DeviceType::Loop => Color::DarkGray,
                    _ => Color::DarkGray,
                };

                let m = &dev.metrics;

                let util_color = usage_color(m.util_pct);
                let await_color = |ms: f64| -> Color {
                    if ms > 100.0 {
                        Color::Red
                    } else if ms > 20.0 {
                        Color::Yellow
                    } else if ms > 5.0 {
                        Color::LightGreen
                    } else {
                        Color::Green
                    }
                };

                let size_str = if dev.size_bytes > 0 {
                    format_bytes(dev.size_bytes)
                } else {
                    "-".to_string()
                };

                let dev_label = dev.dev_type.label().to_string();

                let history: Vec<f64> = dev.util_history.iter().copied().collect();
                let spark = sparkline_str(&history, 12, 0.001);

                const MB: f64 = 1024.0 * 1024.0;

                Row::new(vec![
                    Cell::from(dev.name.clone()).style(row_style),
                    Cell::from(dev_label).style(Style::default().fg(type_color)),
                    Cell::from(size_str).style(row_style),
                    Cell::from(format!("{:.0}", m.r_per_sec)).style(row_style),
                    Cell::from(format!("{:.0}", m.w_per_sec)).style(row_style),
                    Cell::from(format!("{:.1}", m.r_bytes_per_sec / MB))
                        .style(Style::default().fg(Color::Green)),
                    Cell::from(format!("{:.1}", m.w_bytes_per_sec / MB))
                        .style(Style::default().fg(Color::Blue)),
                    Cell::from(format!("{:.1}", m.r_await))
                        .style(Style::default().fg(await_color(m.r_await))),
                    Cell::from(format!("{:.1}", m.w_await))
                        .style(Style::default().fg(await_color(m.w_await))),
                    Cell::from(format!("{:.1}", m.aqu_sz)).style(row_style),
                    Cell::from(format!("{:.1}", m.util_pct)).style(Style::default().fg(util_color)),
                    Cell::from(dev.scheduler.clone()).style(Style::default().fg(Color::DarkGray)),
                    Cell::from(spark).style(Style::default().fg(Color::Cyan)),
                ])
            })
            .collect();

        let widths = [
            Constraint::Length(10), // Device
            Constraint::Length(5),  // Type
            Constraint::Length(9),  // Size
            Constraint::Length(7),  // r/s
            Constraint::Length(7),  // w/s
            Constraint::Length(8),  // rMB/s
            Constraint::Length(8),  // wMB/s
            Constraint::Length(8),  // r_await
            Constraint::Length(8),  // w_await
            Constraint::Length(7),  // aqu-sz
            Constraint::Length(6),  // %util
            Constraint::Length(7),  // Sched
            Constraint::Min(6),     // Sparkline
        ];

        let table = Table::new(rows, widths)
            .header(header)
            .block(
                Block::default()
                    .title(format!(
                        " Devices (sort: {}) [Tab: sort, p: partitions] ",
                        self.sort_by.label()
                    ))
                    .borders(Borders::ALL)
                    .border_style(Style::default().fg(Color::DarkGray)),
            )
            .row_highlight_style(Style::default().fg(Color::Yellow));

        frame.render_widget(table, area);
    }

    // ========================================================================
    // Device detail mode
    // ========================================================================

    fn render_detail(&self, frame: &mut Frame, area: Rect, snap: &IoSnapshot) {
        let dev = match &self.detail_dev_name {
            Some(name) => snap.devices.iter().find(|d| &d.name == name),
            None => None,
        };
        let dev = match dev {
            Some(d) => d,
            None => {
                let msg = Paragraph::new("Device not found. Press Esc to go back.")
                    .style(Style::default().fg(Color::Red));
                frame.render_widget(msg, area);
                return;
            }
        };

        let chunks = Layout::default()
            .direction(Direction::Vertical)
            .constraints([
                Constraint::Length(6), // Header info
                Constraint::Length(3), // IOPS sparkline
                Constraint::Length(3), // Throughput sparkline
                Constraint::Length(3), // Utilization sparkline
                Constraint::Min(8),    // Counter details
            ])
            .split(area);

        // Header
        {
            let block = Block::default()
                .title(format!(" {} - Detail ", dev.name))
                .borders(Borders::ALL)
                .border_style(Style::default().fg(Color::Cyan));
            let inner = block.inner(chunks[0]);
            frame.render_widget(block, chunks[0]);

            let size_str = if dev.size_bytes > 0 {
                format_bytes(dev.size_bytes)
            } else {
                "N/A".to_string()
            };

            let m = &dev.metrics;
            let lines = vec![
                Line::from(vec![
                    Span::styled("  Type: ", Style::default().fg(Color::DarkGray)),
                    Span::styled(dev.dev_type.label(), Style::default().fg(Color::White)),
                    Span::styled("  Model: ", Style::default().fg(Color::DarkGray)),
                    Span::styled(
                        if dev.model.is_empty() {
                            "N/A"
                        } else {
                            &dev.model
                        },
                        Style::default().fg(Color::White),
                    ),
                    Span::styled("  Size: ", Style::default().fg(Color::DarkGray)),
                    Span::styled(size_str, Style::default().fg(Color::White)),
                    Span::styled("  Scheduler: ", Style::default().fg(Color::DarkGray)),
                    Span::styled(
                        if dev.scheduler.is_empty() {
                            "N/A"
                        } else {
                            &dev.scheduler
                        },
                        Style::default().fg(Color::White),
                    ),
                ]),
                Line::from(vec![
                    Span::styled("  Read: ", Style::default().fg(Color::Green)),
                    Span::styled(
                        format!(
                            "{:.0} IOPS  {}/s  await {:.1}ms",
                            m.r_per_sec,
                            format_rate(m.r_bytes_per_sec),
                            m.r_await,
                        ),
                        Style::default().fg(Color::White),
                    ),
                    Span::styled("  Write: ", Style::default().fg(Color::Blue)),
                    Span::styled(
                        format!(
                            "{:.0} IOPS  {}/s  await {:.1}ms",
                            m.w_per_sec,
                            format_rate(m.w_bytes_per_sec),
                            m.w_await,
                        ),
                        Style::default().fg(Color::White),
                    ),
                ]),
                Line::from(vec![
                    Span::styled("  Queue: ", Style::default().fg(Color::DarkGray)),
                    Span::styled(
                        format!("{:.1}", m.aqu_sz),
                        Style::default().fg(Color::White),
                    ),
                    Span::styled("  Util: ", Style::default().fg(Color::DarkGray)),
                    Span::styled(
                        format!("{:.1}%", m.util_pct),
                        Style::default().fg(usage_color(m.util_pct)),
                    ),
                    Span::styled("  In-flight: ", Style::default().fg(Color::DarkGray)),
                    Span::styled(
                        format!("{}", dev.counters.in_flight),
                        Style::default().fg(Color::White),
                    ),
                ]),
            ];
            frame.render_widget(Paragraph::new(lines), inner);
        }

        // IOPS Sparkline
        {
            let block = Block::default()
                .title(" IOPS ")
                .borders(Borders::ALL)
                .border_style(Style::default().fg(Color::Green));
            let inner = block.inner(chunks[1]);
            frame.render_widget(block, chunks[1]);

            let data: Vec<f64> = dev.iops_history.iter().copied().collect();
            let spark = SparklineHistory::new(&data).style(Style::default().fg(Color::Green));
            frame.render_widget(spark, inner);
        }

        // Throughput Sparkline
        {
            let block = Block::default()
                .title(" Throughput ")
                .borders(Borders::ALL)
                .border_style(Style::default().fg(Color::Blue));
            let inner = block.inner(chunks[2]);
            frame.render_widget(block, chunks[2]);

            let data: Vec<f64> = dev.throughput_history.iter().copied().collect();
            let spark = SparklineHistory::new(&data).style(Style::default().fg(Color::Blue));
            frame.render_widget(spark, inner);
        }

        // Utilization Sparkline
        {
            let block = Block::default()
                .title(" Utilization (%) ")
                .borders(Borders::ALL)
                .border_style(Style::default().fg(Color::Yellow));
            let inner = block.inner(chunks[3]);
            frame.render_widget(block, chunks[3]);

            let data: Vec<f64> = dev.util_history.iter().copied().collect();
            let spark = SparklineHistory::new(&data)
                .max_value(100.0)
                .style(Style::default().fg(Color::Yellow));
            frame.render_widget(spark, inner);
        }

        // Raw counter details
        {
            let block = Block::default()
                .title(" Raw Counters ")
                .borders(Borders::ALL)
                .border_style(Style::default().fg(Color::DarkGray));
            let inner = block.inner(chunks[4]);
            frame.render_widget(block, chunks[4]);

            let ct = &dev.counters;
            let rows = vec![
                counter_row("I/O Ops", ct.read_ios, ct.write_ios),
                counter_row("Merges", ct.read_merges, ct.write_merges),
                counter_row("Sectors", ct.read_sectors, ct.write_sectors),
                counter_row("Ticks (ms)", ct.read_ticks, ct.write_ticks),
                Row::new(vec![
                    Cell::from("Discards").style(Style::default().fg(Color::DarkGray)),
                    Cell::from(format_count(ct.discard_ios))
                        .style(Style::default().fg(Color::White)),
                    Cell::from(format!("{} sectors", format_count(ct.discard_sectors)))
                        .style(Style::default().fg(Color::White)),
                ]),
                Row::new(vec![
                    Cell::from("Flushes").style(Style::default().fg(Color::DarkGray)),
                    Cell::from(format_count(ct.flush_ios)).style(Style::default().fg(Color::White)),
                    Cell::from(format!("{} ms", format_count(ct.flush_ticks)))
                        .style(Style::default().fg(Color::White)),
                ]),
                Row::new(vec![
                    Cell::from("IO Ticks").style(Style::default().fg(Color::DarkGray)),
                    Cell::from(format!("{} ms", format_count(ct.io_ticks)))
                        .style(Style::default().fg(Color::White)),
                    Cell::from(format!("weighted {} ms", format_count(ct.time_in_queue)))
                        .style(Style::default().fg(Color::White)),
                ]),
            ];

            let widths = [
                Constraint::Length(14),
                Constraint::Length(18),
                Constraint::Length(22),
            ];
            let header = Row::new(vec![
                Cell::from("Counter").style(
                    Style::default()
                        .fg(Color::Cyan)
                        .add_modifier(Modifier::BOLD),
                ),
                Cell::from("Read").style(
                    Style::default()
                        .fg(Color::Green)
                        .add_modifier(Modifier::BOLD),
                ),
                Cell::from("Write").style(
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
    // Process IO TOP mode
    // ========================================================================

    fn render_proc_io(&self, frame: &mut Frame, area: Rect, snap: &IoSnapshot) {
        let chunks = Layout::default()
            .direction(Direction::Vertical)
            .constraints([
                Constraint::Length(3), // Header
                Constraint::Min(5),    // Process table
            ])
            .split(area);

        // Header
        {
            let block = Block::default()
                .title(" Process IO TOP ")
                .borders(Borders::ALL)
                .border_style(Style::default().fg(Color::Cyan));
            let inner = block.inner(chunks[0]);
            frame.render_widget(block, chunks[0]);

            let active_count = snap
                .proc_ios
                .iter()
                .filter(|p| p.read_bytes_per_sec > 0.0 || p.write_bytes_per_sec > 0.0)
                .count();

            let line = Line::from(vec![
                Span::styled(
                    format!(" {} processes with IO", snap.proc_ios.len()),
                    Style::default()
                        .fg(Color::White)
                        .add_modifier(Modifier::BOLD),
                ),
                Span::styled(
                    format!(" ({} active)", active_count),
                    Style::default().fg(Color::DarkGray),
                ),
            ]);
            frame.render_widget(Paragraph::new(line), inner);
        }

        // Process table
        {
            let header_cells = [
                "PID",
                "USER",
                "COMMAND",
                "Read/s",
                "Write/s",
                "Total Read",
                "Total Write",
                "SysR/s",
                "SysW/s",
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

            let procs: Vec<&ProcessIo> = snap.proc_ios.iter().skip(self.proc_scroll).collect();

            let rows: Vec<Row> = procs
                .iter()
                .enumerate()
                .map(|(idx, proc)| {
                    let row_style = if idx == 0 && self.proc_scroll == 0 {
                        Style::default()
                            .fg(Color::Yellow)
                            .add_modifier(Modifier::BOLD)
                    } else {
                        Style::default().fg(Color::White)
                    };

                    Row::new(vec![
                        Cell::from(format!("{}", proc.pid)).style(row_style),
                        Cell::from(proc.user.clone()).style(Style::default().fg(Color::DarkGray)),
                        Cell::from(proc.comm.clone()).style(row_style),
                        Cell::from(format_rate(proc.read_bytes_per_sec))
                            .style(Style::default().fg(Color::Green)),
                        Cell::from(format_rate(proc.write_bytes_per_sec))
                            .style(Style::default().fg(Color::Blue)),
                        Cell::from(format_bytes(proc.read_bytes))
                            .style(Style::default().fg(Color::DarkGray)),
                        Cell::from(format_bytes(proc.write_bytes))
                            .style(Style::default().fg(Color::DarkGray)),
                        Cell::from(format!("{:.0}", proc.syscr_per_sec)).style(row_style),
                        Cell::from(format!("{:.0}", proc.syscw_per_sec)).style(row_style),
                    ])
                })
                .collect();

            let widths = [
                Constraint::Length(8),  // PID
                Constraint::Length(10), // USER
                Constraint::Length(16), // COMMAND
                Constraint::Length(10), // Read/s
                Constraint::Length(10), // Write/s
                Constraint::Length(11), // Total Read
                Constraint::Length(11), // Total Write
                Constraint::Length(8),  // SysR/s
                Constraint::Min(8),     // SysW/s
            ];

            let table = Table::new(rows, widths).header(header).block(
                Block::default()
                    .title(" Processes (sorted by IO rate) ")
                    .borders(Borders::ALL)
                    .border_style(Style::default().fg(Color::DarkGray)),
            );

            frame.render_widget(table, chunks[1]);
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
        for (keys, desc) in keymap::module_help_rows("IO") {
            lines.push(Line::from(vec![
                Span::styled(format!("  {:<13}", keys), ks),
                Span::styled(desc, ds),
            ]));
        }
        lines.extend(vec![
            Line::from(""),
            Line::from(vec![Span::styled("  Device Metrics:", hs)]),
            Line::from(vec![
                Span::styled("  r/s         ", ks),
                Span::styled("Read IOPS (I/O operations per second)", ds),
            ]),
            Line::from(vec![
                Span::styled("  w/s         ", ks),
                Span::styled("Write IOPS", ds),
            ]),
            Line::from(vec![
                Span::styled("  rMB/s       ", ks),
                Span::styled("Read throughput (megabytes/sec)", ds),
            ]),
            Line::from(vec![
                Span::styled("  wMB/s       ", ks),
                Span::styled("Write throughput (megabytes/sec)", ds),
            ]),
            Line::from(vec![
                Span::styled("  r_await     ", ks),
                Span::styled("Avg read latency (ms per I/O)", ds),
            ]),
            Line::from(vec![
                Span::styled("  w_await     ", ks),
                Span::styled("Avg write latency (ms per I/O)", ds),
            ]),
            Line::from(vec![
                Span::styled("  aqu-sz      ", ks),
                Span::styled("Average I/O queue depth", ds),
            ]),
            Line::from(vec![
                Span::styled("  %util       ", ks),
                Span::styled("Device utilization (100% = saturated)", ds),
            ]),
            Line::from(""),
            Line::from(vec![Span::styled("  Process IO Columns:", hs)]),
            Line::from(vec![
                Span::styled("  IO_R/IO_W   ", ks),
                Span::styled("Bytes read/written per interval", ds),
            ]),
            Line::from(vec![
                Span::styled("  SYSCR/SYSCW  ", ks),
                Span::styled("Read/write syscall count per interval", ds),
            ]),
            Line::from(""),
            Line::from(vec![Span::styled("  USE band:", hs)]),
            Line::from(vec![
                Span::styled("  U           ", ks),
                Span::styled("Utilization: IOPS, throughput, top device %util", ds),
            ]),
            Line::from(vec![
                Span::styled("  S           ", ks),
                Span::styled("Saturation: queue depth, await, in-flight, PSI io", ds),
            ]),
            Line::from(vec![
                Span::styled("  E           ", ks),
                Span::styled("Errors: none — diskstats exposes no error counter", ds),
            ]),
            Line::from(""),
        ]);
        crate::framework::widgets::draw_help_overlay(frame, area, " Help - IO Monitor ", lines);
    }

    // ========================================================================
}

// ============================================================================
// Helper functions
// ============================================================================

/// Create a counter row for Read/Write table
fn counter_row<'a>(label: &'a str, read: u64, write: u64) -> Row<'a> {
    Row::new(vec![
        Cell::from(label).style(Style::default().fg(Color::DarkGray)),
        Cell::from(format_count(read)).style(Style::default().fg(Color::White)),
        Cell::from(format_count(write)).style(Style::default().fg(Color::White)),
    ])
}
