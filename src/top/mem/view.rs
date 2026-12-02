// Memory monitoring - view rendering
//
// Provides NUMA memory overview, hugepage detail, vmstat page-fault
// statistics, THP info, and DirectMap/CMA breakdown.

use ratatui::{
    Frame,
    layout::{Constraint, Direction, Layout, Rect},
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::{Block, Borders, Paragraph, Row, Table},
};

use super::background::MemSnapshot;
use super::collector::{GlobalHugepages, HugepagesInfo, NumaNodeMemory, VmstatInfo};
use crate::framework::keymap;
use crate::framework::widgets::{
    PSI_MEM_FULL, PSI_MEM_SOME, UseBand, UseCell, UseLevel, format_bytes, format_bytes_short,
    psi_cell, render_use_band, usage_color, use_level,
};

/// USE band for memory: how much is in use, how much work is blocked on
/// reclaim/swap, and the allocation failures that degrade the system.
fn use_band(snap: &MemSnapshot) -> UseBand {
    let total_kb: u64 = snap.numa_info.iter().map(|n| n.total).sum();
    let used_kb: u64 = snap.numa_info.iter().map(|n| n.used).sum();
    let slab_kb: u64 = snap.numa_info.iter().map(|n| n.slab).sum();
    let used_pct = if total_kb > 0 {
        used_kb as f64 / total_kb as f64 * 100.0
    } else {
        0.0
    };
    let hp = &snap.global_hugepages;

    let util = vec![
        UseCell::pct("used", used_pct, (80.0, 90.0)),
        UseCell::new("slab", format_bytes_short(slab_kb * 1024), UseLevel::Normal),
        UseCell::new(
            "hugetlb",
            format!(
                "{}/{}",
                hp.hugepages_total.saturating_sub(hp.hugepages_free),
                hp.hugepages_total
            ),
            UseLevel::Normal,
        ),
    ];

    let v = &snap.vmstat;
    let sat = vec![
        psi_cell(
            "psi-mem",
            snap.psi.mem_some,
            snap.psi.available,
            snap.replay,
            PSI_MEM_SOME,
        ),
        psi_cell(
            "psi-mfull",
            snap.psi.mem_full,
            snap.psi.available,
            snap.replay,
            PSI_MEM_FULL,
        ),
        // Direct reclaim blocks the allocating task: the strongest sign that
        // memory pressure has reached the application.
        UseCell::new(
            "direct",
            v.pgsteal_direct_delta.to_string(),
            use_level(v.pgsteal_direct_delta as f64, (1.0, 500.0)),
        ),
        UseCell::new(
            "swap",
            format!("{}/{}", v.pswpin_delta, v.pswpout_delta),
            use_level((v.pswpin_delta + v.pswpout_delta) as f64, (1.0, 100.0)),
        ),
        UseCell::new(
            "c-fail",
            v.compact_fail_delta.to_string(),
            use_level(v.compact_fail_delta as f64, (1.0, 100.0)),
        ),
    ];

    let err = vec![
        UseCell::new(
            "oom",
            v.oom_kill_total.to_string(),
            use_level(v.oom_kill_total as f64, (1.0, 1.0)),
        ),
        UseCell::new(
            "thp-fb",
            v.thp_fault_fallback_delta.to_string(),
            use_level(v.thp_fault_fallback_delta as f64, (1.0, 100.0)),
        ),
        UseCell::new(
            "thp-fail",
            v.thp_collapse_alloc_failed_delta.to_string(),
            use_level(v.thp_collapse_alloc_failed_delta as f64, (1.0, 100.0)),
        ),
        UseCell::new(
            "hp-surp",
            hp.hugepages_surp.to_string(),
            use_level(hp.hugepages_surp as f64, (1.0, 1.0)),
        ),
    ];

    UseBand::new(util, sat, err)
}

/// Memory view state (scroll only, no mode switching)
pub struct MemView {
    pub scroll_offset: usize,
    /// Whether the help overlay is visible
    pub show_help: bool,
}

