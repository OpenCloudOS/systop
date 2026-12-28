// Homepage view - compact two-zone system overview rendering
//
// Layout:
//   Upper zone (fixed ~10 lines): resource summary panels, tightly packed
//     - Header: hostname + kernel/arch + uptime + load + time (1 line)
//     - CPU: topology + avg utilization + heatmap (2 lines)
//     - MEM: total/used/avail + cache/slab + hugepage + NUMA (2 lines)
//     - VMM: vm count + vcpu + rss + top exits + hugepage (1 line)
//     - IRQ: total rate + top irq + softirq rates (1 line)
//     - Placeholders: NET/DISK/PERF combined (1 line)
//   Lower zone (dynamic): process list table filling remaining space
//   Bottom bar (fixed 1 line): help/shortcut hints

use super::collector::{HomeSnapshot, ProcessSortField, ProcessViewMode};
use crate::framework::RenderCtx;
use crate::framework::keymap;
use crate::framework::widgets::{format_bytes, format_bytes_short, usage_color};
use ratatui::{
    Frame,
    layout::{Constraint, Direction, Layout, Rect},
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::{Block, Borders, Paragraph, Scrollbar, ScrollbarOrientation, ScrollbarState},
};

/// Main render entry point for homepage
pub fn render_home(
    frame: &mut Frame,
    area: Rect,
    c: &HomeSnapshot,
    scroll: usize,
    filter_text: &str,
    filter_input: Option<&str>,
    cpu_filter: &Option<Vec<usize>>,
    cpu_filter_input: Option<&str>,
    ctx: RenderCtx,
) {
    // Outer border
    let outer_block = Block::default().borders(Borders::ALL).title(" systop ");
    let inner = outer_block.inner(area);
    frame.render_widget(outer_block, area);

    if inner.height < 5 || inner.width < 40 {
        frame.render_widget(Paragraph::new("Terminal too small"), inner);
        return;
    }

    // Build upper-zone lines to measure their height
    let upper_lines = build_upper_zone(c);
    let upper_height = upper_lines.len() as u16;

    // Layout: upper (resource summary) + lower (process list) + bottom footer.
    // An active filter prompt needs its own row even when an outer shell owns
    // the normal hint bar.
    let footer_active = ctx.paint_footer || filter_input.is_some() || cpu_filter_input.is_some();
    let help_height = u16::from(footer_active);
    let available_for_procs = inner.height.saturating_sub(upper_height + help_height);

    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(upper_height),
            Constraint::Length(available_for_procs),
            Constraint::Length(help_height),
        ])
        .split(inner);

    let upper_area = chunks[0];
    let proc_area = chunks[1];
    let help_area = chunks[2];

    // ---- Upper zone: resource summary ----
    frame.render_widget(Paragraph::new(upper_lines.clone()), upper_area);

    // ---- Lower zone: process list ----
    render_process_list(frame, proc_area, c, scroll, filter_text, cpu_filter);

    // ---- Bottom: help bar or filter input ----
    if let Some(input) = cpu_filter_input {
        render_cpu_filter_bar(frame, help_area, input);
    } else if let Some(input) = filter_input {
        render_filter_bar(frame, help_area, input);
    } else if ctx.paint_footer {
        render_help_bar(frame, help_area, c, cpu_filter);
    }
}

// ============================================================================
// Upper Zone: Resource Summary
// ============================================================================

fn build_upper_zone(c: &HomeSnapshot) -> Vec<Line<'static>> {
    let mut lines: Vec<Line<'static>> = Vec::with_capacity(16);

    // Header line
    build_header(&mut lines, c);

    // PRC panel: atop style (1 line)
    build_prc_panel(&mut lines, c);

    // CPL panel: atop style (1 line)
    build_cpl_panel(&mut lines, c);

    // PSI panel: pressure stall info (1 line, only if available)
    build_psi_panel(&mut lines, c);

    // CPU panel: atop style (1 line)
    build_cpu_panel_atop(&mut lines, c);

    // Memory panel (1-2 lines)
    build_mem_panel(&mut lines, c);

    // IRQ panel (1 line)
    build_irq_panel(&mut lines, c);

    // NUMA panel (1 line, only if multi-node)
    build_numa_panel(&mut lines, c);

    // NET panel (1 line)
    build_net_panel(&mut lines, c);

    // DISK panel (1 line)
    build_disk_panel(&mut lines, c);

    // MSR/PMC panel (1 line)
    build_msr_panel(&mut lines, c);

    // VMM panel (1 line)
    build_vmm_panel(&mut lines, c);

    // Cgroup/container panel (1 line, only if containers detected)
    build_cg_panel(&mut lines, c);

    lines
}

// ---- Header ----

fn build_header(lines: &mut Vec<Line<'static>>, c: &HomeSnapshot) {
    let s = &c.sys_info;
    let la = &c.load_avg;
    let now = chrono_now_str();
    let cpu_count = c.cpu_summary.cpu_count.max(1) as f64;

    let mut spans = vec![
        Span::styled(" ", Style::default()),
        Span::styled(
            s.hostname.clone(),
            Style::default()
                .fg(Color::White)
                .add_modifier(Modifier::BOLD),
        ),
        Span::styled("  ", Style::default()),
        Span::styled(
            format!("{}/{}", s.kernel_version, s.arch),
            Style::default().fg(Color::White),
        ),
        Span::styled("  up ", Style::default().fg(Color::DarkGray)),
        Span::styled(s.uptime_str(), Style::default().fg(Color::Cyan)),
        Span::styled("  load ", Style::default().fg(Color::DarkGray)),
        Span::styled(
            format!("{:.2}", la.one),
            Style::default().fg(load_color(la.one, cpu_count)),
        ),
        Span::styled(" ", Style::default()),
        Span::styled(
            format!("{:.2}", la.five),
            Style::default().fg(load_color(la.five, cpu_count)),
        ),
        Span::styled(" ", Style::default()),
        Span::styled(
            format!("{:.2}", la.fifteen),
            Style::default().fg(load_color(la.fifteen, cpu_count)),
        ),
        Span::styled("  ", Style::default()),
        Span::styled(now, Style::default().fg(Color::White)),
    ];

    // Append kdump status inline (only if crashkernel is configured)
    let kd = &c.kdump_status;
    if !kd.crashkernel_param.is_empty() || kd.crash_loaded || kd.crash_size_bytes > 0 {
        let (status_str, status_color) = if kd.crash_loaded && kd.service_active {
            ("active", Color::Green)
        } else if kd.crash_loaded {
            ("loaded", Color::Yellow)
        } else {
            ("inactive", Color::Red)
        };
        let resv_str = if kd.crash_size_bytes > 0 {
            format_bytes(kd.crash_size_bytes)
        } else {
            "-".to_string()
        };
        spans.extend_from_slice(&[
            Span::styled("  kdump:", Style::default().fg(Color::DarkGray)),
            Span::styled(status_str, Style::default().fg(status_color)),
            Span::styled(" resv:", Style::default().fg(Color::DarkGray)),
            Span::styled(resv_str, Style::default().fg(Color::White)),
        ]);
    }

    lines.push(Line::from(spans));
}

// ---- CPU Panel: atop style (1 line) ----
// NOTE: All percentage values are displayed as **total CPU** (avg × cpu_count),
// consistent with atop's display convention.
//
// Uniform column layout: each cell = "key" (padded to CELL_KEY_W) + "value" (padded to CELL_VAL_W)
// separated by " | ". This ensures columns line up across CPU/PRC/CPL/NET/DSK/PMC rows.

/// Total width for a combined key+value cell (key and value share this space).
/// key is left-aligned, value is right-aligned, sharing CELL_W characters.
/// When the key is short the value gets more room, and vice versa.
const CELL_W: usize = 15;

/// Build a key+value cell as two Spans sharing CELL_W total width.
/// key: DarkGray, left-aligned; value: `color`, right-aligned in remaining space.
fn cell(name: &str, text: &str, color: Color) -> Vec<Span<'static>> {
    let key_part = format!("{} ", name); // key + 1 trailing space
    let val_w = CELL_W.saturating_sub(key_part.len());
    let val_part = format!("{:>width$}", text, width = val_w);
    vec![
        Span::styled(key_part, Style::default().fg(Color::DarkGray)),
        Span::styled(val_part, Style::default().fg(color)),
    ]
}

