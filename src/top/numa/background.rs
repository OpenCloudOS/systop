// Background-collection wiring for the NUMA module.
//
// `NumaCollectorBg` owns `NumaCollector` and publishes a `NumaSnapshot`.
// `NumaViewBg` owns view/scroll/selection state. NUMA has no
// collection-affecting commands.

use std::any::Any;
use std::sync::mpsc::Sender;

use anyhow::Result;
use crossterm::event::{KeyCode, KeyEvent};
use ratatui::{Frame, layout::Rect};

use crate::framework::ModuleAction;
use crate::framework::background::{Collector, View};
use crate::framework::encoding::{read_snapshot, write_snapshot};

use super::collector::{
    BandwidthSource, NodeHugepages, NodeMemInfo, NodeNumaRate, NumaCollector, NumaSummary,
    NumaTopology, ProcessNumaInfo,
};
use super::view::NumaView;

/// Commands from the view that affect collection.
pub enum NumaCommand {
    /// Whether a view that renders `proc_numa` is currently open. The
    /// per-process scan is skipped while it is not.
    SetProcView(bool),
}

/// NUMA snapshot: topology, per-node memory/rates/hugepages, process NUMA
/// placement, summary, bandwidth source, and the configured `top_n`.
pub struct NumaSnapshot {
    pub topology: NumaTopology,
    pub node_mem: Vec<NodeMemInfo>,
    pub node_rates: Vec<NodeNumaRate>,
    pub node_hugepages: Vec<Vec<NodeHugepages>>,
    pub proc_numa: Vec<ProcessNumaInfo>,
    pub summary: NumaSummary,
    pub bw_source: BandwidthSource,
    pub top_n: usize,
}

/// Worker-side NUMA collector.
pub struct NumaCollectorBg {
    inner: NumaCollector,
}

impl Default for NumaCollectorBg {
    fn default() -> Self {
        Self::new()
    }
}

impl NumaCollectorBg {
    pub fn new() -> Self {
        Self {
            inner: NumaCollector::new(false),
        }
    }

    pub fn with_top_n(top_n: usize) -> Self {
        let mut inner = NumaCollector::new(false);
        inner.top_n = top_n.clamp(5, 100);
        Self { inner }
    }

    /// Ticks between per-process `numa_maps` scans.
    pub fn set_proc_interval(&mut self, interval: u32) {
        self.inner.set_proc_interval(interval);
    }
}

impl Collector for NumaCollectorBg {
    type Snapshot = NumaSnapshot;

    fn name(&self) -> &str {
        "NUMA"
    }

    fn collect(&mut self) -> Result<NumaSnapshot> {
        self.inner.collect()?;
        Ok(NumaSnapshot {
            topology: self.inner.topology.clone(),
            node_mem: self.inner.node_mem.clone(),
            node_rates: self.inner.node_rates.clone(),
            node_hugepages: self.inner.node_hugepages.clone(),
            proc_numa: self.inner.proc_numa.clone(),
            summary: self.inner.summary.clone(),
            bw_source: self.inner.bw_source,
            top_n: self.inner.top_n,
        })
    }

    fn apply_command(&mut self, cmd: Box<dyn Any + Send>) {
        if let Some(c) = cmd.downcast_ref::<NumaCommand>() {
            match c {
                NumaCommand::SetProcView(want) => self.inner.set_want_proc_numa(*want),
            }
        }
    }

    fn snapshot_bytes(&self, snap: &NumaSnapshot) -> Option<Vec<u8>> {
        // 7-field layout matches the legacy MonitorModule::snapshot format
        // (top_n is view config, not recorded).
        write_snapshot(&(
            &snap.topology,
            &snap.node_mem,
            &snap.node_rates,
            &snap.node_hugepages,
            &snap.proc_numa,
            &snap.summary,
            snap.bw_source,
        ))
    }

    fn restore_snapshot(&self, data: &[u8]) -> Result<Option<NumaSnapshot>> {
        let (topology, node_mem, node_rates, node_hugepages, proc_numa, summary, bw_source): (
            NumaTopology,
            Vec<NodeMemInfo>,
            Vec<NodeNumaRate>,
            Vec<Vec<NodeHugepages>>,
            Vec<ProcessNumaInfo>,
            NumaSummary,
            BandwidthSource,
        ) = read_snapshot(data)?;
        Ok(Some(NumaSnapshot {
            topology,
            node_mem,
            node_rates,
            node_hugepages,
            proc_numa,
            summary,
            bw_source,
            top_n: self.inner.top_n,
        }))
    }
}

