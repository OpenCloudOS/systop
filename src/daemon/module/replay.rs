// Daemon replay — TUI interactive playback of recorded data
//
// Provides atop-style TUI replay of .dat files with module tab switching,
// auto-play, speed control, and time navigation.

use std::path::Path;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};

use crate::framework::{ModuleAction, MonitorModule, RenderCtx, keymap};

use super::markers::{MarkerKind, MarkerSet, MarkerSeverity};
use super::player;
use super::recorder::ModuleId;

/// Create a MonitorModule for a given ModuleId (used in replay)
fn create_module_for_id(module_id: ModuleId, tick: u64) -> Option<Box<dyn MonitorModule>> {
    match module_id {
        ModuleId::Cpu => crate::top::cpu::new(None)
            .ok()
            .map(|m| Box::new(m) as Box<dyn MonitorModule>),
        ModuleId::Memory => crate::top::mem::new()
            .ok()
            .map(|m| Box::new(m) as Box<dyn MonitorModule>),
        ModuleId::Irq => Some(Box::new(crate::top::irq::new(None)) as Box<dyn MonitorModule>),
        ModuleId::Net => Some(Box::new(crate::top::net::new()) as Box<dyn MonitorModule>),
        ModuleId::Io => Some(Box::new(crate::top::io::new()) as Box<dyn MonitorModule>),
        ModuleId::Vmm => Some(Box::new(crate::top::vmm::new(tick)) as Box<dyn MonitorModule>),
        ModuleId::Msr => Some(Box::new(crate::top::msr::new()) as Box<dyn MonitorModule>),
        ModuleId::Process => Some(
            Box::new(super::process_collector::DaemonProcessCollector::new())
                as Box<dyn MonitorModule>,
        ),
        _ => None,
    }
}

