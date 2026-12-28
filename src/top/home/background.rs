// Background-collection wiring for the homepage.
//
// `HomeCollectorBg` runs in the worker thread (owns the heavy `HomeCollector`,
// publishes a `HomeSnapshot` each cycle). `HomeViewBg` runs in the UI thread
// (owns interaction state, renders from the snapshot, and emits `HomeCommand`s
// for anything that must affect collection).

use std::any::Any;
use std::cell::{Cell, RefCell};
use std::collections::HashSet;
use std::sync::mpsc::Sender;
use std::time::{Duration, Instant};

use anyhow::Result;
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

use crate::collector::sysfs::parse_cpu_set;
use crate::framework::ModuleAction;
use crate::framework::background::{BackgroundRunner, Collector, View};
use crate::top::home::collector::{HomeCollector, HomeSnapshot, ProcessInfo, ProcessSortField};
use crate::top::home::process::ProcessCollector;
use crate::top::home::process_detail::ProcessDetailView;
use crate::top::home::process_profiler::HotspotEntry;
use crate::top::home::view::{format_cpu_list, render_help_overlay, render_home};

/// View mode for the homepage.
#[derive(Debug, Clone, PartialEq, Eq)]
enum HomeViewMode {
    ProcessList,
    ProcessDetail,
}

/// Commands that affect collection, sent from the UI thread to the worker.
pub enum HomeCommand {
    /// (field, reverse) — `reverse` flips the column's natural direction.
    SetSort(ProcessSortField, bool),
    SetCpuFilter(Option<Vec<usize>>),
    ToggleViewMode,
}

/// Worker-side homepage collector.
pub struct HomeCollectorBg {
    inner: HomeCollector,
}

impl HomeCollectorBg {
    pub fn new(tick: u64) -> std::io::Result<Self> {
        Ok(Self {
            inner: HomeCollector::new(tick)?,
        })
    }
}

impl Collector for HomeCollectorBg {
    type Snapshot = HomeSnapshot;

    fn name(&self) -> &str {
        "Home"
    }

    fn collect(&mut self) -> Result<HomeSnapshot> {
        self.inner.collect()?;
        Ok(self.inner.snapshot())
    }

    fn apply_command(&mut self, cmd: Box<dyn Any + Send>) {
        if let Some(cmd) = cmd.downcast_ref::<HomeCommand>() {
            match cmd {
                HomeCommand::SetSort(f, rev) => {
                    self.inner.proc_sort = *f;
                    self.inner.proc_sort_rev = *rev;
                    self.inner.proc_collector.sort_by(*f, *rev, 0);
                }
                HomeCommand::SetCpuFilter(opt) => {
                    self.inner.proc_collector.cpu_filter = opt.clone();
                }
                HomeCommand::ToggleViewMode => {
                    self.inner.proc_collector.toggle_view_mode();
                    self.inner.proc_collector.collect();
                    self.inner.proc_collector.sort_by(
                        self.inner.proc_sort,
                        self.inner.proc_sort_rev,
                        0,
                    );
                }
            }
        }
    }
}

/// UI-side homepage view.
pub struct HomeViewBg {
    cmd_tx: Sender<Box<dyn Any + Send>>,
    tick_ms: u64,
    view_mode: HomeViewMode,
    proc_scroll: usize,
    filter_mode: bool,
    filter_input: String,
    filter_text: String,
    detail_view: RefCell<Option<ProcessDetailView>>,
    cpu_filter_mode: bool,
    cpu_filter_input: String,
    cpu_filter: Option<Vec<usize>>,
    show_help: bool,
    /// Mirrors the collector's sort state so `s` / `S` work without a snapshot.
    sort_field: ProcessSortField,
    sort_rev: bool,
    last_detail_tick: Cell<Instant>,
}

impl HomeViewBg {
    pub fn new(cmd_tx: Sender<Box<dyn Any + Send>>, tick_ms: u64) -> Self {
        Self {
            cmd_tx,
            tick_ms,
            view_mode: HomeViewMode::ProcessList,
            proc_scroll: 0,
            filter_mode: false,
            filter_input: String::new(),
            filter_text: String::new(),
            detail_view: RefCell::new(None),
            cpu_filter_mode: false,
            cpu_filter_input: String::new(),
            cpu_filter: None,
            show_help: false,
            sort_field: ProcessSortField::Cpu,
            sort_rev: false,
            last_detail_tick: Cell::new(Instant::now()),
        }
    }

