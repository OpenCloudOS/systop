// Background-collection wiring for the CPU module.
//
// `CpuCollectorBg` runs in the worker thread (owns `CpuCollector`, publishes a
// `Vec<CpuUsage>` snapshot each cycle). `CpuViewBg` runs in the UI thread (owns
// interaction state via `CpuView`). CPU has no collection-affecting commands,
// so no command channel is used.

use std::io;

use anyhow::Result;
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::{Frame, layout::Rect};

use crate::collector::psi::{PsiCollector, PsiSummary};
use crate::collector::zero_copy::HeapBufferReader;
use crate::framework::ModuleAction;
use crate::framework::background::{Collector, View};
use crate::framework::encoding::{read_snapshot, write_snapshot};
use crate::top::home::collector::LoadAverage;

use super::collector::{CpuCollector, CpuUsage};
use super::view::CpuView;
#[cfg(test)]
use super::view::{BarChartMetric, CpuSortBy, CpuViewMode};

/// CPU snapshot: per-CPU usage/freq/topology plus the signals the USE band
/// needs. Only `usages` is recorded, so `load1` and `psi` stay empty on replay.
#[derive(Debug, Clone, Default)]
pub struct CpuSnapshot {
    pub usages: Vec<CpuUsage>,
    /// 1-minute load average; `None` while replaying a recording.
    pub load1: Option<f64>,
    pub psi: PsiSummary,
    /// True when this snapshot was restored from a recording.
    pub replay: bool,
}

/// Worker-side CPU collector.
pub struct CpuCollectorBg {
    inner: CpuCollector,
    psi: PsiCollector,
    loadavg_reader: HeapBufferReader,
}

impl CpuCollectorBg {
    pub fn new() -> io::Result<Self> {
        Ok(Self {
            inner: CpuCollector::new()?,
            psi: PsiCollector::new(),
            loadavg_reader: HeapBufferReader::new(256),
        })
    }
}

impl Collector for CpuCollectorBg {
    type Snapshot = CpuSnapshot;

    fn name(&self) -> &str {
        "CPU"
    }

    fn collect(&mut self) -> Result<CpuSnapshot> {
        let usages = self.inner.collect()?.to_vec();
        // Only the avg10 averages are consumed, so the interval is irrelevant.
        let _ = self.psi.collect(1.0);
        let load1 = Some(LoadAverage::read_with(&mut self.loadavg_reader).one);
        Ok(CpuSnapshot {
            usages,
            load1,
            psi: self.psi.summary(),
            replay: false,
        })
    }

    fn snapshot_bytes(&self, snap: &CpuSnapshot) -> Option<Vec<u8>> {
        write_snapshot(&snap.usages)
    }

    fn restore_snapshot(&self, data: &[u8]) -> Result<Option<CpuSnapshot>> {
        Ok(read_snapshot::<Vec<CpuUsage>>(data)
            .ok()
            .map(|usages| CpuSnapshot {
                usages,
                load1: None,
                psi: PsiSummary::default(),
                replay: true,
            }))
    }
}

/// UI-side CPU view.
pub struct CpuViewBg {
    view: CpuView,
}

impl CpuViewBg {
    pub fn new(per_page: Option<usize>) -> Self {
        Self {
            view: CpuView::new(per_page),
        }
    }
}

impl View for CpuViewBg {
    type Snapshot = CpuSnapshot;

    fn render(
        &self,
        snap: &CpuSnapshot,
        frame: &mut Frame,
        area: Rect,
        _ctx: crate::framework::RenderCtx,
    ) {
        self.view.render(frame, area, snap);
    }