/// Run TUI replay with optional event-marker sources overlaid on the timeline.
///
/// `trigger_log` and `markers_dir` are explicit override paths; when both are
/// None, the .dat file's own directory is probed for a sibling `trigger.log`
/// and a `snapshots/` directory.
pub fn run_replay_with_markers(
    file_path: &Path,
    from: Option<&str>,
    to: Option<&str>,
    trigger_log: Option<&Path>,
    markers_dir: Option<&Path>,
) -> Result<()> {
    use crossterm::{
        event::{self, Event, KeyCode, KeyModifiers},
        execute,
        terminal::{self, EnterAlternateScreen, LeaveAlternateScreen},
    };
    use ratatui::{
        Terminal,
        backend::CrosstermBackend,
        layout::{Constraint, Direction, Layout},
        style::{Color, Modifier as StyleModifier, Style},
        text::{Line, Span},
        widgets::{Block, Borders, Gauge, Paragraph, Tabs},
    };
    use std::io;

    let mut player = player::DataPlayer::open(file_path)?;

    // Load event markers (explicit paths, else probe the .dat file's directory).
    let markers = load_markers(file_path, trigger_log, markers_dir);
    let mut show_markers = !markers.is_empty();

    // Apply time range filter
    if let Some(from_str) = from
        && let Ok(ts) = parse_timestamp(from_str)
    {
        player.seek_to_time(ts)?;
    }

    let end_time = if let Some(to_str) = to {
        parse_timestamp(to_str).ok()
    } else {
        None
    };

    let tick = player.header.tick;
    let module_mask = player.header.module_mask;
    let total_ticks = player.total_ticks();

    // Create modules for all recorded module types based on module_mask
    let mut modules: Vec<(ModuleId, Box<dyn MonitorModule>)> = Vec::new();
    for i in 0..9u8 {
        if module_mask & (1 << i) != 0
            && let Some(mid) = ModuleId::from_u8(i)
            && let Some(module) = create_module_for_id(mid, tick as u64)
        {
            modules.push((mid, module));
        }
    }

    // If no modules from mask, try creating modules from the first tick's records
    if modules.is_empty() {
        // Read first tick to discover modules, then reset
        if let Some(records) = player.next_tick_records()? {
            for record in &records {
                if !modules.iter().any(|(id, _)| *id == record.module_id)
                    && let Some(module) = create_module_for_id(record.module_id, tick as u64)
                {
                    modules.push((record.module_id, module));
                }
            }
            // Apply first tick data to modules
            for record in &records {
                if let Some((_, module)) =
                    modules.iter_mut().find(|(id, _)| *id == record.module_id)
                {
                    let _ = module.restore(&record.data);
                }
            }
        }
        player.seek_to_start();
        // Load first tick again
        if let Some(records) = player.next_tick_records()? {
            for record in &records {
                if let Some((_, module)) =
                    modules.iter_mut().find(|(id, _)| *id == record.module_id)
                {
                    let _ = module.restore(&record.data);
                }
            }
        }
    } else {
        // Load the first tick
        if let Some(records) = player.next_tick_records()? {
            for record in &records {
                if let Some((_, module)) =
                    modules.iter_mut().find(|(id, _)| *id == record.module_id)
                {
                    let _ = module.restore(&record.data);
                }
            }
        }
    }

    if modules.is_empty() {
        anyhow::bail!("no supported modules found in data file");
    }

    let mut active_tab: usize = 0;
    let mut auto_play = false;
    let mut last_advance = Instant::now();

    // Time-jump input mode state (triggered by 'b')
    let mut jump_input_mode = false;
    let mut jump_input_buf = String::new();
    let mut jump_input_err: Option<String> = None;

    // Setup terminal
    terminal::enable_raw_mode()?;
    let mut stdout = io::stdout();
    execute!(stdout, EnterAlternateScreen)?;
    let backend = CrosstermBackend::new(stdout);
    let mut terminal = Terminal::new(backend)?;

    let result = (|| -> Result<()> {
        loop {
            // Draw current state
            let current_ts = player.displayed_timestamp();
            let current_tick = player.current_tick();
            let progress = player.progress();
            let speed_label = player.speed.label();
            let is_finished = player.is_finished();

            terminal.draw(|frame| {
                let size = frame.area();

                // Layout: tab bar (3) + module content (flex) + replay status bar (3)
                let chunks = Layout::default()
                    .direction(Direction::Vertical)
                    .constraints([
                        Constraint::Length(3), // Tab bar
                        Constraint::Min(0),    // Module content
                        Constraint::Length(3), // Replay status bar
                    ])
                    .split(size);

                // Render tab bar
                let titles: Vec<Line> = modules
                    .iter()
                    .enumerate()
                    .map(|(i, (_, m))| {
                        let style = if i == active_tab {
                            Style::default()
                                .fg(Color::Yellow)
                                .add_modifier(StyleModifier::BOLD)
                        } else {
                            Style::default().fg(Color::Gray)
                        };
                        Line::from(Span::styled(format!(" {}:{} ", i + 1, m.name()), style))
                    })
                    .collect();

                let tabs = Tabs::new(titles)
                    .block(
                        Block::default()
                            .borders(Borders::ALL)
                            .title(" systop replay "),
                    )
                    .select(active_tab)
                    .style(Style::default().fg(Color::White))
                    .highlight_style(
                        Style::default()
                            .fg(Color::Yellow)
                            .add_modifier(StyleModifier::BOLD),
                    )
                    .divider(Span::raw("|"));
                frame.render_widget(tabs, chunks[0]);

                // Render active module content. Replay always owns the hint
                // bar in its status row below, so nested pages must not paint
                // another footer inside this area.
                if let Some((_, module)) = modules.get(active_tab) {
                    module.render(frame, chunks[1], RenderCtx::HOST_OWNS_FOOTER);
                }

                // Render replay status bar (3 lines)
                let status_chunks = Layout::default()
                    .direction(Direction::Vertical)
                    .constraints([
                        Constraint::Length(1), // Progress bar
                        Constraint::Length(1), // Time + tick info
                        Constraint::Length(1), // Key hints
                    ])
                    .split(chunks[2]);

                // Progress bar
                let pct = (progress * 100.0) as u16;
                let gauge = Gauge::default()
                    .gauge_style(Style::default().fg(Color::Cyan).bg(Color::DarkGray))
                    .percent(pct)
                    .label(format!("{}%", pct));
                frame.render_widget(gauge, status_chunks[0]);

                // Time + tick info + configured collection interval
                let play_icon = if auto_play { "▶" } else { "⏸" };
                let ts_str = format_timestamp(current_ts);
                let intv = player.tick();
                let interval_str = if intv >= 1000 && intv % 1000 == 0 {
                    format!("@{}s", intv / 1000)
                } else {
                    format!("@{}ms", intv)
                };
                // Markers near the current tick (within half a collection interval).
                let marker_note = if show_markers && !markers.is_empty() {
                    let tol = (intv / 2).max(500);
                    let hits = markers.at(current_ts, tol);
                    if let Some(m) = hits.first() {
                        let sev = match m.severity {
                            Some(MarkerSeverity::Crit) => "CRIT ",
                            Some(MarkerSeverity::Warn) => "WARN ",
                            None => "",
                        };
                        let extra = if hits.len() > 1 {
                            format!(" +{}", hits.len() - 1)
                        } else {
                            String::new()
                        };
                        format!("  ◀ {}{}{}", sev, m.label, extra)
                    } else {
                        String::new()
                    }
                } else {
                    String::new()
                };
                // Marker count used to live in the hint bar; keep it here now
                // that hints come from the shared registry.
                let marker_total = if markers.is_empty() {
                    String::new()
                } else {
                    format!("  markers:{}", markers.len())
                };
                let status_line = format!(
                    " {} {}  tick {}/{}  {}  {}  {}{}{}",
                    play_icon,
                    ts_str,
                    current_tick,
                    total_ticks,
                    interval_str,
                    speed_label,
                    if is_finished { "[END]" } else { "" },
                    marker_total,
                    marker_note,
                );
                let status = Paragraph::new(status_line)
                    .style(Style::default().fg(Color::White).bg(Color::DarkGray));
                frame.render_widget(status, status_chunks[1]);

                // Key hints (or jump input prompt when in input mode)
                if jump_input_mode {
                    let prompt = match &jump_input_err {
                        Some(e) => format!(
                            " Jump to time: {}_  ({})  [Enter:OK Esc:Cancel]",
                            jump_input_buf, e
                        ),
                        None => format!(
                            " Jump to time: {}_  (HH:MM:SS or YYYY-MM-DD HH:MM:SS)  [Enter:OK Esc:Cancel]",
                            jump_input_buf
                        ),
                    };
                    let style = if jump_input_err.is_some() {
                        Style::default().fg(Color::Red)
                    } else {
                        Style::default().fg(Color::Yellow)
                    };
                    let prompt_widget = Paragraph::new(prompt).style(style);
                    frame.render_widget(prompt_widget, status_chunks[2]);
                } else {
                    // Hints derive from the shared key registry, so the bar can
                    // never drift from the actual bindings (doc/zh/keybindings.md).
                    // The bar lists only keys that hold in every context; each
                    // module documents its own keys in the help overlay (`h`).
                    let module = modules.get(active_tab).map(|(id, _)| id.name());
                    let hints = Paragraph::new(keymap::hint_line(
                        keymap::HintContext {
                            replay: true,
                            has_markers: !markers.is_empty(),
                            tabs: modules.len(),
                            module,
                        },
                        status_chunks[2].width as usize,
                    ));
                    frame.render_widget(hints, status_chunks[2]);
                }
            })?;

            // Poll for input with a short timeout so auto-play advances on wall
            // clock regardless of incoming non-Key events (Resize/Focus/Mouse).
            let auto_interval =
                Duration::from_millis((tick as f64 / player.speed.multiplier()) as u64);
            let poll_timeout = if auto_play {
                let elapsed = last_advance.elapsed();
                auto_interval
                    .saturating_sub(elapsed)
                    .max(Duration::from_millis(10))
            } else {
                Duration::from_secs(60)
            };

            if event::poll(poll_timeout)?
                && let Event::Key(key) = event::read()?
            {
                // While in jump-input mode, capture all keys for the input field
                if jump_input_mode {
                    match key.code {
                        KeyCode::Esc => {
                            jump_input_mode = false;
                            jump_input_buf.clear();
                            jump_input_err = None;
                        }
                        KeyCode::Enter => {
                            let trimmed = jump_input_buf.trim().to_string();
                            if trimmed.is_empty() {
                                jump_input_mode = false;
                                jump_input_err = None;
                            } else {
                                match parse_jump_target(&trimmed, player.start_time) {
                                    Ok(ts) => {
                                        let target = ts.clamp(player.start_time, player.end_time);
                                        player.seek_to_time(target)?;
                                        if let Some(records) = player.next_tick_records()? {
                                            apply_records_to_modules(
                                                &records,
                                                &mut modules,
                                                end_time,
                                            );
                                        }
                                        jump_input_mode = false;
                                        jump_input_buf.clear();
                                        jump_input_err = None;
                                    }
                                    Err(e) => {
                                        jump_input_err = Some(e);
                                    }
                                }
                            }
                        }
                        KeyCode::Backspace => {
                            jump_input_buf.pop();
                            jump_input_err = None;
                        }
                        KeyCode::Char(c)
                            if key.modifiers.contains(KeyModifiers::CONTROL)
                                && (c == 'c' || c == 'C') =>
                        {
                            break;
                        }
                        KeyCode::Char(c) => {
                            jump_input_buf.push(c);
                            jump_input_err = None;
                        }
                        _ => {}
                    }
                    continue;
                }

                match key.code {
                    // L0 — lifecycle. `Esc` is deliberately absent: it
                    // pops one view level first and only quits once the
                    // outermost level is reached (see the delegate arm).
                    KeyCode::Char('q') | KeyCode::Char('Q') => {
                        break;
                    }
                    KeyCode::Char('c') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                        break;
                    }

                    // Enter time-jump input mode
                    KeyCode::Char('b') => {
                        jump_input_mode = true;
                        jump_input_buf.clear();
                        jump_input_err = None;
                        // Pause auto-play while user is typing
                        auto_play = false;
                    }

                    // Next tick for current module (skip to next collection point)
                    KeyCode::Char('t') => {
                        let target_module = modules[active_tab].0;
                        if let Some(records) = player.next_tick_for_module(target_module)? {
                            apply_records_to_modules(&records, &mut modules, end_time);
                        }
                    }

                    // Previous tick for current module (skip to previous collection point)
                    KeyCode::Char('T') => {
                        let target_module = modules[active_tab].0;
                        player.skip_backward_for_module(target_module);
                        if let Some(records) = player.next_tick_records()? {
                            apply_records_to_modules(&records, &mut modules, end_time);
                        }
                    }

                    // Toggle auto-play / pause
                    KeyCode::Char(' ') => {
                        auto_play = !auto_play;
                        if auto_play {
                            // Reset so the first auto-advance happens one
                            // interval from now, not instantly.
                            last_advance = Instant::now();
                        }
                    }

                    // Speed up
                    KeyCode::Char('+') | KeyCode::Char('=') => {
                        player.speed_up();
                    }

                    // Slow down
                    KeyCode::Char('-') => {
                        player.slow_down();
                    }

                    // Jump to start
                    KeyCode::Home => {
                        player.seek_to_start();
                        if let Some(records) = player.next_tick_records()? {
                            apply_records_to_modules(&records, &mut modules, end_time);
                        }
                    }

                    // Jump to end
                    KeyCode::End => {
                        player.seek_to_time(player.end_time)?;
                        // Back up one tick so we can read the last tick
                        player.skip_backward(1);
                        if let Some(records) = player.next_tick_records()? {
                            apply_records_to_modules(&records, &mut modules, end_time);
                        }
                    }

                    // Jump to next event marker
                    KeyCode::Char(']') => {
                        let cur = player.displayed_timestamp();
                        if let Some(m) = markers.next_after(cur) {
                            player.seek_to_time(m.timestamp_ms)?;
                            if let Some(records) = player.next_tick_records()? {
                                apply_records_to_modules(&records, &mut modules, end_time);
                            }
                            auto_play = false;
                        }
                    }

                    // Jump to previous event marker
                    KeyCode::Char('[') => {
                        let cur = player.displayed_timestamp();
                        if let Some(m) = markers.prev_before(cur) {
                            player.seek_to_time(m.timestamp_ms)?;
                            if let Some(records) = player.next_tick_records()? {
                                apply_records_to_modules(&records, &mut modules, end_time);
                            }
                            auto_play = false;
                        }
                    }

                    // Global non-navigation: marker overlay toggle.
                    // `m` was yielded to the modules (CPU view mode, MSR
                    // heatmap, process sort-by-mem) per the key standard.
                    KeyCode::Char('x') | KeyCode::Char('X') => {
                        show_markers = !show_markers;
                    }

                    // L2 — tab navigation. Switching tabs is done with the
                    // number keys; `Tab` / `BackTab` are left to the active
                    // module (several use them to cycle their own views).
                    KeyCode::Char(c) if c.is_ascii_digit() => {
                        let idx = (c as usize) - ('1' as usize);
                        if idx < modules.len() {
                            active_tab = idx;
                        }
                    }

                    // L3/L4 — delegate to the active module and honor what
                    // it asks for (previously the action was discarded).
                    // `Esc` reaching the outermost level quits.
                    _ => {
                        let action = match modules.get_mut(active_tab) {
                            Some((_, module)) => module.handle_key(key),
                            None => ModuleAction::None,
                        };
                        match action {
                            ModuleAction::Quit => break,
                            ModuleAction::None if key.code == KeyCode::Esc => break,
                            _ => {}
                        }
                    }
                }
            }
            // Non-Key events (Resize/Focus/Mouse) fall through; auto-play
            // is still evaluated below based on wall-clock.

            // Auto-advance on wall clock, independent of event source.
            if auto_play && last_advance.elapsed() >= auto_interval {
                if let Some(records) = player.next_tick_records()? {
                    apply_records_to_modules(&records, &mut modules, end_time);
                    last_advance = Instant::now();
                } else {
                    auto_play = false; // Reached end
                }
            }
        }

        Ok(())
    })();

    // Restore terminal (always, even on error)
    terminal::disable_raw_mode()?;
    execute!(terminal.backend_mut(), LeaveAlternateScreen)?;
    terminal.show_cursor()?;

    result
}