    fn set_sort(&mut self, field: ProcessSortField, rev: bool) {
        self.sort_field = field;
        self.sort_rev = rev;
        let _ = self.cmd_tx.send(Box::new(HomeCommand::SetSort(field, rev)));
    }

    fn max_proc_scroll(&self, snap: &HomeSnapshot) -> usize {
        snap.proc_collector.all.len().saturating_sub(1)
    }

    fn selected_process<'a>(&self, snap: &'a HomeSnapshot) -> Option<&'a ProcessInfo> {
        let lower = self.filter_text.to_lowercase();
        // Must match the row filtering in `view::render_process_list` so
        // `proc_scroll` indexes the same list the user sees.
        snap.proc_collector
            .all
            .iter()
            .filter(|p| ProcessCollector::cpu_matches(&self.cpu_filter, p))
            .filter(|p| {
                self.filter_text.is_empty()
                    || p.pid.to_string().starts_with(&self.filter_text)
                    || p.command.to_lowercase().contains(&lower)
            })
            .nth(self.proc_scroll)
    }

    fn enter_detail(&mut self, snap: &HomeSnapshot) {
        if let Some(p) = self.selected_process(snap) {
            let detail = ProcessDetailView::new(p.pid, p.tgid, &p.user, &p.command);
            self.detail_view.replace(Some(detail));
            self.view_mode = HomeViewMode::ProcessDetail;
        }
    }

    fn exit_detail(&mut self) {
        self.detail_view.replace(None);
        self.view_mode = HomeViewMode::ProcessList;
    }

    fn total_visible_rows(detail: &ProcessDetailView) -> usize {
        fn count_entry(
            entry: &HotspotEntry,
            path: &[usize],
            expanded: &HashSet<Vec<usize>>,
        ) -> usize {
            let mut count = 1;
            if expanded.contains(&path.to_vec()) {
                for (ci, child) in entry.children.iter().enumerate() {
                    let mut child_path = path.to_vec();
                    child_path.push(ci);
                    count += count_entry(child, &child_path, expanded);
                }
            }
            count
        }

        let mut total = 0;
        for (idx, entry) in detail.hotspots.iter().enumerate() {
            total += count_entry(entry, &[idx], &detail.expanded_entries);
        }
        total
    }

    fn handle_detail_key(&mut self, key: KeyEvent) -> ModuleAction {
        // Help is the innermost overlay: Esc closes it instead of popping the
        // detail view. `h` toggles but does not swallow the other keys.
        {
            let mut view = self.detail_view.borrow_mut();
            if let Some(detail) = view.as_mut() {
                match key.code {
                    KeyCode::Esc | KeyCode::Backspace if detail.show_help => {
                        detail.show_help = false;
                        return ModuleAction::Redraw;
                    }
                    KeyCode::Char('h') | KeyCode::Char('H') => {
                        detail.show_help = !detail.show_help;
                        return ModuleAction::Redraw;
                    }
                    _ => {}
                }
            }
        }

        match key.code {
            // L3 — common: pop one level back to the process list.
            KeyCode::Esc | KeyCode::Backspace => {
                self.exit_detail();
                ModuleAction::Redraw
            }
            KeyCode::Char('q') | KeyCode::Char('Q') => ModuleAction::Quit,
            KeyCode::Up | KeyCode::Char('k') => {
                if let Some(detail) = self.detail_view.borrow_mut().as_mut() {
                    if detail.fd_expanded {
                        if detail.fd_scroll > 0 {
                            detail.fd_scroll -= 1;
                        }
                    } else if detail.hotspot_selected > 0 {
                        detail.hotspot_selected -= 1;
                    }
                }
                ModuleAction::Redraw
            }
            KeyCode::Down | KeyCode::Char('j') => {
                if let Some(detail) = self.detail_view.borrow_mut().as_mut() {
                    if detail.fd_expanded {
                        let max = detail.fd_list.len().saturating_sub(1);
                        if detail.fd_scroll < max {
                            detail.fd_scroll += 1;
                        }
                    } else {
                        let max = Self::total_visible_rows(detail).saturating_sub(1);
                        if detail.hotspot_selected < max {
                            detail.hotspot_selected += 1;
                        }
                    }
                }
                ModuleAction::Redraw
            }
            KeyCode::PageUp => {
                if let Some(detail) = self.detail_view.borrow_mut().as_mut() {
                    if detail.fd_expanded {
                        detail.fd_scroll = detail.fd_scroll.saturating_sub(20);
                    } else {
                        detail.hotspot_selected = detail.hotspot_selected.saturating_sub(20);
                    }
                }
                ModuleAction::Redraw
            }
            KeyCode::PageDown => {
                if let Some(detail) = self.detail_view.borrow_mut().as_mut() {
                    if detail.fd_expanded {
                        let max = detail.fd_list.len().saturating_sub(1);
                        detail.fd_scroll = (detail.fd_scroll + 20).min(max);
                    } else {
                        let max = Self::total_visible_rows(detail).saturating_sub(1);
                        detail.hotspot_selected = (detail.hotspot_selected + 20).min(max);
                    }
                }
                ModuleAction::Redraw
            }
            // L3 — common: jump to the top / bottom of the active list.
            KeyCode::Char('g') => {
                if let Some(detail) = self.detail_view.borrow_mut().as_mut() {
                    if detail.fd_expanded {
                        detail.fd_scroll = 0;
                    } else {
                        detail.hotspot_selected = 0;
                    }
                }
                ModuleAction::Redraw
            }
            KeyCode::Char('G') => {
                if let Some(detail) = self.detail_view.borrow_mut().as_mut() {
                    if detail.fd_expanded {
                        detail.fd_scroll = detail.fd_list.len().saturating_sub(1);
                    } else {
                        detail.hotspot_selected =
                            Self::total_visible_rows(detail).saturating_sub(1);
                    }
                }
                ModuleAction::Redraw
            }
            KeyCode::Char('f') | KeyCode::Char('F') => {
                if let Some(detail) = self.detail_view.borrow_mut().as_mut() {
                    detail.fd_expanded = !detail.fd_expanded;
                    detail.fd_scroll = 0;
                }
                ModuleAction::Redraw
            }
            // `h`/`l` are NOT tree navigation here: `h` is the help overlay
            // (L3), so the callchain walks with Enter and the arrows only.
            KeyCode::Enter | KeyCode::Right => {
                if let Some(detail) = self.detail_view.borrow_mut().as_mut() {
                    detail.toggle_expand_selected();
                }
                ModuleAction::Redraw
            }
            KeyCode::Left => {
                if let Some(detail) = self.detail_view.borrow_mut().as_mut() {
                    detail.collapse_selected();
                }
                ModuleAction::Redraw
            }
            KeyCode::Char('r') | KeyCode::Char('R') => {
                if let Some(detail) = self.detail_view.borrow_mut().as_mut() {
                    detail.refresh();
                }
                ModuleAction::Redraw
            }
            KeyCode::Char('s') | KeyCode::Char('S') => {
                if let Some(detail) = self.detail_view.borrow_mut().as_mut() {
                    detail.reset_samples();
                }
                ModuleAction::Redraw
            }
            _ => ModuleAction::None,
        }
    }
}

