// Background-collection wiring for the VMM module.
//
// `VmmCollectorBg` owns `VmmCollector` and publishes a `VmmSnapshot` (vm_stats
// + debug files for the currently detailed pid). Detail pid is driven by
// `VmmCommand` from the view. Note: the view's render already takes data
// slices (not &collector), so view.rs needs no change.

use std::any::Any;
use std::collections::HashMap;
use std::sync::mpsc::Sender;

use anyhow::Result;
use crossterm::event::{KeyCode, KeyEvent};
use ratatui::{Frame, layout::Rect};

use crate::framework::ModuleAction;
use crate::framework::background::{Collector, View};

use super::collector::{DebugFileInfo, Pid, VmStats, VmmCollector};
use super::view::{THREAD_PANEL_MAX_ROWS, VmmView, VmmViewMode};

/// Tag byte marking the compact VMM payload.
const VMM_PAYLOAD_V2_TAG: u8 = 0x5A;

/// Compact VMM payload (v2).
///
/// The v1 layout repeated every debug-file name as a `String` for every VM
/// on every tick — ~102 names per VM, per tick — even though the name set is
/// identical for all VMs and effectively constant across ticks. Here names
/// are interned once per snapshot and each VM stores only
/// `(name index, current, delta, rate)`.
#[derive(serde::Serialize, serde::Deserialize)]
struct VmmPayloadV2 {
    vm_stats: Vec<VmStats>,
    /// Debug-file names shared by every VM, referenced by index.
    names: Vec<String>,
    /// Per VM: `(name index, current, delta, rate)`.
    files: Vec<(Pid, Vec<(u32, u64, u64, f64)>)>,
}

/// VMM snapshot: VM stats + debug files for **every** VM.
///
/// Keyed by pid rather than holding a single VM's files, so a recording
/// captures all of them and replay can show any VM's detail view.
pub struct VmmSnapshot {
    pub vm_stats: Vec<VmStats>,
    pub debug_files: HashMap<Pid, Vec<DebugFileInfo>>,
}

/// Commands from the view that affect collection.
pub enum VmmCommand {
    EnterDetail(Pid),
    ExitDetail,
}

/// Worker-side VMM collector.
pub struct VmmCollectorBg {
    inner: VmmCollector,
    detail_pid: Option<Pid>,
}

impl VmmCollectorBg {
    pub fn new(tick: u64) -> Self {
        Self {
            inner: VmmCollector::new(tick),
            detail_pid: None,
        }
    }
}

impl Collector for VmmCollectorBg {
    type Snapshot = VmmSnapshot;

    fn name(&self) -> &str {
        "VMM"
    }

    fn collect(&mut self) -> Result<VmmSnapshot> {
        self.inner.collect()?;
        // Collect for every VM, not just the detailed one: the daemon has no
        // UI to pick a VM, so gating on `detail_pid` meant recorded .dat files
        // never contained debug files at all.
        let debug_files = self.inner.collect_all_debug_files();
        Ok(VmmSnapshot {
            vm_stats: self.inner.vm_stats.clone(),
            debug_files,
        })
    }

    fn apply_command(&mut self, cmd: Box<dyn Any + Send>) {
        if let Some(c) = cmd.downcast_ref::<VmmCommand>() {
            match c {
                VmmCommand::EnterDetail(pid) => self.detail_pid = Some(*pid),
                VmmCommand::ExitDetail => self.detail_pid = None,
            }
        }
    }

    fn snapshot_bytes(&self, snap: &VmmSnapshot) -> Option<Vec<u8>> {
        let mut names: Vec<String> = Vec::new();
        let mut index: HashMap<String, u32> = HashMap::new();
        let mut files = Vec::with_capacity(snap.debug_files.len());

        for (pid, infos) in &snap.debug_files {
            let mut entries = Vec::with_capacity(infos.len());
            for f in infos {
                let name_idx = match index.get(&f.name) {
                    Some(&i) => i,
                    None => {
                        let i = names.len() as u32;
                        names.push(f.name.clone());
                        index.insert(f.name.clone(), i);
                        i
                    }
                };
                entries.push((name_idx, f.current_value, f.delta_value, f.rate));
            }
            files.push((*pid, entries));
        }

        let payload = VmmPayloadV2 {
            vm_stats: snap.vm_stats.clone(),
            names,
            files,
        };

        let body = bincode::serialize(&payload).ok()?;
        let mut out = Vec::with_capacity(body.len() + 1);
        out.push(VMM_PAYLOAD_V2_TAG);
        out.extend_from_slice(&body);
        Some(out)
    }

