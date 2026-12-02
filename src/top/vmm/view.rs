// VMM monitoring - view rendering
//
// Provides VM list, detail, hugepage, and vCPU topology views.

use super::collector::Pid;
use ratatui::{
    Frame,
    layout::{Constraint, Direction, Layout, Rect},
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::{Block, Borders, Cell, Paragraph, Row, Table},
};

use super::collector::{DebugFileInfo, VmStats};
use crate::framework::keymap;
use crate::framework::widgets::format_bytes;

/// VMM view mode
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VmmViewMode {
    VmList,
    VmDetail,
}

/// Maximum number of vCPU thread rows rendered at once.
///
/// A VM can own far more vCPU threads than fit on screen (128 on large
/// hosts); the panel is capped to this many rows and scrolled instead of
/// growing unbounded and pushing the debug-file table off screen.
/// 线程面板最多显示多少行（超出后滚动）。实际高度还会按终端可用高度收缩，
/// 保证下面的 KVM debug 文件表不被挤没。
pub const THREAD_PANEL_MAX_ROWS: usize = 20;
/// 详情视图中标题栏 + VM 信息面板占用的固定高度
const DETAIL_FIXED_HEIGHT: u16 = 8;
/// 给 KVM debug 文件表保留的最小高度（含边框与表头）
const MIN_DEBUG_PANEL_HEIGHT: u16 = 6;

/// Which table fills the bottom area of the detail view.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VmmDetailTable {
    /// BPF（`tracepoint/kvm/kvm_exit`）统计的退出原因分解
    ExitReasons,
    /// debugfs 计数器文件（只读兜底数据源）
    DebugFiles,
}

/// VMM view state
pub struct VmmView {
    pub mode: VmmViewMode,
    pub selected_index: usize,
    pub detail_pid: Option<Pid>,
    pub detail_scroll: usize,
    /// Scroll offset of the vCPU thread panel in the detail view.
    pub vcpu_scroll: usize,
    /// Which panel owns the scroll keys in the detail view:
    /// `false` = bottom table (exit reasons / debug files), `true` = vCPU thread panel.
    pub vcpu_focus: bool,
    /// Bottom table selection; toggled with `e`.
    pub detail_table: VmmDetailTable,
    /// Whether the help overlay is visible
    pub show_help: bool,
}

impl Default for VmmView {
    fn default() -> Self {
        Self::new()
    }
}

impl VmmView {
    pub fn new() -> Self {
        Self {
            mode: VmmViewMode::VmList,
            selected_index: 0,
            detail_pid: None,
            detail_scroll: 0,
            vcpu_scroll: 0,
            vcpu_focus: false,
            detail_table: VmmDetailTable::ExitReasons,
            show_help: false,
        }
    }

    /// Toggle the bottom table between the BPF exit-reason breakdown and the
    /// debugfs counters.
    pub fn toggle_detail_table(&mut self) {
        self.detail_table = match self.detail_table {
            VmmDetailTable::ExitReasons => VmmDetailTable::DebugFiles,
            VmmDetailTable::DebugFiles => VmmDetailTable::ExitReasons,
        };
        self.detail_scroll = 0;
    }

    /// Render the VMM view
    pub fn render(
        &self,
        frame: &mut Frame,
        area: Rect,
        vm_stats: &[VmStats],
        debug_files: &[DebugFileInfo],
    ) {
        match self.mode {
            VmmViewMode::VmList => self.render_vm_list(frame, area, vm_stats),
            VmmViewMode::VmDetail => {
                if let Some(pid) = self.detail_pid {
                    let vm = vm_stats.iter().find(|v| v.pid == pid);
                    self.render_vm_detail(frame, area, pid, vm, debug_files);
                }
            }
        }

        if self.show_help {
            self.render_help_overlay(frame, area);
        }
    }