impl View for HomeViewBg {
    type Snapshot = HomeSnapshot;

    fn render(
        &self,
        snap: &HomeSnapshot,
        frame: &mut ratatui::Frame,
        area: ratatui::layout::Rect,
        ctx: crate::framework::RenderCtx,
    ) {
        match self.view_mode {
            HomeViewMode::ProcessList => {
                render_home(
                    frame,
                    area,
                    snap,
                    self.proc_scroll,
                    &self.filter_text,
                    if self.filter_mode {
                        Some(&self.filter_input)
                    } else {
                        None
                    },
                    &self.cpu_filter,
                    if self.cpu_filter_mode {
                        Some(&self.cpu_filter_input)
                    } else {
                        None
                    },
                    ctx,
                );
                if self.show_help {
                    render_help_overlay(frame, area);
                }
            }
            HomeViewMode::ProcessDetail => {
                if let Some(detail) = self.detail_view.borrow_mut().as_mut() {
                    if self.last_detail_tick.get().elapsed()
                        >= Duration::from_millis(self.tick_ms.max(1))
                    {
                        detail.tick();
                        self.last_detail_tick.set(Instant::now());
                    }
                    // Look up in the full collection, not the display list: a
                    // process that dropped out of the top-N is still running
                    // and must keep reporting live data.
                    let proc_info = snap.proc_collector.all.iter().find(|p| p.pid == detail.pid);
                    crate::top::home::process_detail::render_process_detail(
                        frame, area, detail, proc_info,
                    );
                }
            }
        }
    }