impl Default for MemView {
    fn default() -> Self {
        Self::new()
    }
}

impl MemView {
    pub fn new() -> Self {
        Self {
            scroll_offset: 0,
            show_help: false,
        }
    }

    /// Render the memory view
    pub fn render(&self, frame: &mut Frame, area: Rect, snap: &MemSnapshot) {
        // Help overlay takes priority
        if self.show_help {
            self.render_help_overlay(frame, area);
            return;
        }

        let numa_info = &snap.numa_info;
        // Calculate dynamic NUMA section height
        let mut numa_lines_count = 0;
        for node in numa_info {
            numa_lines_count += 1; // Main line
            if node.has_hugepages() {
                numa_lines_count += 1; // Hugepage line
            }
        }
        // Swap + DirectMap lines
        if !numa_info.is_empty() {
            numa_lines_count += 2;
        }
        let numa_height = (numa_lines_count + 2) as u16;
        let numa_height = numa_height.max(4).min(area.height / 3);

        let chunks = Layout::default()
            .direction(Direction::Vertical)
            .constraints([
                Constraint::Length(3),               // Title
                Constraint::Length(UseBand::HEIGHT), // USE band
                Constraint::Length(numa_height),     // NUMA + Memory overview
                Constraint::Min(0),                  // Detailed memory info
            ])
            .split(area);

        // Title
        let title = format!(
            " Memory Monitor | NUMA Nodes: {} | Total: {} ",
            numa_info.len(),
            format_bytes(snap.total_mem_kb * 1024),
        );
        let title_widget = Paragraph::new(title)
            .block(Block::default().borders(Borders::ALL))
            .style(
                Style::default()
                    .fg(Color::Cyan)
                    .add_modifier(Modifier::BOLD),
            );
        frame.render_widget(title_widget, chunks[0]);

        render_use_band(frame, chunks[1], &use_band(snap));

        // NUMA memory summary (same as before)
        self.render_numa_summary(frame, chunks[2], numa_info);

        // Detailed memory panels: hugepages + vmstat + meminfo details
        self.render_detail_panels(
            frame,
            chunks[3],
            numa_info,
            &snap.global_hugepages,
            &snap.vmstat,
        );
    }