/// Build a key+percentage cell (shorthand for cell with "X%" format).
fn cell_pct(name: &str, val: f64, color: Color) -> Vec<Span<'static>> {
    cell(name, &format!("{:.0}%", val), color)
}

/// Percentage cell that says N/A when its PMU counter is unavailable.
fn cell_pct_opt(name: &str, available: bool, val: f64, color: Color) -> Vec<Span<'static>> {
    if available {
        cell_pct(name, val, color)
    } else {
        cell(name, "N/A", Color::DarkGray)
    }
}

fn build_cpu_panel_atop(lines: &mut Vec<Line<'static>>, c: &HomeSnapshot) {
    let cpu = &c.cpu_summary;
    let n = cpu.cpu_count as f64;
    let ks = Style::default()
        .fg(Color::Blue)
        .add_modifier(Modifier::BOLD);
    let sep = Style::default().fg(Color::DarkGray);

    let sys_total = cpu.avg_system * n;
    let user_total = cpu.avg_user * n;
    let nice_total = cpu.avg_nice * n;
    let irq_total = cpu.avg_irq * n;
    let softirq_total = cpu.avg_softirq * n;
    let idle_total = cpu.avg_idle * n;
    let wait_total = cpu.avg_iowait * n;
    let steal_total = cpu.avg_steal * n;
    let guest_total = cpu.avg_guest * n;

    let freq_str = if cpu.avg_freq_mhz >= 1000.0 {
        format!("{:.2}GHz", cpu.avg_freq_mhz / 1000.0)
    } else if cpu.avg_freq_mhz > 0.0 {
        format!("{:.0}MHz", cpu.avg_freq_mhz)
    } else {
        "-".to_string()
    };

    let mut spans: Vec<Span<'static>> = vec![Span::styled(" [C]PU", ks), Span::styled(" | ", sep)];
    spans.extend(cell_pct("sys", sys_total, Color::Red));
    spans.push(Span::styled(" | ", sep));
    spans.extend(cell_pct("user", user_total, Color::Green));
    spans.push(Span::styled(" | ", sep));
    spans.extend(cell_pct("nice", nice_total, Color::Green));
    spans.push(Span::styled(" | ", sep));
    spans.extend(cell_pct("irq", irq_total, Color::Magenta));
    spans.push(Span::styled(" | ", sep));
    spans.extend(cell_pct("softirq", softirq_total, Color::Magenta));
    spans.push(Span::styled(" | ", sep));
    spans.extend(cell_pct("idle", idle_total, Color::White));
    spans.push(Span::styled(" | ", sep));
    spans.extend(cell_pct("wait", wait_total, Color::Yellow));
    spans.push(Span::styled(" | ", sep));
    spans.extend(cell_pct("steal", steal_total, Color::LightRed));
    spans.push(Span::styled(" | ", sep));
    spans.extend(cell_pct("guest", guest_total, Color::Cyan));
    spans.push(Span::styled(" | ", sep));
    spans.extend(cell("curf", &freq_str, Color::White));
    spans.push(Span::styled(" | ", sep));
    spans.extend(cell_pct(
        "curscal",
        cpu.freq_scale_pct,
        usage_color(cpu.freq_scale_pct),
    ));
    spans.push(Span::styled(" |", sep));
    lines.push(Line::from(spans));
}

// ---- PRC Panel: atop style (1 line) ----
// Format: PRC |  sys  2.92s |  user  4.09s |  #proc 3238 |  #trun  1 | #tslpi 1011 | #tslpu  1 | #zombie  1 | clones 2205 |           | #exit 1974 |

fn build_prc_panel(lines: &mut Vec<Line<'static>>, c: &HomeSnapshot) {
    let prc = &c.prc_summary;
    let ks = Style::default()
        .fg(Color::Blue)
        .add_modifier(Modifier::BOLD);
    let sep = Style::default().fg(Color::DarkGray);

    let sys_str = format!("{:.2}s", prc.sys_time_secs);
    let usr_str = format!("{:.2}s", prc.user_time_secs);
    let trun_c = if prc.num_trun > 0 {
        Color::Green
    } else {
        Color::White
    };
    let tslpu_c = if prc.num_tslpu > 0 {
        Color::Red
    } else {
        Color::White
    };
    let zombie_c = if prc.num_zombie > 0 {
        Color::LightRed
    } else {
        Color::White
    };

    let mut spans: Vec<Span<'static>> = vec![Span::styled(" PRC  ", ks), Span::styled(" | ", sep)];
    spans.extend(cell("sys", &sys_str, Color::White));
    spans.push(Span::styled(" | ", sep));
    spans.extend(cell("user", &usr_str, Color::White));
    spans.push(Span::styled(" | ", sep));
    spans.extend(cell("#proc", &format!("{}", prc.num_proc), Color::White));
    spans.push(Span::styled(" | ", sep));
    spans.extend(cell("#trun", &format!("{}", prc.num_trun), trun_c));
    spans.push(Span::styled(" | ", sep));
    spans.extend(cell("#tslpi", &format!("{}", prc.num_tslpi), Color::White));
    spans.push(Span::styled(" | ", sep));
    spans.extend(cell("#tslpu", &format!("{}", prc.num_tslpu), tslpu_c));
    spans.push(Span::styled(" | ", sep));
    spans.extend(cell("#zombie", &format!("{}", prc.num_zombie), zombie_c));
    spans.push(Span::styled(" | ", sep));
    spans.extend(cell(
        "clones",
        &format!("{}", prc.clones_delta),
        Color::White,
    ));
    spans.push(Span::styled(" | ", sep));
    spans.extend(cell("#exit", &format!("{}", prc.exit_delta), Color::White));
    spans.push(Span::styled(" |", sep));
    lines.push(Line::from(spans));
}

// ---- CPL Panel: atop style (1 line) ----
// Format: CPL |  avg1  2.60 |  avg5  2.99 |  avg15  3.02 |            | csw  203703 | intr  101480 |            |            | numcpu  128 |

fn build_cpl_panel(lines: &mut Vec<Line<'static>>, c: &HomeSnapshot) {
    let la = &c.load_avg;
    let cpl = &c.cpl_summary;
    let cpu_count = c.cpu_summary.cpu_count;
    let ks = Style::default()
        .fg(Color::Blue)
        .add_modifier(Modifier::BOLD);
    let sep = Style::default().fg(Color::DarkGray);

    let mut spans: Vec<Span<'static>> = vec![Span::styled(" CPL  ", ks), Span::styled(" | ", sep)];
    spans.extend(cell(
        "avg1",
        &format!("{:.2}", la.one),
        load_color(la.one, cpu_count as f64),
    ));
    spans.push(Span::styled(" | ", sep));
    spans.extend(cell(
        "avg5",
        &format!("{:.2}", la.five),
        load_color(la.five, cpu_count as f64),
    ));
    spans.push(Span::styled(" | ", sep));
    spans.extend(cell(
        "avg15",
        &format!("{:.2}", la.fifteen),
        load_color(la.fifteen, cpu_count as f64),
    ));
    spans.push(Span::styled(" | ", sep));
    spans.extend(cell("csw", &fmtn(cpl.csw_delta), Color::White));
    spans.push(Span::styled(" | ", sep));
    spans.extend(cell("intr", &fmtn(cpl.intr_delta), Color::White));
    spans.push(Span::styled(" | ", sep));
    spans.extend(cell("numcpu", &format!("{}", cpu_count), Color::White));
    spans.push(Span::styled(" |", sep));
    lines.push(Line::from(spans));
}

// ---- Cgroup/Container Panel (1 line) ----
// Hidden unless container cgroups are detected.

