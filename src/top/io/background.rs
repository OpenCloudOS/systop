// Background-collection wiring for the IO module.
//
// `IoCollectorBg` owns `IoCollector` (+ optional `ProcessCollector` for
// standalone mode) and publishes an `IoSnapshot` (devices sorted by `sort_by`).
// Sort cycling and partition toggle are driven by commands.

use std::any::Any;
use std::sync::mpsc::Sender;

use anyhow::Result;
use crossterm::event::{KeyCode, KeyEvent};
use ratatui::{Frame, layout::Rect};

use crate::collector::process_backend::BackendPreference;
use crate::collector::psi::{PsiCollector, PsiSummary};
use crate::framework::ModuleAction;
use crate::framework::background::{Collector, View};
use crate::framework::encoding::{read_snapshot, write_snapshot};
use crate::top::home::process::{ProcessCollector, ProcessSortField};

use super::collector::{IoCollector, IoSnapshot};
use super::view::{IoSortBy, IoView, IoViewMode};

/// Commands from the view that affect collection.
pub enum IoCommand {
    SetSort(IoSortBy),
    TogglePartitions,
}

/// Worker-side IO collector.
pub struct IoCollectorBg {
    inner: IoCollector,
    proc_collector: Option<ProcessCollector>,
    psi: PsiCollector,
    tick: u64,
    sort_by: IoSortBy,
}

impl IoCollectorBg {
    /// Embedded in the homepage (no own ProcessCollector).
    #[cfg_attr(not(feature = "module"), allow(dead_code))]
    pub fn new() -> Self {
        Self {
            inner: IoCollector::new(),
            proc_collector: None,
            psi: PsiCollector::new(),
            tick: 1000,
            sort_by: IoSortBy::Name,
        }
    }

    /// Standalone `systop io` with its own ProcessCollector.
    pub fn new_standalone(tick: u64) -> Self {
        Self {
            inner: IoCollector::new(),
            proc_collector: Some(ProcessCollector::with_preference(BackendPreference::Auto)),
            psi: PsiCollector::new(),
            tick,
            sort_by: IoSortBy::Name,
        }
    }

    fn sort_devices(&mut self) {
        match self.sort_by {
            IoSortBy::Name => self.inner.devices.sort_by(|a, b| a.name.cmp(&b.name)),
            IoSortBy::Iops => self.inner.devices.sort_by(|a, b| {
                let ta = a.metrics.r_per_sec + a.metrics.w_per_sec;
                let tb = b.metrics.r_per_sec + b.metrics.w_per_sec;
                tb.partial_cmp(&ta).unwrap_or(std::cmp::Ordering::Equal)
            }),
            IoSortBy::Throughput => self.inner.devices.sort_by(|a, b| {
                let ta = a.metrics.r_bytes_per_sec + a.metrics.w_bytes_per_sec;
                let tb = b.metrics.r_bytes_per_sec + b.metrics.w_bytes_per_sec;
                tb.partial_cmp(&ta).unwrap_or(std::cmp::Ordering::Equal)
            }),
            IoSortBy::Util => self.inner.devices.sort_by(|a, b| {
                b.metrics
                    .util_pct
                    .partial_cmp(&a.metrics.util_pct)
                    .unwrap_or(std::cmp::Ordering::Equal)
            }),
            IoSortBy::Latency => self.inner.devices.sort_by(|a, b| {
                let la = a.metrics.r_await.max(a.metrics.w_await);
                let lb = b.metrics.r_await.max(b.metrics.w_await);
                lb.partial_cmp(&la).unwrap_or(std::cmp::Ordering::Equal)
            }),
        }
    }

    fn feed_proc_io(&mut self) {
        if let Some(pc) = &mut self.proc_collector {
            pc.collect();
            pc.sort_by(ProcessSortField::Io, false, 0);
            let elapsed = self.tick as f64 / 1000.0;
            self.inner.update_proc_io_from_processes(&pc.all, elapsed);
        }
    }

    fn feed_proc_io_cooperative(&mut self, yield_fn: &mut dyn FnMut()) {
        if let Some(pc) = &mut self.proc_collector {
            yield_fn();
            pc.collect_cooperative(yield_fn);
            pc.sort_by(ProcessSortField::Io, false, 0);
            let elapsed = self.tick as f64 / 1000.0;
            self.inner.update_proc_io_from_processes(&pc.all, elapsed);
        }
    }

