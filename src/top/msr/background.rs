// Background-collection wiring for the MSR/PMC module.
//
// `MsrCollectorBg` owns `MsrCollector` and publishes an `MsrSnapshot` carrying
// all render data plus a precomputed `sorted_indices` (sorting moved here from
// the view, driven by `MsrCommand::SetSort`).

use std::any::Any;
use std::collections::VecDeque;
use std::sync::mpsc::Sender;

use anyhow::Result;
use crossterm::event::{KeyCode, KeyEvent};
use ratatui::{Frame, layout::Rect};

use crate::framework::ModuleAction;
use crate::framework::background::{Collector, View};
use crate::framework::encoding::{read_snapshot, write_snapshot};

use super::collector::{
    CpuPmcMetrics, MsrCollector, MsrSnapshot, PmcAvailability, PmcSource, PmcSummary,
};
use super::platform::PlatformInfo;
use super::view::{MsrSortBy, MsrView, MsrViewMode};
use crate::collector::msr::CpuModelInfo;

/// MSR snapshot: all render data + precomputed sorted CPU indices.
/// Compute sorted CPU indices for the per-CPU view (pure, from metrics).
fn sorted_indices_from(metrics: &[CpuPmcMetrics], sort_by: MsrSortBy) -> Vec<usize> {
    let mut idx: Vec<usize> = (0..metrics.len()).filter(|&i| metrics[i].valid).collect();
    match sort_by {
        MsrSortBy::CpuId => idx.sort_unstable(),
        MsrSortBy::Ipc => idx.sort_unstable_by(|&a, &b| {
            metrics[b]
                .ipc
                .partial_cmp(&metrics[a].ipc)
                .unwrap_or(std::cmp::Ordering::Equal)
        }),
        MsrSortBy::LlcMissRate => idx.sort_unstable_by(|&a, &b| {
            metrics[b]
                .llc_miss_rate
                .partial_cmp(&metrics[a].llc_miss_rate)
                .unwrap_or(std::cmp::Ordering::Equal)
        }),
        MsrSortBy::BranchMissRate => idx.sort_unstable_by(|&a, &b| {
            metrics[b]
                .branch_miss_rate
                .partial_cmp(&metrics[a].branch_miss_rate)
                .unwrap_or(std::cmp::Ordering::Equal)
        }),
        MsrSortBy::StalledPct => idx.sort_unstable_by(|&a, &b| {
            let sa = metrics[a].stalled_frontend_pct + metrics[a].stalled_backend_pct;
            let sb = metrics[b].stalled_frontend_pct + metrics[b].stalled_backend_pct;
            sb.partial_cmp(&sa).unwrap_or(std::cmp::Ordering::Equal)
        }),
    }
    idx
}

/// Commands from the view that affect collection.
pub enum MsrCommand {
    SetSort(MsrSortBy),
}

/// Worker-side MSR collector.
pub struct MsrCollectorBg {
    inner: MsrCollector,
    sort_by: MsrSortBy,
}

impl Default for MsrCollectorBg {
    fn default() -> Self {
        Self::new()
    }
}

impl MsrCollectorBg {
    pub fn new() -> Self {
        Self {
            inner: MsrCollector::new(),
            sort_by: MsrSortBy::CpuId,
        }
    }

    fn build_snapshot(&self) -> MsrSnapshot {
        let metrics = self.inner.metrics.clone();
        let sorted_indices = sorted_indices_from(&metrics, self.sort_by);
        MsrSnapshot {
            cpu_info: self.inner.cpu_info.clone(),
            source: self.inner.source,
            cpu_count: self.inner.cpu_count,
            metrics,
            summary: self.inner.summary.clone(),
            availability: self.inner.availability,
            platform: self.inner.platform_info(),
            ipc_history: self.inner.ipc_history.clone(),
            llc_miss_history: self.inner.llc_miss_history.clone(),
            branch_miss_history: self.inner.branch_miss_history.clone(),
            stalled_history: self.inner.stalled_history.clone(),
            init_warning: self.inner.init_warning.clone(),
            sorted_indices,
        }
    }
}

impl Collector for MsrCollectorBg {
    type Snapshot = MsrSnapshot;

