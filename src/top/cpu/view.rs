// CPU monitoring - view rendering
//
// Provides three display modes:
// 1. BarChart mode: Per-CPU utilization bar chart with tab-switchable metrics
// 2. Table mode: Traditional per-CPU detailed table with pagination
// 3. Topology mode: Socket → Core → Thread tree structure
//
// Supports CPU frequency and topology display as new features.

use std::borrow::Cow;
use std::cell::Cell;

use ratatui::{
    Frame,
    layout::{Constraint, Direction, Layout, Rect},
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::{Block, Borders, Paragraph, Row, Table, Tabs},
};

use super::background::CpuSnapshot;
use super::collector::CpuUsage;
use crate::framework::keymap;
use crate::framework::widgets::{
    PSI_CPU_SOME, UseBand, UseCell, UseLevel, psi_cell, render_use_band, usage_color, use_level,
};

/// Ordering of the per-CPU entries. The usage variants order by whatever
/// [`BarChartMetric`] is currently selected, so `s` / `S` stay meaningful in
/// every metric.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CpuSortBy {
    CpuId,
    UsageDesc,
    UsageAsc,
}

impl CpuSortBy {
    pub fn all() -> &'static [CpuSortBy] {
        &[CpuSortBy::CpuId, CpuSortBy::UsageDesc, CpuSortBy::UsageAsc]
    }

    pub fn index(&self) -> usize {
        match self {
            CpuSortBy::CpuId => 0,
            CpuSortBy::UsageDesc => 1,
            CpuSortBy::UsageAsc => 2,
        }
    }

    pub fn label(&self) -> &'static str {
        match self {
            CpuSortBy::CpuId => "CPU id",
            CpuSortBy::UsageDesc => "Metric ↓",
            CpuSortBy::UsageAsc => "Metric ↑",
        }
    }

    pub fn next(&self) -> Self {
        let all = Self::all();
        all[(self.index() + 1) % all.len()]
    }

    pub fn prev(&self) -> Self {
        let all = Self::all();
        all[(self.index() + all.len() - 1) % all.len()]
    }
}

/// Metric displayed in BarChart mode, switchable via `Tab` / `BackTab`
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BarChartMetric {
    Total,
    User,
    System,
    Irq,
    Softirq,
    Iowait,
    Idle,
}

impl BarChartMetric {
    pub fn all() -> &'static [BarChartMetric] {
        &[
            BarChartMetric::Total,
            BarChartMetric::User,
            BarChartMetric::System,
            BarChartMetric::Irq,
            BarChartMetric::Softirq,
            BarChartMetric::Iowait,
            BarChartMetric::Idle,
        ]
    }

    pub fn index(&self) -> usize {
        match self {
            BarChartMetric::Total => 0,
            BarChartMetric::User => 1,
            BarChartMetric::System => 2,
            BarChartMetric::Irq => 3,
            BarChartMetric::Softirq => 4,
            BarChartMetric::Iowait => 5,
            BarChartMetric::Idle => 6,
        }
    }

    pub fn label(&self) -> &str {
        match self {
            BarChartMetric::Total => "Total%",
            BarChartMetric::User => "User%",
            BarChartMetric::System => "System%",
            BarChartMetric::Irq => "IRQ%",
            BarChartMetric::Softirq => "SoftIRQ%",
            BarChartMetric::Iowait => "IOWait%",
            BarChartMetric::Idle => "Idle%",
        }
    }

    pub fn next(&self) -> Self {
        let all = Self::all();
        let idx = (self.index() + 1) % all.len();
        all[idx]
    }

    pub fn prev(&self) -> Self {
        let all = Self::all();
        let idx = if self.index() == 0 {
            all.len() - 1
        } else {
            self.index() - 1
        };
        all[idx]
    }

    /// Extract the relevant value from a CpuUsage
    pub fn value(&self, u: &CpuUsage) -> f64 {
        match self {
            BarChartMetric::Total => u.total,
            BarChartMetric::User => u.user,
            BarChartMetric::System => u.system,
            BarChartMetric::Irq => u.irq,
            BarChartMetric::Softirq => u.softirq,
            BarChartMetric::Iowait => u.iowait,
            BarChartMetric::Idle => u.idle,
        }
    }

    /// Color for bar based on metric type and value
    pub fn bar_color(&self, val: f64) -> Color {
        match self {
            BarChartMetric::Idle => {
                // For idle, high is good (green), low is bad (red)
                if val >= 75.0 {
                    Color::Green
                } else if val >= 50.0 {
                    Color::LightGreen
                } else if val >= 25.0 {
                    Color::Yellow
                } else if val >= 10.0 {
                    Color::LightRed
                } else {
                    Color::Red
                }
            }
            _ => usage_color(val),
        }
    }
}