    fn render_vm_list(&self, frame: &mut Frame, area: Rect, vm_stats: &[VmStats]) {
        let chunks = Layout::default()
            .direction(Direction::Vertical)
            .constraints([
                Constraint::Length(3), // Title
                Constraint::Min(0),    // Table
            ])
            .split(area);

        // Title
        let title = format!(" VMM Monitor | {} VMs ", vm_stats.len());
        let title_widget = Paragraph::new(title)
            .block(Block::default().borders(Borders::ALL))
            .style(
                Style::default()
                    .fg(Color::Cyan)
                    .add_modifier(Modifier::BOLD),
            );
        frame.render_widget(title_widget, chunks[0]);

        // VM table
        #[cfg(target_arch = "x86_64")]
        let (headers, widths) = Self::x86_headers();

        #[cfg(target_arch = "aarch64")]
        let (headers, widths) = Self::aarch64_headers();

        #[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
        let (headers, widths) = Self::x86_headers();

        let header_row = Row::new(headers)
            .style(
                Style::default()
                    .fg(Color::Yellow)
                    .add_modifier(Modifier::BOLD),
            )
            .bottom_margin(1);

        let rows: Vec<Row> = vm_stats
            .iter()
            .enumerate()
            .map(|(i, vm)| {
                let style = if i == self.selected_index {
                    Style::default().bg(Color::Blue).fg(Color::White)
                } else {
                    Style::default()
                };

                let exit_rate_str = if vm.exit_rate > 0.0 {
                    format!("{:.0}/s", vm.exit_rate)
                } else {
                    "0".into()
                };

                let hp_str = if vm.hugetlb_kb > 0 || vm.hugepage_total_kb > 0 {
                    format_bytes((vm.hugetlb_kb.max(vm.hugepage_total_kb)) * 1024)
                } else {
                    "-".into()
                };

                #[cfg(target_arch = "x86_64")]
                let cells = vec![
                    Cell::from(vm.pid.to_string()),
                    Cell::from(vm.name.chars().take(20).collect::<String>()),
                    Cell::from(format!("{}", vm.vcpu_count)),
                    Cell::from(format!("{:.1}", vm.total_cpu())),
                    Cell::from(format!("{:.1}", vm.vcpu_guest_usage)),
                    Cell::from(format!("{:.1}", vm.hypervisor_usage())),
                    Cell::from(format!("{:.1}", vm.other_threads_usage())),
                    Cell::from(format_bytes(vm.memory_bytes)),
                    Cell::from(hp_str),
                    Cell::from(exit_rate_str),
                    Cell::from(
                        vm.exit_stats_delta
                            .get("halt_exits")
                            .unwrap_or(&0)
                            .to_string(),
                    ),
                    Cell::from(
                        vm.exit_stats_delta
                            .get("io_exits")
                            .unwrap_or(&0)
                            .to_string(),
                    ),
                    Cell::from(
                        vm.exit_stats_delta
                            .get("mmio_exits")
                            .unwrap_or(&0)
                            .to_string(),
                    ),
                    Cell::from(
                        vm.exit_stats_delta
                            .get("irq_exits")
                            .unwrap_or(&0)
                            .to_string(),
                    ),
                ];

                #[cfg(target_arch = "aarch64")]
                let cells = vec![
                    Cell::from(vm.pid.to_string()),
                    Cell::from(vm.name.chars().take(20).collect::<String>()),
                    Cell::from(format!("{}", vm.vcpu_count)),
                    Cell::from(format!("{:.1}", vm.total_cpu())),
                    Cell::from(format!("{:.1}", vm.vcpu_guest_usage)),
                    Cell::from(format!("{:.1}", vm.hypervisor_usage())),
                    Cell::from(format!("{:.1}", vm.other_threads_usage())),
                    Cell::from(format_bytes(vm.memory_bytes)),
                    Cell::from(hp_str),
                    Cell::from(exit_rate_str),
                    Cell::from(
                        vm.exit_stats_delta
                            .get("hvc_exit_stat")
                            .unwrap_or(&0)
                            .to_string(),
                    ),
                    Cell::from(
                        vm.exit_stats_delta
                            .get("wfe_exit_stat")
                            .unwrap_or(&0)
                            .to_string(),
                    ),
                    Cell::from(
                        vm.exit_stats_delta
                            .get("wfi_exit_stat")
                            .unwrap_or(&0)
                            .to_string(),
                    ),
                    Cell::from(
                        vm.exit_stats_delta
                            .get("mmio_exit_kernel")
                            .unwrap_or(&0)
                            .to_string(),
                    ),
                ];

                #[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
                let cells = vec![
                    Cell::from(vm.pid.to_string()),
                    Cell::from(vm.name.chars().take(20).collect::<String>()),
                    Cell::from(format!("{}", vm.vcpu_count)),
                    Cell::from(format!("{:.1}", vm.total_cpu())),
                    Cell::from(format!("{:.1}", vm.vcpu_guest_usage)),
                    Cell::from(format!("{:.1}", vm.hypervisor_usage())),
                    Cell::from(format!("{:.1}", vm.other_threads_usage())),
                    Cell::from(format_bytes(vm.memory_bytes)),
                    Cell::from(hp_str),
                    Cell::from(exit_rate_str),
                    Cell::from("-".to_string()),
                    Cell::from("-".to_string()),
                    Cell::from("-".to_string()),
                    Cell::from("-".to_string()),
                ];

                Row::new(cells).style(style)
            })
            .collect();

        if vm_stats.is_empty() {
            let empty =
                Paragraph::new("No VMs found. Make sure KVM debug filesystem is accessible.")
                    .block(
                        Block::default()
                            .borders(Borders::ALL)
                            .title(" Virtual Machines "),
                    )
                    .style(Style::default().fg(Color::DarkGray));
            frame.render_widget(empty, chunks[1]);
        } else {
            let table = Table::new(rows, widths).header(header_row).block(
                Block::default()
                    .borders(Borders::ALL)
                    .title(" Virtual Machines "),
            );
            frame.render_widget(table, chunks[1]);
        }
    }

