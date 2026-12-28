// Background-collection wiring for the CPU module.
//
// `CpuCollectorBg` runs in the worker thread (owns `CpuCollector`, publishes a
// `Vec<CpuUsage>` snapshot each cycle). `CpuViewBg` runs in the UI thread (owns
// interaction state via `CpuView`). CPU has no collection-affecting commands,
// so no command channel is used.

use std::any::Any;
use std::cell::{Cell, RefCell};
use std::io;
use std::sync::Arc;
use std::sync::mpsc::Sender;
use std::time::{Duration, Instant};

use anyhow::Result;
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::{Frame, layout::Rect};

use crate::collector::psi::{PsiCollector, PsiSummary};
use crate::collector::zero_copy::HeapBufferReader;
use crate::framework::ModuleAction;
use crate::framework::background::{Collector, View};
use crate::framework::encoding::{read_snapshot, write_snapshot};
use crate::top::home::collector::LoadAverage;
use crate::top::home::process_detail::{ProcessDetailAction, ProcessDetailController};

use super::collector::{CpuCollector, CpuUsage};
use super::oncpu::view::{OnCpuListAction, OnCpuListView};
use super::oncpu::{OnCpuService, OnCpuSnapshot};
use super::selection::CpuDirection;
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
    /// Live pinned-thread query result. Never serialized with the snapshot.
    pub oncpu: Option<Arc<OnCpuSnapshot>>,
}

/// Collection-affecting commands emitted by the CPU view.
pub enum CpuCommand {
    OpenOnCpu { cpu_id: usize, generation: u64 },
    CloseOnCpu,
}

/// Worker-side CPU collector.
pub struct CpuCollectorBg {
    inner: CpuCollector,
    psi: PsiCollector,
    loadavg_reader: HeapBufferReader,
    oncpu: OnCpuService,
}

impl CpuCollectorBg {
    pub fn new() -> io::Result<Self> {
        Ok(Self {
            inner: CpuCollector::new()?,
            psi: PsiCollector::new(),
            loadavg_reader: HeapBufferReader::new(256),
            oncpu: OnCpuService::new(),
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
            oncpu: self.oncpu.latest(),
        })
    }

    fn apply_command(&mut self, cmd: Box<dyn Any + Send>) {
        if let Some(cmd) = cmd.downcast_ref::<CpuCommand>() {
            match *cmd {
                CpuCommand::OpenOnCpu { cpu_id, generation } => self.oncpu.open(cpu_id, generation),
                CpuCommand::CloseOnCpu => self.oncpu.close(),
            }
        }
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
                oncpu: None,
            }))
    }
}

/// UI-side CPU view.
pub struct CpuViewBg {
    cmd_tx: Sender<Box<dyn Any + Send>>,
    view: CpuView,
    page: RefCell<CpuPage>,
    next_generation: u64,
    last_detail_tick: Cell<Option<Instant>>,
}

enum CpuPage {
    Overview,
    OnCpu(OnCpuListView),
    ProcessDetail {
        list: OnCpuListView,
        detail: ProcessDetailController,
    },
}

#[derive(Clone, Copy)]
enum PageKind {
    Overview,
    OnCpu,
    ProcessDetail,
}

impl CpuViewBg {
    pub fn with_commands(per_page: Option<usize>, cmd_tx: Sender<Box<dyn Any + Send>>) -> Self {
        Self {
            cmd_tx,
            view: CpuView::new(per_page),
            page: RefCell::new(CpuPage::Overview),
            next_generation: 0,
            last_detail_tick: Cell::new(None),
        }
    }

    fn send_command(&self, command: CpuCommand) {
        let _ = self.cmd_tx.send(Box::new(command));
    }

    fn enter_on_cpu(&mut self, snap: &CpuSnapshot) {
        if snap.replay {
            return;
        }
        let Some(cpu_id) = self.view.selected_cpu(&snap.usages) else {
            return;
        };
        self.next_generation = self.next_generation.wrapping_add(1).max(1);
        let generation = self.next_generation;
        self.send_command(CpuCommand::OpenOnCpu { cpu_id, generation });
        *self.page.borrow_mut() = CpuPage::OnCpu(OnCpuListView::new(cpu_id, generation));
    }