    /// Key handling follows the shared standard (doc/zh/keybindings.md):
    /// L3 common keys first, then L4 CPU-private keys. `q` and `Esc` are owned
    /// by the runner (quit / pop one level), so they are deliberately absent.
    fn handle_key(&mut self, snap: Option<&CpuSnapshot>, key: KeyEvent) -> ModuleAction {
        match key.code {
            // L3 — common interaction. CPU lays out a paged per-CPU grid, so
            // the scroll keys walk pages.
            KeyCode::Up | KeyCode::Char('k') | KeyCode::Left => {
                if let Some(s) = snap {
                    self.view.prev_page(s.usages.len());
                }
                ModuleAction::Redraw
            }
            KeyCode::Down | KeyCode::Char('j') | KeyCode::Right => {
                if let Some(s) = snap {
                    self.view.next_page(s.usages.len());
                }
                ModuleAction::Redraw
            }
            KeyCode::PageUp => {
                if let Some(s) = snap {
                    self.view.prev_page(s.usages.len());
                }
                ModuleAction::Redraw
            }
            KeyCode::PageDown => {
                if let Some(s) = snap {
                    self.view.next_page(s.usages.len());
                }
                ModuleAction::Redraw
            }
            KeyCode::Char('g') => {
                self.view.first_page();
                ModuleAction::Redraw
            }
            KeyCode::Char('G') => {
                if let Some(s) = snap {
                    self.view.last_page(s.usages.len());
                }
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
            // L4 — CPU-private keys.
            //
            // `Tab` / `BackTab` cycle the bar-chart metric, mirroring the tab
            // bar rendered at the top of the view. The runner yields these keys
            // to CPU (see `keymap::module_owns_tab`) so this works even when
            // several top-level modules are open.
            KeyCode::Tab => {
                self.view.next_metric();
                ModuleAction::Redraw
            }
            KeyCode::BackTab => {
                self.view.prev_metric();
                ModuleAction::Redraw
            }
            KeyCode::Char('m') => {
                self.view.mode = self.view.mode.next();
                ModuleAction::Redraw
            }
            KeyCode::Char('M') => {
                self.view.mode = self.view.mode.prev();
                ModuleAction::Redraw
            }
            // L3 — common: cycle the per-CPU ordering. Some terminals report
            // Shift+S as `Char('s')` with a SHIFT modifier.
            KeyCode::Char('S') | KeyCode::Char('s')
                if key.modifiers.contains(KeyModifiers::SHIFT) =>
            {
                self.view.prev_sort();
                ModuleAction::Redraw
            }
            KeyCode::Char('S') => {
                self.view.prev_sort();
                ModuleAction::Redraw
            }
            KeyCode::Char('s') => {
                self.view.next_sort();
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
        let c = CpuCollectorBg::new().unwrap();
        let bytes = c.snapshot_bytes(&CpuSnapshot::default()).unwrap();
        let restored = c.restore_snapshot(&bytes).unwrap().unwrap();
        assert!(restored.replay);
        // External signals are not recorded, so they must not pretend to be 0.
        assert!(restored.load1.is_none());
        assert!(!restored.psi.available);
    }

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    /// Regression: a keymap refactor moved metric cycling onto `s` and deleted
    /// the Tab arms. `Tab` / `BackTab` must drive the bar-chart metric, while
    /// `s` / `S` drive the per-CPU ordering.
    #[test]
    fn tab_cycles_metric_and_s_cycles_sort() {
        let mut v = CpuViewBg::new(None);
        assert_eq!(v.view.bar_metric, BarChartMetric::Total);
        assert_eq!(v.view.sort_by, CpuSortBy::CpuId);

        assert_eq!(v.handle_key(None, key(KeyCode::Tab)), ModuleAction::Redraw);
        assert_eq!(v.view.bar_metric, BarChartMetric::User);
        assert_eq!(v.view.sort_by, CpuSortBy::CpuId);

        assert_eq!(
            v.handle_key(None, key(KeyCode::BackTab)),
            ModuleAction::Redraw
        );
        assert_eq!(v.view.bar_metric, BarChartMetric::Total);

        assert_eq!(
            v.handle_key(None, key(KeyCode::Char('s'))),
            ModuleAction::Redraw
        );
        assert_eq!(v.view.sort_by, CpuSortBy::UsageDesc);
        assert_eq!(v.view.bar_metric, BarChartMetric::Total);

        assert_eq!(
            v.handle_key(None, key(KeyCode::Char('S'))),
            ModuleAction::Redraw
        );
        assert_eq!(v.view.sort_by, CpuSortBy::CpuId);

        // Shift+S reported as lowercase `s` with a SHIFT modifier.
        let shift_s = KeyEvent::new(KeyCode::Char('s'), KeyModifiers::SHIFT);
        assert_eq!(v.handle_key(None, shift_s), ModuleAction::Redraw);
        assert_eq!(v.view.sort_by, CpuSortBy::UsageAsc);
    }

    #[test]
    fn snapshot_round_trips_1024_cpus() {
        let bg = CpuCollectorBg::new().expect("collector");
        let snap = CpuSnapshot {
            usages: (0..1024)
                .map(|cpu_id| CpuUsage {
                    cpu_id,
                    ..Default::default()
                })
                .collect(),
            ..Default::default()
        };
        let bytes = bg.snapshot_bytes(&snap).expect("encode 1024 CPUs");
        let restored = bg
            .restore_snapshot(&bytes)
            .expect("decode 1024 CPUs")
            .expect("snapshot");
        assert_eq!(restored.usages.len(), 1024);
        assert_eq!(restored.usages.last().unwrap().cpu_id, 1023);
        assert!(restored.replay);
    }

    #[test]
    fn m_still_cycles_view_mode() {
        let mut v = CpuViewBg::new(None);
        assert_eq!(v.view.mode, CpuViewMode::BarChart);
        v.handle_key(None, key(KeyCode::Char('m')));
        assert_eq!(v.view.mode, CpuViewMode::Table);
        v.handle_key(None, key(KeyCode::Char('M')));
        assert_eq!(v.view.mode, CpuViewMode::BarChart);
    }
}