    fn render_vm_detail(
        &self,
        frame: &mut Frame,
        area: Rect,
        pid: Pid,
        vm: Option<&VmStats>,
        debug_files: &[DebugFileInfo],
    ) {
        // 线程面板尽量高（最多 THREAD_PANEL_MAX_ROWS 行），但受终端高度限制：
        // 至少给下面的 KVM debug 文件表留 MIN_DEBUG_PANEL_HEIGHT 行，超出部分滚动。
        let thread_total = vm
            .map(|v| v.vcpu_threads.len() + v.other_threads.len())
            .unwrap_or(0);
        let max_panel_height = area
            .height
            .saturating_sub(DETAIL_FIXED_HEIGHT + MIN_DEBUG_PANEL_HEIGHT)
            .max(5);
        let threads_panel_height = if thread_total == 0 {
            3
        } else {
            let wanted = (THREAD_PANEL_MAX_ROWS.min(thread_total) as u16) + 3; // + 边框 + 表头
            wanted.min(max_panel_height).max(5)
        };
        // 面板能容纳的数据行数（扣掉上下边框和表头）
        let visible_rows = threads_panel_height.saturating_sub(3) as usize;

        let chunks = Layout::default()
            .direction(Direction::Vertical)
            .constraints([
                Constraint::Length(3),                    // Title
                Constraint::Length(5),                    // VM Info
                Constraint::Length(threads_panel_height), // QEMU threads (capped + scrollable)
                Constraint::Min(0),                       // Debug files table
            ])
            .split(area);

        // Title
        let vm_name = vm.map(|v| v.name.as_str()).unwrap_or("Unknown");
        let title = format!(" VM Detail - PID: {} | {} ", pid, vm_name);
        let title_widget = Paragraph::new(title)
            .block(Block::default().borders(Borders::ALL))
            .style(
                Style::default()
                    .fg(Color::Cyan)
                    .add_modifier(Modifier::BOLD),
            );
        frame.render_widget(title_widget, chunks[0]);

        // VM info panel
        if let Some(vm) = vm {
            let info_lines = vec![
                Line::from(vec![
                    Span::styled("UUID: ", Style::default().fg(Color::Yellow)),
                    Span::raw(&vm.uuid),
                    Span::raw("  "),
                    Span::styled("Name: ", Style::default().fg(Color::Yellow)),
                    Span::raw(&vm.name),
                    Span::raw("  "),
                    Span::styled("vCPUs: ", Style::default().fg(Color::Yellow)),
                    Span::raw(format!("{}", vm.vcpu_count)),
                ]),
                Line::from(vec![
                    Span::styled("Memory: ", Style::default().fg(Color::Yellow)),
                    Span::raw(format_bytes(vm.memory_bytes)),
                    Span::raw("  "),
                    Span::styled("RSS: ", Style::default().fg(Color::Yellow)),
                    Span::raw(format_bytes(vm.rss_kb * 1024)),
                    Span::raw("  "),
                    Span::styled("HugePages: ", Style::default().fg(Color::Yellow)),
                    Span::raw(if vm.hugetlb_kb > 0 {
                        format_bytes(vm.hugetlb_kb * 1024)
                    } else {
                        "-".into()
                    }),
                    Span::raw("  "),
                    Span::styled("AnonHP: ", Style::default().fg(Color::Yellow)),
                    Span::raw(if vm.hugepage_total_kb > 0 {
                        format_bytes(vm.hugepage_total_kb * 1024)
                    } else {
                        "-".into()
                    }),
                ]),
                Line::from(vec![
                    Span::styled("Exit Rate: ", Style::default().fg(Color::Yellow)),
                    Span::styled(
                        format!("{:.0}/s", vm.exit_rate),
                        if vm.exit_rate > 10000.0 {
                            Style::default().fg(Color::Red)
                        } else if vm.exit_rate > 1000.0 {
                            Style::default().fg(Color::Yellow)
                        } else {
                            Style::default().fg(Color::Green)
                        },
                    ),
                ]),
            ];

            let info_widget = Paragraph::new(info_lines).block(
                Block::default()
                    .borders(Borders::ALL)
                    .title(" VM Information "),
            );
            frame.render_widget(info_widget, chunks[1]);
        }

        // QEMU threads panel — vCPU threads first, then main loop / iothread /
        // workers. Capped height, scrollable, focus-aware.
        if let Some(vm) = vm {
            let start = if thread_total == 0 {
                0
            } else {
                self.vcpu_scroll.min(thread_total - 1)
            };
            let rows: Vec<Row> = vm
                .vcpu_threads
                .iter()
                .chain(vm.other_threads.iter())
                .enumerate()
                .skip(start)
                .take(visible_rows)
                .map(|(i, t)| {
                    let kind = if t.is_vcpu {
                        "vCPU"
                    } else if t.tid == pid.as_u32() {
                        "Main"
                    } else if t.name.to_lowercase().contains("iothread") {
                        "IO"
                    } else {
                        "Other"
                    };
                    // GUE%/HYP% 只对 vCPU 线程有意义（非 vCPU 线程 gtime 恒为 0）
                    let (gue, hyp) = if t.is_vcpu {
                        (
                            format!("{:.1}", t.guest_usage),
                            format!("{:.1}", t.host_usage()),
                        )
                    } else {
                        ("-".to_string(), "-".to_string())
                    };

                    Row::new(vec![
                        Cell::from(kind),
                        Cell::from(format!("#{}", i)),
                        Cell::from(t.name.clone()),
                        Cell::from(t.tid.to_string()),
                        Cell::from(t.cpu_affinity.clone()),
                        Cell::from(format!("{:.1}", t.cpu_usage)),
                        Cell::from(gue),
                        Cell::from(hyp),
                    ])
                })
                .collect();

            let end = (start + visible_rows).min(thread_total);
            let focus_hint = if self.vcpu_focus {
                " [v] leave"
            } else {
                " [v] focus"
            };
            let title = format!(
                " QEMU Threads ({}) {}-{}{} ",
                thread_total,
                if thread_total == 0 { 0 } else { start + 1 },
                end,
                focus_hint
            );

            let header = Row::new(vec![
                Cell::from("Kind"),
                Cell::from("#"),
                Cell::from("Thread"),
                Cell::from("TID"),
                Cell::from("Affinity"),
                Cell::from("CPU%"),
                Cell::from("GUE%"),
                Cell::from("HYP%"),
            ])
            .style(
                Style::default()
                    .fg(Color::Yellow)
                    .add_modifier(Modifier::BOLD),
            );

            let border_style = if self.vcpu_focus {
                Style::default().fg(Color::Cyan)
            } else {
                Style::default().fg(Color::DarkGray)
            };

            let table = Table::new(
                rows,
                [
                    Constraint::Length(6),
                    Constraint::Length(4),
                    Constraint::Length(22),
                    Constraint::Length(8),
                    Constraint::Min(24), // Affinity: 长掩码（如 0-63,128-191）需要空间
                    Constraint::Length(8),
                    Constraint::Length(8),
                    Constraint::Length(8),
                ],
            )
            .header(header)
            .block(
                Block::default()
                    .borders(Borders::ALL)
                    .title(title)
                    .style(border_style),
            );
            frame.render_widget(table, chunks[2]);
        }

        // Bottom table: BPF exit-reason breakdown (preferred) or the debugfs
        // counters. `e` switches between the two.
        let reasons: &[crate::top::vmm::collector::ExitReasonStat] =
            vm.map(|v| v.exit_reasons.as_slice()).unwrap_or(&[]);
        let show_reasons = self.detail_table == VmmDetailTable::ExitReasons && !reasons.is_empty();

        if show_reasons {
            let total_rate: f64 = reasons.iter().map(|r| r.rate).sum();
            let total_delta: u64 = reasons.iter().map(|r| r.delta).sum();

            let header = Row::new(vec![
                Cell::from("Reason"),
                Cell::from("Delta"),
                Cell::from("Rate (/s)"),
                Cell::from("Percent"),
            ])
            .style(
                Style::default()
                    .fg(Color::Yellow)
                    .add_modifier(Modifier::BOLD),
            )
            .bottom_margin(1);

            let rows: Vec<Row> = reasons
                .iter()
                .skip(self.detail_scroll)
                .map(|r| {
                    let share = if total_delta > 0 {
                        r.delta as f64 / total_delta as f64 * 100.0
                    } else {
                        0.0
                    };
                    Row::new(vec![
                        Cell::from(r.name.clone()),
                        Cell::from(r.delta.to_string()),
                        Cell::from(format!("{:.1}", r.rate)),
                        Cell::from(format!("{:.1}%", share)),
                    ])
                })
                .collect();

            let table = Table::new(
                rows,
                [
                    Constraint::Length(24),
                    Constraint::Length(14),
                    Constraint::Length(14),
                    Constraint::Length(12),
                ],
            )
            .header(header)
            .block(Block::default().borders(Borders::ALL).title(format!(
                " KVM Exit Reasons (BPF) {} kinds, {:.0}/s  [e] debug files ",
                reasons.len(),
                total_rate
            )));

            frame.render_widget(table, chunks[3]);
            return;
        }

        // Debug files table (single column; Rate column dropped).
        let header = Row::new(vec![
            Cell::from("File"),
            Cell::from("Current"),
            Cell::from("Delta"),
        ])
        .style(
            Style::default()
                .fg(Color::Yellow)
                .add_modifier(Modifier::BOLD),
        )
        .bottom_margin(1);

        let rows: Vec<Row> = debug_files
            .iter()
            .skip(self.detail_scroll)
            .map(|file| {
                let delta_style = if file.delta_value > 0 {
                    Style::default().fg(Color::Yellow)
                } else {
                    Style::default().fg(Color::DarkGray)
                };

                Row::new(vec![
                    Cell::from(file.name.clone()),
                    Cell::from(file.current_value.to_string()),
                    Cell::from(file.delta_value.to_string()).style(delta_style),
                ])
            })
            .collect();

        // 无 BPF 数据时提示可用 `e` 切回（实际不可用则不给假希望）
        let hint = if reasons.is_empty() {
            ""
        } else {
            " [e] exit reasons"
        };
        let table = Table::new(
            rows,
            [
                Constraint::Length(28),
                Constraint::Length(15),
                Constraint::Length(12),
            ],
        )
        .header(header)
        .block(Block::default().borders(Borders::ALL).title(format!(
            " KVM Debug Files ({}){} ",
            debug_files.len(),
            hint
        )));

        frame.render_widget(table, chunks[3]);
    }

