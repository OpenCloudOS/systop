// TUI application state and event loop for pmu ps.

use std::collections::HashSet;
use std::io;
use std::time::Duration;

use anyhow::Result;
use crossterm::event::{self, Event, KeyCode, KeyEvent, KeyModifiers};
use crossterm::execute;
use crossterm::terminal::{
    EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode,
};
use ratatui::Terminal;
use ratatui::backend::CrosstermBackend;

use super::LoadSummary;
use super::process::{ProcessInfo, ProcessTree};
use super::ui;

/// Sort field for the process list.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SortField {
    Pid,
    Samples,
    Comm,
    Children,
}

impl SortField {
    /// Cycle to the next sort field.
    pub fn next(self) -> Self {
        match self {
            SortField::Pid => SortField::Samples,
            SortField::Samples => SortField::Comm,
            SortField::Comm => SortField::Children,
            SortField::Children => SortField::Pid,
        }
    }

    /// Display name for the sort field.
    pub fn name(&self) -> &'static str {
        match self {
            SortField::Pid => "PID",
            SortField::Samples => "Samples",
            SortField::Comm => "COMM",
            SortField::Children => "Children",
        }
    }
}

/// A single row in the flattened display list.
pub struct DisplayRow {
    pub pid: u32,
    pub depth: usize,
    pub is_last_sibling: bool,
    /// Prefix connectors for tree drawing (for ancestors: true = has more siblings).
    pub ancestors_has_next: Vec<bool>,
}

/// View state for the TUI.
pub struct ViewState {
    pub selected_index: usize,
    pub scroll_offset: usize,
    pub expanded_pids: HashSet<u32>,
    pub sort_field: SortField,
    pub sort_ascending: bool,
    pub search_query: String,
    pub search_mode: bool,
    pub show_mmap_panel: Option<u32>,
    pub mmap_scroll: usize,
    pub show_help: bool,
}

impl Default for ViewState {
    fn default() -> Self {
        Self {
            selected_index: 0,
            scroll_offset: 0,
            expanded_pids: HashSet::new(),
            sort_field: SortField::Pid,
            sort_ascending: true,
            search_query: String::new(),
            search_mode: false,
            show_mmap_panel: None,
            mmap_scroll: 0,
            show_help: false,
        }
    }
}

/// Application state holding all data and view state.
pub struct AppState {
    pub tree: ProcessTree,
    pub summary: LoadSummary,
    pub view: ViewState,
    /// Cached visible rows (rebuilt on state change).
    pub cached_rows: Vec<DisplayRow>,
    rows_dirty: bool,
}

/// Action returned by key handler.
pub enum Action {
    Redraw,
    Quit,
    None,
}

impl AppState {
    pub fn new(tree: ProcessTree, summary: LoadSummary) -> Self {
        let mut state = Self {
            tree,
            summary,
            view: ViewState::default(),
            cached_rows: Vec::new(),
            rows_dirty: true,
        };
        state.rebuild_rows();
        state
    }

    /// Ensure cached rows are up-to-date (call before reading cached_rows).
    pub fn ensure_rows_fresh(&mut self) {
        if self.rows_dirty {
            self.rebuild_rows();
        }
    }

    /// Mark rows as needing rebuild.
    fn invalidate_rows(&mut self) {
        self.rows_dirty = true;
    }

    /// Rebuild the flattened display row list.
    fn rebuild_rows(&mut self) {
        let mut rows = Vec::new();
        let mut root_pids = self.get_sorted_root_pids();

        // Apply search filter to root pids
        if !self.view.search_query.is_empty() {
            let query = self.view.search_query.to_lowercase();
            root_pids.retain(|pid| self.process_matches_search(*pid, &query));
        }

        let root_count = root_pids.len();
        for (i, &pid) in root_pids.iter().enumerate() {
            let is_last = i == root_count - 1;
            self.build_rows_recursive(pid, 0, is_last, &[], &mut rows);
        }

        self.cached_rows = rows;
        self.rows_dirty = false;

        // Clamp selected index
        let max = self.cached_rows.len().saturating_sub(1);
        if self.view.selected_index > max {
            self.view.selected_index = max;
        }
    }

    /// Check if a process (or any of its descendants) matches the search query.
    fn process_matches_search(&self, pid: u32, query: &str) -> bool {
        if let Some(info) = self.tree.get(pid)
            && (info.comm.to_lowercase().contains(query) || pid.to_string().contains(query))
        {
            return true;
        }
        // Check children recursively
        for &child_pid in self.tree.children_of(pid) {
            if self.process_matches_search(child_pid, query) {
                return true;
            }
        }
        false
    }

    /// Get root PIDs sorted by current sort field.
    fn get_sorted_root_pids(&self) -> Vec<u32> {
        let mut pids = self.tree.root_pids();
        self.sort_pids(&mut pids);
        pids
    }