fn build_cg_panel(lines: &mut Vec<Line<'static>>, c: &HomeSnapshot) {
    let g = &c.cgroup_summary;
    if !g.has_containers {
        return;
    }
    let ks = Style::default()
        .fg(Color::Blue)
        .add_modifier(Modifier::BOLD);
    let sep = Style::default().fg(Color::DarkGray);

    let mut spans: Vec<Span<'static>> = vec![Span::styled(" [G]RP", ks), Span::styled(" | ", sep)];
    spans.extend(cell(
        "cgroups",
        &format!("{}", g.cgroup_count),
        Color::White,
    ));
    spans.push(Span::styled(" | ", sep));
    spans.extend(cell(
        "containers",
        &format!("{}", g.container_count),
        Color::White,
    ));
    spans.push(Span::styled(" | ", sep));
    let thr_color = if g.throttled_count > 0 {
        Color::Yellow
    } else {
        Color::White
    };
    spans.extend(cell(
        "throttled",
        &format!("{}", g.throttled_count),
        thr_color,
    ));
    spans.push(Span::styled(" | ", sep));
    let thr_name = g
        .top_throttle
        .as_ref()
        .map(|(n, _)| trunc(n, 10))
        .unwrap_or_else(|| "-".to_string());
    spans.extend(cell("top-thr", &thr_name, Color::Red));
    spans.push(Span::styled(" | ", sep));
    let oom_color = if g.oom_recent > 0 {
        Color::Red
    } else {
        Color::White
    };
    spans.extend(cell("oom", &format!("{}", g.oom_recent), oom_color));
    spans.push(Span::styled(" | ", sep));
    let cpu_name = g
        .top_cpu
        .as_ref()
        .map(|(n, _)| trunc(n, 10))
        .unwrap_or_else(|| "-".to_string());
    spans.extend(cell("top-cpu", &cpu_name, Color::Green));
    spans.push(Span::styled(" |", sep));
    lines.push(Line::from(spans));
}

/// Truncate a label to `max` chars with an ellipsis.
fn trunc(s: &str, max: usize) -> String {
    if s.chars().count() > max {
        let t: String = s.chars().take(max.saturating_sub(1)).collect();
        format!("{}…", t)
    } else {
        s.to_string()
    }
}
// Shows avg10 some/full stall percentages for cpu/memory/io. Hidden when the
// kernel does not expose /proc/pressure/* (< 4.20 or CONFIG_PSI=n).

/// Color a PSI avg10 value (percent) by warn/crit thresholds.
fn psi_color(val: f32, warn: f32, crit: f32) -> Color {
    if val >= crit {
        Color::Red
    } else if val >= warn {
        Color::Yellow
    } else {
        Color::Green
    }
}

fn build_psi_panel(lines: &mut Vec<Line<'static>>, c: &HomeSnapshot) {
    let p = &c.psi_summary;
    if !p.available {
        return;
    }
    let ks = Style::default()
        .fg(Color::Blue)
        .add_modifier(Modifier::BOLD);
    let sep = Style::default().fg(Color::DarkGray);

    let pct = |v: f32| format!("{:.1}%", v);

    let mut spans: Vec<Span<'static>> = vec![Span::styled(" [P]SI", ks), Span::styled(" | ", sep)];
    spans.extend(cell(
        "cpu-some",
        &pct(p.cpu_some10),
        psi_color(p.cpu_some10, 10.0, 30.0),
    ));
    spans.push(Span::styled(" | ", sep));
    spans.extend(cell(
        "mem-some",
        &pct(p.mem_some10),
        psi_color(p.mem_some10, 5.0, 15.0),
    ));
    spans.push(Span::styled(" | ", sep));
    // mem-full is an OOM precursor: any non-zero is notable.
    spans.extend(cell(
        "mem-full",
        &pct(p.mem_full10),
        psi_color(p.mem_full10, 0.01, 10.0),
    ));
    spans.push(Span::styled(" | ", sep));
    spans.extend(cell(
        "io-some",
        &pct(p.io_some10),
        psi_color(p.io_some10, 10.0, 30.0),
    ));
    spans.push(Span::styled(" | ", sep));
    spans.extend(cell(
        "io-full",
        &pct(p.io_full10),
        psi_color(p.io_full10, 5.0, 20.0),
    ));
    spans.push(Span::styled(" |", sep));
    lines.push(Line::from(spans));
}

// ---- Memory Panel (1-2 lines) ----

fn build_mem_panel(lines: &mut Vec<Line<'static>>, c: &HomeSnapshot) {
    let m = &c.mem_summary;
    let ks = Style::default()
        .fg(Color::Blue)
        .add_modifier(Modifier::BOLD);
    let sep = Style::default().fg(Color::DarkGray);
    let up = if m.total_kb > 0 {
        m.used_kb as f64 / m.total_kb as f64 * 100.0
    } else {
        0.0
    };

    let total_str = format_bytes(m.total_kb * 1024);
    let used_str = format_bytes(m.used_kb * 1024);
    let avail_str = format_bytes(m.available_kb * 1024);
    let buf_str = format_bytes(m.buffers_kb * 1024);
    let cch_str = format_bytes(m.cached_kb * 1024);
    let slb_str = format_bytes(m.slab_kb * 1024);
    let dirty_str = format_bytes(m.dirty_kb * 1024);

    let mut spans: Vec<Span<'static>> = vec![Span::styled(" [M]EM", ks), Span::styled(" | ", sep)];
    spans.extend(cell("tot", &total_str, Color::White));
    spans.push(Span::styled(" | ", sep));
    spans.extend(cell("free", &avail_str, Color::White));
    spans.push(Span::styled(" | ", sep));
    spans.extend(cell("used", &used_str, usage_color(up)));
    spans.push(Span::styled(" | ", sep));
    spans.extend(cell("buf", &buf_str, Color::White));
    spans.push(Span::styled(" | ", sep));
    spans.extend(cell("cache", &cch_str, Color::White));
    spans.push(Span::styled(" | ", sep));
    spans.extend(cell("slab", &slb_str, Color::White));
    spans.push(Span::styled(" | ", sep));
    spans.extend(cell(
        "dirty",
        &dirty_str,
        if m.dirty_kb > 1048576 {
            Color::Yellow
        } else {
            Color::White
        },
    ));
    spans.push(Span::styled(" |", sep));
    lines.push(Line::from(spans));
}

// ---- VMM Panel (1 line) ----

fn build_vmm_panel(lines: &mut Vec<Line<'static>>, c: &HomeSnapshot) {
    let v = &c.vmm_summary;
    let ks = Style::default()
        .fg(Color::Blue)
        .add_modifier(Modifier::BOLD);
    let sep = Style::default().fg(Color::DarkGray);

    if v.vm_count == 0 {
        lines.push(Line::from(vec![
            Span::styled(" [V]MM", ks),
            Span::styled(" | ", sep),
            Span::styled("no VMs detected", Style::default().fg(Color::DarkGray)),
        ]));
    } else {
        let rss_str = format_bytes(v.total_rss_kb * 1024);
        let hp_str = format!("{}/{}", v.hugepage_vm_count, v.vm_count);

        let mut spans: Vec<Span<'static>> =
            vec![Span::styled(" [V]MM", ks), Span::styled(" | ", sep)];
        spans.extend(cell("vms", &format!("{}", v.vm_count), Color::White));
        spans.push(Span::styled(" | ", sep));
        spans.extend(cell("vcpus", &format!("{}", v.total_vcpus), Color::White));
        spans.push(Span::styled(" | ", sep));
        spans.extend(cell("rss", &rss_str, Color::White));
        spans.push(Span::styled(" | ", sep));
        spans.extend(cell("hp_vm", &hp_str, Color::White));

        // Total exit rate instead of per-VM display (avoids showing UUIDs)
        if v.total_exit_rate > 0.0 {
            spans.push(Span::styled(" | ", sep));
            spans.extend(cell(
                "exits",
                &format!("{:.0}/s", v.total_exit_rate),
                Color::White,
            ));
        }

        spans.push(Span::styled(" |", sep));
        lines.push(Line::from(spans));
    }
}

// ---- IRQ Panel (1 line) ----