    /// Render NUMA memory overview
    fn render_numa_summary(&self, frame: &mut Frame, area: Rect, numa_info: &[NumaNodeMemory]) {
        let mut numa_lines: Vec<Line> = Vec::new();

        for node in numa_info {
            let used_pct = if node.total > 0 {
                (node.used as f64 / node.total as f64) * 100.0
            } else {
                0.0
            };
            let color = usage_color(used_pct);

            numa_lines.push(Line::from(vec![
                Span::styled(
                    format!("Node{:<2}", node.node_id),
                    Style::default()
                        .fg(Color::Yellow)
                        .add_modifier(Modifier::BOLD),
                ),
                Span::raw(" "),
                Span::styled("total:", Style::default().fg(Color::Gray)),
                Span::raw(format!("{:>8}MB ", node.total / 1024)),
                Span::styled("used:", Style::default().fg(Color::Gray)),
                Span::styled(
                    format!("{:>8}MB", node.used / 1024),
                    Style::default().fg(color),
                ),
                Span::styled(format!("({:>5.1}%) ", used_pct), Style::default().fg(color)),
                Span::styled("free:", Style::default().fg(Color::Gray)),
                Span::raw(format!("{:>8}MB ", node.free / 1024)),
                Span::styled("buff/cache:", Style::default().fg(Color::Gray)),
                Span::raw(format!("{:>8}MB ", node.buff_cache / 1024)),
                Span::styled("avail:", Style::default().fg(Color::Gray)),
                Span::styled(
                    format!("{:>8}MB", node.available / 1024),
                    Style::default().fg(Color::Green),
                ),
            ]));

            // Per-node hugepage line
            let hp_with_pages: Vec<&HugepagesInfo> =
                node.hugepages.iter().filter(|hp| hp.total > 0).collect();

            if !hp_with_pages.is_empty() {
                let mut hp_spans =
                    vec![Span::styled("  HP: ", Style::default().fg(Color::Magenta))];
                for (i, hp) in hp_with_pages.iter().enumerate() {
                    if i > 0 {
                        hp_spans.push(Span::raw(" | "));
                    }
                    hp_spans.push(Span::styled(
                        hp.size_human().to_string(),
                        Style::default().fg(Color::Cyan),
                    ));
                    let mut detail = format!("[T:{} F:{} U:{}", hp.total, hp.free, hp.used());
                    if hp.surplus > 0 {
                        detail.push_str(&format!(" S:{}", hp.surplus));
                    }
                    detail.push(']');
                    hp_spans.push(Span::raw(detail));
                }
                numa_lines.push(Line::from(hp_spans));
            }
        }

        // Swap + Slab/KStack/PgTbl line
        if let Some(node) = numa_info.first() {
            let swap_used = node.swap_total.saturating_sub(node.swap_free);
            let swap_pct = if node.swap_total > 0 {
                (swap_used as f64 / node.swap_total as f64) * 100.0
            } else {
                0.0
            };
            let swap_color = usage_color(swap_pct);
            numa_lines.push(Line::from(vec![
                Span::styled(
                    "Swap  ",
                    Style::default()
                        .fg(Color::Yellow)
                        .add_modifier(Modifier::BOLD),
                ),
                Span::raw(" "),
                Span::styled("total:", Style::default().fg(Color::Gray)),
                Span::raw(format!("{:>8}MB ", node.swap_total / 1024)),
                Span::styled("used:", Style::default().fg(Color::Gray)),
                Span::styled(
                    format!("{:>8}MB", swap_used / 1024),
                    Style::default().fg(swap_color),
                ),
                Span::styled(
                    format!("({:>5.1}%) ", swap_pct),
                    Style::default().fg(swap_color),
                ),
                Span::styled("free:", Style::default().fg(Color::Gray)),
                Span::raw(format!("{:>8}MB ", node.swap_free / 1024)),
                Span::styled(" Slab:", Style::default().fg(Color::Gray)),
                Span::raw(format!("{}MB", node.slab / 1024)),
                Span::styled(" KStack:", Style::default().fg(Color::Gray)),
                Span::raw(format!("{}MB", node.kernel_stack / 1024)),
                Span::styled(" PgTbl:", Style::default().fg(Color::Gray)),
                Span::raw(format!("{}MB", node.page_tables / 1024)),
            ]));

            // DirectMap + CMA line
            let mut dm_spans: Vec<Span> = vec![
                Span::styled(
                    "DMap  ",
                    Style::default()
                        .fg(Color::Yellow)
                        .add_modifier(Modifier::BOLD),
                ),
                Span::raw(" "),
            ];
            if node.directmap_4k > 0 {
                dm_spans.push(Span::styled("4K:", Style::default().fg(Color::Gray)));
                dm_spans.push(Span::raw(format!(
                    "{} ",
                    format_bytes(node.directmap_4k * 1024)
                )));
            }
            if node.directmap_2m > 0 {
                dm_spans.push(Span::styled("2M:", Style::default().fg(Color::Gray)));
                dm_spans.push(Span::raw(format!(
                    "{} ",
                    format_bytes(node.directmap_2m * 1024)
                )));
            }
            if node.directmap_1g > 0 {
                dm_spans.push(Span::styled("1G:", Style::default().fg(Color::Gray)));
                dm_spans.push(Span::raw(format!(
                    "{} ",
                    format_bytes(node.directmap_1g * 1024)
                )));
            }
            if node.cma_total > 0 {
                dm_spans.push(Span::styled(" CMA:", Style::default().fg(Color::Gray)));
                dm_spans.push(Span::raw(format!(
                    "total:{} free:{}",
                    format_bytes(node.cma_total * 1024),
                    format_bytes(node.cma_free * 1024)
                )));
            }
            if node.vmalloc_used > 0 {
                dm_spans.push(Span::styled(" Vmalloc:", Style::default().fg(Color::Gray)));
                dm_spans.push(Span::raw(format_bytes(node.vmalloc_used * 1024)));
            }
            numa_lines.push(Line::from(dm_spans));
        }

        let numa_widget = Paragraph::new(numa_lines).block(
            Block::default()
                .borders(Borders::ALL)
                .title(" NUMA Memory "),
        );
        frame.render_widget(numa_widget, area);
    }