    fn handle_key(&mut self, snap: Option<&HomeSnapshot>, key: KeyEvent) -> ModuleAction {
        if self.view_mode == HomeViewMode::ProcessDetail {
            return self.handle_detail_key(key);
        }

        if self.filter_mode {
            return match key.code {
                KeyCode::Esc => {
                    self.filter_mode = false;
                    self.filter_input.clear();
                    ModuleAction::Redraw
                }
                KeyCode::Enter => {
                    self.filter_text = self.filter_input.trim().to_string();
                    self.filter_input.clear();
                    self.filter_mode = false;
                    self.proc_scroll = 0;
                    ModuleAction::Redraw
                }
                KeyCode::Backspace => {
                    self.filter_input.pop();
                    ModuleAction::Redraw
                }
                KeyCode::Char(ch) => {
                    self.filter_input.push(ch);
                    ModuleAction::Redraw
                }
                _ => ModuleAction::None,
            };
        }

        if self.cpu_filter_mode {
            return match key.code {
                KeyCode::Esc => {
                    self.cpu_filter_mode = false;
                    self.cpu_filter_input.clear();
                    ModuleAction::Redraw
                }
                KeyCode::Enter => {
                    let input = self.cpu_filter_input.trim().to_string();
                    self.cpu_filter_mode = false;
                    self.cpu_filter_input.clear();
                    if input.is_empty() {
                        self.cpu_filter = None;
                        let _ = self.cmd_tx.send(Box::new(HomeCommand::SetCpuFilter(None)));
                    } else if let Ok(cpus) = parse_cpu_set(&input) {
                        self.cpu_filter = Some(cpus.clone());
                        let _ = self
                            .cmd_tx
                            .send(Box::new(HomeCommand::SetCpuFilter(Some(cpus))));
                    }
                    self.proc_scroll = 0;
                    ModuleAction::Redraw
                }
                KeyCode::Backspace => {
                    self.cpu_filter_input.pop();
                    ModuleAction::Redraw
                }
                KeyCode::Char(ch) => {
                    self.cpu_filter_input.push(ch);
                    ModuleAction::Redraw
                }
                _ => ModuleAction::None,
            };
        }

        match key.code {
            KeyCode::Enter => {
                if let Some(s) = snap {
                    self.enter_detail(s);
                }
                ModuleAction::Redraw
            }
            KeyCode::Char('h') | KeyCode::Char('H') => {
                self.show_help = !self.show_help;
                ModuleAction::Redraw
            }
            KeyCode::Char('c') | KeyCode::Char('C') => {
                ModuleAction::LaunchModule("cpu".to_string())
            }
            KeyCode::Char('m') | KeyCode::Char('M') => {
                ModuleAction::LaunchModule("mem".to_string())
            }
            KeyCode::Char('v') | KeyCode::Char('V') => {
                ModuleAction::LaunchModule("vmm".to_string())
            }
            KeyCode::Char('i') => ModuleAction::LaunchModule("irq".to_string()),
            KeyCode::Char('I') => {
                self.filter_mode = true;
                self.filter_input = self.filter_text.clone();
                ModuleAction::Redraw
            }
            KeyCode::Char('a') => {
                self.cpu_filter_mode = true;
                self.cpu_filter_input = match &self.cpu_filter {
                    Some(cpus) => format_cpu_list(cpus),
                    None => String::new(),
                };
                ModuleAction::Redraw
            }
            KeyCode::Char('n') | KeyCode::Char('N') => {
                ModuleAction::LaunchModule("net".to_string())
            }
            KeyCode::Char('d') | KeyCode::Char('D') => ModuleAction::LaunchModule("io".to_string()),
            KeyCode::Char('p') | KeyCode::Char('P') => {
                ModuleAction::LaunchModule("msr".to_string())
            }
            KeyCode::Char('u') | KeyCode::Char('U') => {
                ModuleAction::LaunchModule("numa".to_string())
            }
            KeyCode::Char('t') | KeyCode::Char('T') => {
                ModuleAction::LaunchModule("topo".to_string())
            }
            KeyCode::Char('g') | KeyCode::Char('G') => ModuleAction::LaunchModule("cg".to_string()),
            KeyCode::Char('l') | KeyCode::Char('L') => {
                ModuleAction::LaunchModule("lat".to_string())
            }
            KeyCode::Char('y') | KeyCode::Char('Y') => {
                let _ = self.cmd_tx.send(Box::new(HomeCommand::ToggleViewMode));
                self.proc_scroll = 0;
                ModuleAction::Redraw
            }
            // L3 — common: `s` cycles the sort column, `S` reverses it.
            //
            // Terminals disagree on how Shift+s arrives: most send `Char('S')`,
            // but some report `Char('s')` with a SHIFT modifier. Both spellings
            // mean "reverse" here, so they are matched before plain `s`.
            KeyCode::Char('S') => {
                self.set_sort(self.sort_field, !self.sort_rev);
                self.proc_scroll = 0;
                ModuleAction::Redraw
            }
            KeyCode::Char('s') if key.modifiers.contains(KeyModifiers::SHIFT) => {
                self.set_sort(self.sort_field, !self.sort_rev);
                self.proc_scroll = 0;
                ModuleAction::Redraw
            }
            KeyCode::Char('s') => {
                self.set_sort(self.sort_field.next(), self.sort_rev);
                self.proc_scroll = 0;
                ModuleAction::Redraw
            }
            KeyCode::Char('r') | KeyCode::Char('R') => ModuleAction::Redraw,
            KeyCode::Char('q') | KeyCode::Char('Q') => ModuleAction::Quit,
            KeyCode::Up | KeyCode::Char('k') => {
                if self.proc_scroll > 0 {
                    self.proc_scroll -= 1;
                }
                ModuleAction::Redraw
            }
            KeyCode::Down | KeyCode::Char('j') => {
                if let Some(s) = snap {
                    let max = self.max_proc_scroll(s);
                    if self.proc_scroll < max {
                        self.proc_scroll += 1;
                    }
                }
                ModuleAction::Redraw
            }
            KeyCode::PageUp => {
                self.proc_scroll = self.proc_scroll.saturating_sub(20);
                ModuleAction::Redraw
            }
            KeyCode::PageDown => {
                if let Some(s) = snap {
                    let max = self.max_proc_scroll(s);
                    self.proc_scroll = (self.proc_scroll + 20).min(max);
                }
                ModuleAction::Redraw
            }
            KeyCode::Home => {
                self.proc_scroll = 0;
                ModuleAction::Redraw
            }
            KeyCode::End => {
                if let Some(s) = snap {
                    self.proc_scroll = self.max_proc_scroll(s);
                }
                ModuleAction::Redraw
            }
            _ => ModuleAction::None,
        }
    }
}