fn build_irq_panel(lines: &mut Vec<Line<'static>>, c: &HomeSnapshot) {
    let irq = &c.irq_summary;
    let ks = Style::default()
        .fg(Color::Blue)
        .add_modifier(Modifier::BOLD);
    let sep = Style::default().fg(Color::DarkGray);

    let total_str = format!("{}/s", fmtn(irq.total_irq_delta));

    let mut spans: Vec<Span<'static>> = vec![Span::styled(" [I]RQ", ks), Span::styled(" | ", sep)];
    spans.extend(cell("total", &total_str, Color::White));

    // Top IRQ
    if let Some((name, delta)) = &irq.top_irq {
        let sn = truncate_str(name, 10);
        spans.push(Span::styled(" | ", sep));
        spans.extend(cell("top", &sn, Color::White));
        spans.push(Span::styled(" | ", sep));
        spans.extend(cell(&sn, &fmtn(*delta), Color::White));
    }

    // SoftIRQ rates
    for (name, delta) in irq.softirq_rates.iter().take(4) {
        let short = match name.as_str() {
            "NET_RX" => "si_rx",
            "NET_TX" => "si_tx",
            "TIMER" => "si_tmr",
            "SCHED" => "si_sched",
            "TASKLET" => "si_task",
            "HRTIMER" => "si_hrt",
            other => other,
        };
        let val_str = format!("{}/s", fmtn(*delta));
        spans.push(Span::styled(" | ", sep));
        spans.extend(cell(short, &val_str, Color::White));
    }

    spans.push(Span::styled(" |", sep));
    lines.push(Line::from(spans));
}

// ---- NUMA Panel (1 line) ----

fn build_numa_panel(lines: &mut Vec<Line<'static>>, c: &HomeSnapshot) {
    let numa = &c.numa_summary;
    // Only show NUMA panel if there are multiple nodes or any data
    if numa.num_nodes <= 1 && numa.total_hit_per_sec == 0.0 {
        return;
    }
    let ks = Style::default()
        .fg(Color::Blue)
        .add_modifier(Modifier::BOLD);
    let sep = Style::default().fg(Color::DarkGray);

    let local_color = if numa.local_pct >= 95.0 {
        Color::Green
    } else if numa.local_pct >= 80.0 {
        Color::Yellow
    } else {
        Color::Red
    };
    let miss_color = if numa.total_miss_per_sec > 0.0 {
        Color::Red
    } else {
        Color::White
    };

    let hit_str = format!("{}/s", fmtn(numa.total_hit_per_sec as u64));
    let miss_str = format!("{}/s", fmtn(numa.total_miss_per_sec as u64));

    let mut spans: Vec<Span<'static>> = vec![Span::styled(" N[U]MA", ks), Span::styled("| ", sep)];
    spans.extend(cell("nodes", &format!("{}", numa.num_nodes), Color::White));
    spans.push(Span::styled(" | ", sep));
    spans.extend(cell_pct("local", numa.local_pct, local_color));
    spans.push(Span::styled(" | ", sep));
    spans.extend(cell("hit", &hit_str, Color::White));
    spans.push(Span::styled(" | ", sep));
    spans.extend(cell("miss", &miss_str, miss_color));

    // Per-node memory usage
    for (nid, pct) in &numa.node_usage {
        let key = format!("N{}mem", nid);
        spans.push(Span::styled(" | ", sep));
        spans.extend(cell_pct(&key, *pct, usage_color(*pct)));
    }

    spans.push(Span::styled(" |", sep));
    lines.push(Line::from(spans));

    // Line 2: per-NUMA-node hugepage details (only if hugepage data exists)
    let has_hp = numa.numa_hugepages.iter().any(|nh| !nh.pages.is_empty());
    if has_hp {
        let mut hp_spans: Vec<Span<'static>> = vec![
            Span::styled("  HP  ", Style::default().fg(Color::Cyan)),
            Span::styled(" | ", sep),
        ];
        for nh in &numa.numa_hugepages {
            if nh.pages.is_empty() {
                continue;
            }
            for hp in &nh.pages {
                let used = hp.total.saturating_sub(hp.free);
                let pct = if hp.total > 0 {
                    used as f64 / hp.total as f64 * 100.0
                } else {
                    0.0
                };
                let key = format!("N{}{}", nh.node_id, hp.size_label);
                let val = format!("{}/{}", used, hp.total);
                hp_spans.extend(cell(&key, &val, usage_color(pct)));
                hp_spans.push(Span::styled(" | ", sep));
            }
        }
        lines.push(Line::from(hp_spans));
    }
}

// ---- NET Panel (1 line) ----
// Format: NET | rx 1.23G/s | tx 456M/s | rxp 125K/s | txp 98K/s | tcp_estab 1024 | retrans 0.2/s | top: eth0(1.5G/s) |

fn build_net_panel(lines: &mut Vec<Line<'static>>, c: &HomeSnapshot) {
    let net = &c.net_summary;
    let ks = Style::default()
        .fg(Color::Blue)
        .add_modifier(Modifier::BOLD);
    let sep = Style::default().fg(Color::DarkGray);

    let mut spans: Vec<Span<'static>> = vec![Span::styled(" [N]ET", ks)];

    if net.iface_count == 0 {
        spans.push(Span::styled(
            " no interfaces",
            Style::default().fg(Color::DarkGray),
        ));
    } else {
        let rx_str = format!(
            "{}/s",
            format_bytes_short(net.total_rx_bytes_per_sec as u64)
        );
        let tx_str = format!(
            "{}/s",
            format_bytes_short(net.total_tx_bytes_per_sec as u64)
        );
        let rxp_str = format!("{}/s", fmtn(net.total_rx_pkts_per_sec as u64));
        let txp_str = format!("{}/s", fmtn(net.total_tx_pkts_per_sec as u64));
        let retrans_c = if net.tcp_retrans_rate > 10.0 {
            Color::Red
        } else if net.tcp_retrans_rate > 1.0 {
            Color::Yellow
        } else {
            Color::White
        };
        let retrans_str = format!("{:.1}/s", net.tcp_retrans_rate);

        spans.push(Span::styled(" | ", sep));
        spans.extend(cell(
            "ifaces",
            &format!("{}", net.iface_count),
            Color::White,
        ));
        spans.push(Span::styled(" | ", sep));
        spans.extend(cell("rx", &rx_str, Color::Green));
        spans.push(Span::styled(" | ", sep));
        spans.extend(cell("tx", &tx_str, Color::Cyan));
        spans.push(Span::styled(" | ", sep));
        spans.extend(cell("rxp", &rxp_str, Color::White));
        spans.push(Span::styled(" | ", sep));
        spans.extend(cell("txp", &txp_str, Color::White));
        spans.push(Span::styled(" | ", sep));
        spans.extend(cell("tcpest", &fmtn(net.tcp_curr_estab), Color::White));
        spans.push(Span::styled(" | ", sep));
        spans.extend(cell("retrans", &retrans_str, retrans_c));

        if net.softnet_dropped_rate > 0.0 {
            spans.push(Span::styled(" | ", sep));
            spans.extend(cell(
                "bl_drop",
                &format!("{:.0}/s", net.softnet_dropped_rate),
                Color::Red,
            ));
        }
        if net.softnet_squeeze_rate > 0.0 {
            spans.push(Span::styled(" | ", sep));
            spans.extend(cell(
                "squeeze",
                &format!("{:.0}/s", net.softnet_squeeze_rate),
                Color::Yellow,
            ));
        }

        if let Some((name, _rate)) = &net.top_iface {
            spans.push(Span::styled(" | ", sep));
            spans.extend(cell("top", &truncate_str(name, CELL_W - 4), Color::White));
        }

        spans.push(Span::styled(" |", sep));
    }

    lines.push(Line::from(spans));
}

// ---- DISK Panel (1 line) ----
// Format: DSK | sda | busy  42% | read 1234/s | write  567/s | KiB/r 45.2K/s | KiB/w 23.1K/s | ...