    #[cfg(target_arch = "x86_64")]
    fn x86_headers() -> (Vec<Cell<'static>>, Vec<Constraint>) {
        (
            vec![
                Cell::from("PID"),
                Cell::from("Name"),
                Cell::from("vCPU"),
                Cell::from("CPU%"),
                Cell::from("GUE%"),
                Cell::from("Hyp%"),
                Cell::from("OTHER%"),
                Cell::from("Mem"),
                Cell::from("HugeP"),
                Cell::from("Exit/s"),
                Cell::from("Halt"),
                Cell::from("IO"),
                Cell::from("MMIO"),
                Cell::from("IRQ"),
            ],
            vec![
                Constraint::Length(7),
                Constraint::Length(22),
                Constraint::Length(6),
                Constraint::Length(6),
                Constraint::Length(8),
                Constraint::Length(6),
                Constraint::Length(8),
                Constraint::Length(10),
                Constraint::Length(10),
                Constraint::Length(10),
                Constraint::Length(8),
                Constraint::Length(6),
                Constraint::Length(6),
                Constraint::Length(6),
            ],
        )
    }

    #[cfg(not(target_arch = "x86_64"))]
    #[allow(dead_code)] // Platform-specific fallback
    fn x86_headers() -> (Vec<Cell<'static>>, Vec<Constraint>) {
        (
            vec![
                Cell::from("PID"),
                Cell::from("Name"),
                Cell::from("vCPU"),
                Cell::from("CPU%"),
                Cell::from("GUE%"),
                Cell::from("Hyp%"),
                Cell::from("OTHER%"),
                Cell::from("Mem"),
                Cell::from("HugeP"),
                Cell::from("Exit/s"),
                Cell::from("Stat1"),
                Cell::from("Stat2"),
                Cell::from("Stat3"),
                Cell::from("Stat4"),
            ],
            vec![
                Constraint::Length(7),
                Constraint::Length(22),
                Constraint::Length(6),
                Constraint::Length(6),
                Constraint::Length(8),
                Constraint::Length(6),
                Constraint::Length(8),
                Constraint::Length(10),
                Constraint::Length(10),
                Constraint::Length(10),
                Constraint::Length(8),
                Constraint::Length(8),
                Constraint::Length(8),
                Constraint::Length(8),
            ],
        )
    }