    fn build_snapshot(&self) -> IoSnapshot {
        IoSnapshot {
            devices: self.inner.devices.clone(),
            proc_ios: self.inner.proc_ios.clone(),
            show_partitions: self.inner.show_partitions,
            total_r_iops: self.inner.total_r_iops,
            total_w_iops: self.inner.total_w_iops,
            total_r_bytes_per_sec: self.inner.total_r_bytes_per_sec,
            total_w_bytes_per_sec: self.inner.total_w_bytes_per_sec,
            psi: self.psi.summary(),
            replay: false,
        }
    }
}

impl Collector for IoCollectorBg {
    type Snapshot = IoSnapshot;

    fn name(&self) -> &str {
        "IO"
    }

    fn collect(&mut self) -> Result<IoSnapshot> {
        self.inner.collect()?;
        // Only the avg10 averages are consumed, so the interval is irrelevant.
        let _ = self.psi.collect(1.0);
        self.feed_proc_io();
        self.sort_devices();
        Ok(self.build_snapshot())
    }

    fn collect_cooperative(&mut self, yield_fn: &mut dyn FnMut()) -> Result<IoSnapshot> {
        self.inner.collect_cooperative(yield_fn)?;
        let _ = self.psi.collect(1.0);
        self.feed_proc_io_cooperative(yield_fn);
        self.sort_devices();
        Ok(self.build_snapshot())
    }

    fn apply_command(&mut self, cmd: Box<dyn Any + Send>) {
        if let Some(c) = cmd.downcast_ref::<IoCommand>() {
            match c {
                IoCommand::SetSort(s) => self.sort_by = *s,
                IoCommand::TogglePartitions => {
                    self.inner.show_partitions = !self.inner.show_partitions;
                }
            }
        }
    }

    fn snapshot_bytes(&self, snap: &IoSnapshot) -> Option<Vec<u8>> {
        write_snapshot(&(
            &snap.devices,
            &snap.proc_ios,
            snap.total_r_iops,
            snap.total_w_iops,
            snap.total_r_bytes_per_sec,
            snap.total_w_bytes_per_sec,
        ))
    }

    fn restore_snapshot(&self, data: &[u8]) -> Result<Option<IoSnapshot>> {
        let (
            devices,
            proc_ios,
            total_r_iops,
            total_w_iops,
            total_r_bytes_per_sec,
            total_w_bytes_per_sec,
        ) = read_snapshot(data)?;
        Ok(Some(IoSnapshot {
            devices,
            proc_ios,
            show_partitions: false,
            total_r_iops,
            total_w_iops,
            total_r_bytes_per_sec,
            total_w_bytes_per_sec,
            psi: PsiSummary::default(),
            replay: true,
        }))
    }
}

/// UI-side IO view.
pub struct IoViewBg {
    cmd_tx: Sender<Box<dyn Any + Send>>,
    view: IoView,
}

impl IoViewBg {
    pub fn new(cmd_tx: Sender<Box<dyn Any + Send>>) -> Self {
        Self {
            cmd_tx,
            view: IoView::new(),
        }
    }

    fn get_selected_device<'a>(&self, snap: &'a IoSnapshot) -> Option<&'a str> {
        snap.visible_devices()
            .get(self.view.selected_row)
            .map(|d| d.name.as_str())
    }
}

impl View for IoViewBg {
    type Snapshot = IoSnapshot;

    fn render(
        &self,
        snap: &IoSnapshot,
        frame: &mut Frame,
        area: Rect,
        _ctx: crate::framework::RenderCtx,
    ) {
        self.view.render(frame, area, snap);
    }