fn build_disk_panel(lines: &mut Vec<Line<'static>>, c: &HomeSnapshot) {
    let disk = &c.disk_summary;
    let ks = Style::default()
        .fg(Color::Blue)
        .add_modifier(Modifier::BOLD);
    let sep = Style::default().fg(Color::DarkGray);

    let mut spans: Vec<Span<'static>> = vec![Span::styled(" [D]SK", ks)];

    if disk.dev_count == 0 {
        spans.push(Span::styled(
            " no devices",
            Style::default().fg(Color::DarkGray),
        ));
    } else {
        let r_iops_str = format!("{}/s", fmtn(disk.total_r_iops as u64));
        let w_iops_str = format!("{}/s", fmtn(disk.total_w_iops as u64));
        let r_bw_str = format!(
            "{}/s",
            format_bytes_short(disk.total_r_bytes_per_sec as u64)
        );
        let w_bw_str = format!(
            "{}/s",
            format_bytes_short(disk.total_w_bytes_per_sec as u64)
        );

        spans.push(Span::styled(" | ", sep));
        spans.extend(cell("devs", &format!("{}", disk.dev_count), Color::White));
        spans.push(Span::styled(" | ", sep));
        spans.extend(cell("r_iops", &r_iops_str, Color::White));
        spans.push(Span::styled(" | ", sep));
        spans.extend(cell("w_iops", &w_iops_str, Color::White));
        spans.push(Span::styled(" | ", sep));
        spans.extend(cell("read", &r_bw_str, Color::Green));
        spans.push(Span::styled(" | ", sep));
        spans.extend(cell("write", &w_bw_str, Color::Yellow));

        if let Some((name, util)) = &disk.top_dev {
            let top_str = format!("{}({:.0}%)", truncate_str(name, 4), util);
            spans.push(Span::styled(" | ", sep));
            spans.extend(cell("top", &top_str, usage_color(*util)));
        }

        spans.push(Span::styled(" |", sep));
    }

    lines.push(Line::from(spans));
}

// ---- MSR/PMC Panel (1 line) ----
// Format: PMC | src perf_event | ipc  1.23 | llc_miss  2.3% | br_miss  0.5% | stall_fe  5.2% | stall_be 12.3% |

fn build_msr_panel(lines: &mut Vec<Line<'static>>, c: &HomeSnapshot) {
    let msr = &c.msr_summary;
    let ks = Style::default()
        .fg(Color::Blue)
        .add_modifier(Modifier::BOLD);
    let sep = Style::default().fg(Color::DarkGray);

    let mut spans: Vec<Span<'static>> = vec![Span::styled(" [P]MC", ks)];

    if !msr.available {
        spans.push(Span::styled(
            " unavailable (press p)",
            Style::default().fg(Color::DarkGray),
        ));
    } else {
        let ipc_color = if msr.avg_ipc >= 1.5 {
            Color::Green
        } else if msr.avg_ipc >= 0.5 {
            Color::Yellow
        } else {
            Color::Red
        };
        let llc_c = if msr.avg_llc_miss_rate > 10.0 {
            Color::Red
        } else if msr.avg_llc_miss_rate > 5.0 {
            Color::Yellow
        } else {
            Color::White
        };
        let br_c = if msr.avg_branch_miss_rate > 5.0 {
            Color::Red
        } else if msr.avg_branch_miss_rate > 2.0 {
            Color::Yellow
        } else {
            Color::White
        };

        spans.push(Span::styled(" | ", sep));
        spans.extend(cell("src", msr.source.trim(), Color::DarkGray));
        spans.push(Span::styled(" | ", sep));
        if msr.pipeline_available {
            spans.extend(cell("ipc", &format!("{:.2}", msr.avg_ipc), ipc_color));
        } else {
            spans.extend(cell("ipc", "N/A", Color::DarkGray));
        }
        spans.push(Span::styled(" | ", sep));
        spans.extend(cell_pct_opt(
            &msr.ll_label,
            msr.llc_available,
            msr.avg_llc_miss_rate,
            llc_c,
        ));
        spans.push(Span::styled(" | ", sep));
        spans.extend(cell_pct_opt(
            "br_miss",
            msr.branch_available,
            msr.avg_branch_miss_rate,
            br_c,
        ));
        spans.push(Span::styled(" | ", sep));
        spans.extend(cell_pct_opt(
            "stallfe",
            msr.stalled_available,
            msr.avg_stalled_frontend_pct,
            usage_color(msr.avg_stalled_frontend_pct),
        ));
        spans.push(Span::styled(" | ", sep));
        spans.extend(cell_pct_opt(
            "stallbe",
            msr.stalled_available,
            msr.avg_stalled_backend_pct,
            usage_color(msr.avg_stalled_backend_pct),
        ));
        spans.push(Span::styled(" |", sep));
    }

    lines.push(Line::from(spans));
}

// ============================================================================
// Lower Zone: Process List
// ============================================================================

/// Sort column plus a direction arrow, e.g. `CPU%↓`.
fn sort_display(field: &ProcessSortField, reverse: bool) -> String {
    let arrow = if field.descending(reverse) {
        "↓"
    } else {
        "↑"
    };
    format!("{}{}", field.label(), arrow)
}

fn render_process_list(
    frame: &mut Frame,
    area: Rect,
    c: &HomeSnapshot,
    scroll: usize,
    filter_text: &str,
    cpu_filter: &Option<Vec<usize>>,
) {
    if area.height < 2 {
        return;
    }

    // Every collected process is a candidate; the CPU and text filters are
    // display-time filters applied here, so neither hides a process from the
    // counts or from the detail view.
    let filter_lower = filter_text.to_lowercase();
    let filtered_procs: Vec<&super::collector::ProcessInfo> = c
        .proc_collector
        .all
        .iter()
        .filter(|p| super::collector::ProcessCollector::cpu_matches(cpu_filter, p))
        .filter(|p| {
            // Match by PID (exact prefix match) or command (case-insensitive substring)
            filter_text.is_empty()
                || p.pid.to_string().starts_with(filter_text)
                || p.command.to_lowercase().contains(&filter_lower)
        })
        .collect();

    let task_total = filtered_procs.len() as u32;
    let task_running = filtered_procs.iter().filter(|p| p.state == 'R').count() as u32;

    // Process list separator / title line (1 line)
    let sort_label = sort_display(&c.proc_sort, c.proc_sort_rev);
    let view_label = c.proc_collector.view_mode.label();
    let backend_label = c.proc_collector.backend_name();
    let mut title_parts = format!(
        " ─── Process Top (sort: {}, view: {}, backend: {}",
        sort_label, view_label, backend_label
    );
    if !filter_text.is_empty() {
        title_parts.push_str(&format!(", filter: {}", filter_text));
    }
    if let Some(cpus) = cpu_filter {
        title_parts.push_str(&format!(", cpus: {}", format_cpu_list(cpus)));
    }
    title_parts.push_str(") ");
    let sep_line = Line::from(vec![
        Span::styled(title_parts, Style::default().fg(Color::DarkGray)),
        Span::styled(
            format!(
                " ──── {} {}, {} running ────",
                task_total,
                if c.proc_collector.view_mode == ProcessViewMode::Thread {
                    "threads"
                } else {
                    "tasks"
                },
                task_running
            ),
            Style::default().fg(Color::DarkGray),
        ),
    ]);
    let sep_area = Rect { height: 1, ..area };
    frame.render_widget(Paragraph::new(sep_line), sep_area);

    if area.height < 3 {
        return;
    }

    // Table header (1 line)
    let header_y = area.y + 1;
    let is_thread_view = c.proc_collector.view_mode == ProcessViewMode::Thread;
    let header_line = build_proc_header(
        area.width,
        &c.proc_sort,
        c.proc_sort.descending(c.proc_sort_rev),
        is_thread_view,
    );
    let header_area = Rect {
        y: header_y,
        height: 1,
        ..area
    };
    frame.render_widget(Paragraph::new(header_line), header_area);

    // Process rows (remaining height)
    let rows_start_y = area.y + 2;
    let max_rows = area.height.saturating_sub(2) as usize;
    if max_rows == 0 {
        return;
    }

    let total = filtered_procs.len();
    let start = scroll.min(total.saturating_sub(1));

    let mut row_lines: Vec<Line<'static>> = Vec::with_capacity(max_rows);
    for i in start..total.min(start + max_rows) {
        let p = filtered_procs[i];
        let mut line = build_proc_row(p, area.width, is_thread_view);
        // Highlight the selected row with a prominent color
        if i == start {
            line = line.style(
                Style::default()
                    .bg(Color::Indexed(24)) // deep blue background
                    .fg(Color::White)
                    .add_modifier(Modifier::BOLD),
            );
        }
        row_lines.push(line);
    }

    // Fill empty rows if process list is short
    while row_lines.len() < max_rows {
        row_lines.push(Line::from(""));
    }

    let rows_area = Rect {
        y: rows_start_y,
        height: max_rows as u16,
        ..area
    };
    frame.render_widget(Paragraph::new(row_lines), rows_area);

    // Scrollbar for process list
    if total > max_rows {
        let mut scrollbar_state =
            ScrollbarState::new(total.saturating_sub(max_rows)).position(start);
        let scrollbar = Scrollbar::new(ScrollbarOrientation::VerticalRight)
            .begin_symbol(Some("↑"))
            .end_symbol(Some("↓"));
        frame.render_stateful_widget(scrollbar, rows_area, &mut scrollbar_state);
    }
}