    /// Sort a list of PIDs by the current sort field.
    fn sort_pids(&self, pids: &mut [u32]) {
        let ascending = self.view.sort_ascending;
        match self.view.sort_field {
            SortField::Pid => {
                pids.sort();
                if !ascending {
                    pids.reverse();
                }
            }
            SortField::Samples => {
                pids.sort_by(|a, b| {
                    let sa = self.tree.get(*a).map(|p| p.sample_count).unwrap_or(0);
                    let sb = self.tree.get(*b).map(|p| p.sample_count).unwrap_or(0);
                    if ascending { sa.cmp(&sb) } else { sb.cmp(&sa) }
                });
            }
            SortField::Comm => {
                pids.sort_by(|a, b| {
                    let ca = self.tree.get(*a).map(|p| p.comm.as_str()).unwrap_or("");
                    let cb = self.tree.get(*b).map(|p| p.comm.as_str()).unwrap_or("");
                    if ascending { ca.cmp(cb) } else { cb.cmp(ca) }
                });
            }
            SortField::Children => {
                pids.sort_by(|a, b| {
                    let ca = self.tree.children_of(*a).len();
                    let cb = self.tree.children_of(*b).len();
                    if ascending { ca.cmp(&cb) } else { cb.cmp(&ca) }
                });
            }
        }
    }

    /// Recursively build display rows for a process and its expanded children.
    fn build_rows_recursive(
        &self,
        pid: u32,
        depth: usize,
        is_last: bool,
        ancestors_has_next: &[bool],
        rows: &mut Vec<DisplayRow>,
    ) {
        rows.push(DisplayRow {
            pid,
            depth,
            is_last_sibling: is_last,
            ancestors_has_next: ancestors_has_next.to_vec(),
        });

        // If expanded, add children
        if self.view.expanded_pids.contains(&pid) {
            let mut children: Vec<u32> = self.tree.children_of(pid).to_vec();
            self.sort_pids(&mut children);

            // Apply search filter to children if search is active
            if !self.view.search_query.is_empty() {
                let query = self.view.search_query.to_lowercase();
                children.retain(|&cpid| self.process_matches_search(cpid, &query));
            }

            let child_count = children.len();
            for (i, &child_pid) in children.iter().enumerate() {
                let child_is_last = i == child_count - 1;
                let mut child_ancestors = ancestors_has_next.to_vec();
                child_ancestors.push(!is_last);
                self.build_rows_recursive(
                    child_pid,
                    depth + 1,
                    child_is_last,
                    &child_ancestors,
                    rows,
                );
            }
        }
    }

    /// Get the PID of the currently selected row.
    pub fn selected_pid(&self) -> Option<u32> {
        self.cached_rows
            .get(self.view.selected_index)
            .map(|r| r.pid)
    }

    /// Handle a key event and return the resulting action.
    pub fn handle_key(&mut self, key: KeyEvent) -> Action {
        // Handle Ctrl+C globally
        if key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('c') {
            return Action::Quit;
        }

        // Help popup mode
        if self.view.show_help {
            match key.code {
                KeyCode::Esc | KeyCode::Char('h') | KeyCode::Char('q') => {
                    self.view.show_help = false;
                    return Action::Redraw;
                }
                _ => return Action::None,
            }
        }

        // Mmap panel mode: arrow keys scroll the panel
        if self.view.show_mmap_panel.is_some() {
            match key.code {
                KeyCode::Esc | KeyCode::Char('m') => {
                    self.view.show_mmap_panel = None;
                    self.view.mmap_scroll = 0;
                    return Action::Redraw;
                }
                KeyCode::Up | KeyCode::Char('k') => {
                    self.view.mmap_scroll = self.view.mmap_scroll.saturating_sub(1);
                    return Action::Redraw;
                }
                KeyCode::Down | KeyCode::Char('j') => {
                    self.view.mmap_scroll += 1;
                    return Action::Redraw;
                }
                KeyCode::Char('q') => return Action::Quit,
                _ => return Action::None,
            }
        }

        // Search mode
        if self.view.search_mode {
            match key.code {
                KeyCode::Esc => {
                    self.view.search_mode = false;
                    self.view.search_query.clear();
                    self.invalidate_rows();
                    return Action::Redraw;
                }
                KeyCode::Enter => {
                    self.view.search_mode = false;
                    // Keep the search query active for filtering
                    self.invalidate_rows();
                    return Action::Redraw;
                }
                KeyCode::Backspace => {
                    self.view.search_query.pop();
                    self.invalidate_rows();
                    return Action::Redraw;
                }
                KeyCode::Char(c) => {
                    self.view.search_query.push(c);
                    self.invalidate_rows();
                    return Action::Redraw;
                }
                _ => return Action::None,
            }
        }

        // Normal mode
        match key.code {
            KeyCode::Char('q') => Action::Quit,
            KeyCode::Up | KeyCode::Char('k') => {
                self.move_up(1);
                Action::Redraw
            }
            KeyCode::Down | KeyCode::Char('j') => {
                self.move_down(1);
                Action::Redraw
            }
            KeyCode::PageUp => {
                self.move_up(20);
                Action::Redraw
            }
            KeyCode::PageDown => {
                self.move_down(20);
                Action::Redraw
            }
            KeyCode::Home => {
                self.view.selected_index = 0;
                self.view.scroll_offset = 0;
                Action::Redraw
            }
            KeyCode::End => {
                let rows = self.cached_rows.len();
                self.view.selected_index = rows.saturating_sub(1);
                Action::Redraw
            }
            KeyCode::Enter | KeyCode::Right | KeyCode::Char('l') => {
                self.toggle_expand();
                Action::Redraw
            }
            // `x` collapses (NERDTree convention); `h` is the help key,
            // unified with the rest of the TUI modules.
            KeyCode::Left | KeyCode::Char('x') => {
                self.collapse_or_parent();
                Action::Redraw
            }
            KeyCode::Char('/') => {
                self.view.search_mode = true;
                self.view.search_query.clear();
                Action::Redraw
            }
            KeyCode::Esc => {
                // Clear search filter
                if !self.view.search_query.is_empty() {
                    self.view.search_query.clear();
                    self.invalidate_rows();
                    return Action::Redraw;
                }
                Action::None
            }
            KeyCode::Char('s') => {
                self.view.sort_field = self.view.sort_field.next();
                self.invalidate_rows();
                Action::Redraw
            }
            KeyCode::Char('S') => {
                self.view.sort_ascending = !self.view.sort_ascending;
                self.invalidate_rows();
                Action::Redraw
            }
            KeyCode::Char('m') => {
                if let Some(pid) = self.selected_pid() {
                    self.view.show_mmap_panel = Some(pid);
                    self.view.mmap_scroll = 0;
                }
                Action::Redraw
            }
            KeyCode::Char('h') => {
                self.view.show_help = true;
                Action::Redraw
            }
            _ => Action::None,
        }
    }