    fn restore_snapshot(&self, data: &[u8]) -> Result<Option<VmmSnapshot>> {
        // Newest first: compact interned payload, tagged so it can never be
        // mistaken for one of the layouts below.
        if data.first() == Some(&VMM_PAYLOAD_V2_TAG)
            && let Ok(p) = bincode::deserialize::<VmmPayloadV2>(&data[1..])
        {
            let mut debug_files = HashMap::with_capacity(p.files.len());
            for (pid, entries) in p.files {
                let infos = entries
                    .into_iter()
                    .filter_map(|(i, cur, delta, rate)| {
                        p.names.get(i as usize).map(|name| DebugFileInfo {
                            name: name.clone(),
                            current_value: cur,
                            delta_value: delta,
                            rate,
                        })
                    })
                    .collect();
                debug_files.insert(pid, infos);
            }
            return Ok(Some(VmmSnapshot {
                vm_stats: p.vm_stats,
                debug_files,
            }));
        }

        // Current format — carries the per-VM debug files.
        if let Ok((vm_stats, debug_files)) =
            bincode::deserialize::<(Vec<VmStats>, HashMap<Pid, Vec<DebugFileInfo>>)>(data)
        {
            return Ok(Some(VmmSnapshot {
                vm_stats,
                debug_files,
            }));
        }

        // Legacy format: stats only, so detail views show no debug files.
        let vm_stats: Vec<VmStats> = bincode::deserialize(data)?;
        Ok(Some(VmmSnapshot {
            vm_stats,
            debug_files: HashMap::new(),
        }))
    }
}

/// UI-side VMM view.
pub struct VmmViewBg {
    cmd_tx: Sender<Box<dyn Any + Send>>,
    view: VmmView,
}

impl VmmViewBg {
    pub fn new(cmd_tx: Sender<Box<dyn Any + Send>>) -> Self {
        Self {
            cmd_tx,
            view: VmmView::new(),
        }
    }
    /// The VM currently shown in the detail view, if it is still present.
    fn detail_vm<'a>(&self, snap: Option<&'a VmmSnapshot>) -> Option<&'a VmStats> {
        let pid = self.view.detail_pid?;
        snap?.vm_stats.iter().find(|v| v.pid == pid)
    }

    /// Scroll whichever detail panel owns the scroll keys (`v` toggles which
    /// one that is), clamped so the view cannot run past the end of the list.
    fn scroll_detail(&mut self, snap: Option<&VmmSnapshot>, delta: i64) {
        if self.view.vcpu_focus {
            let len = self
                .detail_vm(snap)
                .map(|v| v.vcpu_threads.len() + v.other_threads.len())
                .unwrap_or(0);
            let max = len.saturating_sub(THREAD_PANEL_MAX_ROWS) as i64;
            let cur = self.view.vcpu_scroll as i64;
            self.view.vcpu_scroll = (cur + delta).clamp(0, max.max(0)) as usize;
        } else {
            let len = snap
                .and_then(|s| self.view.detail_pid.and_then(|p| s.debug_files.get(&p)))
                .map(|f| f.len())
                .unwrap_or(0);
            let max = len.saturating_sub(1) as i64;
            let cur = self.view.detail_scroll as i64;
            self.view.detail_scroll = (cur + delta).clamp(0, max.max(0)) as usize;
        }
    }
}

impl View for VmmViewBg {
    type Snapshot = VmmSnapshot;

    fn render(
        &self,
        snap: &VmmSnapshot,
        frame: &mut Frame,
        area: Rect,
        _ctx: crate::framework::RenderCtx,
    ) {
        // The snapshot carries every VM's files; render the detailed one.
        let files = self
            .view
            .detail_pid
            .and_then(|pid| snap.debug_files.get(&pid))
            .map(Vec::as_slice)
            .unwrap_or(&[]);
        self.view.render(frame, area, &snap.vm_stats, files);
    }