    fn close_on_cpu(&mut self) {
        self.send_command(CpuCommand::CloseOnCpu);
        *self.page.borrow_mut() = CpuPage::Overview;
    }

    fn handle_overview_key(&mut self, snap: Option<&CpuSnapshot>, key: KeyEvent) -> ModuleAction {
        match key.code {
            // L3 — common interaction. Arrows move the CPU cursor through the
            // current layout; PageUp/PageDown still jump whole pages.
            KeyCode::Up | KeyCode::Char('k') => {
                if let Some(s) = snap {
                    self.view.move_cursor(&s.usages, CpuDirection::Up);
                }
                ModuleAction::Redraw
            }
            KeyCode::Down | KeyCode::Char('j') => {
                if let Some(s) = snap {
                    self.view.move_cursor(&s.usages, CpuDirection::Down);
                }
                ModuleAction::Redraw
            }
            KeyCode::Left => {
                if let Some(s) = snap {
                    self.view.move_cursor(&s.usages, CpuDirection::Left);
                }
                ModuleAction::Redraw
            }
            KeyCode::Right => {
                if let Some(s) = snap {
                    self.view.move_cursor(&s.usages, CpuDirection::Right);
                }
                ModuleAction::Redraw
            }
            KeyCode::PageUp => {
                if let Some(s) = snap {
                    self.view.move_page(&s.usages, -1);
                }
                ModuleAction::Redraw
            }
            KeyCode::PageDown => {
                if let Some(s) = snap {
                    self.view.move_page(&s.usages, 1);
                }
                ModuleAction::Redraw
            }
            KeyCode::Char('g') => {
                if let Some(s) = snap {
                    self.view.first_cpu(&s.usages);
                }
                ModuleAction::Redraw
            }
            KeyCode::Char('G') => {
                if let Some(s) = snap {
                    self.view.last_cpu(&s.usages);
                }
                ModuleAction::Redraw
            }
            KeyCode::Enter => {
                if let Some(s) = snap {
                    self.enter_on_cpu(s);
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

    fn handle_oncpu_key(&mut self, snap: Option<&CpuSnapshot>, key: KeyEvent) -> ModuleAction {
        let (action, row) = {
            let mut page = self.page.borrow_mut();
            let CpuPage::OnCpu(list) = &mut *page else {
                return ModuleAction::None;
            };
            let active = active_oncpu(snap, list.cpu_id, list.generation);
            let rows = active.map(|s| s.rows.as_slice()).unwrap_or(&[]);
            let action = list.handle_key(rows, key);
            let row = match action {
                OnCpuListAction::OpenProcess(key) => {
                    active.and_then(|s| s.rows.iter().find(|row| key.matches(row)).cloned())
                }
                _ => None,
            };
            (action, row)
        };

        match action {
            OnCpuListAction::None => ModuleAction::None,
            OnCpuListAction::Redraw => ModuleAction::Redraw,
            OnCpuListAction::Back => {
                self.close_on_cpu();
                ModuleAction::Redraw
            }
            OnCpuListAction::OpenProcess(_) => {
                if let Some(row) = row {
                    let detail = ProcessDetailController::new(
                        row.tgid,
                        row.tgid,
                        &row.user,
                        &row.command,
                        true,
                    );
                    let mut page = self.page.borrow_mut();
                    let old = std::mem::replace(&mut *page, CpuPage::Overview);
                    if let CpuPage::OnCpu(list) = old {
                        *page = CpuPage::ProcessDetail { list, detail };
                        self.last_detail_tick.set(None);
                    }
                }
                ModuleAction::Redraw
            }
        }
    }

    fn handle_detail_key(&mut self, key: KeyEvent) -> ModuleAction {
        let action = {
            let mut page = self.page.borrow_mut();
            match &mut *page {
                CpuPage::ProcessDetail { detail, .. } => detail.handle_key(key),
                _ => ProcessDetailAction::None,
            }
        };
        match action {
            ProcessDetailAction::None => ModuleAction::None,
            ProcessDetailAction::Redraw => ModuleAction::Redraw,
            ProcessDetailAction::Quit => ModuleAction::Quit,
            ProcessDetailAction::Back => {
                let mut page = self.page.borrow_mut();
                let old = std::mem::replace(&mut *page, CpuPage::Overview);
                if let CpuPage::ProcessDetail { list, .. } = old {
                    *page = CpuPage::OnCpu(list);
                }
                ModuleAction::Redraw
            }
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
        ctx: crate::framework::RenderCtx,
    ) {
        let mut page = self.page.borrow_mut();
        match &mut *page {
            CpuPage::Overview => self.view.render(frame, area, snap),
            CpuPage::OnCpu(list) => {
                let active = active_oncpu(Some(snap), list.cpu_id, list.generation);
                list.render(frame, area, snap, active, ctx);
            }
            CpuPage::ProcessDetail { detail, .. } => {
                let now = Instant::now();
                let due = self
                    .last_detail_tick
                    .get()
                    .map(|last| now.duration_since(last) >= Duration::from_millis(500))
                    .unwrap_or(true);
                if due {
                    detail.tick();
                    self.last_detail_tick.set(Some(now));
                }
                detail.render(frame, area, None, ctx);
            }
        }
    }

    fn handle_key(&mut self, snap: Option<&CpuSnapshot>, key: KeyEvent) -> ModuleAction {
        let kind = match &*self.page.borrow() {
            CpuPage::Overview => PageKind::Overview,
            CpuPage::OnCpu(_) => PageKind::OnCpu,
            CpuPage::ProcessDetail { .. } => PageKind::ProcessDetail,
        };
        match kind {
            PageKind::Overview => self.handle_overview_key(snap, key),
            PageKind::OnCpu => self.handle_oncpu_key(snap, key),
            PageKind::ProcessDetail => self.handle_detail_key(key),
        }
    }
}

fn active_oncpu(
    snap: Option<&CpuSnapshot>,
    cpu_id: usize,
    generation: u64,
) -> Option<&OnCpuSnapshot> {
    snap?
        .oncpu
        .as_deref()
        .filter(|oncpu| oncpu.cpu_id == cpu_id && oncpu.generation == generation)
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
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut v = CpuViewBg::with_commands(None, tx);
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
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut v = CpuViewBg::with_commands(None, tx);
        assert_eq!(v.view.mode, CpuViewMode::BarChart);
        v.handle_key(None, key(KeyCode::Char('m')));
        assert_eq!(v.view.mode, CpuViewMode::Table);
        v.handle_key(None, key(KeyCode::Char('M')));
        assert_eq!(v.view.mode, CpuViewMode::BarChart);
    }
}

#[cfg(test)]
mod oncpu_flow_tests {
    use super::*;
    use crate::top::cpu::oncpu::model::OnCpuProcess;
    use std::sync::mpsc::{Receiver, channel};

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    fn cpu_snapshot(replay: bool, oncpu: Option<Arc<OnCpuSnapshot>>) -> CpuSnapshot {
        CpuSnapshot {
            usages: vec![
                CpuUsage {
                    cpu_id: 0,
                    total: 10.0,
                    ..Default::default()
                },
                CpuUsage {
                    cpu_id: 1,
                    total: 20.0,
                    ..Default::default()
                },
            ],
            replay,
            oncpu,
            ..Default::default()
        }
    }

    fn view() -> (CpuViewBg, Receiver<Box<dyn Any + Send>>) {
        let (tx, rx) = channel();
        (CpuViewBg::with_commands(None, tx), rx)
    }

    fn take_command(rx: &Receiver<Box<dyn Any + Send>>) -> CpuCommand {
        let command = rx.try_recv().expect("expected a CPU command");
        *command.downcast::<CpuCommand>().expect("CPU command type")
    }

    fn process_row(tgid: u32) -> OnCpuProcess {
        OnCpuProcess {
            tgid,
            starttime: 123,
            user: "alice".into(),
            command: "worker".into(),
            state: 'R',
            ppid: 7,
            nice: 0,
            running_threads: 1,
            total_threads: 2,
            cpu_pct: 25.0,
        }
    }

    #[test]
    fn enter_opens_the_selected_cpu_and_escape_walks_the_page_stack() {
        let (mut view, rx) = view();
        let snap = cpu_snapshot(false, None);

        view.handle_key(Some(&snap), key(KeyCode::Down));
        view.handle_key(Some(&snap), key(KeyCode::Enter));
        let generation = match take_command(&rx) {
            CpuCommand::OpenOnCpu { cpu_id, generation } => {
                assert_eq!(cpu_id, 1, "Enter must use the cursor-selected CPU");
                generation
            }
            CpuCommand::CloseOnCpu => panic!("expected OpenOnCpu"),
        };

        let active = cpu_snapshot(
            false,
            Some(Arc::new(OnCpuSnapshot {
                cpu_id: 1,
                generation,
                rows: vec![process_row(std::process::id())],
                sampled: true,
                total_pct: Some(25.0),
                tasks_pct: 25.0,
                usr_pct: 20.0,
                sys_pct: 5.0,
                user_pct: 18.0,
                nice_pct: 2.0,
                system_pct: 4.0,
                irq_pct: 0.5,
                softirq_pct: 0.5,
                idle_pct: 75.0,
                iowait_pct: 0.0,
                steal_pct: 0.0,
                error: None,
            })),
        );
        view.handle_key(Some(&active), key(KeyCode::Enter));
        match &*view.page.borrow() {
            CpuPage::ProcessDetail { detail, .. } => {
                assert_eq!(detail.view.pid, std::process::id());
            }
            _ => panic!("expected process detail"),
        }

        view.handle_key(Some(&active), key(KeyCode::Esc));
        assert!(
            rx.try_recv().is_err(),
            "leaving detail must keep the pinned-process query alive"
        );
        assert!(matches!(&*view.page.borrow(), CpuPage::OnCpu(_)));

        view.handle_key(Some(&active), key(KeyCode::Esc));
        assert!(matches!(take_command(&rx), CpuCommand::CloseOnCpu));
        assert!(matches!(&*view.page.borrow(), CpuPage::Overview));
    }

    #[test]
    fn stale_generation_cannot_be_opened_and_replay_does_not_query() {
        let (mut view, rx) = view();
        let snap = cpu_snapshot(false, None);
        view.handle_key(Some(&snap), key(KeyCode::Enter));
        let generation = match take_command(&rx) {
            CpuCommand::OpenOnCpu { generation, .. } => generation,
            CpuCommand::CloseOnCpu => panic!("expected OpenOnCpu"),
        };

        let stale = cpu_snapshot(
            false,
            Some(Arc::new(OnCpuSnapshot {
                cpu_id: 0,
                generation: generation + 1,
                rows: vec![process_row(std::process::id())],
                sampled: true,
                total_pct: Some(25.0),
                tasks_pct: 25.0,
                usr_pct: 20.0,
                sys_pct: 5.0,
                user_pct: 18.0,
                nice_pct: 2.0,
                system_pct: 4.0,
                irq_pct: 0.5,
                softirq_pct: 0.5,
                idle_pct: 75.0,
                iowait_pct: 0.0,
                steal_pct: 0.0,
                error: None,
            })),
        );
        view.handle_key(Some(&stale), key(KeyCode::Enter));
        assert!(
            matches!(&*view.page.borrow(), CpuPage::OnCpu(_)),
            "a snapshot for another generation must not open detail"
        );
        view.handle_key(Some(&stale), key(KeyCode::Esc));
        assert!(matches!(take_command(&rx), CpuCommand::CloseOnCpu));

        let replay = cpu_snapshot(true, None);
        view.handle_key(Some(&replay), key(KeyCode::Enter));
        assert!(rx.try_recv().is_err());
        assert!(matches!(&*view.page.borrow(), CpuPage::Overview));
    }
}

#[cfg(test)]
mod oncpu_render_tests {
    use super::*;
    use crate::top::cpu::oncpu::model::OnCpuProcess;
    use ratatui::{Terminal, backend::TestBackend};
    use std::sync::mpsc::channel;

    #[test]
    fn runtime_list_and_process_detail_render_through_the_cpu_module() {
        let (tx, _rx) = channel();
        let mut view = CpuViewBg::with_commands(None, tx);
        let snapshot = CpuSnapshot {
            usages: vec![CpuUsage {
                cpu_id: 0,
                total: 12.5,
                ..Default::default()
            }],
            ..Default::default()
        };
        view.handle_key(
            Some(&snapshot),
            KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
        );
        let generation = 1;

        let active = CpuSnapshot {
            usages: snapshot.usages.clone(),
            oncpu: Some(Arc::new(OnCpuSnapshot {
                cpu_id: 0,
                generation,
                rows: vec![OnCpuProcess {
                    tgid: std::process::id(),
                    starttime: 1,
                    user: "tester".into(),
                    command: "cpu-worker".into(),
                    state: 'R',
                    ppid: 7,
                    nice: 0,
                    running_threads: 1,
                    total_threads: 2,
                    cpu_pct: 25.0,
                }],
                sampled: true,
                total_pct: Some(25.0),
                tasks_pct: 25.0,
                usr_pct: 20.0,
                sys_pct: 5.0,
                user_pct: 18.0,
                nice_pct: 2.0,
                system_pct: 4.0,
                irq_pct: 0.5,
                softirq_pct: 0.5,
                idle_pct: 75.0,
                iowait_pct: 0.0,
                steal_pct: 0.0,
                error: None,
            })),
            ..Default::default()
        };

        let mut terminal = Terminal::new(TestBackend::new(120, 34)).unwrap();
        terminal
            .draw(|frame| {
                view.render(
                    &active,
                    frame,
                    Rect::new(0, 0, 120, 34),
                    crate::framework::RenderCtx::HOST_OWNS_FOOTER,
                )
            })
            .unwrap();
        let list_text = buffer_text(terminal.backend().buffer(), 120, 34);
        assert!(list_text.contains("cpu-worker"), "{list_text}");
        assert!(list_text.contains("PPID"), "{list_text}");
        assert!(list_text.contains("CPU%"), "{list_text}");
        assert!(list_text.contains("25.00"), "{list_text}");
        assert!(list_text.contains("user 18.00%"), "{list_text}");
        assert!(!list_text.contains("AFFINITY"), "{list_text}");
        assert!(
            !list_text.contains("Enter: detail"),
            "module footer must be suppressed when the shell owns it: {list_text}"
        );

        view.handle_key(
            Some(&active),
            KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
        );
        terminal
            .draw(|frame| {
                view.render(
                    &active,
                    frame,
                    Rect::new(0, 0, 120, 34),
                    crate::framework::RenderCtx::HOST_OWNS_FOOTER,
                )
            })
            .unwrap();
        let detail_text = buffer_text(terminal.backend().buffer(), 120, 34);
        assert!(detail_text.contains("Process Detail"), "{detail_text}");
        assert!(detail_text.contains("cpu-worker"), "{detail_text}");
        assert!(
            !detail_text.contains("h:Help"),
            "a host-owned footer must not be painted again by the nested detail page: {detail_text}"
        );

        terminal
            .draw(|frame| {
                view.render(
                    &active,
                    frame,
                    Rect::new(0, 0, 120, 34),
                    crate::framework::RenderCtx::VIEW_OWNS_FOOTER,
                )
            })
            .unwrap();
        let owned_text = buffer_text(terminal.backend().buffer(), 120, 34);
        assert_eq!(
            owned_text.matches("h:Help").count(),
            1,
            "when the view owns the footer it must paint exactly one: {owned_text}"
        );
    }

    fn buffer_text(buffer: &ratatui::buffer::Buffer, w: u16, h: u16) -> String {
        (0..h)
            .map(|y| (0..w).map(|x| buffer[(x, y)].symbol()).collect::<String>())
            .collect::<Vec<_>>()
            .join("\n")
    }
}