/// Display modes for CPU monitoring
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CpuViewMode {
    BarChart,
    Table,
    Topology,
}

impl CpuViewMode {
    pub fn next(&self) -> Self {
        match self {
            CpuViewMode::BarChart => CpuViewMode::Table,
            CpuViewMode::Table => CpuViewMode::Topology,
            CpuViewMode::Topology => CpuViewMode::BarChart,
        }
    }

    pub fn prev(&self) -> Self {
        match self {
            CpuViewMode::BarChart => CpuViewMode::Topology,
            CpuViewMode::Table => CpuViewMode::BarChart,
            CpuViewMode::Topology => CpuViewMode::Table,
        }
    }
}

/// CPU view state
pub struct CpuView {
    pub mode: CpuViewMode,
    pub current_page: usize,
    /// Per-page capacity, auto-computed from screen dimensions on each render.
    /// Cell allows write-back from `&self` render methods.
    pub per_page: Cell<usize>,
    /// Current metric shown in BarChart mode
    pub bar_metric: BarChartMetric,
    /// Ordering of the per-CPU grid (`s` / `S`)
    pub sort_by: CpuSortBy,
    /// Whether the help overlay is visible
    pub show_help: bool,
}

/// USE band for CPU: busy time and its breakdown are utilization, load/PSI/
/// steal say how much work is queued behind the CPUs, and a frequency drop on
/// a busy core is the degradation signal.
fn use_band(snap: &CpuSnapshot) -> UseBand {
    let usages = &snap.usages;
    let n = usages.len().max(1) as f64;
    // The first tick has no /proc/stat baseline, so deltas can come out
    // slightly negative (or as -0.0) — clamp instead of printing "-0.0%".
    let avg = |f: fn(&CpuUsage) -> f64| {
        let v = usages.iter().map(f).sum::<f64>() / n;
        if v <= 0.0 { 0.0 } else { v }
    };

    let busy = avg(|c| c.total);
    let user = avg(|c| c.user);
    let system = avg(|c| c.system);
    let irq = avg(|c| c.irq);
    let softirq = avg(|c| c.softirq);
    let iowait = avg(|c| c.iowait);
    let steal = avg(|c| c.steal);
    let freq = avg(|c| c.freq_mhz);
    let max_freq = usages.iter().map(|c| c.max_freq_mhz).fold(0.0, f64::max);

    let mut util = vec![
        UseCell::new("cpus", usages.len().to_string(), UseLevel::Normal),
        UseCell::pct("busy", busy, (80.0, 95.0)),
        UseCell::new(
            "usr/sys",
            format!("{:.0}/{:.0}%", user, system),
            UseLevel::Normal,
        ),
        UseCell::new(
            "irq/si",
            format!("{:.1}/{:.1}%", irq, softirq),
            UseLevel::Normal,
        ),
        UseCell::pct("iowait", iowait, (10.0, 30.0)),
    ];
    if max_freq > 0.0 {
        util.push(UseCell::new(
            "freq",
            format!("{:.1}/{:.1}G", freq / 1000.0, max_freq / 1000.0),
            UseLevel::Normal,
        ));
    }

    let load = match snap.load1 {
        Some(l) => {
            let per_cpu = l / n;
            UseCell::new(
                "load/cpu",
                format!("{:.2}", per_cpu),
                use_level(per_cpu, (1.0, 2.0)),
            )
        }
        None => UseCell::na_note("load/cpu", "replay"),
    };
    let sat = vec![
        load,
        psi_cell(
            "psi-cpu",
            snap.psi.cpu_some,
            snap.psi.available,
            snap.replay,
            PSI_CPU_SOME,
        ),
        UseCell::pct("steal", steal, (0.5, 5.0)),
    ];

    // A busy core below 90% of its max frequency is running degraded
    // (turbo/thermal limits); cpufreq is not always readable, hence the check.
    let freq_drop = usages
        .iter()
        .filter(|c| c.max_freq_mhz > 0.0 && c.total > 50.0 && c.freq_mhz < c.max_freq_mhz * 0.9)
        .count();
    let err = if max_freq > 0.0 {
        vec![UseCell::new(
            "freq-drop",
            freq_drop.to_string(),
            if freq_drop > 0 {
                UseLevel::Warn
            } else {
                UseLevel::Normal
            },
        )]
    } else {
        vec![UseCell::na("freq-drop")]
    };

    UseBand::new(util, sat, err)
}