    fn name(&self) -> &str {
        "MSR/PMC"
    }

    fn collect(&mut self) -> Result<MsrSnapshot> {
        self.inner.collect()?;
        Ok(self.build_snapshot())
    }

    fn apply_command(&mut self, cmd: Box<dyn Any + Send>) {
        if let Some(c) = cmd.downcast_ref::<MsrCommand>() {
            match c {
                MsrCommand::SetSort(s) => self.sort_by = *s,
            }
        }
    }

    fn snapshot_bytes(&self, snap: &MsrSnapshot) -> Option<Vec<u8>> {
        write_snapshot(&(
            &snap.metrics,
            &snap.summary,
            &snap.cpu_info,
            &snap.source,
            &snap.availability,
            &snap.platform,
        ))
    }

    fn restore_snapshot(&self, data: &[u8]) -> Result<Option<MsrSnapshot>> {
        let (metrics, summary, cpu_info, source, availability, platform): (
            Vec<CpuPmcMetrics>,
            PmcSummary,
            CpuModelInfo,
            PmcSource,
            PmcAvailability,
            PlatformInfo,
        ) = read_snapshot(data)?;
        let sorted_indices = sorted_indices_from(&metrics, self.sort_by);
        Ok(Some(MsrSnapshot {
            cpu_info,
            source,
            cpu_count: 0,
            metrics,
            summary,
            availability,
            platform,
            ipc_history: VecDeque::new(),
            llc_miss_history: VecDeque::new(),
            branch_miss_history: VecDeque::new(),
            stalled_history: VecDeque::new(),
            init_warning: None,
            sorted_indices,
        }))
    }
}

/// UI-side MSR view.
pub struct MsrViewBg {
    view: MsrView,
    cmd_tx: Sender<Box<dyn Any + Send>>,
}

impl MsrViewBg {
    pub fn new(cmd_tx: Sender<Box<dyn Any + Send>>) -> Self {
        Self {
            view: MsrView::new(),
            cmd_tx,
        }
    }
}

impl View for MsrViewBg {
    type Snapshot = MsrSnapshot;

    fn render(
        &self,
        snap: &MsrSnapshot,
        frame: &mut Frame,
        area: Rect,
        _ctx: crate::framework::RenderCtx,
    ) {
        self.view.render(frame, area, snap);
    }

