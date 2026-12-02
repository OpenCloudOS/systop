// Background-collection wiring for the Network module.
//
// `NetCollectorBg` owns `NetCollector` and publishes a `NetSnapshot` (interfaces
// sorted by the current `sort_by`). Sort/show_virtual are driven by commands.

use std::any::Any;
use std::sync::mpsc::Sender;

use anyhow::Result;
use crossterm::event::{KeyCode, KeyEvent};
use ratatui::{Frame, layout::Rect};

use crate::framework::ModuleAction;
use crate::framework::background::{Collector, View};
use crate::framework::encoding::{read_snapshot, write_snapshot};

use super::collector::{InterfaceType, NetCollector, NetSnapshot};
use super::view::{NetSortBy, NetView, NetViewMode};

/// Commands from the view that affect collection.
pub enum NetCommand {
    SetSort(NetSortBy),
}

/// Worker-side network collector.
pub struct NetCollectorBg {
    inner: NetCollector,
    sort_by: NetSortBy,
}

impl Default for NetCollectorBg {
    fn default() -> Self {
        Self::new()
    }
}

impl NetCollectorBg {
    pub fn new() -> Self {
        Self {
            inner: NetCollector::new(),
            sort_by: NetSortBy::Name,
        }
    }

    fn sort_interfaces(&mut self) {
        match self.sort_by {
            NetSortBy::Name => self.inner.interfaces.sort_by(|a, b| a.name.cmp(&b.name)),
            NetSortBy::RxRate => self.inner.interfaces.sort_by(|a, b| {
                b.rates
                    .rx_bytes_per_sec
                    .partial_cmp(&a.rates.rx_bytes_per_sec)
                    .unwrap_or(std::cmp::Ordering::Equal)
            }),
            NetSortBy::TxRate => self.inner.interfaces.sort_by(|a, b| {
                b.rates
                    .tx_bytes_per_sec
                    .partial_cmp(&a.rates.tx_bytes_per_sec)
                    .unwrap_or(std::cmp::Ordering::Equal)
            }),
        }
    }

    fn build_snapshot(&self) -> NetSnapshot {
        NetSnapshot {
            interfaces: self.inner.interfaces.clone(),
            tcp_stats: self.inner.tcp_stats.clone(),
            udp_stats: self.inner.udp_stats.clone(),
            ip_stats: self.inner.ip_stats.clone(),
            sock_stats: self.inner.sock_stats.clone(),
            tcp_ext_stats: self.inner.tcp_ext_stats.clone(),
            total_rx_bytes_per_sec: self.inner.total_rx_bytes_per_sec,
            total_tx_bytes_per_sec: self.inner.total_tx_bytes_per_sec,
            total_rx_pkts_per_sec: self.inner.total_rx_pkts_per_sec,
            total_tx_pkts_per_sec: self.inner.total_tx_pkts_per_sec,
        }
    }
}

impl Collector for NetCollectorBg {
    type Snapshot = NetSnapshot;

    fn name(&self) -> &str {
        "Network"
    }

    fn collect(&mut self) -> Result<NetSnapshot> {
        self.inner.collect()?;
        self.sort_interfaces();
        Ok(self.build_snapshot())
    }

    fn collect_cooperative(&mut self, yield_fn: &mut dyn FnMut()) -> Result<NetSnapshot> {
        self.inner.collect_cooperative(yield_fn)?;
        self.sort_interfaces();
        Ok(self.build_snapshot())
    }

    fn apply_command(&mut self, cmd: Box<dyn Any + Send>) {
        if let Some(c) = cmd.downcast_ref::<NetCommand>() {
            match c {
                NetCommand::SetSort(s) => self.sort_by = *s,
            }
        }
    }

    fn snapshot_bytes(&self, snap: &NetSnapshot) -> Option<Vec<u8>> {
        write_snapshot(&(
            &snap.interfaces,
            &snap.tcp_stats,
            &snap.udp_stats,
            &snap.ip_stats,
            &snap.sock_stats,
            &snap.tcp_ext_stats,
            snap.total_rx_bytes_per_sec,
            snap.total_tx_bytes_per_sec,
            snap.total_rx_pkts_per_sec,
            snap.total_tx_pkts_per_sec,
        ))
    }