    /// Move selection up by `n` rows.
    fn move_up(&mut self, n: usize) {
        self.view.selected_index = self.view.selected_index.saturating_sub(n);
    }

    /// Move selection down by `n` rows.
    fn move_down(&mut self, n: usize) {
        let max = self.cached_rows.len().saturating_sub(1);
        self.view.selected_index = (self.view.selected_index + n).min(max);
    }

    /// Toggle expand/collapse for the selected process.
    fn toggle_expand(&mut self) {
        if let Some(pid) = self.selected_pid() {
            // Only toggle if the process has children
            if !self.tree.children_of(pid).is_empty() {
                if self.view.expanded_pids.contains(&pid) {
                    self.view.expanded_pids.remove(&pid);
                } else {
                    self.view.expanded_pids.insert(pid);
                }
                self.invalidate_rows();
            }
        }
    }

    /// Collapse current process or jump to parent.
    fn collapse_or_parent(&mut self) {
        if let Some(pid) = self.selected_pid() {
            if self.view.expanded_pids.contains(&pid) {
                // Collapse this node
                self.view.expanded_pids.remove(&pid);
                self.invalidate_rows();
            } else {
                // Jump to parent
                if let Some(info) = self.tree.get(pid) {
                    let ppid = info.ppid;
                    // Find parent in visible rows
                    // Need to rebuild first to get fresh rows
                    self.rebuild_rows();
                    if let Some(idx) = self.cached_rows.iter().position(|r| r.pid == ppid) {
                        self.view.selected_index = idx;
                    }
                }
            }
        }
    }

    /// Adjust scroll offset to keep selected row visible.
    pub fn adjust_scroll(&mut self, visible_height: usize) {
        if visible_height == 0 {
            return;
        }
        if self.view.selected_index < self.view.scroll_offset {
            self.view.scroll_offset = self.view.selected_index;
        } else if self.view.selected_index >= self.view.scroll_offset + visible_height {
            self.view.scroll_offset = self.view.selected_index - visible_height + 1;
        }
    }
}

/// Run the TUI event loop.
pub fn run_tui(tree: ProcessTree, summary: LoadSummary) -> Result<()> {
    // Setup terminal
    enable_raw_mode()?;
    let mut stdout = io::stdout();
    execute!(stdout, EnterAlternateScreen)?;
    let backend = CrosstermBackend::new(stdout);
    let mut terminal = Terminal::new(backend)?;

    let mut state = AppState::new(tree, summary);

    // Main event loop
    loop {
        // Render
        terminal.draw(|frame| {
            ui::render(frame, &mut state);
        })?;

        // Wait for events (100ms timeout for responsive UI)
        if event::poll(Duration::from_millis(100))?
            && let Event::Key(key) = event::read()?
        {
            match state.handle_key(key) {
                Action::Quit => break,
                Action::Redraw => {} // Will redraw on next loop iteration
                Action::None => {}
            }
        }
    }

    // Restore terminal
    disable_raw_mode()?;
    execute!(terminal.backend_mut(), LeaveAlternateScreen)?;
    terminal.show_cursor()?;

    Ok(())
}