impl CpuView {
    pub fn new(per_page: Option<usize>) -> Self {
        Self {
            mode: CpuViewMode::BarChart,
            current_page: 0,
            per_page: Cell::new(per_page.unwrap_or(64)),
            bar_metric: BarChartMetric::Total,
            sort_by: CpuSortBy::CpuId,
            show_help: false,
        }
    }

    fn per_page(&self) -> usize {
        self.per_page.get().max(1)
    }

    pub fn next_page(&mut self, total: usize) {
        let pp = self.per_page();
        let total_pages = total.div_ceil(pp);
        if total_pages > 0 {
            self.current_page = (self.current_page + 1) % total_pages;
        }
    }

    pub fn prev_page(&mut self, total: usize) {
        let pp = self.per_page();
        let total_pages = total.div_ceil(pp);
        if total_pages > 0 && self.current_page > 0 {
            self.current_page -= 1;
        } else if total_pages > 0 {
            self.current_page = total_pages - 1;
        }
    }

    /// Jump to the first page (`g` in the shared key standard).
    pub fn first_page(&mut self) {
        self.current_page = 0;
    }

    /// Jump to the last page (`G` in the shared key standard).
    pub fn last_page(&mut self, total: usize) {
        let pp = self.per_page();
        let total_pages = total.div_ceil(pp);
        if total_pages > 0 {
            self.current_page = total_pages - 1;
        }
    }

    /// Switch to next bar chart metric (Tab key)
    pub fn next_metric(&mut self) {
        self.bar_metric = self.bar_metric.next();
    }

    /// Switch to previous bar chart metric (Shift+Tab)
    pub fn prev_metric(&mut self) {
        self.bar_metric = self.bar_metric.prev();
    }

    /// Cycle the per-CPU ordering (`s`).
    pub fn next_sort(&mut self) {
        self.sort_by = self.sort_by.next();
        self.current_page = 0;
    }

    /// Cycle the per-CPU ordering backwards (`S`).
    pub fn prev_sort(&mut self) {
        self.sort_by = self.sort_by.prev();
        self.current_page = 0;
    }