    fn handle_key(&mut self, snap: Option<&VmmSnapshot>, key: KeyEvent) -> ModuleAction {
        match self.view.mode {
            VmmViewMode::VmList => match key.code {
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
                KeyCode::Up | KeyCode::Char('k') => {
                    if self.view.selected_index > 0 {
                        self.view.selected_index -= 1;
                    }
                    ModuleAction::Redraw
                }
                KeyCode::Down | KeyCode::Char('j') => {
                    if let Some(s) = snap
                        && !s.vm_stats.is_empty()
                    {
                        self.view.selected_index =
                            (self.view.selected_index + 1).min(s.vm_stats.len() - 1);
                    }
                    ModuleAction::Redraw
                }
                // `g`/`G` replace Home/End, which replay now owns for time
                // navigation (they are always live, see doc/zh/keybindings.md).
                KeyCode::Char('g') => {
                    self.view.selected_index = 0;
                    ModuleAction::Redraw
                }
                KeyCode::Char('G') => {
                    if let Some(s) = snap
                        && !s.vm_stats.is_empty()
                    {
                        self.view.selected_index = s.vm_stats.len() - 1;
                    }
                    ModuleAction::Redraw
                }
                // Tab enters the detail view of the selected VM — the module
                // owns Tab whenever it is the only module open.
                KeyCode::Enter | KeyCode::Tab => {
                    if let Some(s) = snap
                        && let Some(vm) = s.vm_stats.get(self.view.selected_index)
                    {
                        self.view.detail_pid = Some(vm.pid);
                        self.view.mode = VmmViewMode::VmDetail;
                        self.view.detail_scroll = 0;
                        self.view.vcpu_scroll = 0;
                        self.view.vcpu_focus = false;
                        let _ = self.cmd_tx.send(Box::new(VmmCommand::EnterDetail(vm.pid)));
                    }
                    ModuleAction::Redraw
                }
                _ => ModuleAction::None,
            },
            VmmViewMode::VmDetail => match key.code {
                // Help is the innermost overlay: `Esc` closes it instead of
                // bubbling up to the runner / popping the detail view.
                KeyCode::Esc | KeyCode::Backspace if self.view.show_help => {
                    self.view.show_help = false;
                    ModuleAction::Redraw
                }
                KeyCode::Char('h') | KeyCode::Char('H') | KeyCode::Char('?') => {
                    self.view.show_help = !self.view.show_help;
                    ModuleAction::Redraw
                }
                // Switch the bottom table between the BPF exit-reason
                // breakdown and the debugfs counters.
                KeyCode::Char('e') | KeyCode::Char('E') => {
                    self.view.toggle_detail_table();
                    ModuleAction::Redraw
                }
                // Esc / Backspace / Tab pop one level; `q` is owned by the runner.
                KeyCode::Esc | KeyCode::Backspace | KeyCode::Tab | KeyCode::BackTab => {
                    self.view.mode = VmmViewMode::VmList;
                    self.view.detail_pid = None;
                    let _ = self.cmd_tx.send(Box::new(VmmCommand::ExitDetail));
                    ModuleAction::BackToHome
                }
                // `v` hands the scroll keys to the other panel.
                KeyCode::Char('v') => {
                    self.view.vcpu_focus = !self.view.vcpu_focus;
                    ModuleAction::Redraw
                }
                KeyCode::Down | KeyCode::Char('j') => {
                    self.scroll_detail(snap, 1);
                    ModuleAction::Redraw
                }
                KeyCode::Up | KeyCode::Char('k') => {
                    self.scroll_detail(snap, -1);
                    ModuleAction::Redraw
                }
                KeyCode::PageDown | KeyCode::Char('d') => {
                    self.scroll_detail(snap, 10);
                    ModuleAction::Redraw
                }
                KeyCode::PageUp | KeyCode::Char('u') => {
                    self.scroll_detail(snap, -10);
                    ModuleAction::Redraw
                }
                KeyCode::Char('g') => {
                    self.scroll_detail(snap, i64::MIN / 4);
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

    /// Names must be interned (no per-VM/per-tick repetition) and every
    /// counter must survive, so replay shows the same file list as the live
    /// top view (including the ones that are currently zero).
    #[test]
    fn v2_interns_names_and_keeps_all_counters() {
        let mut debug_files = HashMap::new();
        debug_files.insert(
            Pid::from(42u32),
            vec![
                DebugFileInfo {
                    name: "exits".into(),
                    current_value: 100,
                    delta_value: 5,
                    rate: 1.0,
                },
                DebugFileInfo {
                    name: "mmio_exits".into(),
                    current_value: 0,
                    delta_value: 0,
                    rate: 0.0,
                },
            ],
        );

        let snap = VmmSnapshot {
            vm_stats: Vec::new(),
            debug_files,
        };

        let collector = VmmCollectorBg::new(1000);
        let bytes = collector.snapshot_bytes(&snap).expect("encode v2");
        assert_eq!(bytes.first(), Some(&VMM_PAYLOAD_V2_TAG));

        let restored = collector
            .restore_snapshot(&bytes)
            .ok()
            .flatten()
            .expect("decode v2");

        let files = &restored.debug_files[&Pid::from(42u32)];
        assert_eq!(files.len(), 2, "zero counters must survive too");
        assert_eq!(files[0].name, "exits");
        assert_eq!(files[1].name, "mmio_exits");
        assert_eq!(files[1].current_value, 0);
        assert_eq!(files[0].current_value, 100);
        assert_eq!(files[0].delta_value, 5);
        assert!((files[0].rate - 1.0).abs() < f64::EPSILON);
    }

    /// The v1 layout (a bare tuple, no tag byte) must still load.
    #[test]
    fn dense_payload_still_restores() {
        let mut debug_files: HashMap<Pid, Vec<DebugFileInfo>> = HashMap::new();
        debug_files.insert(
            Pid::from(7u32),
            vec![DebugFileInfo {
                name: "exits".into(),
                current_value: 9,
                delta_value: 1,
                rate: 0.5,
            }],
        );
        let dense = bincode::serialize(&(Vec::<VmStats>::new(), debug_files)).expect("encode v1");

        let collector = VmmCollectorBg::new(1000);
        let restored = collector
            .restore_snapshot(&dense)
            .ok()
            .flatten()
            .expect("decode v1");
        assert_eq!(restored.debug_files[&Pid::from(7u32)][0].name, "exits");
    }
}