/// Column widths, PID → IO_W. The header and the rows share them; COMMAND
/// takes whatever is left.
const PROC_COL_W: [usize; 15] = [7, 11, 8, 8, 8, 8, 7, 9, 9, 4, 4, 5, 6, 8, 8];

/// Everything before COMMAND, including its leading space.
const PROC_FIXED_W: u16 = {
    let mut sum = 1; // the space before COMMAND
    let mut i = 0;
    while i < PROC_COL_W.len() {
        sum += PROC_COL_W[i];
        i += 1;
    }
    sum as u16
};

/// Where a header name sits inside its column.
enum HdrAlign {
    Left,
    Centre,
    Right,
}

/// One header cell, painted across its whole width: a highlighted column
/// reads as a coloured column, not as a loose label.
fn hdr_cell(text: &str, width: usize, align: HdrAlign, style: Style) -> Span<'static> {
    let pad = width.saturating_sub(text.chars().count());
    let left = match align {
        HdrAlign::Left => 0,
        HdrAlign::Centre => pad / 2,
        HdrAlign::Right => pad,
    };
    Span::styled(
        format!("{}{}{}", " ".repeat(left), text, " ".repeat(pad - left)),
        style,
    )
}

pub fn build_proc_header(
    width: u16,
    sort_field: &ProcessSortField,
    descending: bool,
    is_thread_view: bool,
) -> Line<'static> {
    // The whole header is a white bar so it reads as a table header; the
    // sorted column is painted cyan on top of it to keep the sort obvious.
    let hs = Style::default()
        .fg(Color::Black)
        .bg(Color::White)
        .add_modifier(Modifier::BOLD);
    let ha = Style::default()
        .fg(Color::Black)
        .bg(Color::Cyan)
        .add_modifier(Modifier::BOLD);

    // The sorted column is highlighted and marked with its direction.
    let col = |field: ProcessSortField, label: &str| -> (String, Style) {
        if *sort_field == field {
            let arrow = if descending { "↓" } else { "↑" };
            (format!("{}{}", label, arrow), ha)
        } else {
            (label.to_string(), hs)
        }
    };

    let cmd_w = width.saturating_sub(PROC_FIXED_W).max(8) as usize;

    let id_label = if is_thread_view { "TID" } else { "PID" };
    let (id, id_s) = col(ProcessSortField::Pid, id_label);
    let (user, user_s) = col(ProcessSortField::User, "USER");
    let (cpu, cpu_s) = col(ProcessSortField::Cpu, "CPU%");
    let (syscpu, syscpu_s) = col(ProcessSortField::SysCpu, "SYSCPU");
    let (usrcpu, usrcpu_s) = col(ProcessSortField::UsrCpu, "USRCPU");
    let (guest, guest_s) = col(ProcessSortField::Guest, "GUEST");
    let (mem, mem_s) = col(ProcessSortField::Mem, "MEM%");
    let (rss, rss_s) = col(ProcessSortField::Rss, "RSS");
    let (virt, virt_s) = col(ProcessSortField::Virt, "VIRT");
    let (state, state_s) = col(ProcessSortField::State, "S");
    let (ni, ni_s) = col(ProcessSortField::Nice, "NI");
    let (thr, thr_s) = col(ProcessSortField::Threads, "THR");
    let (cpunr, cpunr_s) = col(ProcessSortField::CpuNr, "CPUNR");
    let (io_r, io_r_s) = col(ProcessSortField::IoRead, "IO_R");
    let (io_w, io_w_s) = col(ProcessSortField::IoWrite, "IO_W");
    let (command, command_s) = col(ProcessSortField::Command, "COMMAND");

    Line::from(vec![
        hdr_cell(&id, PROC_COL_W[0], HdrAlign::Centre, id_s),
        hdr_cell(&user, PROC_COL_W[1], HdrAlign::Centre, user_s),
        hdr_cell(&cpu, PROC_COL_W[2], HdrAlign::Centre, cpu_s),
        hdr_cell(&syscpu, PROC_COL_W[3], HdrAlign::Centre, syscpu_s),
        hdr_cell(&usrcpu, PROC_COL_W[4], HdrAlign::Centre, usrcpu_s),
        hdr_cell(&guest, PROC_COL_W[5], HdrAlign::Centre, guest_s),
        hdr_cell(&mem, PROC_COL_W[6], HdrAlign::Centre, mem_s),
        hdr_cell(&rss, PROC_COL_W[7], HdrAlign::Centre, rss_s),
        hdr_cell(&virt, PROC_COL_W[8], HdrAlign::Centre, virt_s),
        // Right-aligned: centring a one-letter name would push it back into
        // VIRT, which is the gap this column was widened for.
        hdr_cell(&state, PROC_COL_W[9], HdrAlign::Right, state_s),
        hdr_cell(&ni, PROC_COL_W[10], HdrAlign::Centre, ni_s),
        hdr_cell(&thr, PROC_COL_W[11], HdrAlign::Centre, thr_s),
        hdr_cell(&cpunr, PROC_COL_W[12], HdrAlign::Centre, cpunr_s),
        hdr_cell(&io_r, PROC_COL_W[13], HdrAlign::Centre, io_r_s),
        hdr_cell(&io_w, PROC_COL_W[14], HdrAlign::Centre, io_w_s),
        // Painted too, so the bar has no gap before COMMAND.
        Span::styled(" ", hs),
        // COMMAND runs to the right edge, so its name stays at the left where
        // the values start.
        hdr_cell(&command, cmd_w, HdrAlign::Left, command_s),
    ])
}

/// Generate a deterministic color from a tgid, used to visually group threads of the same process.
fn tgid_color(tgid: u32) -> Color {
    // Use a simple hash to map tgid to one of several distinguishable colors.
    // Avoid colors already used for specific semantics (e.g. Red=D-state, Green=R-state).
    const PALETTE: [Color; 12] = [
        Color::LightBlue,
        Color::LightMagenta,
        Color::LightCyan,
        Color::LightYellow,
        Color::LightGreen,
        Color::LightRed,
        Color::Magenta,
        Color::Cyan,
        Color::Blue,
        Color::Yellow,
        Color::Green,
        Color::Red,
    ];
    // Simple multiplicative hash for decent distribution
    let hash = tgid.wrapping_mul(2654435761); // Knuth's multiplicative hash
    PALETTE[(hash >> 20) as usize % PALETTE.len()]
}