    #[cfg(target_arch = "aarch64")]
    fn aarch64_headers() -> (Vec<Cell<'static>>, Vec<Constraint>) {
        (
            vec![
                Cell::from("PID"),
                Cell::from("Name"),
                Cell::from("vCPU"),
                Cell::from("CPU%"),
                Cell::from("GUE%"),
                Cell::from("Hyp%"),
                Cell::from("OTHER%"),
                Cell::from("Mem"),
                Cell::from("HugeP"),
                Cell::from("Exit/s"),
                Cell::from("HVC"),
                Cell::from("WFE"),
                Cell::from("WFI"),
                Cell::from("MMIO-K"),
            ],
            vec![
                Constraint::Length(7),
                Constraint::Length(22),
                Constraint::Length(6),
                Constraint::Length(6),
                Constraint::Length(8),
                Constraint::Length(6),
                Constraint::Length(8),
                Constraint::Length(10),
                Constraint::Length(10),
                Constraint::Length(10),
                Constraint::Length(8),
                Constraint::Length(8),
                Constraint::Length(8),
                Constraint::Length(8),
            ],
        )
    }

    #[cfg(not(target_arch = "aarch64"))]
    #[allow(dead_code)] // Platform-specific fallback
    fn aarch64_headers() -> (Vec<Cell<'static>>, Vec<Constraint>) {
        Self::x86_headers()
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
        for (keys, desc) in keymap::module_help_rows("VMM") {
            lines.push(Line::from(vec![
                Span::styled(format!("  {:<13}", keys), ks),
                Span::styled(desc, ds),
            ]));
        }
        lines.extend(vec![
            Line::from(""),
            Line::from(vec![Span::styled("  VM List Columns:", hs)]),
            Line::from(vec![
                Span::styled("  PID         ", ks),
                Span::styled("QEMU process ID", ds),
            ]),
            Line::from(vec![
                Span::styled("  Name        ", ks),
                Span::styled("VM name (from QEMU cmdline)", ds),
            ]),
            Line::from(vec![
                Span::styled("  vCPU        ", ks),
                Span::styled("Number of virtual CPUs", ds),
            ]),
            Line::from(vec![
                Span::styled("  CPU%        ", ks),
                Span::styled("QEMU process CPU usage (user + kernel) = GUE+Hyp+OTHER", ds),
            ]),
            Line::from(vec![
                Span::styled("  GUE%        ", ks),
                Span::styled("vCPU thread time running inside the guest (gtime)", ds),
            ]),
            Line::from(vec![
                Span::styled("  Hyp%        ", ks),
                Span::styled(
                    "vCPU thread time spent on host (vmtop %HYP, may exceed 100)",
                    ds,
                ),
            ]),
            Line::from(vec![
                Span::styled("  OTHER%      ", ks),
                Span::styled(
                    "Non-vCPU QEMU threads: main loop, iothread, RCU, workers",
                    ds,
                ),
            ]),
            Line::from(vec![
                Span::styled("  Mem         ", ks),
                Span::styled("VM assigned memory size", ds),
            ]),
            Line::from(vec![
                Span::styled("  HugeP       ", ks),
                Span::styled("Hugepage memory (hugetlb or AnonHP)", ds),
            ]),
            Line::from(vec![
                Span::styled("  Exit/s      ", ks),
                Span::styled("Total VM exits per second (all reasons)", ds),
            ]),
            Line::from(""),
            Line::from(vec![Span::styled("  x86 Exit Types:", hs)]),
            Line::from(vec![
                Span::styled("  Halt        ", ks),
                Span::styled("HLT instruction exits (vCPU idle)", ds),
            ]),
            Line::from(vec![
                Span::styled("  IO          ", ks),
                Span::styled("Port I/O exits", ds),
            ]),
            Line::from(vec![
                Span::styled("  MMIO        ", ks),
                Span::styled("Memory-mapped I/O exits", ds),
            ]),
            Line::from(vec![
                Span::styled("  IRQ         ", ks),
                Span::styled("External interrupt exits", ds),
            ]),
            Line::from(""),
            Line::from(vec![Span::styled("  ARM Exit Types:", hs)]),
            Line::from(vec![
                Span::styled("  HVC         ", ks),
                Span::styled("Hypervisor call exits", ds),
            ]),
            Line::from(vec![
                Span::styled("  WFE/WFI     ", ks),
                Span::styled("Wait-for-event/interrupt (vCPU idle)", ds),
            ]),
            Line::from(vec![
                Span::styled("  MMIO-K      ", ks),
                Span::styled("MMIO exits handled in kernel", ds),
            ]),
            Line::from(""),
        ]);
        crate::framework::widgets::draw_help_overlay_sized(
            frame,
            area,
            " Help - VMM Monitor ",
            lines,
            62,
            75,
        );
    }
}