    /// Render detailed memory info panels (hugepages + vmstat + meminfo)
    fn render_detail_panels(
        &self,
        frame: &mut Frame,
        area: Rect,
        numa_info: &[NumaNodeMemory],
        global_hugepages: &GlobalHugepages,
        vmstat: &VmstatInfo,
    ) {
        // Split into left (hugepages + meminfo detail) and right (vmstat)
        let h_chunks = Layout::default()
            .direction(Direction::Horizontal)
            .constraints([
                Constraint::Percentage(50), // Left: hugepages + meminfo
                Constraint::Percentage(50), // Right: vmstat + THP
            ])
            .split(area);

        self.render_left_panel(frame, h_chunks[0], numa_info, global_hugepages);
        self.render_right_panel(frame, h_chunks[1], vmstat);
    }

    /// Left panel: global hugepages + detailed meminfo breakdown
    fn render_left_panel(
        &self,
        frame: &mut Frame,
        area: Rect,
        numa_info: &[NumaNodeMemory],
        global_hugepages: &GlobalHugepages,
    ) {
        let v_chunks = Layout::default()
            .direction(Direction::Vertical)
            .constraints([
                Constraint::Length(8), // Global hugepage summary
                Constraint::Min(0),    // Detailed meminfo breakdown
            ])
            .split(area);

        // Global hugepage table
        let hp = global_hugepages;
        let hp_used = hp.hugepages_total.saturating_sub(hp.hugepages_free);
        let hp_lines = vec![
            Line::from(vec![
                Span::styled(
                    "HugePages ",
                    Style::default()
                        .fg(Color::Magenta)
                        .add_modifier(Modifier::BOLD),
                ),
                Span::styled("Total:", Style::default().fg(Color::Gray)),
                Span::raw(format!("{:>6} ", hp.hugepages_total)),
                Span::styled("Free:", Style::default().fg(Color::Gray)),
                Span::raw(format!("{:>6} ", hp.hugepages_free)),
                Span::styled("Used:", Style::default().fg(Color::Gray)),
                Span::styled(
                    format!("{:>6}", hp_used),
                    Style::default().fg(if hp_used > 0 {
                        Color::Yellow
                    } else {
                        Color::Green
                    }),
                ),
                Span::styled(" Rsvd:", Style::default().fg(Color::Gray)),
                Span::raw(format!("{:>6}", hp.hugepages_rsvd)),
                Span::styled(" Surp:", Style::default().fg(Color::Gray)),
                Span::raw(format!("{:>6}", hp.hugepages_surp)),
            ]),
            Line::from(vec![
                Span::styled("  PageSize:", Style::default().fg(Color::Gray)),
                Span::raw(format!(" {}  ", format_bytes(hp.hugepagesize_kb * 1024))),
                Span::styled("Hugetlb:", Style::default().fg(Color::Gray)),
                Span::raw(format!(" {}", format_bytes(hp.hugetlb_kb * 1024))),
            ]),
            Line::from(vec![
                Span::styled("  AnonHP:", Style::default().fg(Color::Gray)),
                Span::raw(format!(" {}  ", format_bytes(hp.anon_hugepages_kb * 1024))),
                Span::styled("ShmemHP:", Style::default().fg(Color::Gray)),
                Span::raw(format!(" {}  ", format_bytes(hp.shmem_hugepages_kb * 1024))),
                Span::styled("FileHP:", Style::default().fg(Color::Gray)),
                Span::raw(format!(" {}", format_bytes(hp.file_hugepages_kb * 1024))),
            ]),
        ];
        let hp_widget = Paragraph::new(hp_lines)
            .block(Block::default().borders(Borders::ALL).title(" HugePages "));
        frame.render_widget(hp_widget, v_chunks[0]);

        // Detailed meminfo breakdown table
        let node = numa_info.first();
        let mut detail_rows: Vec<Row> = Vec::new();

        if let Some(n) = node {
            let kv = |label: &str, val_kb: u64| -> Row {
                Row::new(vec![label.to_string(), format_bytes(val_kb * 1024)])
            };
            detail_rows.push(kv("Active", n.active));
            detail_rows.push(kv("  Active(anon)", n.active_anon));
            detail_rows.push(kv("  Active(file)", n.active_file));
            detail_rows.push(kv("Inactive", n.inactive));
            detail_rows.push(kv("  Inactive(anon)", n.inactive_anon));
            detail_rows.push(kv("  Inactive(file)", n.inactive_file));
            detail_rows.push(
                Row::new(vec!["─".repeat(20), "─".repeat(10)])
                    .style(Style::default().fg(Color::DarkGray)),
            );
            detail_rows.push(kv("AnonPages", n.anon_pages));
            detail_rows.push(kv("Mapped", n.mapped));
            detail_rows.push(kv("Shmem", n.shmem));
            detail_rows.push(kv("FilePages", n.file_pages));
            detail_rows.push(
                Row::new(vec!["─".repeat(20), "─".repeat(10)])
                    .style(Style::default().fg(Color::DarkGray)),
            );
            detail_rows.push(kv("Slab", n.slab));
            detail_rows.push(kv("  SReclaimable", n.s_reclaimable));
            detail_rows.push(kv("  SUnreclaim", n.s_unreclaim));
            detail_rows.push(kv("KernelStack", n.kernel_stack));
            detail_rows.push(kv("PageTables", n.page_tables));
            detail_rows.push(kv("Dirty", n.dirty));
            detail_rows.push(kv("Writeback", n.writeback));
        }

        let detail_header = Row::new(vec!["Field", "Value"])
            .style(
                Style::default()
                    .fg(Color::Yellow)
                    .add_modifier(Modifier::BOLD),
            )
            .bottom_margin(1);

        // Apply the shared-standard scroll offset (`↑↓`/`j`/`k`, PgUp/PgDn,
        // `g`/`G`). Clamped here because only the renderer knows the viewport
        // height and the row count — previously the offset was updated by keys
        // but never consumed, making the scroll keys dead.
        let visible_rows = v_chunks[1].height.saturating_sub(4) as usize;
        let max_scroll = detail_rows.len().saturating_sub(visible_rows);
        let offset = self.scroll_offset.min(max_scroll);
        let detail_rows: Vec<Row> = detail_rows.into_iter().skip(offset).collect();

        let detail_table = Table::new(detail_rows, [Constraint::Length(20), Constraint::Min(12)])
            .header(detail_header)
            .block(
                Block::default()
                    .borders(Borders::ALL)
                    .title(" Memory Detail "),
            );

        frame.render_widget(detail_table, v_chunks[1]);
    }