pub fn build_proc_row(
    p: &super::collector::ProcessInfo,
    width: u16,
    is_thread_view: bool,
) -> Line<'static> {
    let cpu_color = usage_color(p.cpu_pct);
    let cpu_sys_color = usage_color(p.cpu_sys_pct);
    let cpu_usr_color = usage_color(p.cpu_user_pct);
    let mem_color = usage_color(p.mem_pct);
    let state_color = match p.state {
        'R' => Color::Green,
        'D' => Color::Red,
        'Z' => Color::LightRed,
        'T' => Color::Yellow,
        _ => Color::White,
    };

    // In thread view, use tgid-based color for thread group identification
    let thread_group_color = if is_thread_view {
        Some(tgid_color(p.tgid))
    } else {
        None
    };

    let cmd_w = width.saturating_sub(PROC_FIXED_W).max(8) as usize;
    let cmd = if p.command.len() > cmd_w {
        p.command[..cmd_w].to_string()
    } else {
        format!("{:<width$}", p.command, width = cmd_w)
    };

    let pid_color = thread_group_color.unwrap_or(Color::White);
    let cmd_color = thread_group_color.unwrap_or(Color::White);
    let user_color = if is_thread_view {
        Color::DarkGray
    } else {
        Color::Cyan
    };

    Line::from(vec![
        Span::styled(format!("{:>7}", p.pid), Style::default().fg(pid_color)),
        Span::styled(
            format!(" {:<10}", truncate_str(&p.user, 10)),
            Style::default().fg(user_color),
        ),
        Span::styled(
            format!("{:>8.2}", p.cpu_pct),
            Style::default().fg(cpu_color),
        ),
        Span::styled(
            format!("{:>8.2}", p.cpu_sys_pct),
            Style::default().fg(cpu_sys_color),
        ),
        Span::styled(
            format!("{:>8.2}", p.cpu_user_pct),
            Style::default().fg(cpu_usr_color),
        ),
        Span::styled(
            format!("{:>8.2}", p.cpu_guest_pct),
            Style::default().fg(if p.cpu_guest_pct > 0.0 {
                Color::Cyan
            } else {
                Color::DarkGray
            }),
        ),
        Span::styled(
            format!("{:>7.1}", p.mem_pct),
            Style::default().fg(mem_color),
        ),
        Span::styled(
            format!("{:>9}", format_bytes_short(p.rss_kb * 1024)),
            Style::default().fg(Color::White),
        ),
        Span::styled(
            format!("{:>9}", format_bytes_short(p.virt_kb * 1024)),
            Style::default().fg(Color::White),
        ),
        Span::styled(format!("{:>4}", p.state), Style::default().fg(state_color)),
        Span::styled(format!("{:>4}", p.nice), Style::default().fg(Color::White)),
        Span::styled(
            format!("{:>5}", p.threads),
            Style::default().fg(if p.threads > 100 {
                Color::Yellow
            } else {
                Color::White
            }),
        ),
        Span::styled(
            format!("{:>6}", p.processor),
            Style::default().fg(Color::DarkGray),
        ),
        Span::styled(
            format!("{:>8}", format_bytes_short(p.io_read_bytes)),
            Style::default().fg(if p.io_read_bytes > 0 {
                Color::Green
            } else {
                Color::DarkGray
            }),
        ),
        Span::styled(
            format!("{:>8}", format_bytes_short(p.io_write_bytes)),
            Style::default().fg(if p.io_write_bytes > 0 {
                Color::Yellow
            } else {
                Color::DarkGray
            }),
        ),
        Span::styled(format!(" {}", cmd), Style::default().fg(cmd_color)),
    ])
}

// ============================================================================
// Help Bar
// ============================================================================

fn render_help_bar(
    frame: &mut Frame,
    area: Rect,
    c: &HomeSnapshot,
    cpu_filter: &Option<Vec<usize>>,
) {
    let gs = Style::default().fg(Color::DarkGray);
    let sort_label = sort_display(&c.proc_sort, c.proc_sort_rev);
    let view = if c.proc_collector.view_mode == ProcessViewMode::Thread {
        "thread"
    } else {
        "process"
    };

    // Keys live in the help overlay (`h`); the footer carries only state plus
    // the pointer to that overlay.
    let mut help_spans = vec![
        Span::styled(format!("sort:{} │ view:{} │ ", sort_label, view), gs),
        Span::styled(keymap::HELP_HINT, gs),
    ];

    // If CPU filter is active, show indicator
    if let Some(cpus) = cpu_filter {
        help_spans.push(Span::styled(
            format!(" │ CPUs: {}", format_cpu_list(cpus)),
            Style::default().fg(Color::Cyan),
        ));
    }

    frame.render_widget(Paragraph::new(Line::from(help_spans)), area);
}

/// Render the filter input bar (replaces help bar when filter mode is active)
fn render_filter_bar(frame: &mut Frame, area: Rect, input: &str) {
    let line = Line::from(vec![
        Span::styled(
            " Filter (command/pid): ",
            Style::default()
                .fg(Color::Cyan)
                .add_modifier(Modifier::BOLD),
        ),
        Span::styled(input.to_string(), Style::default().fg(Color::White)),
        Span::styled("█", Style::default().fg(Color::White)),
        Span::styled(
            "  (Enter: apply, Esc: cancel)",
            Style::default().fg(Color::DarkGray),
        ),
    ]);
    frame.render_widget(Paragraph::new(line), area);
}

/// Render the CPU filter input bar (by last-used CPU)
fn render_cpu_filter_bar(frame: &mut Frame, area: Rect, input: &str) {
    let line = Line::from(vec![
        Span::styled(
            " CPU filter / last-used CPU (e.g. 0-7,16,32-34): ",
            Style::default()
                .fg(Color::Cyan)
                .add_modifier(Modifier::BOLD),
        ),
        Span::styled(input.to_string(), Style::default().fg(Color::White)),
        Span::styled("█", Style::default().fg(Color::White)),
        Span::styled(
            "  (Enter: apply, Esc: cancel, empty: clear)",
            Style::default().fg(Color::DarkGray),
        ),
    ]);
    frame.render_widget(Paragraph::new(line), area);
}

/// Format a CPU list into a compact human-readable string (e.g. "0-3,5,7-9")
pub fn format_cpu_list(cpus: &[usize]) -> String {
    if cpus.is_empty() {
        return String::new();
    }
    let mut sorted: Vec<usize> = cpus.to_vec();
    sorted.sort_unstable();
    sorted.dedup();

    let mut result = String::new();
    let mut i = 0;
    while i < sorted.len() {
        let start = sorted[i];
        let mut end = start;
        while i + 1 < sorted.len() && sorted[i + 1] == end + 1 {
            end = sorted[i + 1];
            i += 1;
        }
        if !result.is_empty() {
            result.push(',');
        }
        if start == end {
            result.push_str(&start.to_string());
        } else {
            result.push_str(&format!("{}-{}", start, end));
        }
        i += 1;
    }
    result
}

// ============================================================================
// Help Overlay
// ============================================================================