/// Build the backgrounded homepage runner (home is the native module;
/// sub-modules are added by the caller as legacy modules).
pub fn build_home_runner(tick: u64) -> std::io::Result<BackgroundRunner> {
    let mut runner = BackgroundRunner::new(tick);
    runner.set_homepage_mode(true);
    let (cmd_tx, cmd_rx) = std::sync::mpsc::channel();
    let collector = HomeCollectorBg::new(tick)?;
    let view = HomeViewBg::new(cmd_tx, tick);
    runner.add_native(collector, view, cmd_rx);
    Ok(runner)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    #[test]
    fn s_cycles_the_sort_column() {
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut view = HomeViewBg::new(tx, 1000);
        assert_eq!(view.sort_field, ProcessSortField::Cpu);
        assert_eq!(
            view.handle_key(None, key(KeyCode::Char('s'))),
            ModuleAction::Redraw
        );
        assert_eq!(view.sort_field, ProcessSortField::SysCpu);
    }

    #[test]
    fn capital_s_reverses_the_direction() {
        let (tx, rx) = std::sync::mpsc::channel();
        let mut view = HomeViewBg::new(tx, 1000);
        assert!(!view.sort_rev);
        assert_eq!(
            view.handle_key(None, key(KeyCode::Char('S'))),
            ModuleAction::Redraw
        );
        assert!(view.sort_rev);
        let cmd = rx.try_recv().expect("S must emit a sort command");
        let cmd = cmd.downcast_ref::<HomeCommand>().expect("HomeCommand");
        assert!(
            matches!(cmd, HomeCommand::SetSort(ProcessSortField::Cpu, true)),
            "S should keep the column and flip the direction"
        );
    }

    /// Some terminals report Shift+s as `s` plus a SHIFT modifier instead of
    /// `S`; that must still reverse, never cycle.
    #[test]
    fn shift_modified_lowercase_s_also_reverses() {
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut view = HomeViewBg::new(tx, 1000);
        let shift_s = KeyEvent::new(KeyCode::Char('s'), KeyModifiers::SHIFT);
        assert_eq!(view.handle_key(None, shift_s), ModuleAction::Redraw);
        assert!(view.sort_rev);
        // Reversing must not also move to the next column.
        assert_eq!(view.sort_field, ProcessSortField::Cpu);
    }
}
