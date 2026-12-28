// Background-collection wiring for the Topology module.
//
// `TopoCollectorBg` owns `TopoCollector` (static tree + live CPU sampling) and
// publishes a `TopoSnapshot`. `show_util` is collector-side state (controls
// whether CPU is sampled each tick) toggled via `TopoCommand` from the view.

use std::any::Any;
use std::io;
use std::sync::mpsc::Sender;

use anyhow::Result;
use crossterm::event::{KeyCode, KeyEvent};
use ratatui::{Frame, layout::Rect};

use crate::framework::ModuleAction;
use crate::framework::background::{Collector, View};
use crate::framework::encoding::{read_snapshot, write_snapshot};
use crate::top::cpu::collector::CpuUsage;

use super::collector::{TopoCollector, TopoTree};

/// Topology snapshot: static hardware tree + optional live per-CPU usage.
pub struct TopoSnapshot {
    pub tree: TopoTree,
    pub usages: Vec<CpuUsage>,
}

impl TopoSnapshot {
    /// Look up the latest usage for a logical CPU.
    pub fn cpu_util(&self, cpu_id: usize) -> Option<&CpuUsage> {
        self.usages.iter().find(|u| u.cpu_id == cpu_id)
    }

    /// Average `total%` across a set of logical CPUs (0 when unknown).
    pub fn avg_util(&self, cpus: &[usize]) -> f64 {
        let mut sum = 0.0;
        let mut n = 0;
        for &c in cpus {
            if let Some(u) = self.cpu_util(c) {
                sum += u.total;
                n += 1;
            }
        }
        if n == 0 { 0.0 } else { sum / n as f64 }
    }
}

/// Commands from the view that affect collection.
pub enum TopoCommand {
    SetShowUtil(bool),
}

/// Worker-side topology collector.
pub struct TopoCollectorBg {
    inner: TopoCollector,
    show_util: bool,
}

impl TopoCollectorBg {
    pub fn new() -> io::Result<Self> {
        Ok(Self {
            inner: TopoCollector::new()?,
            show_util: true,
        })
    }
}

impl Collector for TopoCollectorBg {
    type Snapshot = TopoSnapshot;

    fn name(&self) -> &str {
        "Topology"
    }

    fn collect(&mut self) -> Result<TopoSnapshot> {
        if self.show_util {
            self.inner.collect()?;
        }
        Ok(TopoSnapshot {
            tree: self.inner.tree.clone(),
            usages: self.inner.usages.clone(),
        })
    }

    fn apply_command(&mut self, cmd: Box<dyn Any + Send>) {
        if let Some(c) = cmd.downcast_ref::<TopoCommand>() {
            match c {
                TopoCommand::SetShowUtil(v) => self.show_util = *v,
            }
        }
    }

    fn snapshot_bytes(&self, snap: &TopoSnapshot) -> Option<Vec<u8>> {
        write_snapshot(&snap.tree)
    }

    fn restore_snapshot(&self, data: &[u8]) -> Result<Option<TopoSnapshot>> {
        let tree: TopoTree = read_snapshot(data)?;
        Ok(Some(TopoSnapshot {
            tree,
            usages: Vec::new(),
        }))
    }
}

/// UI-side topology view.
pub struct TopoViewBg {
    cmd_tx: Sender<Box<dyn Any + Send>>,
    scroll: usize,
    show_util: bool,
    show_help: bool,
}

impl TopoViewBg {
    pub fn new(cmd_tx: Sender<Box<dyn Any + Send>>) -> Self {
        Self {
            cmd_tx,
            scroll: 0,
            show_util: true,
            show_help: false,
        }
    }

    fn max_scroll(&self, snap: &TopoSnapshot) -> usize {
        snap.tree.line_count().saturating_sub(1)
    }
}

impl View for TopoViewBg {
    type Snapshot = TopoSnapshot;

    fn render(
        &self,
        snap: &TopoSnapshot,
        frame: &mut Frame,
        area: Rect,
        _ctx: crate::framework::RenderCtx,
    ) {
        super::view::render_topo(
            frame,
            area,
            snap,
            self.scroll,
            self.show_util,
            self.show_help,
        );
    }

    fn handle_key(&mut self, snap: Option<&TopoSnapshot>, key: KeyEvent) -> ModuleAction {
        match key.code {
            KeyCode::Esc | KeyCode::Backspace => ModuleAction::BackToHome,
            KeyCode::Char('q') | KeyCode::Char('Q') => ModuleAction::Quit,
            KeyCode::Char('h') | KeyCode::Char('H') => {
                self.show_help = !self.show_help;
                ModuleAction::Redraw
            }
            KeyCode::Char('t') | KeyCode::Char('T') => {
                self.show_util = !self.show_util;
                let _ = self
                    .cmd_tx
                    .send(Box::new(TopoCommand::SetShowUtil(self.show_util)));
                ModuleAction::Redraw
            }
            KeyCode::Char('r') | KeyCode::Char('R') => ModuleAction::Redraw,
            KeyCode::Up | KeyCode::Char('k') => {
                self.scroll = self.scroll.saturating_sub(1);
                ModuleAction::Redraw
            }
            KeyCode::Down | KeyCode::Char('j') => {
                if let Some(s) = snap {
                    self.scroll = (self.scroll + 1).min(self.max_scroll(s));
                }
                ModuleAction::Redraw
            }
            KeyCode::PageUp => {
                self.scroll = self.scroll.saturating_sub(20);
                ModuleAction::Redraw
            }
            KeyCode::PageDown => {
                if let Some(s) = snap {
                    self.scroll = (self.scroll + 20).min(self.max_scroll(s));
                }
                ModuleAction::Redraw
            }
            KeyCode::Home => {
                self.scroll = 0;
                ModuleAction::Redraw
            }
            KeyCode::End => {
                if let Some(s) = snap {
                    self.scroll = self.max_scroll(s);
                }
                ModuleAction::Redraw
            }
            _ => ModuleAction::None,
        }
    }
}