    /// Right panel: vmstat page faults + THP + compaction stats
    fn render_right_panel(&self, frame: &mut Frame, area: Rect, vmstat: &VmstatInfo) {
        let v_chunks = Layout::default()
            .direction(Direction::Vertical)
            .constraints([
                Constraint::Length(10), // Page fault & swap
                Constraint::Length(10), // Page reclaim & alloc
                Constraint::Min(0),     // THP & compaction
            ])
            .split(area);

        // Page fault & swap panel
        let fault_color = if vmstat.pgmajfault_delta > 0 {
            Color::Red
        } else {
            Color::Green
        };
        let swap_color = if vmstat.pswpin_delta + vmstat.pswpout_delta > 0 {
            Color::Red
        } else {
            Color::Green
        };
        let fault_lines = vec![
            Line::from(vec![
                Span::styled("pgfault     ", Style::default().fg(Color::Gray)),
                Span::styled(
                    format!("{:>12}/s", vmstat.pgfault_delta),
                    Style::default().fg(Color::White),
                ),
                Span::raw("  (minor page faults)"),
            ]),
            Line::from(vec![
                Span::styled("pgmajfault  ", Style::default().fg(Color::Gray)),
                Span::styled(
                    format!("{:>12}/s", vmstat.pgmajfault_delta),
                    Style::default().fg(fault_color),
                ),
                Span::raw("  (major page faults — disk I/O)"),
            ]),
            Line::from(""),
            Line::from(vec![
                Span::styled("pswpin      ", Style::default().fg(Color::Gray)),
                Span::styled(
                    format!("{:>12}/s", vmstat.pswpin_delta),
                    Style::default().fg(swap_color),
                ),
                Span::raw("  (pages swapped in)"),
            ]),
            Line::from(vec![
                Span::styled("pswpout     ", Style::default().fg(Color::Gray)),
                Span::styled(
                    format!("{:>12}/s", vmstat.pswpout_delta),
                    Style::default().fg(swap_color),
                ),
                Span::raw("  (pages swapped out)"),
            ]),
            Line::from(vec![
                Span::styled("oom_kill    ", Style::default().fg(Color::Gray)),
                Span::styled(
                    format!("{:>12}", vmstat.oom_kill_total),
                    Style::default().fg(if vmstat.oom_kill_total > 0 {
                        Color::Red
                    } else {
                        Color::Green
                    }),
                ),
                Span::raw("  (total OOM kills)"),
            ]),
        ];
        let fault_widget = Paragraph::new(fault_lines).block(
            Block::default()
                .borders(Borders::ALL)
                .title(" Page Faults & Swap (/interval) "),
        );
        frame.render_widget(fault_widget, v_chunks[0]);

        // Page reclaim & allocation panel
        let reclaim_active = vmstat.pgsteal_kswapd_delta + vmstat.pgsteal_direct_delta > 0;
        let reclaim_color = if vmstat.pgsteal_direct_delta > 0 {
            Color::Red
        } else if vmstat.pgsteal_kswapd_delta > 0 {
            Color::Yellow
        } else {
            Color::Green
        };
        let reclaim_lines = vec![
            Line::from(vec![
                Span::styled("pgalloc     ", Style::default().fg(Color::Gray)),
                Span::styled(
                    format!("{:>12}/s", vmstat.pgalloc_delta),
                    Style::default().fg(Color::White),
                ),
                Span::raw("  (pages allocated)"),
            ]),
            Line::from(vec![
                Span::styled("pgfree      ", Style::default().fg(Color::Gray)),
                Span::styled(
                    format!("{:>12}/s", vmstat.pgfree_delta),
                    Style::default().fg(Color::White),
                ),
                Span::raw("  (pages freed)"),
            ]),
            Line::from(vec![
                Span::styled("steal_kswapd", Style::default().fg(Color::Gray)),
                Span::styled(
                    format!("{:>12}/s", vmstat.pgsteal_kswapd_delta),
                    Style::default().fg(reclaim_color),
                ),
                Span::raw("  (kswapd reclaimed)"),
            ]),
            Line::from(vec![
                Span::styled("steal_direct", Style::default().fg(Color::Gray)),
                Span::styled(
                    format!("{:>12}/s", vmstat.pgsteal_direct_delta),
                    Style::default().fg(if vmstat.pgsteal_direct_delta > 0 {
                        Color::Red
                    } else {
                        Color::Green
                    }),
                ),
                Span::raw("  (direct reclaim ⚠)"),
            ]),
            Line::from(vec![
                Span::styled("scan_kswapd ", Style::default().fg(Color::Gray)),
                Span::raw(format!("{:>12}/s", vmstat.pgscan_kswapd_delta)),
            ]),
            Line::from(vec![
                Span::styled("scan_direct ", Style::default().fg(Color::Gray)),
                Span::raw(format!("{:>12}/s", vmstat.pgscan_direct_delta)),
            ]),
        ];
        let reclaim_widget = Paragraph::new(reclaim_lines).block(
            Block::default().borders(Borders::ALL).title(format!(
                " Page Reclaim {} ",
                if reclaim_active {
                    "🔴 ACTIVE"
                } else {
                    "🟢 idle"
                }
            )),
        );
        frame.render_widget(reclaim_widget, v_chunks[1]);

        // THP & compaction panel
        let thp_active = vmstat.thp_fault_alloc_delta + vmstat.thp_collapse_alloc_delta > 0;
        let compact_fail_color = if vmstat.compact_fail_delta > 0 {
            Color::Red
        } else {
            Color::Green
        };
        let thp_lines = vec![
            Line::from(vec![
                Span::styled(
                    "THP ",
                    Style::default()
                        .fg(Color::Magenta)
                        .add_modifier(Modifier::BOLD),
                ),
                Span::styled("fault_alloc:", Style::default().fg(Color::Gray)),
                Span::styled(
                    format!("{:>8}", vmstat.thp_fault_alloc_delta),
                    Style::default().fg(Color::White),
                ),
                Span::styled("  fallback:", Style::default().fg(Color::Gray)),
                Span::styled(
                    format!("{:>8}", vmstat.thp_fault_fallback_delta),
                    Style::default().fg(if vmstat.thp_fault_fallback_delta > 0 {
                        Color::Yellow
                    } else {
                        Color::Green
                    }),
                ),
            ]),
            Line::from(vec![
                Span::styled("    ", Style::default()),
                Span::styled("collapse:   ", Style::default().fg(Color::Gray)),
                Span::styled(
                    format!("{:>8}", vmstat.thp_collapse_alloc_delta),
                    Style::default().fg(Color::White),
                ),
                Span::styled("  coll_fail:", Style::default().fg(Color::Gray)),
                Span::styled(
                    format!("{:>8}", vmstat.thp_collapse_alloc_failed_delta),
                    Style::default().fg(if vmstat.thp_collapse_alloc_failed_delta > 0 {
                        Color::Yellow
                    } else {
                        Color::Green
                    }),
                ),
            ]),
            Line::from(vec![
                Span::styled("    ", Style::default()),
                Span::styled("split_page: ", Style::default().fg(Color::Gray)),
                Span::styled(
                    format!("{:>8}", vmstat.thp_split_page_delta),
                    Style::default().fg(if vmstat.thp_split_page_delta > 0 {
                        Color::Yellow
                    } else {
                        Color::Green
                    }),
                ),
            ]),
            Line::from(""),
            Line::from(vec![
                Span::styled(
                    "Compact ",
                    Style::default()
                        .fg(Color::Cyan)
                        .add_modifier(Modifier::BOLD),
                ),
                Span::styled("stall:", Style::default().fg(Color::Gray)),
                Span::styled(
                    format!("{:>8}", vmstat.compact_stall_delta),
                    Style::default().fg(Color::White),
                ),
                Span::styled("  success:", Style::default().fg(Color::Gray)),
                Span::styled(
                    format!("{:>8}", vmstat.compact_success_delta),
                    Style::default().fg(Color::Green),
                ),
                Span::styled("  fail:", Style::default().fg(Color::Gray)),
                Span::styled(
                    format!("{:>8}", vmstat.compact_fail_delta),
                    Style::default().fg(compact_fail_color),
                ),
            ]),
            Line::from(""),
            Line::from(vec![
                Span::styled("pgrotated:  ", Style::default().fg(Color::Gray)),
                Span::raw(format!("{:>8}/s  ", vmstat.pgrotated_delta)),
                Span::styled("pglazyfreed:", Style::default().fg(Color::Gray)),
                Span::raw(format!("{:>8}/s", vmstat.pglazyfreed_delta)),
            ]),
        ];
        let thp_widget =
            Paragraph::new(thp_lines).block(Block::default().borders(Borders::ALL).title(format!(
                " THP & Compaction {} ",
                if thp_active { "▲" } else { "" }
            )));
        frame.render_widget(thp_widget, v_chunks[2]);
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
        for (keys, desc) in keymap::module_help_rows("Memory") {
            lines.push(Line::from(vec![
                Span::styled(format!("  {:<13}", keys), ks),
                Span::styled(desc, ds),
            ]));
        }
        lines.extend(vec![
            Line::from(""),
            Line::from(vec![Span::styled("  NUMA Memory:", hs)]),
            Line::from(vec![
                Span::styled("  Used        ", ks),
                Span::styled("Total - Free - Buffers/Cache", ds),
            ]),
            Line::from(vec![
                Span::styled("  Avail       ", ks),
                Span::styled("Estimated available memory without swapping", ds),
            ]),
            Line::from(vec![
                Span::styled("  Buff/Cache  ", ks),
                Span::styled("Buffer + cached file pages", ds),
            ]),
            Line::from(""),
            Line::from(vec![Span::styled("  Page Faults & Swap:", hs)]),
            Line::from(vec![
                Span::styled("  pgfault     ", ks),
                Span::styled("Minor page faults/s (no disk I/O)", ds),
            ]),
            Line::from(vec![
                Span::styled("  pgmajfault  ", ks),
                Span::styled("Major page faults/s (require disk I/O)", ds),
            ]),
            Line::from(vec![
                Span::styled("  pswpin/out  ", ks),
                Span::styled("Pages swapped in/out per second", ds),
            ]),
            Line::from(vec![
                Span::styled("  oom_kill    ", ks),
                Span::styled("Total OOM killer invocations", ds),
            ]),
            Line::from(""),
            Line::from(vec![Span::styled("  Page Reclaim:", hs)]),
            Line::from(vec![
                Span::styled("  steal_kswapd", ks),
                Span::styled("Pages reclaimed by kswapd (background)", ds),
            ]),
            Line::from(vec![
                Span::styled("  steal_direct", ks),
                Span::styled("Pages reclaimed synchronously (⚠ stall)", ds),
            ]),
            Line::from(""),
            Line::from(vec![Span::styled("  THP & Compaction:", hs)]),
            Line::from(vec![
                Span::styled("  fault_alloc ", ks),
                Span::styled("Transparent huge pages allocated on fault", ds),
            ]),
            Line::from(vec![
                Span::styled("  collapse    ", ks),
                Span::styled("Pages collapsed into THP by khugepaged", ds),
            ]),
            Line::from(vec![
                Span::styled("  split_page  ", ks),
                Span::styled("THP split back into small pages", ds),
            ]),
            Line::from(vec![
                Span::styled("  compact_*   ", ks),
                Span::styled("Memory compaction stall/success/fail", ds),
            ]),
            Line::from(""),
            Line::from(vec![Span::styled("  USE band:", hs)]),
            Line::from(vec![
                Span::styled("  U           ", ks),
                Span::styled("Utilization: used%, slab, hugetlb in use", ds),
            ]),
            Line::from(vec![
                Span::styled("  S           ", ks),
                Span::styled("Saturation: PSI mem, direct reclaim, swap, compaction", ds),
            ]),
            Line::from(vec![
                Span::styled("  E           ", ks),
                Span::styled(
                    "Errors: oom kills, THP fallback/failure, hugepage surplus",
                    ds,
                ),
            ]),
            Line::from(""),
        ]);
        crate::framework::widgets::draw_help_overlay(frame, area, " Help - Memory Monitor ", lines);
    }
}