/// Apply a tick's records to the corresponding modules via restore()
fn apply_records_to_modules(
    records: &[player::PlaybackRecord],
    modules: &mut [(ModuleId, Box<dyn MonitorModule>)],
    end_time: Option<u64>,
) {
    // Check end time filter
    if let Some(end) = end_time
        && let Some(first) = records.first()
        && first.timestamp > end
    {
        return;
    }

    for record in records {
        if let Some((_, module)) = modules.iter_mut().find(|(id, _)| *id == record.module_id) {
            let _ = module.restore(&record.data);
        }
    }
}

/// Load replay markers from explicit paths, or probe the .dat file's directory
/// for a sibling `trigger.log` and `snapshots/` directory.
fn load_markers(
    file_path: &Path,
    trigger_log: Option<&Path>,
    markers_dir: Option<&Path>,
) -> MarkerSet {
    let parent = file_path.parent();

    // Resolve trigger.log: explicit, else sibling "trigger.log" if it exists.
    let trigger_owned;
    let trigger = match trigger_log {
        Some(p) => Some(p),
        None => match parent.map(|d| d.join("trigger.log")) {
            Some(p) if p.exists() => {
                trigger_owned = p;
                Some(trigger_owned.as_path())
            }
            _ => None,
        },
    };

    // Resolve snapshots dir: explicit, else sibling "snapshots/" if it exists.
    let snaps_owned;
    let snaps = match markers_dir {
        Some(p) => Some(p),
        None => match parent.map(|d| d.join("snapshots")) {
            Some(p) if p.is_dir() => {
                snaps_owned = p;
                Some(snaps_owned.as_path())
            }
            _ => None,
        },
    };

    MarkerSet::load(trigger, snaps)
}