    fn restore_snapshot(&self, data: &[u8]) -> Result<Option<NetSnapshot>> {
        let (
            interfaces,
            tcp_stats,
            udp_stats,
            ip_stats,
            sock_stats,
            tcp_ext_stats,
            total_rx_bytes_per_sec,
            total_tx_bytes_per_sec,
            total_rx_pkts_per_sec,
            total_tx_pkts_per_sec,
        ) = read_snapshot(data)?;
        Ok(Some(NetSnapshot {
            interfaces,
            tcp_stats,
            udp_stats,
            ip_stats,
            sock_stats,
            tcp_ext_stats,
            total_rx_bytes_per_sec,
            total_tx_bytes_per_sec,
            total_rx_pkts_per_sec,
            total_tx_pkts_per_sec,
        }))
    }
}

/// UI-side network view.
pub struct NetViewBg {
    cmd_tx: Sender<Box<dyn Any + Send>>,
    view: NetView,
}

impl NetViewBg {
    pub fn new(cmd_tx: Sender<Box<dyn Any + Send>>) -> Self {
        Self {
            cmd_tx,
            view: NetView::new(),
        }
    }

    fn is_visible(i: &super::collector::NetInterface, show_virtual: bool) -> bool {
        if show_virtual {
            return true;
        }
        matches!(
            i.iface_type,
            InterfaceType::Physical | InterfaceType::Bond | InterfaceType::Loopback
        )
    }

    fn visible_count(&self, snap: &NetSnapshot) -> usize {
        snap.interfaces
            .iter()
            .filter(|i| Self::is_visible(i, self.view.show_virtual))
            .count()
    }

    fn get_selected_iface<'a>(&self, snap: &'a NetSnapshot) -> Option<&'a str> {
        snap.interfaces
            .iter()
            .filter(|i| Self::is_visible(i, self.view.show_virtual))
            .nth(self.view.selected_row)
            .map(|i| i.name.as_str())
    }
}

impl View for NetViewBg {
    type Snapshot = NetSnapshot;

    fn render(&self, snap: &NetSnapshot, frame: &mut Frame, area: Rect) {
        self.view.render(frame, area, snap);
    }

    fn handle_key(&mut self, snap: Option<&NetSnapshot>, key: KeyEvent) -> ModuleAction {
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
            NetViewMode::Overview => match key.code {
                // L3 — common: cycle the sort field (`s`, was Tab).
                KeyCode::Char('s') => {
                    self.view.sort_by = self.view.sort_by.next();
                    let _ = self
                        .cmd_tx
                        .send(Box::new(NetCommand::SetSort(self.view.sort_by)));
                    ModuleAction::Redraw
                }
                KeyCode::Char('v') => {
                    self.view.show_virtual = !self.view.show_virtual;
                    self.view.selected_row = 0;
                    ModuleAction::Redraw
                }
                // Tab toggles the two list views (module owns Tab when it is
                // the only module open).
                KeyCode::Tab | KeyCode::BackTab => {
                    self.view.mode = NetViewMode::ProtocolStats;
                    ModuleAction::Redraw
                }
                KeyCode::Char('p') => {
                    self.view.mode = NetViewMode::ProtocolStats;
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
                        let count = self.visible_count(s);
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
                        let count = self.visible_count(s);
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
                        let count = self.visible_count(s);
                        if count > 0 {
                            self.view.selected_row = count - 1;
                        }
                    }
                    ModuleAction::Redraw
                }
                KeyCode::Enter => {
                    if let Some(s) = snap
                        && let Some(iface) = self.get_selected_iface(s)
                    {
                        self.view.detail_iface_name = Some(iface.to_string());
                        self.view.mode = NetViewMode::InterfaceDetail;
                        self.view.detail_scroll = 0;
                    }
                    ModuleAction::Redraw
                }
                _ => ModuleAction::None,
            },
            NetViewMode::InterfaceDetail => match key.code {
                // Esc / Backspace pop one level; `q` is owned by the runner.
                KeyCode::Esc | KeyCode::Backspace => {
                    self.view.mode = NetViewMode::Overview;
                    self.view.detail_iface_name = None;
                    ModuleAction::BackToHome
                }
                KeyCode::Down | KeyCode::Char('j') => {
                    self.view.detail_scroll += 1;
                    ModuleAction::Redraw
                }
                KeyCode::Up | KeyCode::Char('k') => {
                    self.view.detail_scroll = self.view.detail_scroll.saturating_sub(1);
                    ModuleAction::Redraw
                }
                _ => ModuleAction::None,
            },
            NetViewMode::ProtocolStats => match key.code {
                KeyCode::Esc | KeyCode::Backspace => {
                    self.view.mode = NetViewMode::Overview;
                    ModuleAction::BackToHome
                }
                KeyCode::Tab | KeyCode::BackTab => {
                    self.view.mode = NetViewMode::Overview;
                    ModuleAction::Redraw
                }
                _ => ModuleAction::None,
            },
        }
    }
}
