// Background-collection wiring for the Latency module (bio + runq via eBPF).
//
// `LatCollectorBg` owns the two histogram sources and publishes a `LatSnapshot`
// (state + sorted series). `LatViewBg` is stateless (latency has no scroll /
// mode state, only global keys).

use anyhow::Result;
use crossterm::event::{KeyCode, KeyEvent};
use ratatui::{Frame, layout::Rect};

use crate::framework::ModuleAction;
use crate::framework::background::{Collector, View};

use super::hist::HistSeries;
use super::source::{BioSource, HistogramSource, RunqSource, SourceState};
use super::view::{LatViewData, render_lat};

/// Latency snapshot: source states + per-interval histogram series.
pub struct LatSnapshot {
    pub bio_state: SourceState,
    pub runq_state: SourceState,
    pub bio_series: Vec<HistSeries>,
    pub runq_series: Vec<HistSeries>,
}

/// Worker-side latency collector.
pub struct LatCollectorBg {
    bio: BioSource,
    runq: RunqSource,
}

impl Default for LatCollectorBg {
    fn default() -> Self {
        Self::new()
    }
}

impl LatCollectorBg {
    pub fn new() -> Self {
        Self {
            bio: BioSource::new(),
            runq: RunqSource::new(),
        }
    }
}

impl Collector for LatCollectorBg {
    type Snapshot = LatSnapshot;

    fn name(&self) -> &str {
        "Latency"
    }

    fn collect(&mut self) -> Result<LatSnapshot> {
        let mut bio_series = self.bio.sample();
        let runq_series = self.runq.sample();
        // Sort bio series by p99 descending so the worst devices surface first.
        bio_series.sort_by(|a, b| b.percentile_us(99.0).cmp(&a.percentile_us(99.0)));
        Ok(LatSnapshot {
            bio_state: self.bio.state(),
            runq_state: self.runq.state(),
            bio_series,
            runq_series,
        })
    }
}

/// UI-side latency view (stateless).
pub struct LatViewBg;

impl Default for LatViewBg {
    fn default() -> Self {
        Self::new()
    }
}

impl LatViewBg {
    pub fn new() -> Self {
        Self
    }
}

impl View for LatViewBg {
    type Snapshot = LatSnapshot;

    fn render(
        &self,
        snap: &LatSnapshot,
        frame: &mut Frame,
        area: Rect,
        _ctx: crate::framework::RenderCtx,
    ) {
        let data = LatViewData {
            bio_state: snap.bio_state,
            runq_state: snap.runq_state,
            bio: &snap.bio_series,
            runq: &snap.runq_series,
        };
        render_lat(frame, area, &data);
    }

    fn handle_key(&mut self, _snap: Option<&LatSnapshot>, key: KeyEvent) -> ModuleAction {
        match key.code {
            KeyCode::Esc | KeyCode::Backspace => ModuleAction::BackToHome,
            KeyCode::Char('q') | KeyCode::Char('Q') => ModuleAction::Quit,
            KeyCode::Char('r') | KeyCode::Char('R') => ModuleAction::Redraw,
            _ => ModuleAction::None,
        }
    }
}