/// Parse a timestamp string like "2024-01-15 10:00:00" to unix millis
fn parse_timestamp(s: &str) -> Result<u64> {
    use chrono::{Local, NaiveDateTime, TimeZone};
    let dt = NaiveDateTime::parse_from_str(s, "%Y-%m-%d %H:%M:%S")
        .with_context(|| format!("invalid timestamp format: {}", s))?;
    // Treat user input as local time, not UTC
    let local_dt = Local
        .from_local_datetime(&dt)
        .single()
        .with_context(|| format!("ambiguous local time: {}", s))?;
    Ok(local_dt.timestamp_millis() as u64)
}

/// Parse a user-entered jump target.
///
/// Accepts either:
///   - "YYYY-MM-DD HH:MM:SS" (absolute local time)
///   - "HH:MM:SS" or "HH:MM" (interpreted on the date of `reference_millis`)
fn parse_jump_target(s: &str, reference_millis: u64) -> std::result::Result<u64, String> {
    use chrono::{Local, NaiveDate, NaiveDateTime, NaiveTime, TimeZone};

    let s = s.trim();
    if let Ok(ts) = parse_timestamp(s) {
        return Ok(ts);
    }

    let time_fmt = if s.matches(':').count() == 1 {
        "%H:%M"
    } else {
        "%H:%M:%S"
    };
    let time =
        NaiveTime::parse_from_str(s, time_fmt).map_err(|_| format!("invalid time: {}", s))?;

    let ref_secs = (reference_millis / 1000) as i64;
    let ref_nsecs = ((reference_millis % 1000) * 1_000_000) as u32;
    let ref_date: NaiveDate = chrono::DateTime::from_timestamp(ref_secs, ref_nsecs)
        .ok_or_else(|| "invalid reference time".to_string())?
        .with_timezone(&Local)
        .date_naive();

    let dt = NaiveDateTime::new(ref_date, time);
    let local_dt = Local
        .from_local_datetime(&dt)
        .single()
        .ok_or_else(|| format!("ambiguous local time: {}", s))?;
    Ok(local_dt.timestamp_millis() as u64)
}

/// Format unix millis to human-readable string
fn format_timestamp(millis: u64) -> String {
    let secs = (millis / 1000) as i64;
    let nsecs = ((millis % 1000) * 1_000_000) as u32;
    match chrono::DateTime::from_timestamp(secs, nsecs) {
        Some(dt) => {
            let local: chrono::DateTime<chrono::Local> = dt.with_timezone(&chrono::Local);
            local.format("%Y-%m-%d %H:%M:%S").to_string()
        }
        None => format!("{}ms", millis),
    }
}
