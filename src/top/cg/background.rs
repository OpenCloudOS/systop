// Background-collection wiring for the Cgroup module.
//
// `CgCollectorBg` owns `CgroupCollector` and publishes a `CgSnapshot`. Sort
// cycling is driven by `CgCommand::CycleSort` from the view.

use std::any::Any;
use std::sync::mpsc::Sender;

use anyhow::Result;
use crossterm::event::{KeyCode, KeyEvent};
use ratatui::{Frame, layout::Rect};

use crate::framework::ModuleAction;
use crate::framework::background::{Collector, View};

use super::collector::{CgSnapshot, CgroupCollector};
use super::view::{CgView, next_sort};

/// Commands from the view that affect collection.
pub enum CgCommand {
    CycleSort,
}

/// Worker-side cgroup collector.
pub struct CgCollectorBg {
    inner: CgroupCollector,
}

impl Default for CgCollectorBg {
    fn default() -> Self {
        Self::new()
    }
}

impl CgCollectorBg {
    pub fn new() -> Self {
        Self {
            inner: CgroupCollector::new(),
        }
    }

    pub fn with_top_n(top_n: usize) -> Self {
        Self {
            inner: CgroupCollector::with_top_n(top_n),
        }
    }
}

impl Collector for CgCollectorBg {
    type Snapshot = CgSnapshot;

    fn name(&self) -> &str {
        "Cgroup"
    }

    fn collect(&mut self) -> Result<CgSnapshot> {
        self.inner.collect()?;
        Ok(CgSnapshot {
            cgroups: self.inner.cgroups.clone(),
            sort: self.inner.sort,
            mode: self.inner.mode(),
            available: self.inner.available(),
            throttle_history: self.inner.throttle_history_map().clone(),
        })
    }

    fn apply_command(&mut self, cmd: Box<dyn Any + Send>) {
        if let Some(c) = cmd.downcast_ref::<CgCommand>() {
            match c {
                CgCommand::CycleSort => {
                    self.inner.sort = next_sort(self.inner.sort);
                    self.inner.resort();
                }
            }
        }
    }
}

/// UI-side cgroup view.
pub struct CgViewBg {
    cmd_tx: Sender<Box<dyn Any + Send>>,
    view: CgView,
    selected: usize,
    scroll: usize,
}

impl CgViewBg {
    pub fn new(cmd_tx: Sender<Box<dyn Any + Send>>) -> Self {
        Self {
            cmd_tx,
            view: CgView::List,
            selected: 0,
            scroll: 0,
        }
    }

    fn max_index(&self, snap: &CgSnapshot) -> usize {
        snap.cgroups.len().saturating_sub(1)
    }
}

impl View for CgViewBg {
    type Snapshot = CgSnapshot;

    fn render(
        &self,
        snap: &CgSnapshot,
        frame: &mut Frame,
        area: Rect,
        _ctx: crate::framework::RenderCtx,
    ) {
        super::view::render_cg(frame, area, snap, self.view, self.selected, self.scroll);
    }

    fn handle_key(&mut self, snap: Option<&CgSnapshot>, key: KeyEvent) -> ModuleAction {
        match key.code {
            KeyCode::Esc | KeyCode::Backspace => {
                if self.view == CgView::Detail {
                    self.view = CgView::List;
                    ModuleAction::Redraw
                } else {
                    ModuleAction::BackToHome
                }
            }
            KeyCode::Char('q') | KeyCode::Char('Q') => ModuleAction::Quit,
            KeyCode::Tab | KeyCode::Enter => {
                self.view = match self.view {
                    CgView::List => CgView::Detail,
                    CgView::Detail => CgView::List,
                };
                ModuleAction::Redraw
            }
            KeyCode::Char('s') | KeyCode::Char('S') => {
                let _ = self.cmd_tx.send(Box::new(CgCommand::CycleSort));
                self.selected = 0;
                self.scroll = 0;
                ModuleAction::Redraw
            }
            KeyCode::Char('r') | KeyCode::Char('R') => ModuleAction::Redraw,
            KeyCode::Up | KeyCode::Char('k') => {
                if self.selected > 0 {
                    self.selected -= 1;
                    if self.selected < self.scroll {
                        self.scroll = self.selected;
                    }
                }
                ModuleAction::Redraw
            }
            KeyCode::Down | KeyCode::Char('j') => {
                if let Some(s) = snap {
                    let max = self.max_index(s);
                    if self.selected < max {
                        self.selected += 1;
                        if self.selected >= self.scroll + 20 {
                            self.scroll = self.selected - 19;
                        }
                    }
                }
                ModuleAction::Redraw
            }
            KeyCode::PageUp => {
                self.selected = self.selected.saturating_sub(10);
                self.scroll = self.scroll.saturating_sub(10);
                ModuleAction::Redraw
            }
            KeyCode::PageDown => {
                if let Some(s) = snap {
                    let max = self.max_index(s);
                    self.selected = (self.selected + 10).min(max);
                    self.scroll = (self.scroll + 10).min(max);
                }
                ModuleAction::Redraw
            }
            KeyCode::Home => {
                self.selected = 0;
                self.scroll = 0;
                ModuleAction::Redraw
            }
            KeyCode::End => {
                if let Some(s) = snap {
                    self.selected = self.max_index(s);
                }
                ModuleAction::Redraw
            }
            _ => ModuleAction::None,
        }
    }
}