    /// Order a snapshot's per-CPU entries for display. `CpuId` keeps the
    /// collector's natural order (and avoids a clone); usage ordering follows
    /// the currently displayed metric so the grid is sorted by what the user
    /// is actually looking at. Ties fall back to CPU id for a stable layout.
    fn ordered_usages<'a>(&self, usages: &'a [CpuUsage]) -> Cow<'a, [CpuUsage]> {
        if self.sort_by == CpuSortBy::CpuId {
            return Cow::Borrowed(usages);
        }
        let mut out = usages.to_vec();
        let metric = self.bar_metric;
        let desc = self.sort_by == CpuSortBy::UsageDesc;
        out.sort_by(|a, b| {
            let by_value = if desc {
                metric.value(b).total_cmp(&metric.value(a))
            } else {
                metric.value(a).total_cmp(&metric.value(b))
            };
            by_value.then_with(|| a.cpu_id.cmp(&b.cpu_id))
        });
        Cow::Owned(out)
    }

    /// Render the CPU view into the given area
    pub fn render(&self, frame: &mut Frame, area: Rect, snap: &CpuSnapshot) {
        let usages = self.ordered_usages(&snap.usages);
        let usages: &[CpuUsage] = usages.as_ref();
        let chunks = Layout::default()
            .direction(Direction::Vertical)
            .constraints([Constraint::Length(UseBand::HEIGHT), Constraint::Min(0)])
            .split(area);

        // USE band first so utilization / saturation / errors are readable in
        // every mode.
        render_use_band(frame, chunks[0], &use_band(snap));

        match self.mode {
            CpuViewMode::BarChart => self.render_barchart(frame, chunks[1], usages),
            CpuViewMode::Table => self.render_table(frame, chunks[1], usages),
            CpuViewMode::Topology => self.render_topology(frame, chunks[1], usages),
        }

        if self.show_help {
            self.render_help_overlay(frame, area);
        }
    }

    /// Render numeric mode: per-CPU metric values displayed as colored numbers.
    ///
    /// Each row shows: `CPU0   42.3%` with color based on the value.
    /// Automatically splits into multiple columns when CPUs exceed available height.
    fn render_barchart(&self, frame: &mut Frame, area: Rect, usages: &[CpuUsage]) {
        let chunks = Layout::default()
            .direction(Direction::Vertical)
            .constraints([
                Constraint::Length(3), // Tab bar for metric selection
                Constraint::Min(5),    // Per-CPU numeric data area
            ])
            .split(area);

        // 1. Tab bar for metric selection
        let tab_titles: Vec<Line> = BarChartMetric::all()
            .iter()
            .map(|m| Line::from(format!(" {} ", m.label())))
            .collect();

        let tabs = Tabs::new(tab_titles)
            .block(
                Block::default()
                    .borders(Borders::ALL)
                    .title(" CPU Monitor "),
            )
            .select(self.bar_metric.index())
            .style(Style::default().fg(Color::Gray))
            .highlight_style(
                Style::default()
                    .fg(Color::Yellow)
                    .add_modifier(Modifier::BOLD),
            )
            .divider(Span::raw("│"));
        frame.render_widget(tabs, chunks[0]);

        // 2. Paging geometry; per_page is derived from the data area size.
        let total_cpus = usages.len();
        let metric = self.bar_metric;

        // The title carries the page counter, so measure with a plain box.
        let probe = Block::default().borders(Borders::ALL);
        let inner_area = probe.inner(chunks[1]);

        let available_height = inner_area.height as usize;
        let available_width = inner_area.width as usize;

        // Label width based on global max CPU id (stable across pages).
        let global_max_cpu_id = usages.iter().map(|u| u.cpu_id).max().unwrap_or(0);
        let cpu_id_digits = if global_max_cpu_id == 0 {
            1
        } else {
            ((global_max_cpu_id as f64).log10().floor() as usize) + 1
        };
        let label_width = 3 + cpu_id_digits; // "CPUxxx"
        // Each entry: " CPUxxx " (1 + label_width + 1) + " xxx.xx%" (8) = label_width + 10.
        let entry_width = label_width + 10;
        let col_width = entry_width; // separator handled by Constraint::Length(1)

        let rows_per_col = available_height.max(1);
        let cols_fit = if available_width == 0 {
            1
        } else {
            ((available_width + 1) / (col_width + 1)).max(1)
        };
        let per_page = (rows_per_col * cols_fit).max(1);
        self.per_page.set(per_page);

        let total_pages = total_cpus.div_ceil(per_page);
        let current_page = self.current_page.min(total_pages.saturating_sub(1));

        let outer_block = Block::default().borders(Borders::ALL).title(format!(
            " {} per CPU │ Page {}/{} │ Sort: {} ",
            metric.label(),
            current_page + 1,
            total_pages.max(1),
            self.sort_by.label()
        ));
        frame.render_widget(outer_block, chunks[1]);

        if available_height == 0 || available_width == 0 || total_cpus == 0 {
            return;
        }

        // Get the page slice of CPUs
        let start_idx = current_page * per_page;
        let end_idx = (start_idx + per_page).min(total_cpus);
        let page_usages = &usages[start_idx..end_idx];
        let page_count = page_usages.len();

        if page_count == 0 {
            return;
        }

        // Multi-column layout: fixed-width columns + 1-char separators.
        let num_cols = page_count.div_ceil(rows_per_col).max(1).min(cols_fit);

        let col_constraints: Vec<Constraint> = (0..num_cols)
            .flat_map(|i| {
                let mut v = vec![Constraint::Length(col_width as u16)];
                if i < num_cols - 1 {
                    v.push(Constraint::Length(1));
                }
                v
            })
            .collect();

        let col_areas = Layout::default()
            .direction(Direction::Horizontal)
            .constraints(col_constraints)
            .split(inner_area);

        // Render each column
        for col in 0..num_cols {
            let col_start = col * rows_per_col;
            let col_end = ((col + 1) * rows_per_col).min(page_count);
            if col_start >= page_count {
                break;
            }
            let col_usages = &page_usages[col_start..col_end];
            let area_idx = col * 2; // skip separator areas
            if area_idx >= col_areas.len() {
                break;
            }
            let col_area = col_areas[area_idx];

            // Build lines: each CPU gets one row showing "CPUxxx  xxx.x%"
            let lines: Vec<Line> = col_usages
                .iter()
                .map(|u| {
                    let val = metric.value(u);
                    let color = metric.bar_color(val);
                    let label = format!(
                        "{:<width$}",
                        format!("CPU{}", u.cpu_id),
                        width = label_width
                    );

                    Line::from(vec![
                        Span::styled(format!(" {}", label), Style::default().fg(Color::DarkGray)),
                        Span::styled(
                            format!(" {:>6.2}%", val),
                            Style::default().fg(color).add_modifier(Modifier::BOLD),
                        ),
                    ])
                })
                .collect();

            let paragraph = Paragraph::new(lines);
            frame.render_widget(paragraph, col_area);
        }

        // No per-module hint bar here: module keys are documented in the help
        // overlay (`h`), and the runner already renders the global hint bar.
    }

    /// Render table mode: traditional per-CPU table with pagination
    fn render_table(&self, frame: &mut Frame, area: Rect, usages: &[CpuUsage]) {
        let total_cpus = usages.len();

        let chunks = Layout::default()
            .direction(Direction::Vertical)
            .constraints([
                Constraint::Length(3), // Title
                Constraint::Min(0),    // Table
            ])
            .split(area);

        // Per-page = visible body rows. Table widget consumes: 2 border lines,
        // 1 header line, 1 header bottom_margin = 4 lines of overhead.
        let table_h = chunks[1].height as usize;
        let per_page = table_h.saturating_sub(4).max(1);
        self.per_page.set(per_page);

        let total_pages = total_cpus.div_ceil(per_page);
        let current_page = self.current_page.min(total_pages.saturating_sub(1));

        let start_idx = current_page * per_page;
        let end_idx = (start_idx + per_page).min(total_cpus);
        let page_usages = if total_cpus > 0 {
            &usages[start_idx..end_idx]
        } else {
            &[]
        };

        // Title
        let title = format!(
            " CPU Table | Page {}/{} | CPUs {}-{}/{} | Sort: {} ",
            current_page + 1,
            total_pages.max(1),
            start_idx,
            end_idx.saturating_sub(1),
            total_cpus,
            self.sort_by.label()
        );
        let title_widget = Paragraph::new(title)
            .block(Block::default().borders(Borders::ALL))
            .style(
                Style::default()
                    .fg(Color::Cyan)
                    .add_modifier(Modifier::BOLD),
            );
        frame.render_widget(title_widget, chunks[0]);

        // Table
        let header = Row::new(vec![
            "CPU",
            "TOTAL%",
            "USR%",
            "SYS%",
            "IRQ%",
            "SOFT%",
            "IOWAIT%",
            "STEAL%",
            "GUEST%",
            "IDLE%",
            "FREQ(MHz)",
            "SOCK",
            "CORE",
            "NUMA",
        ])
        .style(
            Style::default()
                .fg(Color::Yellow)
                .add_modifier(Modifier::BOLD),
        )
        .bottom_margin(1);

        let rows: Vec<Row> = page_usages
            .iter()
            .map(|usage| {
                let color = usage_color(usage.total);
                let (sock, core, numa) = if let Some(ref topo) = usage.topology {
                    (
                        format!("{}", topo.socket_id),
                        format!("{}", topo.core_id),
                        format!("{}", topo.numa_node),
                    )
                } else {
                    ("-".into(), "-".into(), "-".into())
                };

                Row::new(vec![
                    format!("CPU{}", usage.cpu_id),
                    format!("{:>6.2}", usage.total),
                    format!("{:>5.2}", usage.user),
                    format!("{:>5.2}", usage.system),
                    format!("{:>5.2}", usage.irq),
                    format!("{:>5.2}", usage.softirq),
                    format!("{:>7.2}", usage.iowait),
                    format!("{:>6.2}", usage.steal),
                    format!("{:>6.2}", usage.guest),
                    format!("{:>5.2}", usage.idle),
                    if usage.freq_mhz > 0.0 {
                        format!("{:.0}", usage.freq_mhz)
                    } else {
                        "-".into()
                    },
                    sock,
                    core,
                    numa,
                ])
                .style(Style::default().fg(color))
            })
            .collect();

        let table = Table::new(
            rows,
            [
                Constraint::Length(8),  // CPU
                Constraint::Length(8),  // TOTAL%
                Constraint::Length(7),  // USR%
                Constraint::Length(7),  // SYS%
                Constraint::Length(7),  // IRQ%
                Constraint::Length(7),  // SOFT%
                Constraint::Length(9),  // IOWAIT%
                Constraint::Length(8),  // STEAL%
                Constraint::Length(8),  // GUEST%
                Constraint::Length(7),  // IDLE%
                Constraint::Length(11), // FREQ
                Constraint::Length(6),  // SOCK
                Constraint::Length(6),  // CORE
                Constraint::Length(6),  // NUMA
            ],
        )
        .header(header)
        .block(Block::default().borders(Borders::ALL));

        frame.render_widget(table, chunks[1]);
    }

    /// Render topology mode: grouped by Socket → NUMA → Core
    fn render_topology(&self, frame: &mut Frame, area: Rect, usages: &[CpuUsage]) {
        let chunks = Layout::default()
            .direction(Direction::Vertical)
            .constraints([
                Constraint::Length(3), // Title
                Constraint::Min(0),    // Topology tree
            ])
            .split(area);

        let title = format!(
            " CPU Topology | [m] switch mode | Sort: {} ",
            self.sort_by.label()
        );
        let title_widget = Paragraph::new(title)
            .block(Block::default().borders(Borders::ALL))
            .style(
                Style::default()
                    .fg(Color::Cyan)
                    .add_modifier(Modifier::BOLD),
            );
        frame.render_widget(title_widget, chunks[0]);

        // Group by socket → NUMA → core
        let mut socket_map: std::collections::BTreeMap<
            usize,
            std::collections::BTreeMap<usize, Vec<&CpuUsage>>,
        > = std::collections::BTreeMap::new();

        for usage in usages {
            if let Some(ref topo) = usage.topology {
                socket_map
                    .entry(topo.socket_id)
                    .or_default()
                    .entry(topo.numa_node)
                    .or_default()
                    .push(usage);
            }
        }

        let mut lines: Vec<Line> = Vec::new();

        for (socket_id, numa_map) in &socket_map {
            lines.push(Line::from(vec![Span::styled(
                format!("╔═ Socket {} ", socket_id),
                Style::default()
                    .fg(Color::Yellow)
                    .add_modifier(Modifier::BOLD),
            )]));

            for (numa_id, cpus) in numa_map {
                let avg_usage = cpus.iter().map(|c| c.total).sum::<f64>() / cpus.len() as f64;
                let color = usage_color(avg_usage);

                lines.push(Line::from(vec![
                    Span::raw("║ "),
                    Span::styled(
                        format!("├─ NUMA {} ", numa_id),
                        Style::default().fg(Color::Cyan),
                    ),
                    Span::styled(
                        format!("({} CPUs, avg {:.1}%)", cpus.len(), avg_usage),
                        Style::default().fg(color),
                    ),
                ]));

                // Show CPUs as compact heatmap-like line
                let mut cpu_spans: Vec<Span> = vec![Span::raw("║   ")];
                for cpu in cpus {
                    let blocks = ['▁', '▂', '▃', '▄', '▅', '▆', '▇', '█'];
                    let idx = ((cpu.total / 100.0) * (blocks.len() - 1) as f64)
                        .round()
                        .clamp(0.0, (blocks.len() - 1) as f64)
                        as usize;
                    let ch = blocks[idx];
                    let color = usage_color(cpu.total);
                    cpu_spans.push(Span::styled(ch.to_string(), Style::default().fg(color)));
                }
                lines.push(Line::from(cpu_spans));
            }

            lines.push(Line::from(Span::styled(
                "╚═",
                Style::default().fg(Color::Yellow),
            )));
            lines.push(Line::from(""));
        }

        let topo_widget = Paragraph::new(lines).block(
            Block::default()
                .borders(Borders::ALL)
                .title(" Socket → NUMA → Core "),
        );
        frame.render_widget(topo_widget, chunks[1]);
    }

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
        for (keys, desc) in keymap::module_help_rows("CPU") {
            lines.push(Line::from(vec![
                Span::styled(format!("  {:<13}", keys), ks),
                Span::styled(desc, ds),
            ]));
        }
        lines.extend(vec![
            Line::from(""),
            Line::from(vec![Span::styled("  Sort (s/S):", hs)]),
            Line::from(vec![
                Span::styled("  CPU id      ", ks),
                Span::styled("Natural CPU number order", ds),
            ]),
            Line::from(vec![
                Span::styled("  Metric ↓    ", ks),
                Span::styled("Busiest first, by the selected metric", ds),
            ]),
            Line::from(vec![
                Span::styled("  Metric ↑    ", ks),
                Span::styled("Idlest first, by the selected metric", ds),
            ]),
            Line::from(""),
            Line::from(vec![Span::styled("  Metrics (Tab/Shift-Tab):", hs)]),
            Line::from(vec![
                Span::styled("  Total%      ", ks),
                Span::styled("Overall CPU utilization (100% - idle%)", ds),
            ]),
            Line::from(vec![
                Span::styled("  User%       ", ks),
                Span::styled("Time in user-space (application code)", ds),
            ]),
            Line::from(vec![
                Span::styled("  System%     ", ks),
                Span::styled("Time in kernel-space (syscalls, kernel)", ds),
            ]),
            Line::from(vec![
                Span::styled("  IRQ%        ", ks),
                Span::styled("Time handling hardware interrupts", ds),
            ]),
            Line::from(vec![
                Span::styled("  SoftIRQ%    ", ks),
                Span::styled("Time handling software interrupts", ds),
            ]),
            Line::from(vec![
                Span::styled("  IOWait%     ", ks),
                Span::styled("Time waiting for I/O completion", ds),
            ]),
            Line::from(vec![
                Span::styled("  Idle%       ", ks),
                Span::styled("Time CPU was idle", ds),
            ]),
            Line::from(""),
            Line::from(vec![Span::styled("  Table columns:", hs)]),
            Line::from(vec![
                Span::styled("  STEAL%      ", ks),
                Span::styled("Time stolen by hypervisor for other VMs", ds),
            ]),
            Line::from(vec![
                Span::styled("  GUEST%      ", ks),
                Span::styled("Time running guest VM vCPU", ds),
            ]),
            Line::from(vec![
                Span::styled("  FREQ(MHz)   ", ks),
                Span::styled("Current CPU frequency", ds),
            ]),
            Line::from(vec![
                Span::styled("  SOCK/CORE   ", ks),
                Span::styled("Physical socket and core ID", ds),
            ]),
            Line::from(vec![
                Span::styled("  NUMA        ", ks),
                Span::styled("NUMA node assignment", ds),
            ]),
            Line::from(""),
            Line::from(vec![Span::styled("  USE band:", hs)]),
            Line::from(vec![
                Span::styled("  U           ", ks),
                Span::styled("Utilization: busy% and its usr/sys/irq breakdown", ds),
            ]),
            Line::from(vec![
                Span::styled("  S           ", ks),
                Span::styled("Saturation: load per CPU, PSI cpu-some, steal", ds),
            ]),
            Line::from(vec![
                Span::styled("  E           ", ks),
                Span::styled("Errors: freq-drop, busy cores below 90% of max", ds),
            ]),
            Line::from(""),
        ]);
        crate::framework::widgets::draw_help_overlay_sized(
            frame,
            area,
            " Help - CPU Monitor ",
            lines,
            60,
            70,
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::framework::keymap;

    fn usage(cpu_id: usize, total: f64) -> CpuUsage {
        CpuUsage {
            cpu_id,
            total,
            user: total / 2.0,
            system: total / 2.0,
            ..Default::default()
        }
    }

    fn ids(usages: &[CpuUsage]) -> Vec<usize> {
        usages.iter().map(|u| u.cpu_id).collect()
    }

    #[test]
    fn sort_cycles_forward_and_back() {
        assert_eq!(CpuSortBy::CpuId.next(), CpuSortBy::UsageDesc);
        assert_eq!(CpuSortBy::UsageDesc.next(), CpuSortBy::UsageAsc);
        assert_eq!(CpuSortBy::UsageAsc.next(), CpuSortBy::CpuId);
        assert_eq!(CpuSortBy::CpuId.prev(), CpuSortBy::UsageAsc);
        assert_eq!(CpuSortBy::UsageDesc.prev(), CpuSortBy::CpuId);
        for s in CpuSortBy::all() {
            assert_eq!(s.next().prev(), *s);
            assert_eq!(s.prev().next(), *s);
        }
    }

    #[test]
    fn cpu_id_sort_keeps_collector_order_without_reordering() {
        let data = vec![usage(0, 10.0), usage(3, 90.0), usage(1, 50.0)];
        let v = CpuView::new(None);
        assert_eq!(v.sort_by, CpuSortBy::CpuId);
        let out = v.ordered_usages(&data);
        assert!(
            matches!(out, Cow::Borrowed(_)),
            "default sort must not clone"
        );
        assert_eq!(ids(&out), vec![0, 3, 1]);
    }

    #[test]
    fn usage_sorts_follow_the_selected_metric() {
        // Intentionally unsorted input; ties must fall back to CPU id.
        let data = vec![
            usage(5, 40.0),
            usage(2, 90.0),
            usage(7, 90.0),
            usage(1, 10.0),
        ];
        let mut v = CpuView::new(None);

        v.next_sort();
        assert_eq!(v.sort_by, CpuSortBy::UsageDesc);
        assert_eq!(ids(&v.ordered_usages(&data)), vec![2, 7, 5, 1]);

        v.next_sort();
        assert_eq!(v.sort_by, CpuSortBy::UsageAsc);
        assert_eq!(ids(&v.ordered_usages(&data)), vec![1, 5, 2, 7]);

        // The sort key follows the selected metric: CPU0 is busiest overall
        // but CPU1 spends most of its time in user space.
        let mixed = vec![
            CpuUsage {
                cpu_id: 0,
                total: 90.0,
                user: 1.0,
                ..Default::default()
            },
            CpuUsage {
                cpu_id: 1,
                total: 10.0,
                user: 80.0,
                ..Default::default()
            },
        ];
        v.sort_by = CpuSortBy::UsageDesc;
        v.bar_metric = BarChartMetric::Total;
        assert_eq!(ids(&v.ordered_usages(&mixed)), vec![0, 1]);
        v.bar_metric = BarChartMetric::User;
        assert_eq!(ids(&v.ordered_usages(&mixed)), vec![1, 0]);
    }

    #[test]
    fn switching_sort_resets_to_first_page() {
        let mut v = CpuView::new(None);
        v.current_page = 7;
        v.next_sort();
        assert_eq!(v.current_page, 0);
        v.current_page = 3;
        v.prev_sort();
        assert_eq!(v.current_page, 0);
    }

    #[test]
    fn barchart_reaches_the_last_cpu_on_large_hosts() {
        use crate::top::cpu::background::CpuSnapshot;
        use ratatui::{Terminal, backend::TestBackend};

        for cpus in [384usize, 1024] {
            let snap = CpuSnapshot {
                usages: (0..cpus).map(|i| usage(i, 10.0)).collect(),
                ..Default::default()
            };
            let mut v = CpuView::new(None);
            v.last_page(cpus);
            let (w, h) = (160u16, 45u16);
            let area = Rect::new(0, 0, w, h);
            let mut terminal = Terminal::new(TestBackend::new(w, h)).unwrap();
            terminal.draw(|f| v.render(f, area, &snap)).unwrap();
            let buf = terminal.backend().buffer();
            let text = (0..h)
                .map(|y| (0..w).map(|x| buf[(x, y)].symbol()).collect::<String>())
                .collect::<Vec<_>>()
                .join("\n");
            let last = format!("CPU{}", cpus - 1);
            assert!(text.contains(&last), "{last} missing: {text}");
        }
    }

    #[test]
    fn cpu_help_documents_tab_and_sort() {
        let rows = keymap::module_help_rows("CPU");
        let keys: Vec<&str> = rows.iter().map(|(k, _)| *k).collect();
        assert!(keys.iter().any(|k| k.starts_with("Tab")));
        assert!(keys.contains(&"s"));
        assert!(keys.contains(&"S"));
        assert!(rows.iter().any(|(k, d)| *k == "s" && *d == "Sort"));
        assert!(
            rows.iter()
                .any(|(k, d)| k.starts_with("Tab") && *d == "Metric")
        );
    }
}