/// UI-side NUMA view.
pub struct NumaViewBg {
    cmd_tx: Sender<Box<dyn Any + Send>>,
    view: NumaView,
    selected_proc: usize,
    proc_scroll: usize,
    show_help: bool,
}

impl NumaViewBg {
    pub fn new(cmd_tx: Sender<Box<dyn Any + Send>>) -> Self {
        let view = NumaView::Overview;
        // Only the Processes view renders `proc_numa`, so the collector starts
        // out not paying for it.
        let _ = cmd_tx.send(Box::new(NumaCommand::SetProcView(false)));
        Self {
            cmd_tx,
            view,
            selected_proc: 0,
            proc_scroll: 0,
            show_help: false,
        }
    }

    fn set_view(&mut self, view: NumaView) {
        self.view = view;
        self.selected_proc = 0;
        self.proc_scroll = 0;
        let _ = self.cmd_tx.send(Box::new(NumaCommand::SetProcView(
            view == NumaView::Processes,
        )));
    }

    fn max_proc_index(&self, snap: &NumaSnapshot) -> usize {
        snap.proc_numa.len().saturating_sub(1)
    }
}

impl View for NumaViewBg {
    type Snapshot = NumaSnapshot;

    fn render(
        &self,
        snap: &NumaSnapshot,
        frame: &mut Frame,
        area: Rect,
        _ctx: crate::framework::RenderCtx,
    ) {
        super::view::render_numa(
            frame,
            area,
            snap,
            self.view,
            self.selected_proc,
            self.proc_scroll,
            self.show_help,
        );
    }

    fn handle_key(&mut self, snap: Option<&NumaSnapshot>, key: KeyEvent) -> ModuleAction {
        match key.code {
            KeyCode::Tab => {
                self.set_view(self.view.next());
                ModuleAction::Redraw
            }
            KeyCode::Esc | KeyCode::Backspace => ModuleAction::BackToHome,
            KeyCode::Char('q') | KeyCode::Char('Q') => ModuleAction::Quit,
            KeyCode::Char('h') | KeyCode::Char('H') => {
                self.show_help = !self.show_help;
                ModuleAction::Redraw
            }
            KeyCode::Char('r') | KeyCode::Char('R') => ModuleAction::Redraw,
            KeyCode::Char('1') => {
                self.set_view(NumaView::Overview);
                ModuleAction::Redraw
            }
            KeyCode::Char('2') => {
                self.set_view(NumaView::Hugepages);
                ModuleAction::Redraw
            }
            KeyCode::Char('3') => {
                self.set_view(NumaView::Processes);
                ModuleAction::Redraw
            }
            KeyCode::Up | KeyCode::Char('k') => {
                if self.view == NumaView::Processes && self.selected_proc > 0 {
                    self.selected_proc -= 1;
                    if self.selected_proc < self.proc_scroll {
                        self.proc_scroll = self.selected_proc;
                    }
                }
                ModuleAction::Redraw
            }
            KeyCode::Down | KeyCode::Char('j') => {
                if self.view == NumaView::Processes
                    && let Some(s) = snap
                {
                    let max = self.max_proc_index(s);
                    if self.selected_proc < max {
                        self.selected_proc += 1;
                    }
                }
                ModuleAction::Redraw
            }
            KeyCode::PageUp => {
                if self.view == NumaView::Processes {
                    self.selected_proc = self.selected_proc.saturating_sub(10);
                    self.proc_scroll = self.proc_scroll.saturating_sub(10);
                }
                ModuleAction::Redraw
            }
            KeyCode::PageDown => {
                if self.view == NumaView::Processes
                    && let Some(s) = snap
                {
                    let max = self.max_proc_index(s);
                    self.selected_proc = (self.selected_proc + 10).min(max);
                    self.proc_scroll = (self.proc_scroll + 10).min(max);
                }
                ModuleAction::Redraw
            }
            KeyCode::Home => {
                if self.view == NumaView::Processes {
                    self.selected_proc = 0;
                    self.proc_scroll = 0;
                }
                ModuleAction::Redraw
            }
            KeyCode::End => {
                if self.view == NumaView::Processes
                    && let Some(s) = snap
                {
                    self.selected_proc = self.max_proc_index(s);
                }
                ModuleAction::Redraw
            }
            _ => ModuleAction::None,
        }
    }
}
