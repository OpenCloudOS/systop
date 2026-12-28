// Background-collection wiring for the Memory module.
//
// `MemCollectorBg` owns `MemCollector` and publishes a `MemSnapshot` each
// cycle. `MemViewBg` owns `MemView` (scroll/help state). Memory has no
// collection-affecting commands.

use std::io;

use anyhow::Result;
use crossterm::event::{KeyCode, KeyEvent};
use ratatui::{Frame, layout::Rect};

use crate::collector::psi::{PsiCollector, PsiSummary};
use crate::framework::ModuleAction;
use crate::framework::background::{Collector, View};
use crate::framework::encoding::{read_snapshot, write_snapshot};

use super::collector::{GlobalHugepages, MemCollector, NumaNodeMemory, VmstatInfo};
use super::view::MemView;

/// Memory snapshot: NUMA memory, hugepages, vmstat, total memory. `psi` is not
/// recorded, so it stays empty on replay.
#[derive(Clone)]
pub struct MemSnapshot {
    pub numa_info: Vec<NumaNodeMemory>,
    pub global_hugepages: GlobalHugepages,
    pub vmstat: VmstatInfo,
    pub total_mem_kb: u64,
    pub psi: PsiSummary,
    /// True when this snapshot was restored from a recording.
    pub replay: bool,
}

/// Worker-side memory collector.
pub struct MemCollectorBg {
    inner: MemCollector,
    psi: PsiCollector,
}

impl MemCollectorBg {
    pub fn new() -> io::Result<Self> {
        Ok(Self {
            inner: MemCollector::new()?,
            psi: PsiCollector::new(),
        })
    }

    fn snapshot(&self) -> MemSnapshot {
        MemSnapshot {
            numa_info: self.inner.numa_info.clone(),
            global_hugepages: self.inner.global_hugepages.clone(),
            vmstat: self.inner.vmstat.clone(),
            total_mem_kb: self.inner.total_mem_kb,
            psi: self.psi.summary(),
            replay: false,
        }
    }
}

impl Collector for MemCollectorBg {
    type Snapshot = MemSnapshot;

    fn name(&self) -> &str {
        "Memory"
    }

    fn collect(&mut self) -> Result<MemSnapshot> {
        self.inner.collect()?;
        // Only the avg10 averages are consumed, so the interval is irrelevant.
        let _ = self.psi.collect(1.0);
        Ok(self.snapshot())
    }

    fn collect_cooperative(&mut self, yield_fn: &mut dyn FnMut()) -> Result<MemSnapshot> {
        self.inner.collect_cooperative(yield_fn)?;
        let _ = self.psi.collect(1.0);
        Ok(self.snapshot())
    }

    fn snapshot_bytes(&self, snap: &MemSnapshot) -> Option<Vec<u8>> {
        // Tuple layout matches the legacy MonitorModule::snapshot format so
        // existing daemon .dat recordings remain replay-compatible.
        write_snapshot(&(
            &snap.numa_info,
            &snap.global_hugepages,
            &snap.vmstat,
            snap.total_mem_kb,
        ))
    }

    fn restore_snapshot(&self, data: &[u8]) -> Result<Option<MemSnapshot>> {
        let (numa_info, global_hugepages, vmstat, total_mem_kb): (
            Vec<NumaNodeMemory>,
            GlobalHugepages,
            VmstatInfo,
            u64,
        ) = read_snapshot(data)?;
        Ok(Some(MemSnapshot {
            numa_info,
            global_hugepages,
            vmstat,
            total_mem_kb,
            psi: PsiSummary::default(),
            replay: true,
        }))
    }
}

/// UI-side memory view.
pub struct MemViewBg {
    view: MemView,
}

impl Default for MemViewBg {
    fn default() -> Self {
        Self::new()
    }
}

impl MemViewBg {
    pub fn new() -> Self {
        Self {
            view: MemView::new(),
        }
    }
}

impl View for MemViewBg {
    type Snapshot = MemSnapshot;

    fn render(
        &self,
        snap: &MemSnapshot,
        frame: &mut Frame,
        area: Rect,
        _ctx: crate::framework::RenderCtx,
    ) {
        self.view.render(frame, area, snap);
    }

    /// Key handling follows the shared standard (doc/zh/keybindings.md).
    /// `q` and `Esc` are owned by the runner (quit / pop one level), so they
    /// are deliberately absent here.
    fn handle_key(&mut self, _snap: Option<&MemSnapshot>, key: KeyEvent) -> ModuleAction {
        match key.code {
            // L3 — common interaction.
            KeyCode::Down | KeyCode::Char('j') => {
                self.view.scroll_offset = self.view.scroll_offset.saturating_add(1);
                ModuleAction::Redraw
            }
            KeyCode::Up | KeyCode::Char('k') => {
                self.view.scroll_offset = self.view.scroll_offset.saturating_sub(1);
                ModuleAction::Redraw
            }
            KeyCode::PageDown => {
                self.view.scroll_offset = self.view.scroll_offset.saturating_add(10);
                ModuleAction::Redraw
            }
            KeyCode::PageUp => {
                self.view.scroll_offset = self.view.scroll_offset.saturating_sub(10);
                ModuleAction::Redraw
            }
            KeyCode::Char('g') => {
                self.view.scroll_offset = 0;
                ModuleAction::Redraw
            }
            KeyCode::Char('G') => {
                // Clamped against the real content height at render time;
                // only the renderer knows the viewport and row count.
                self.view.scroll_offset = usize::MAX;
                ModuleAction::Redraw
            }
            // Help is the innermost overlay: `Esc` closes it instead of
            // bubbling up to the runner (which would quit).
            KeyCode::Esc | KeyCode::Backspace if self.view.show_help => {
                self.view.show_help = false;
                ModuleAction::Redraw
            }
            KeyCode::Char('h') | KeyCode::Char('H') => {
                self.view.show_help = !self.view.show_help;
                ModuleAction::Redraw
            }
            _ => ModuleAction::None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn restored_snapshot_is_marked_replay() {
        let c = MemCollectorBg::new().unwrap();
        let bytes = c.snapshot_bytes(&c.snapshot()).unwrap();
        let restored = c.restore_snapshot(&bytes).unwrap().unwrap();
        assert!(restored.replay);
        // PSI is not recorded, so it must not pretend to be 0.
        assert!(!restored.psi.available);
    }
}
