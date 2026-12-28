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
use super::qdisc::QdiscSnapshot;
use super::view::{NetSortBy, NetView, NetViewMode};

/// Commands from the view that affect collection.
pub enum NetCommand {
    SetSort(NetSortBy),
    SetDetailIface(Option<String>),
}

/// Worker-side network collector.
pub struct NetCollectorBg {
    inner: NetCollector,
    sort_by: NetSortBy,
    detail_dev: Option<String>,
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
            detail_dev: None,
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
            softnet: self.inner.softnet().clone(),
            qdisc: self.inner.qdisc().clone(),
        }
    }
}

impl Collector for NetCollectorBg {
    type Snapshot = NetSnapshot;

    fn name(&self) -> &str {
        "Network"
    }

    fn collect(&mut self) -> Result<NetSnapshot> {
        self.inner.set_qdisc_dev(self.detail_dev.clone());
        self.inner.collect()?;
        self.sort_interfaces();
        Ok(self.build_snapshot())
    }

    fn collect_cooperative(&mut self, yield_fn: &mut dyn FnMut()) -> Result<NetSnapshot> {
        self.inner.set_qdisc_dev(self.detail_dev.clone());
        self.inner.collect_cooperative(yield_fn)?;
        self.sort_interfaces();
        Ok(self.build_snapshot())
    }