    fn handle_key(&mut self, snap: Option<&MsrSnapshot>, key: KeyEvent) -> ModuleAction {
        // Help is the innermost overlay: `Esc` closes it instead of bubbling
        // up to the runner (which would quit).
        if self.view.show_help && matches!(key.code, KeyCode::Esc | KeyCode::Backspace) {
            self.view.show_help = false;
            return ModuleAction::Redraw;
        }

        // Help toggles but does not swallow other keys — the view stays
        // interactive while the overlay is up (doc/zh/keybindings.md: only text
        // input may own the keyboard).
        if matches!(key.code, KeyCode::Char('h') | KeyCode::Char('H')) {
            self.view.show_help = !self.view.show_help;
            return ModuleAction::Redraw;
        }

        match self.view.mode {
            MsrViewMode::Overview => match key.code {
                // Tab / BackTab toggle Overview <-> per-CPU. The module owns
                // Tab whenever only one module is open.
                KeyCode::Tab | KeyCode::BackTab => {
                    self.view.mode = MsrViewMode::PerCpuDetail;
                    self.view.selected_row = 0;
                    self.view.scroll_offset = 0;
                    ModuleAction::Redraw
                }
                // L4 — MSR-private keys.
                KeyCode::Char('d') => {
                    self.view.mode = MsrViewMode::PerCpuDetail;
                    self.view.selected_row = 0;
                    self.view.scroll_offset = 0;
                    ModuleAction::Redraw
                }
                // L3 — common: cycle the sort field (`s`, was Tab).
                KeyCode::Char('s') => {
                    self.view.sort_by = self.view.sort_by.next();
                    let _ = self
                        .cmd_tx
                        .send(Box::new(MsrCommand::SetSort(self.view.sort_by)));
                    ModuleAction::Redraw
                }
                _ => ModuleAction::None,
            },
            MsrViewMode::PerCpuDetail => match key.code {
                // Esc / Backspace pop one level; `q` is owned by the runner.
                KeyCode::Esc | KeyCode::Backspace => {
                    self.view.mode = MsrViewMode::Overview;
                    ModuleAction::BackToHome
                }
                // Tab / BackTab go back to the overview, closing the cycle.
                KeyCode::Tab | KeyCode::BackTab => {
                    self.view.mode = MsrViewMode::Overview;
                    ModuleAction::Redraw
                }
                KeyCode::Char('s') => {
                    self.view.sort_by = self.view.sort_by.next();
                    let _ = self
                        .cmd_tx
                        .send(Box::new(MsrCommand::SetSort(self.view.sort_by)));
                    ModuleAction::Redraw
                }
                KeyCode::Up | KeyCode::Char('k') => {
                    if self.view.selected_row > 0 {
                        self.view.selected_row -= 1;
                        if self.view.selected_row < self.view.scroll_offset {
                            self.view.scroll_offset = self.view.selected_row;
                        }
                    }
                    ModuleAction::Redraw
                }
                KeyCode::Down | KeyCode::Char('j') => {
                    if let Some(s) = snap {
                        let max = s.sorted_indices.len().saturating_sub(1);
                        if self.view.selected_row < max {
                            self.view.selected_row += 1;
                        }
                    }
                    ModuleAction::Redraw
                }
                KeyCode::PageUp => {
                    self.view.selected_row = self.view.selected_row.saturating_sub(20);
                    self.view.scroll_offset = self.view.scroll_offset.saturating_sub(20);
                    ModuleAction::Redraw
                }
                KeyCode::PageDown => {
                    if let Some(s) = snap {
                        let max = s.sorted_indices.len().saturating_sub(1);
                        self.view.selected_row = (self.view.selected_row + 20).min(max);
                    }
                    ModuleAction::Redraw
                }
                // `g`/`G` replace Home/End, which replay now owns for time
                // navigation (they are always live, see doc/zh/keybindings.md).
                KeyCode::Char('g') => {
                    self.view.selected_row = 0;
                    self.view.scroll_offset = 0;
                    ModuleAction::Redraw
                }
                KeyCode::Char('G') => {
                    if let Some(s) = snap {
                        self.view.selected_row = s.sorted_indices.len().saturating_sub(1);
                    }
                    ModuleAction::Redraw
                }
                _ => ModuleAction::None,
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::framework::background::Collector;
    use crate::top::msr::collector::CpuPmcMetrics;
    use crate::top::msr::platform::generic;

    fn sample_snapshot(availability: PmcAvailability) -> MsrSnapshot {
        MsrSnapshot {
            cpu_info: CpuModelInfo {
                vendor: crate::collector::msr::CpuVendor::Arm,
                family: 1,
                model: 0xd01,
                stepping: 0,
                model_name: "Kunpeng-920".to_string(),
            },
            source: PmcSource::PerfEvent,
            cpu_count: 1,
            metrics: vec![CpuPmcMetrics {
                cpu_id: 0,
                valid: true,
                ipc: 1.25,
                ..Default::default()
            }],
            summary: PmcSummary {
                total_cpus: 1,
                active_cpus: 1,
                avg_ipc: 1.25,
                ..Default::default()
            },
            availability,
            platform: PlatformInfo::from(&generic::spec()),
            ipc_history: VecDeque::new(),
            llc_miss_history: VecDeque::new(),
            branch_miss_history: VecDeque::new(),
            stalled_history: VecDeque::new(),
            init_warning: None,
            sorted_indices: vec![0],
        }
    }

    #[test]
    fn snapshot_round_trips_availability() {
        let bg = MsrCollectorBg::new();
        let mut a = PmcAvailability::default();
        a.mark(0);
        a.mark(1);
        let snap = sample_snapshot(a);

        let bytes = bg.snapshot_bytes(&snap).expect("encode");
        let restored = bg
            .restore_snapshot(&bytes)
            .expect("decode")
            .expect("snapshot");
        assert_eq!(restored.availability, a);
        assert!(restored.availability.pipeline());
        assert!(!restored.availability.ll());
        assert_eq!(restored.metrics[0].ipc, 1.25);
    }
}