pub fn render_help_overlay(frame: &mut Frame, area: Rect) {
    let ks = Style::default().fg(Color::Yellow);
    let ds = Style::default().fg(Color::White);
    let hs = Style::default()
        .fg(Color::Cyan)
        .add_modifier(Modifier::BOLD);

    let lines = vec![
        Line::from(""),
        Line::from(vec![Span::styled("  Navigation:", hs)]),
        Line::from(vec![
            Span::styled("  c/m/v/i/n/d/p/u", ks),
            Span::styled("  Jump to CPU/MEM/VMM/IRQ/NET/IO/MSR/NUMA", ds),
        ]),
        Line::from(vec![
            Span::styled("  t           ", ks),
            Span::styled("Jump to CPU topology tree", ds),
        ]),
        Line::from(vec![
            Span::styled("  s           ", ks),
            Span::styled("Sort by next column (16 columns, wraps around)", ds),
        ]),
        Line::from(vec![
            Span::styled("  S (shift+s) ", ks),
            Span::styled("Reverse sort direction", ds),
        ]),
        Line::from(vec![
            Span::styled("  y           ", ks),
            Span::styled("Toggle process ↔ thread view", ds),
        ]),
        Line::from(vec![
            Span::styled("  I (shift+i) ", ks),
            Span::styled("Filter by command or PID", ds),
        ]),
        Line::from(vec![
            Span::styled("  a           ", ks),
            Span::styled("Filter by last-used CPU (e.g. 0-7,16)", ds),
        ]),
        Line::from(vec![
            Span::styled("  Enter       ", ks),
            Span::styled("Process detail (hotspot profiling)", ds),
        ]),
        Line::from(vec![
            Span::styled("  ↑↓/j/k     ", ks),
            Span::styled("Scroll process list", ds),
        ]),
        Line::from(vec![
            Span::styled("  PgUp/PgDn   ", ks),
            Span::styled("Fast scroll (20 lines)", ds),
        ]),
        Line::from(vec![
            Span::styled("  Home/End    ", ks),
            Span::styled("Jump to top/bottom", ds),
        ]),
        Line::from(vec![
            Span::styled("  r           ", ks),
            Span::styled("Refresh", ds),
        ]),
        Line::from(vec![
            Span::styled("  h           ", ks),
            Span::styled("Toggle this help", ds),
        ]),
        Line::from(vec![
            Span::styled("  q           ", ks),
            Span::styled("Quit", ds),
        ]),
        Line::from(""),
        Line::from(vec![Span::styled("  Upper Zone Panels:", hs)]),
        Line::from(vec![
            Span::styled("  PRC         ", ks),
            Span::styled("Process stats: sys/user time, #proc, #running, #zombie", ds),
        ]),
        Line::from(vec![
            Span::styled("  CPL         ", ks),
            Span::styled("CPU load: avg1/5/15, context switches, interrupts", ds),
        ]),
        Line::from(vec![
            Span::styled("  CPU         ", ks),
            Span::styled(
                "Total CPU%: sys/user/nice/irq/softirq/idle/wait/steal/guest",
                ds,
            ),
        ]),
        Line::from(vec![
            Span::styled("  MEM         ", ks),
            Span::styled("Memory: total/free/used/buffers/cache/slab/dirty", ds),
        ]),
        Line::from(vec![
            Span::styled("  IRQ         ", ks),
            Span::styled("Interrupts: total rate, top IRQ, softIRQ rates", ds),
        ]),
        Line::from(vec![
            Span::styled("  NUMA        ", ks),
            Span::styled("NUMA: node count, local%, hit/miss rates, per-node mem", ds),
        ]),
        Line::from(vec![
            Span::styled("  NET         ", ks),
            Span::styled(
                "Network: rx/tx bytes, packets, TCP established, retransmit",
                ds,
            ),
        ]),
        Line::from(vec![
            Span::styled("  DSK         ", ks),
            Span::styled("Disk: IOPS, read/write bandwidth, top device util%", ds),
        ]),
        Line::from(vec![
            Span::styled("  PMC         ", ks),
            Span::styled("Perf counters: IPC, LLC miss%, branch miss%, stall%", ds),
        ]),
        Line::from(vec![
            Span::styled("  VMM         ", ks),
            Span::styled("VMs: count, vCPUs, RSS, hugepage VMs, exit rate", ds),
        ]),
        Line::from(""),
        Line::from(vec![Span::styled("  Process Columns:", hs)]),
        Line::from(vec![
            Span::styled("  CPU%        ", ks),
            Span::styled("Total CPU usage (user + sys + guest)", ds),
        ]),
        Line::from(vec![
            Span::styled("  SYSCPU      ", ks),
            Span::styled("Kernel-space CPU time", ds),
        ]),
        Line::from(vec![
            Span::styled("  USRCPU      ", ks),
            Span::styled("User-space CPU time", ds),
        ]),
        Line::from(vec![
            Span::styled("  GUEST       ", ks),
            Span::styled("CPU time running guest VM vCPU", ds),
        ]),
        Line::from(vec![
            Span::styled("  MEM%        ", ks),
            Span::styled("Resident set size as % of total memory", ds),
        ]),
        Line::from(vec![
            Span::styled("  RSS/VIRT    ", ks),
            Span::styled("Resident / virtual memory size", ds),
        ]),
        Line::from(vec![
            Span::styled("  S           ", ks),
            Span::styled("State: R=running, S=sleeping, D=disk wait, Z=zombie", ds),
        ]),
        Line::from(vec![
            Span::styled("  NI          ", ks),
            Span::styled("Nice value (-20 to 19, lower = higher priority)", ds),
        ]),
        Line::from(vec![
            Span::styled("  THR         ", ks),
            Span::styled("Thread count", ds),
        ]),
        Line::from(vec![
            Span::styled("  CPUNR       ", ks),
            Span::styled("Last-used CPU core number", ds),
        ]),
        Line::from(vec![
            Span::styled("  IO_R/IO_W   ", ks),
            Span::styled("I/O bytes read/written per interval", ds),
        ]),
        Line::from(""),
    ];
    crate::framework::widgets::draw_help_overlay_sized(frame, area, " Help - Home ", lines, 65, 80);
}

// ============================================================================
// Utility functions
// ============================================================================

/// Format large numbers with K/M suffix
fn fmtn(n: u64) -> String {
    if n >= 1_000_000 {
        format!("{:.1}M", n as f64 / 1_000_000.0)
    } else if n >= 10_000 {
        format!("{:.1}K", n as f64 / 1_000.0)
    } else {
        format!("{}", n)
    }
}

/// Color for load average based on CPU count threshold
fn load_color(load: f64, cpu_count: f64) -> Color {
    let ratio = load / cpu_count;
    if ratio < 0.5 {
        Color::Green
    } else if ratio < 0.75 {
        Color::Yellow
    } else if ratio < 1.0 {
        Color::LightRed
    } else {
        Color::Red
    }
}

/// Get current time as a string (HH:MM:SS) using libc localtime_r
fn chrono_now_str() -> String {
    use std::time::{SystemTime, UNIX_EPOCH};
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    let ts = now as i64;
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    unsafe { libc::localtime_r(&ts, &mut tm) };
    format!("{:02}:{:02}:{:02}", tm.tm_hour, tm.tm_min, tm.tm_sec)
}

/// Truncate a string to max_len characters
pub fn truncate_str(s: &str, max_len: usize) -> String {
    if s.len() <= max_len {
        s.to_string()
    } else {
        s[..max_len].to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::buffer::Buffer;
    use ratatui::layout::Rect;
    use ratatui::widgets::Widget;

    fn header_buffer(width: u16, sort: ProcessSortField) -> Buffer {
        let area = Rect::new(0, 0, width, 1);
        let mut buf = Buffer::empty(area);
        Paragraph::new(build_proc_header(width, &sort, true, false)).render(area, &mut buf);
        buf
    }

    /// The header is a continuous white bar; the sorted column is cyan on top
    /// of it, still painted across its whole width.
    #[test]
    fn header_bar_is_white_and_sorted_column_is_cyan() {
        let buf = header_buffer(140, ProcessSortField::Cpu);
        // The CPU% column spans 18..26 and is filled edge to edge.
        for x in 18..26 {
            assert_eq!(buf[(x, 0)].bg, Color::Cyan, "column {x} should be cyan");
        }
        // MEM% (50..57) is not sorted: white, like the rest of the bar.
        for x in 50..57 {
            assert_eq!(buf[(x, 0)].bg, Color::White, "column {x} should be white");
        }
        // The gap before COMMAND is painted, so the bar has no hole.
        let gap = PROC_FIXED_W - 1;
        assert_eq!(buf[(gap, 0)].bg, Color::White, "gap {gap} should be white");
    }

    /// A name sits in the middle of its column, not against an edge.
    #[test]
    fn header_names_are_centred_in_their_column() {
        let buf = header_buffer(140, ProcessSortField::Cpu);
        // CPU% spans 18..26 and "CPU%↓" is 5 cells: one blank, text, two blanks.
        let text: String = (19..24).map(|x| buf[(x, 0)].symbol()).collect();
        assert_eq!(text, "CPU%↓");
        assert_eq!(buf[(18, 0)].symbol(), " ");
        assert_eq!(buf[(24, 0)].symbol(), " ");
        assert_eq!(buf[(25, 0)].symbol(), " ");
    }

    /// The state column used to sit right against VIRT.
    #[test]
    fn state_column_is_set_off_from_virt() {
        let buf = header_buffer(140, ProcessSortField::Cpu);
        // VIRT ends at 75; the state glyph sits at 78, three blank cells later.
        for x in 75..78 {
            assert_eq!(buf[(x, 0)].symbol(), " ", "column {x} should be blank");
        }
        assert_eq!(buf[(78, 0)].symbol(), "S");
    }
}