    fn apply_command(&mut self, cmd: Box<dyn Any + Send>) {
        if let Some(c) = cmd.downcast_ref::<NetCommand>() {
            match c {
                NetCommand::SetSort(s) => self.sort_by = *s,
                NetCommand::SetDetailIface(d) => {
                    self.detail_dev = d.clone();
                    self.inner.set_qdisc_dev(d.clone());
                }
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
            &snap.softnet,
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
            softnet,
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
            softnet,
            qdisc: QdiscSnapshot::default(),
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

    fn render(
        &self,
        snap: &NetSnapshot,
        frame: &mut Frame,
        area: Rect,
        _ctx: crate::framework::RenderCtx,
    ) {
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
                // Tab cycles the list views (module owns Tab when it is
                // the only module open).
                KeyCode::Tab => {
                    self.view.mode = self.view.mode.next_tab();
                    ModuleAction::Redraw
                }
                KeyCode::BackTab => {
                    self.view.mode = self.view.mode.prev_tab();
                    ModuleAction::Redraw
                }
                KeyCode::Char('p') => {
                    self.view.mode = NetViewMode::ProtocolStats;
                    ModuleAction::Redraw
                }
                KeyCode::Char('n') => {
                    self.view.mode = NetViewMode::Softnet;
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
                        let _ = self.cmd_tx.send(Box::new(NetCommand::SetDetailIface(Some(
                            iface.to_string(),
                        ))));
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
                    let _ = self.cmd_tx.send(Box::new(NetCommand::SetDetailIface(None)));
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
                KeyCode::Tab => {
                    self.view.mode = self.view.mode.next_tab();
                    ModuleAction::Redraw
                }
                KeyCode::BackTab => {
                    self.view.mode = self.view.mode.prev_tab();
                    ModuleAction::Redraw
                }
                KeyCode::Char('n') => {
                    self.view.mode = NetViewMode::Softnet;
                    ModuleAction::Redraw
                }
                _ => ModuleAction::None,
            },
            NetViewMode::Softnet => {
                let rows = snap.map_or(0, |s| s.softnet.per_cpu.len());
                let last = rows.saturating_sub(1);
                match key.code {
                    KeyCode::Esc | KeyCode::Backspace => {
                        self.view.mode = NetViewMode::Overview;
                        ModuleAction::BackToHome
                    }
                    KeyCode::Tab => {
                        self.view.mode = self.view.mode.next_tab();
                        ModuleAction::Redraw
                    }
                    KeyCode::BackTab => {
                        self.view.mode = self.view.mode.prev_tab();
                        ModuleAction::Redraw
                    }
                    KeyCode::Char('p') => {
                        self.view.mode = NetViewMode::ProtocolStats;
                        ModuleAction::Redraw
                    }
                    KeyCode::Char('s') => {
                        self.view.softnet_sort = self.view.softnet_sort.next();
                        self.view.softnet_scroll = 0;
                        ModuleAction::Redraw
                    }
                    KeyCode::Down | KeyCode::Char('j') => {
                        self.view.softnet_scroll = (self.view.softnet_scroll + 1).min(last);
                        ModuleAction::Redraw
                    }
                    KeyCode::Up | KeyCode::Char('k') => {
                        self.view.softnet_scroll = self.view.softnet_scroll.saturating_sub(1);
                        ModuleAction::Redraw
                    }
                    KeyCode::PageDown => {
                        self.view.softnet_scroll = (self.view.softnet_scroll + 10).min(last);
                        ModuleAction::Redraw
                    }
                    KeyCode::PageUp => {
                        self.view.softnet_scroll = self.view.softnet_scroll.saturating_sub(10);
                        ModuleAction::Redraw
                    }
                    KeyCode::Char('g') => {
                        self.view.softnet_scroll = 0;
                        ModuleAction::Redraw
                    }
                    KeyCode::Char('G') => {
                        self.view.softnet_scroll = last;
                        ModuleAction::Redraw
                    }
                    _ => ModuleAction::None,
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::framework::encoding::write_snapshot;
    use crate::top::net::softnet::{
        FindingKind, FindingLevel, NetFinding, SoftnetCpu, SoftnetStats,
    };
    use crossterm::event::KeyModifiers;
    use std::sync::mpsc;

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    fn sample_snapshot() -> NetSnapshot {
        let mut snap = NetCollectorBg::new().build_snapshot();
        let cpu = SoftnetCpu {
            cpu: 3,
            processed: 100.0,
            dropped: 5.0,
            time_squeeze: 2.0,
            si_pct: Some(12.5),
            ..Default::default()
        };
        snap.softnet = SoftnetStats {
            available: true,
            columns: 13,
            online_cpus: 8,
            total: SoftnetCpu {
                cpu: u32::MAX,
                dropped: 5.0,
                ..Default::default()
            },
            per_cpu: vec![cpu],
            findings: vec![NetFinding {
                level: FindingLevel::Crit,
                kind: FindingKind::BacklogDrop,
                message: "backlog drop 5/s on CPU 3".to_string(),
            }],
            ..Default::default()
        };
        snap
    }

    #[test]
    fn live_collect_round_trips_the_real_softnet_payload() {
        let mut bg = NetCollectorBg::new();
        let Ok(_) = bg.collect() else { return };
        let Ok(snap) = bg.collect() else { return };
        if !snap.softnet.available {
            return;
        }
        assert!(snap.softnet.columns >= 9, "cols={}", snap.softnet.columns);
        assert!(snap.softnet.online_cpus > 0);
        assert!(snap.softnet.per_cpu.windows(2).all(|w| w[0].cpu < w[1].cpu));
        println!(
            "live softnet: cols={} online={} active={} proc/s={:.0} drop/s={:.0} squeeze/s={:.0} net_rx/s={:.0} findings={} napi={} threads={}",
            snap.softnet.columns,
            snap.softnet.online_cpus,
            snap.softnet.per_cpu.len(),
            snap.softnet.total.processed,
            snap.softnet.total.dropped,
            snap.softnet.total.time_squeeze,
            snap.softnet.total.net_rx,
            snap.softnet.findings.len(),
            snap.softnet.napi.len(),
            snap.softnet.napi_threads.len(),
        );
        let bytes = bg.snapshot_bytes(&snap).expect("encode live snapshot");
        let restored = bg
            .restore_snapshot(&bytes)
            .expect("decode live snapshot")
            .expect("snapshot");
        assert_eq!(restored.softnet, snap.softnet);
        println!("live net payload: {} bytes", bytes.len());
    }

    #[test]
    fn e2e_recorded_net_payload_decodes_softnet() {
        let Some(path) = std::env::var_os("SYSTOP_E2E_DAT") else {
            return;
        };
        use crate::daemon::module::player::DataPlayer;
        use crate::daemon::module::recorder::ModuleId;

        let mut player = DataPlayer::open(std::path::Path::new(&path)).expect("open .dat");
        let bg = NetCollectorBg::new();
        let mut decoded = 0;
        while let Some(rec) = player.next_record().expect("next record") {
            if rec.module_id != ModuleId::Net {
                continue;
            }
            let snap = bg
                .restore_snapshot(&rec.data)
                .expect("decode recorded net payload")
                .expect("snapshot");
            assert!(snap.softnet.available);
            assert!(snap.softnet.columns >= 9);
            println!(
                "e2e tick {}: cols={} online={} active={} proc/s={:.0}",
                decoded,
                snap.softnet.columns,
                snap.softnet.online_cpus,
                snap.softnet.per_cpu.len(),
                snap.softnet.total.processed
            );
            decoded += 1;
        }
        assert!(decoded > 0, "no net records in {path:?}");
        println!("e2e: decoded {decoded} recorded net snapshots with softnet");
    }

    #[test]
    fn snapshot_round_trips_softnet_without_a_version_tag() {
        let bg = NetCollectorBg::new();
        let snap = sample_snapshot();
        let bytes = bg.snapshot_bytes(&snap).expect("encode");
        // An untagged bincode tuple starts with the interface vector length.
        assert_eq!(bytes.first(), Some(&0));
        let restored = bg
            .restore_snapshot(&bytes)
            .expect("decode")
            .expect("snapshot");
        assert_eq!(restored.softnet, snap.softnet);
        assert_eq!(restored.softnet.per_cpu[0].si_pct, Some(12.5));
    }

    #[test]
    fn ten_tuple_payloads_from_older_builds_are_not_accepted() {
        let bg = NetCollectorBg::new();
        let snap = sample_snapshot();
        let legacy = write_snapshot(&(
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
        .expect("encode legacy");
        assert!(bg.restore_snapshot(&legacy).is_err());
    }

    #[test]
    fn n_key_actually_renders_the_softnet_view() {
        use crate::framework::background::View;
        use ratatui::{Terminal, backend::TestBackend};

        let mut bg = NetCollectorBg::new();
        let Ok(_) = bg.collect() else { return };
        let Ok(snap) = bg.collect() else { return };
        if !snap.softnet.available {
            return;
        }
        let (tx, _rx) = mpsc::channel();
        let mut v = NetViewBg::new(tx);
        assert_eq!(
            v.handle_key(Some(&snap), key(KeyCode::Char('n'))),
            ModuleAction::Redraw
        );
        let (w, h) = (160u16, 45u16);
        let area = ratatui::layout::Rect::new(0, 0, w, h);
        let mut terminal = Terminal::new(TestBackend::new(w, h)).unwrap();
        terminal
            .draw(|f| {
                v.render(
                    &snap,
                    f,
                    area,
                    crate::framework::RenderCtx::HOST_OWNS_FOOTER,
                )
            })
            .unwrap();
        let buf = terminal.backend().buffer();
        let text = (0..h)
            .map(|y| (0..w).map(|x| buf[(x, y)].symbol()).collect::<String>())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(text.contains("Softnet summary"), "got: {text}");
        assert!(text.contains("Per-CPU"), "table missing: {text}");
    }

    #[test]
    fn tab_cycles_all_three_views_in_both_directions() {
        let (tx, _rx) = mpsc::channel();
        let mut v = NetViewBg::new(tx);
        assert_eq!(v.view.mode, NetViewMode::Overview);
        v.handle_key(None, key(KeyCode::Tab));
        assert_eq!(v.view.mode, NetViewMode::ProtocolStats);
        v.handle_key(None, key(KeyCode::Tab));
        assert_eq!(v.view.mode, NetViewMode::Softnet);
        v.handle_key(None, key(KeyCode::Tab));
        assert_eq!(v.view.mode, NetViewMode::Overview);
        v.handle_key(None, key(KeyCode::BackTab));
        assert_eq!(v.view.mode, NetViewMode::Softnet);
        v.handle_key(None, key(KeyCode::BackTab));
        assert_eq!(v.view.mode, NetViewMode::ProtocolStats);
    }

    #[test]
    fn live_detail_collect_renders_real_qdiscs() {
        use crate::top::net::view::NetViewMode;
        use ratatui::{Terminal, backend::TestBackend};

        let Ok(entries) = std::fs::read_dir("/sys/class/net") else {
            return;
        };
        let Some(dev) = entries
            .flatten()
            .filter_map(|e| e.file_name().to_str().map(str::to_string))
            .find(|n| n != "lo")
        else {
            return;
        };
        let mut bg = NetCollectorBg::new();
        bg.apply_command(Box::new(NetCommand::SetDetailIface(Some(dev.clone()))));
        let Ok(snap) = bg.collect() else { return };
        if snap.qdisc.qdiscs.is_empty() {
            return;
        }
        let mut v = NetViewBg::new(mpsc::channel().0);
        v.view.mode = NetViewMode::InterfaceDetail;
        v.view.detail_iface_name = Some(dev);
        let (w, h) = (160u16, 45u16);
        let area = ratatui::layout::Rect::new(0, 0, w, h);
        let mut terminal = Terminal::new(TestBackend::new(w, h)).unwrap();
        terminal
            .draw(|f| {
                v.render(
                    &snap,
                    f,
                    area,
                    crate::framework::RenderCtx::HOST_OWNS_FOOTER,
                )
            })
            .unwrap();
        let buf = terminal.backend().buffer();
        let text = (0..h)
            .map(|y| (0..w).map(|x| buf[(x, y)].symbol()).collect::<String>())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(text.contains("Qdisc of"), "panel missing: {text}");
        assert!(text.contains("requeues"), "metrics missing: {text}");
        println!(
            "live detail: {} qdisc(s), first kind={}",
            snap.qdisc.qdiscs.len(),
            snap.qdisc.qdiscs[0].kind
        );
    }

    #[test]
    fn detail_command_drives_the_qdisc_dev() {
        let mut bg = NetCollectorBg::new();
        bg.apply_command(Box::new(NetCommand::SetDetailIface(Some(
            "eth0".to_string(),
        ))));
        assert_eq!(bg.inner.qdisc().dev, "eth0");
        bg.apply_command(Box::new(NetCommand::SetDetailIface(None)));
        assert!(bg.inner.qdisc().dev.is_empty());
        assert!(bg.inner.qdisc().qdiscs.is_empty());
    }

    #[test]
    fn n_opens_softnet_and_s_cycles_its_sort() {
        let (tx, _rx) = mpsc::channel();
        let mut v = NetViewBg::new(tx);
        v.handle_key(None, key(KeyCode::Char('n')));
        assert_eq!(v.view.mode, NetViewMode::Softnet);
        let before = v.view.softnet_sort;
        v.handle_key(None, key(KeyCode::Char('s')));
        assert_ne!(v.view.softnet_sort, before);
        assert_eq!(v.view.softnet_sort, before.next());
        v.handle_key(None, key(KeyCode::Esc));
        assert_eq!(v.view.mode, NetViewMode::Overview);
    }
}