    fn handle_key(&mut self, snap: Option<&IoSnapshot>, key: KeyEvent) -> ModuleAction {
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
            IoViewMode::Overview => match key.code {
                // L4 — IO-private keys (`p` partitions, `o` process view).
                KeyCode::Char('p') => {
                    let _ = self.cmd_tx.send(Box::new(IoCommand::TogglePartitions));
                    self.view.selected_row = 0;
                    ModuleAction::Redraw
                }
                // Tab toggles the two list views (module owns Tab when it is
                // the only module open).
                KeyCode::Tab | KeyCode::BackTab => {
                    self.view.mode = IoViewMode::ProcessIoTop;
                    self.view.proc_scroll = 0;
                    ModuleAction::Redraw
                }
                KeyCode::Char('o') => {
                    self.view.mode = IoViewMode::ProcessIoTop;
                    self.view.proc_scroll = 0;
                    ModuleAction::Redraw
                }
                // L3 — common: cycle the sort field (`s`, was Tab).
                KeyCode::Char('s') => {
                    self.view.sort_by = self.view.sort_by.next();
                    let _ = self
                        .cmd_tx
                        .send(Box::new(IoCommand::SetSort(self.view.sort_by)));
                    ModuleAction::Redraw
                }
                KeyCode::Up | KeyCode::Char('k') => {
                    if self.view.selected_row > 0 {
                        self.view.selected_row -= 1;
                    }
                    ModuleAction::Redraw
                }
                KeyCode::Down | KeyCode::Char('j') => {
                    if let Some(s) = snap {
                        let count = s.visible_device_count();
                        if count > 0 && self.view.selected_row < count - 1 {
                            self.view.selected_row += 1;
                        }
                    }
                    ModuleAction::Redraw
                }
                KeyCode::PageUp => {
                    self.view.selected_row = self.view.selected_row.saturating_sub(10);
                    ModuleAction::Redraw
                }
                KeyCode::PageDown => {
                    if let Some(s) = snap {
                        let count = s.visible_device_count();
                        if count > 0 {
                            self.view.selected_row = (self.view.selected_row + 10).min(count - 1);
                        }
                    }
                    ModuleAction::Redraw
                }
                // `g`/`G` replace Home/End, which replay now owns for time
                // navigation (they are always live, see doc/zh/keybindings.md).
                KeyCode::Char('g') => {
                    self.view.selected_row = 0;
                    ModuleAction::Redraw
                }
                KeyCode::Char('G') => {
                    if let Some(s) = snap {
                        let count = s.visible_device_count();
                        if count > 0 {
                            self.view.selected_row = count - 1;
                        }
                    }
                    ModuleAction::Redraw
                }
                KeyCode::Enter => {
                    if let Some(s) = snap
                        && let Some(dev_name) = self.get_selected_device(s)
                    {
                        self.view.detail_dev_name = Some(dev_name.to_string());
                        self.view.mode = IoViewMode::DeviceDetail;
                    }
                    ModuleAction::Redraw
                }
                _ => ModuleAction::None,
            },
            IoViewMode::DeviceDetail => match key.code {
                // Esc / Backspace pop one level; `q` is owned by the runner.
                KeyCode::Esc | KeyCode::Backspace => {
                    self.view.mode = IoViewMode::Overview;
                    self.view.detail_dev_name = None;
                    ModuleAction::BackToHome
                }
                _ => ModuleAction::None,
            },
            IoViewMode::ProcessIoTop => match key.code {
                KeyCode::Esc | KeyCode::Backspace => {
                    self.view.mode = IoViewMode::Overview;
                    ModuleAction::BackToHome
                }
                KeyCode::Tab | KeyCode::BackTab => {
                    self.view.mode = IoViewMode::Overview;
                    ModuleAction::Redraw
                }
                KeyCode::Up | KeyCode::Char('k') => {
                    if self.view.proc_scroll > 0 {
                        self.view.proc_scroll -= 1;
                    }
                    ModuleAction::Redraw
                }
                KeyCode::Down | KeyCode::Char('j') => {
                    if let Some(s) = snap {
                        let max = s.proc_ios.len().saturating_sub(1);
                        if self.view.proc_scroll < max {
                            self.view.proc_scroll += 1;
                        }
                    }
                    ModuleAction::Redraw
                }
                KeyCode::PageUp => {
                    self.view.proc_scroll = self.view.proc_scroll.saturating_sub(20);
                    ModuleAction::Redraw
                }
                KeyCode::PageDown => {
                    if let Some(s) = snap {
                        let max = s.proc_ios.len().saturating_sub(1);
                        self.view.proc_scroll = (self.view.proc_scroll + 20).min(max);
                    }
                    ModuleAction::Redraw
                }
                KeyCode::Char('g') => {
                    self.view.proc_scroll = 0;
                    ModuleAction::Redraw
                }
                KeyCode::Char('G') => {
                    if let Some(s) = snap {
                        self.view.proc_scroll = s.proc_ios.len().saturating_sub(1);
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

    #[test]
    fn restored_snapshot_is_marked_replay() {
        let c = IoCollectorBg::new();
        let bytes = c.snapshot_bytes(&c.build_snapshot()).unwrap();
        let restored = c.restore_snapshot(&bytes).unwrap().unwrap();
        assert!(restored.replay);
        // PSI is not recorded, so it must not pretend to be 0.
        assert!(!restored.psi.available);
    }
}
