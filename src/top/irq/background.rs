// Background-collection wiring for the IRQ module.
//
// `IrqCollectorBg` owns both `IrqCollector` and `SoftIrqCollector` (gathers both
// each tick) and publishes an `IrqSnapshot`. The 's' toggle is pure view state;
// sort cycling and cpu filter are driven by commands.

use std::any::Any;
use std::cmp::Ordering;
use std::collections::HashMap;
use std::sync::mpsc::Sender;

use anyhow::Result;
use crossterm::event::{KeyCode, KeyEvent};
use ratatui::{Frame, layout::Rect};

use crate::collector::sysfs::parse_cpu_set;
use crate::framework::ModuleAction;
use crate::framework::background::{Collector, View};
use crate::framework::encoding::{decode_sparse, encode_sparse};

use super::collector::{IrqCollector, IrqData, IrqSnapshot, SoftIrqCollector, SoftIrqData};
use super::stats::{IrqStats, SoftIrqStats};
use super::view::{IrqSortBy, IrqView, SoftIrqSortBy, SoftIrqView, format_cpu_list_public};

/// Compare IRQ ids numerically when both are decimal (so "10" follows "9",
/// not "1"), with non-numeric ids (e.g. "NMI", "LOC") after all numbers in
/// lexical order. Used both for the `Irq` sort and as every sort's tie-break,
/// so a tick that rebuilds `deltas` from a fresh HashMap cannot shuffle rows.
fn cmp_irq_id(a: &str, b: &str) -> Ordering {
    match (a.parse::<u64>(), b.parse::<u64>()) {
        (Ok(x), Ok(y)) => x.cmp(&y),
        (Ok(_), Err(_)) => Ordering::Less,
        (Err(_), Ok(_)) => Ordering::Greater,
        (Err(_), Err(_)) => a.cmp(b),
    }
}

/// Tag byte marking the compact sparse payload.
///
/// The three on-disk layouts (v3 sparse, dense, legacy) are bare bincode
/// blobs with no self-describing header, so they would otherwise be told
/// apart by trial deserialization. The tag removes the guesswork.
const IRQ_PAYLOAD_V3_TAG: u8 = 0xA5;

/// Compact IRQ payload (v3).
///
/// Compared with the dense layout this interns every IRQ name once per
/// snapshot and stores each per-CPU vector sparsely. On a 768-core host an
/// IRQ is affine to a handful of CPUs, so the dense `Vec<u64>` spends ~6 KB
/// per IRQ per tick recording a few meaningful numbers; the sparse form
/// needs a few bytes instead.
#[derive(serde::Serialize, serde::Deserialize)]
struct IrqPayloadV3 {
    /// Logical length of every sparse vector (CPU count).
    n_cpu: u32,
    /// IRQ names, referenced by index.
    names: Vec<String>,
    entries: Vec<IrqEntryV3>,
    /// (name index, total delta) in display order.
    deltas: Vec<(u32, u64)>,
    /// (name index, affinity)
    affinity: Vec<(u32, String)>,
    effective_affinity: Vec<(u32, String)>,
    /// SoftIRQ names, referenced by index from `soft_entries`.
    soft_names: Vec<String>,
    soft_entries: Vec<SoftIrqEntryV3>,
    /// (name index, total delta) in display order.
    soft_deltas: Vec<(u32, u64)>,
}

#[derive(serde::Serialize, serde::Deserialize)]
struct IrqEntryV3 {
    /// Index into [`IrqPayloadV3::names`].
    name_idx: u32,
    /// Sparse-encoded cumulative per-CPU counts.
    counts: Vec<u8>,
    /// Sparse-encoded per-CPU deltas.
    deltas: Vec<u8>,
}

#[derive(serde::Serialize, serde::Deserialize)]
struct SoftIrqEntryV3 {
    /// Index into [`IrqPayloadV3::soft_names`].
    name_idx: u32,
    counts: Vec<u8>,
    deltas: Vec<u8>,
}

/// Commands from the view that affect collection.
pub enum IrqCommand {
    SetIrqSort(IrqSortBy),
    SetSoftIrqSort(SoftIrqSortBy),
    SetCpuFilter(Option<Vec<usize>>),
}

/// Worker-side IRQ collector (owns both IRQ and SoftIRQ collectors).
pub struct IrqCollectorBg {
    irq: IrqCollector,
    softirq: SoftIrqCollector,
    irq_sort_by: IrqSortBy,
    softirq_sort_by: SoftIrqSortBy,
}

impl IrqCollectorBg {
    pub fn new(cpu_filter: Option<Vec<usize>>) -> Self {
        Self {
            irq: IrqCollector::new(cpu_filter.clone()),
            softirq: SoftIrqCollector::new(cpu_filter),
            irq_sort_by: IrqSortBy::Delta,
            softirq_sort_by: SoftIrqSortBy::Delta,
        }
    }

    fn sort_irq(&mut self) {
        let default_str = "N/A";
        match self.irq_sort_by {
            // `deltas` is rebuilt from a fresh HashMap every tick, so equal
            // keys would otherwise appear in a random order on each refresh.
            // Every comparator ends with a deterministic tie-break on the IRQ
            // id; live delta values still decide the primary order.
            IrqSortBy::Irq => self.irq.deltas.sort_by(|a, b| cmp_irq_id(&a.0, &b.0)),
            IrqSortBy::Delta => self
                .irq
                .deltas
                .sort_by(|a, b| b.1.cmp(&a.1).then_with(|| cmp_irq_id(&a.0, &b.0))),
            IrqSortBy::Affinity => self.irq.deltas.sort_by(|a, b| {
                let a_aff = self
                    .irq
                    .affinity_map
                    .get(&a.0)
                    .map(|s| s.as_str())
                    .unwrap_or(default_str);
                let b_aff = self
                    .irq
                    .affinity_map
                    .get(&b.0)
                    .map(|s| s.as_str())
                    .unwrap_or(default_str);
                a_aff.cmp(b_aff).then_with(|| cmp_irq_id(&a.0, &b.0))
            }),
            IrqSortBy::EffectiveAffinity => self.irq.deltas.sort_by(|a, b| {
                let a_aff = self
                    .irq
                    .effective_affinity_map
                    .get(&a.0)
                    .map(|s| s.as_str())
                    .unwrap_or(default_str);
                let b_aff = self
                    .irq
                    .effective_affinity_map
                    .get(&b.0)
                    .map(|s| s.as_str())
                    .unwrap_or(default_str);
                a_aff.cmp(b_aff).then_with(|| cmp_irq_id(&a.0, &b.0))
            }),
            IrqSortBy::Device => self.irq.deltas.sort_by(|a, b| {
                let a_dev = self
                    .irq
                    .irq_data
                    .get(&a.0)
                    .map(|s| s.name.as_str())
                    .unwrap_or(default_str);
                let b_dev = self
                    .irq
                    .irq_data
                    .get(&b.0)
                    .map(|s| s.name.as_str())
                    .unwrap_or(default_str);
                a_dev.cmp(b_dev).then_with(|| cmp_irq_id(&a.0, &b.0))
            }),
        }
    }

    fn sort_softirq(&mut self) {
        match self.softirq_sort_by {
            SoftIrqSortBy::Name => self.softirq.deltas.sort_by(|a, b| a.0.cmp(&b.0)),
            SoftIrqSortBy::Delta => self
                .softirq
                .deltas
                .sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0))),
        }
    }

    fn build_snapshot(&self) -> IrqSnapshot {
        IrqSnapshot {
            irq: IrqData {
                deltas: self.irq.deltas.clone(),
                per_cpu_deltas: self.irq.per_cpu_deltas.clone(),
                affinity_map: self.irq.affinity_map.clone(),
                effective_affinity_map: self.irq.effective_affinity_map.clone(),
                irq_data: self.irq.irq_data.clone(),
            },
            softirq: SoftIrqData {
                deltas: self.softirq.deltas.clone(),
                per_cpu_deltas: self.softirq.per_cpu_deltas.clone(),
                softirq_data: self.softirq.softirq_data.clone(),
            },
        }
    }

    /// Intern `name`, returning its index in `names`.
    fn intern(name: &str, names: &mut Vec<String>, index: &mut HashMap<String, u32>) -> u32 {
        if let Some(&i) = index.get(name) {
            return i;
        }
        let i = names.len() as u32;
        names.push(name.to_string());
        index.insert(name.to_string(), i);
        i
    }

    /// Rebuild a snapshot from the compact payload; `None` if malformed.
    fn from_v3(p: IrqPayloadV3) -> Option<IrqSnapshot> {
        let n_cpu = p.n_cpu as usize;
        let sparse = |bytes: &[u8]| {
            let mut cur = 0usize;
            decode_sparse(bytes, &mut cur, n_cpu)
        };

        let mut irq_data = HashMap::with_capacity(p.entries.len());
        let mut per_cpu_deltas = HashMap::with_capacity(p.entries.len());
        for e in &p.entries {
            let name = p.names.get(e.name_idx as usize)?.clone();
            let counts = sparse(&e.counts)?;
            let deltas = sparse(&e.deltas)?;
            irq_data.insert(
                name.clone(),
                IrqStats {
                    counts,
                    name: name.clone(),
                },
            );
            per_cpu_deltas.insert(name, deltas);
        }

        let deltas = p
            .deltas
            .iter()
            .map(|(i, d)| Some((p.names.get(*i as usize)?.clone(), *d)))
            .collect::<Option<Vec<_>>>()?;

        let affinity_map = p
            .affinity
            .iter()
            .map(|(i, a)| Some((p.names.get(*i as usize)?.clone(), a.clone())))
            .collect::<Option<HashMap<_, _>>>()?;

        let effective_affinity_map = p
            .effective_affinity
            .iter()
            .map(|(i, a)| Some((p.names.get(*i as usize)?.clone(), a.clone())))
            .collect::<Option<HashMap<_, _>>>()?;

        let mut softirq_data = HashMap::with_capacity(p.soft_entries.len());
        let mut s_per_cpu_deltas = HashMap::with_capacity(p.soft_entries.len());
        for e in &p.soft_entries {
            let name = p.soft_names.get(e.name_idx as usize)?.clone();
            let counts = sparse(&e.counts)?;
            let deltas = sparse(&e.deltas)?;
            softirq_data.insert(name.clone(), SoftIrqStats { counts });
            s_per_cpu_deltas.insert(name, deltas);
        }

        let s_deltas = p
            .soft_deltas
            .iter()
            .map(|(i, d)| Some((p.soft_names.get(*i as usize)?.clone(), *d)))
            .collect::<Option<Vec<_>>>()?;

        Some(IrqSnapshot {
            irq: IrqData {
                deltas,
                per_cpu_deltas,
                affinity_map,
                effective_affinity_map,
                irq_data,
            },
            softirq: SoftIrqData {
                deltas: s_deltas,
                per_cpu_deltas: s_per_cpu_deltas,
                softirq_data,
            },
        })
    }
}

impl Collector for IrqCollectorBg {
    type Snapshot = IrqSnapshot;

    fn name(&self) -> &str {
        "IRQ"
    }

    fn collect(&mut self) -> Result<IrqSnapshot> {
        self.irq.collect()?;
        self.softirq.collect()?;
        self.sort_irq();
        self.sort_softirq();
        Ok(self.build_snapshot())
    }

    fn apply_command(&mut self, cmd: Box<dyn Any + Send>) {
        if let Some(c) = cmd.downcast_ref::<IrqCommand>() {
            match c {
                IrqCommand::SetIrqSort(s) => {
                    self.irq_sort_by = *s;
                    self.sort_irq();
                }
                IrqCommand::SetSoftIrqSort(s) => {
                    self.softirq_sort_by = *s;
                    self.sort_softirq();
                }
                IrqCommand::SetCpuFilter(f) => {
                    self.irq.cpu_filter = f.clone();
                    self.softirq.cpu_filter = f.clone();
                }
            }
        }
    }

    fn snapshot_bytes(&self, snap: &IrqSnapshot) -> Option<Vec<u8>> {
        // The per-IRQ stats maps travel with the snapshot: both detail views
        // look up `irq_data` / `softirq_data` first and return early when the
        // entry is missing, so dropping them here used to leave IRQ detail
        // (per-CPU heatmap + per-CPU table) completely blank during replay.
        //
        // They are carried in the compact v3 layout, which interns names and
        // stores the per-CPU vectors sparsely.
        let mut names: Vec<String> = Vec::with_capacity(snap.irq.irq_data.len());
        let mut index: HashMap<String, u32> = HashMap::new();

        let n_cpu = snap
            .irq
            .irq_data
            .values()
            .next()
            .map(|s| s.counts.len())
            .unwrap_or(0) as u32;

        let mut entries = Vec::with_capacity(snap.irq.irq_data.len());
        for (name, stats) in &snap.irq.irq_data {
            let name_idx = Self::intern(name, &mut names, &mut index);
            let empty: &[u64] = &[];
            let deltas = snap
                .irq
                .per_cpu_deltas
                .get(name)
                .map(|v| v.as_slice())
                .unwrap_or(empty);
            entries.push(IrqEntryV3 {
                name_idx,
                counts: encode_sparse(&stats.counts),
                deltas: encode_sparse(deltas),
            });
        }

        let deltas = snap
            .irq
            .deltas
            .iter()
            .map(|(n, d)| (Self::intern(n, &mut names, &mut index), *d))
            .collect();

        let affinity = snap
            .irq
            .affinity_map
            .iter()
            .map(|(n, a)| (Self::intern(n, &mut names, &mut index), a.clone()))
            .collect();

        let effective_affinity = snap
            .irq
            .effective_affinity_map
            .iter()
            .map(|(n, a)| (Self::intern(n, &mut names, &mut index), a.clone()))
            .collect();

        let mut soft_names: Vec<String> = Vec::with_capacity(snap.softirq.softirq_data.len());
        let mut soft_index: HashMap<String, u32> = HashMap::new();

        let mut soft_entries = Vec::with_capacity(snap.softirq.softirq_data.len());
        for (name, stats) in &snap.softirq.softirq_data {
            let name_idx = Self::intern(name, &mut soft_names, &mut soft_index);
            let empty: &[u64] = &[];
            let deltas = snap
                .softirq
                .per_cpu_deltas
                .get(name)
                .map(|v| v.as_slice())
                .unwrap_or(empty);
            soft_entries.push(SoftIrqEntryV3 {
                name_idx,
                counts: encode_sparse(&stats.counts),
                deltas: encode_sparse(deltas),
            });
        }

        let soft_deltas = snap
            .softirq
            .deltas
            .iter()
            .map(|(n, d)| (Self::intern(n, &mut soft_names, &mut soft_index), *d))
            .collect();

        let payload = IrqPayloadV3 {
            n_cpu,
            names,
            entries,
            deltas,
            affinity,
            effective_affinity,
            soft_names,
            soft_entries,
            soft_deltas,
        };

        let body = bincode::serialize(&payload).ok()?;
        let mut out = Vec::with_capacity(body.len() + 1);
        out.push(IRQ_PAYLOAD_V3_TAG);
        out.extend_from_slice(&body);
        Some(out)
    }

    fn restore_snapshot(&self, data: &[u8]) -> Result<Option<IrqSnapshot>> {
        // Newest first: the compact sparse payload, tagged so it can never be
        // mistaken for one of the dense layouts below.
        if data.first() == Some(&IRQ_PAYLOAD_V3_TAG)
            && let Some(snap) = bincode::deserialize::<IrqPayloadV3>(&data[1..])
                .ok()
                .and_then(Self::from_v3)
        {
            return Ok(Some(snap));
        }

        // Current format — carries the stats maps the detail views need.
        type FullPayload = (
            Vec<(String, u64)>,
            HashMap<String, Vec<u64>>,
            HashMap<String, String>,
            HashMap<String, String>,
            HashMap<String, IrqStats>,
            Vec<(String, u64)>,
            HashMap<String, Vec<u64>>,
            HashMap<String, SoftIrqStats>,
        );

        if let Ok((
            deltas,
            per_cpu_deltas,
            affinity_map,
            effective_affinity_map,
            irq_data,
            s_deltas,
            s_per_cpu_deltas,
            s_softirq_data,
        )) = bincode::deserialize::<FullPayload>(data)
        {
            return Ok(Some(IrqSnapshot {
                irq: IrqData {
                    deltas,
                    per_cpu_deltas,
                    affinity_map,
                    effective_affinity_map,
                    irq_data,
                },
                softirq: SoftIrqData {
                    deltas: s_deltas,
                    per_cpu_deltas: s_per_cpu_deltas,
                    softirq_data: s_softirq_data,
                },
            }));
        }

        // Legacy format (stats maps absent) — detail views stay unavailable
        // for those recordings, but the list views still replay.
        type LegacyPayload = (
            Vec<(String, u64)>,
            HashMap<String, Vec<u64>>,
            HashMap<String, String>,
            HashMap<String, String>,
        );
        let (deltas, per_cpu_deltas, affinity_map, effective_affinity_map) =
            bincode::deserialize::<LegacyPayload>(data)?;
        Ok(Some(IrqSnapshot {
            irq: IrqData {
                deltas,
                per_cpu_deltas,
                affinity_map,
                effective_affinity_map,
                irq_data: HashMap::<String, IrqStats>::new(),
            },
            softirq: SoftIrqData {
                deltas: Vec::new(),
                per_cpu_deltas: HashMap::<String, Vec<u64>>::new(),
                softirq_data: HashMap::<String, SoftIrqStats>::new(),
            },
        }))
    }
}

/// UI-side IRQ view (owns both IrqView and SoftIrqView; `show_softirq` toggles).
pub struct IrqViewBg {
    cmd_tx: Sender<Box<dyn Any + Send>>,
    view: IrqView,
    softirq_view: SoftIrqView,
    show_softirq: bool,
}

impl IrqViewBg {
    pub fn new(
        cmd_tx: Sender<Box<dyn Any + Send>>,
        show_softirq: bool,
        cpu_filter: Option<Vec<usize>>,
    ) -> Self {
        Self {
            cmd_tx,
            view: IrqView::new(cpu_filter.clone()),
            softirq_view: SoftIrqView::new(cpu_filter),
            show_softirq,
        }
    }
}

impl View for IrqViewBg {
    type Snapshot = IrqSnapshot;

    fn render(
        &self,
        snap: &IrqSnapshot,
        frame: &mut Frame,
        area: Rect,
        _ctx: crate::framework::RenderCtx,
    ) {
        if self.show_softirq {
            self.softirq_view.render(frame, area, &snap.softirq);
        } else {
            self.view.render(frame, area, &snap.irq);
        }
    }

    fn handle_key(&mut self, snap: Option<&IrqSnapshot>, key: KeyEvent) -> ModuleAction {
        // `deltas` is re-sorted every tick. Resolve the stable IRQ identity
        // against this frame before interpreting any cursor movement, then
        // remember the IRQ the cursor landed on so the next tick does the same.
        self.sync_selection(snap);
        let action = self.dispatch_key(snap, key);
        self.capture_selection(snap);
        action
    }
}

impl IrqViewBg {
    /// Re-anchor both cursors against the latest snapshot.
    fn sync_selection(&mut self, snap: Option<&IrqSnapshot>) {
        if let Some(s) = snap {
            self.view.selected_row = self.view.resolved_row(&s.irq.deltas);
            self.softirq_view.selected_row = self.softirq_view.resolved_row(&s.softirq.deltas);
        }
    }

    /// Record the identity at the cursor's new position after a key event.
    fn capture_selection(&mut self, snap: Option<&IrqSnapshot>) {
        if let Some(s) = snap {
            self.view.set_row(self.view.selected_row, &s.irq.deltas);
            self.softirq_view
                .set_row(self.softirq_view.selected_row, &s.softirq.deltas);
        }
    }

    fn dispatch_key(&mut self, snap: Option<&IrqSnapshot>, key: KeyEvent) -> ModuleAction {
        if self.show_softirq {
            return self.handle_softirq_mode_key(snap, key);
        }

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

        if self.view.cpu_input_mode {
            return self.handle_cpu_input_key(key);
        }

        // L4 — IRQ-private: `Tab` / `BackTab` toggle hard-IRQ <-> SoftIRQ,
        // mirroring the tab bar at the top of the list views. Handled here
        // (above the detail dispatch) so it also works from the detail and
        // help views; only text input mode owns the keyboard. The runner
        // yields Tab to this module via keymap::module_owns_tab.
        if matches!(key.code, KeyCode::Tab | KeyCode::BackTab) {
            return self.toggle_view();
        }

        if self.view.show_detail {
            return self.handle_detail_key(key);
        }

        self.handle_list_key(snap, key)
    }

    fn handle_list_key(&mut self, snap: Option<&IrqSnapshot>, key: KeyEvent) -> ModuleAction {
        match key.code {
            KeyCode::Up | KeyCode::Char('k') => {
                if self.view.selected_row > 0 {
                    self.view.selected_row -= 1;
                }
                ModuleAction::Redraw
            }
            KeyCode::Down | KeyCode::Char('j') => {
                if let Some(s) = snap
                    && !s.irq.deltas.is_empty()
                {
                    self.view.selected_row =
                        (self.view.selected_row + 1).min(s.irq.deltas.len() - 1);
                }
                ModuleAction::Redraw
            }
            KeyCode::PageUp => {
                self.view.selected_row = self.view.selected_row.saturating_sub(10);
                ModuleAction::Redraw
            }
            KeyCode::PageDown => {
                if let Some(s) = snap
                    && !s.irq.deltas.is_empty()
                {
                    self.view.selected_row =
                        (self.view.selected_row + 10).min(s.irq.deltas.len() - 1);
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
                if let Some(s) = snap
                    && !s.irq.deltas.is_empty()
                {
                    self.view.selected_row = s.irq.deltas.len() - 1;
                }
                ModuleAction::Redraw
            }
            // L3 — common: cycle the sort field (`s`). `Tab` is the view toggle.
            KeyCode::Char('s') => {
                self.view.sort_by = self.view.sort_by.next();
                let _ = self
                    .cmd_tx
                    .send(Box::new(IrqCommand::SetIrqSort(self.view.sort_by)));
                ModuleAction::Redraw
            }
            KeyCode::Enter => {
                if let Some(s) = snap
                    && let Some((irq_name, _)) = s.irq.deltas.get(self.view.selected_row)
                {
                    self.view.detail_irq_name = Some(irq_name.clone());
                    self.view.show_detail = true;
                    self.view.detail_scroll = 0;
                }
                ModuleAction::Redraw
            }
            KeyCode::Char('c') => {
                self.view.cpu_input_mode = true;
                self.view.cpu_input = match &self.view.cpu_filter {
                    Some(cpus) => format_cpu_list_public(cpus),
                    None => String::new(),
                };
                ModuleAction::Redraw
            }
            // L4 — IRQ-private: `r` is a synonym for the Tab toggle handled
            // in `handle_key`; `c` opens the CPU filter input above.
            KeyCode::Char('r') => {
                self.show_softirq = true;
                ModuleAction::Redraw
            }
            _ => ModuleAction::None,
        }
    }

    fn handle_detail_key(&mut self, key: KeyEvent) -> ModuleAction {
        match key.code {
            // Esc / Backspace pop one level; `q` is owned by the runner.
            KeyCode::Esc | KeyCode::Backspace => {
                self.view.show_detail = false;
                self.view.detail_irq_name = None;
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
            KeyCode::Char('d') | KeyCode::PageDown => {
                self.view.detail_scroll += 10;
                ModuleAction::Redraw
            }
            KeyCode::Char('u') | KeyCode::PageUp => {
                self.view.detail_scroll = self.view.detail_scroll.saturating_sub(10);
                ModuleAction::Redraw
            }
            _ => ModuleAction::None,
        }
    }

    fn handle_cpu_input_key(&mut self, key: KeyEvent) -> ModuleAction {
        match key.code {
            KeyCode::Esc => {
                self.view.cpu_input_mode = false;
                self.view.cpu_input.clear();
                ModuleAction::Redraw
            }
            KeyCode::Enter => {
                let input = self.view.cpu_input.trim().to_string();
                self.view.cpu_input_mode = false;
                self.view.cpu_input.clear();
                if input.is_empty() {
                    self.view.cpu_filter = None;
                    let _ = self.cmd_tx.send(Box::new(IrqCommand::SetCpuFilter(None)));
                } else if let Ok(cpus) = parse_cpu_set(&input) {
                    self.view.cpu_filter = Some(cpus.clone());
                    let _ = self
                        .cmd_tx
                        .send(Box::new(IrqCommand::SetCpuFilter(Some(cpus))));
                }
                ModuleAction::Redraw
            }
            KeyCode::Backspace => {
                self.view.cpu_input.pop();
                ModuleAction::Redraw
            }
            KeyCode::Char(ch) => {
                self.view.cpu_input.push(ch);
                ModuleAction::Redraw
            }
            _ => ModuleAction::None,
        }
    }

    fn handle_softirq_mode_key(
        &mut self,
        snap: Option<&IrqSnapshot>,
        key: KeyEvent,
    ) -> ModuleAction {
        if self.softirq_view.show_help && matches!(key.code, KeyCode::Esc | KeyCode::Backspace) {
            self.softirq_view.show_help = false;
            return ModuleAction::Redraw;
        }

        if matches!(key.code, KeyCode::Char('h') | KeyCode::Char('H')) {
            self.softirq_view.show_help = !self.softirq_view.show_help;
            return ModuleAction::Redraw;
        }

        if self.softirq_view.cpu_input_mode {
            return self.handle_softirq_cpu_input_key(key);
        }

        // Same toggle from the SoftIRQ side; see the comment in `handle_key`.
        if matches!(key.code, KeyCode::Tab | KeyCode::BackTab) {
            return self.toggle_view();
        }

        if self.softirq_view.show_detail {
            return self.handle_softirq_detail_key(key);
        }

        self.handle_softirq_list_key(snap, key)
    }

    /// Switch between the hard-IRQ and SoftIRQ views. Leaving a detail
    /// overlay open would show the other view's data with stale detail state.
    fn toggle_view(&mut self) -> ModuleAction {
        self.show_softirq = !self.show_softirq;
        self.view.show_detail = false;
        self.view.detail_irq_name = None;
        self.view.detail_scroll = 0;
        self.softirq_view.show_detail = false;
        self.softirq_view.detail_name = None;
        self.softirq_view.detail_scroll = 0;
        ModuleAction::Redraw
    }

    fn handle_softirq_list_key(
        &mut self,
        snap: Option<&IrqSnapshot>,
        key: KeyEvent,
    ) -> ModuleAction {
        match key.code {
            // L3 — common: cycle the sort field (`s`). `Tab` is the view toggle.
            KeyCode::Char('s') => {
                self.softirq_view.sort_by = self.softirq_view.sort_by.next();
                let _ = self.cmd_tx.send(Box::new(IrqCommand::SetSoftIrqSort(
                    self.softirq_view.sort_by,
                )));
                ModuleAction::Redraw
            }
            KeyCode::Char('g') => {
                self.softirq_view.selected_row = 0;
                ModuleAction::Redraw
            }
            KeyCode::Char('G') => {
                if let Some(s) = snap
                    && !s.softirq.deltas.is_empty()
                {
                    self.softirq_view.selected_row = s.softirq.deltas.len() - 1;
                }
                ModuleAction::Redraw
            }
            KeyCode::Up | KeyCode::Char('k') => {
                if self.softirq_view.selected_row > 0 {
                    self.softirq_view.selected_row -= 1;
                }
                ModuleAction::Redraw
            }
            KeyCode::Down | KeyCode::Char('j') => {
                if let Some(s) = snap
                    && !s.softirq.deltas.is_empty()
                {
                    self.softirq_view.selected_row =
                        (self.softirq_view.selected_row + 1).min(s.softirq.deltas.len() - 1);
                }
                ModuleAction::Redraw
            }
            KeyCode::Enter => {
                if let Some(s) = snap
                    && let Some((name, _)) = s.softirq.deltas.get(self.softirq_view.selected_row)
                {
                    self.softirq_view.detail_name = Some(name.clone());
                    self.softirq_view.show_detail = true;
                    self.softirq_view.detail_scroll = 0;
                }
                ModuleAction::Redraw
            }
            KeyCode::Char('c') => {
                self.softirq_view.cpu_input_mode = true;
                self.softirq_view.cpu_input = match &self.softirq_view.cpu_filter {
                    Some(cpus) => format_cpu_list_public(cpus),
                    None => String::new(),
                };
                ModuleAction::Redraw
            }
            // L4 — IRQ-private: `r` is a synonym for the Tab toggle handled
            // in `handle_softirq_mode_key`.
            KeyCode::Char('r') => {
                self.show_softirq = false;
                ModuleAction::Redraw
            }
            _ => ModuleAction::None,
        }
    }

    fn handle_softirq_detail_key(&mut self, key: KeyEvent) -> ModuleAction {
        match key.code {
            KeyCode::Esc | KeyCode::Backspace => {
                self.softirq_view.show_detail = false;
                self.softirq_view.detail_name = None;
                ModuleAction::BackToHome
            }
            KeyCode::Down | KeyCode::Char('j') => {
                self.softirq_view.detail_scroll += 1;
                ModuleAction::Redraw
            }
            KeyCode::Up | KeyCode::Char('k') => {
                self.softirq_view.detail_scroll = self.softirq_view.detail_scroll.saturating_sub(1);
                ModuleAction::Redraw
            }
            _ => ModuleAction::None,
        }
    }

    fn handle_softirq_cpu_input_key(&mut self, key: KeyEvent) -> ModuleAction {
        match key.code {
            KeyCode::Esc => {
                self.softirq_view.cpu_input_mode = false;
                self.softirq_view.cpu_input.clear();
                ModuleAction::Redraw
            }
            KeyCode::Enter => {
                let input = self.softirq_view.cpu_input.trim().to_string();
                self.softirq_view.cpu_input_mode = false;
                self.softirq_view.cpu_input.clear();
                if input.is_empty() {
                    self.softirq_view.cpu_filter = None;
                    let _ = self.cmd_tx.send(Box::new(IrqCommand::SetCpuFilter(None)));
                } else if let Ok(cpus) = parse_cpu_set(&input) {
                    self.softirq_view.cpu_filter = Some(cpus.clone());
                    let _ = self
                        .cmd_tx
                        .send(Box::new(IrqCommand::SetCpuFilter(Some(cpus))));
                }
                ModuleAction::Redraw
            }
            KeyCode::Backspace => {
                self.softirq_view.cpu_input.pop();
                ModuleAction::Redraw
            }
            KeyCode::Char(ch) => {
                self.softirq_view.cpu_input.push(ch);
                ModuleAction::Redraw
            }
            _ => ModuleAction::None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use crate::framework::background::View;
    use crossterm::event::{KeyEventKind, KeyEventState, KeyModifiers};

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent {
            code,
            modifiers: KeyModifiers::NONE,
            kind: KeyEventKind::Press,
            state: KeyEventState::NONE,
        }
    }

    fn view(show_softirq: bool) -> IrqViewBg {
        let (tx, _rx) = std::sync::mpsc::channel();
        IrqViewBg::new(tx, show_softirq, None)
    }

    fn snapshot(names: &[&str], deltas: &[u64]) -> IrqSnapshot {
        IrqSnapshot {
            irq: IrqData {
                deltas: names
                    .iter()
                    .zip(deltas)
                    .map(|(n, d)| ((*n).to_string(), *d))
                    .collect(),
                per_cpu_deltas: HashMap::new(),
                affinity_map: HashMap::new(),
                effective_affinity_map: HashMap::new(),
                irq_data: HashMap::new(),
            },
            softirq: SoftIrqData {
                deltas: Vec::new(),
                per_cpu_deltas: HashMap::new(),
                softirq_data: HashMap::new(),
            },
        }
    }

    #[test]
    fn irq_ids_sort_numerically_and_non_numeric_come_last() {
        let mut ids = vec!["NMI", "10", "2", "LOC", "1", "9"];
        ids.sort_by(|a, b| cmp_irq_id(a, b));
        assert_eq!(ids, vec!["1", "2", "9", "10", "LOC", "NMI"]);
    }

    /// A bare row index used to silently point at a different IRQ after the
    /// per-tick re-sort. The cursor must follow the IRQ identity instead.
    #[test]
    fn cursor_follows_its_irq_across_a_re_sort() {
        let mut v = view(false);
        let before = snapshot(&["10", "20", "30"], &[5, 4, 3]);

        // Select IRQ "20" (row 1), then move down to "30".
        v.handle_key(Some(&before), key(KeyCode::Down));
        assert_eq!(v.view.selected_irq.as_deref(), Some("20"));
        v.handle_key(Some(&before), key(KeyCode::Down));
        assert_eq!(v.view.selected_irq.as_deref(), Some("30"));

        // Next tick: live deltas re-sort the list, moving "30" to the top.
        let after = snapshot(&["30", "10", "20"], &[99, 5, 4]);
        v.handle_key(Some(&after), key(KeyCode::Down));
        assert_eq!(
            v.view.selected_irq.as_deref(),
            Some("10"),
            "cursor must stay on 30 then move to its neighbour in the new order"
        );
        assert_eq!(v.view.selected_row, 1);
    }

    #[test]
    fn changing_sort_field_keeps_the_same_irq_selected() {
        let mut v = view(false);
        let snap = snapshot(&["10", "20", "30"], &[5, 4, 3]);
        v.handle_key(Some(&snap), key(KeyCode::Down));
        assert_eq!(v.view.selected_irq.as_deref(), Some("20"));

        // `s` only cycles the sort field; the collector reorders next tick.
        v.handle_key(Some(&snap), key(KeyCode::Char('s')));
        assert_eq!(v.view.selected_irq.as_deref(), Some("20"));
        let reordered = snapshot(&["30", "20", "10"], &[3, 4, 5]);
        v.handle_key(Some(&reordered), key(KeyCode::Down));
        assert_eq!(v.view.selected_irq.as_deref(), Some("10"));
    }

    #[test]
    fn ties_are_ordered_deterministically_by_irq_id() {
        let mut c = IrqCollectorBg::new(None);
        c.irq.deltas = vec![
            ("30".to_string(), 0),
            ("2".to_string(), 0),
            ("10".to_string(), 0),
            ("NMI".to_string(), 0),
        ];
        c.sort_irq();
        let names: Vec<&str> = c.irq.deltas.iter().map(|(n, _)| n.as_str()).collect();
        assert_eq!(names, vec!["2", "10", "30", "NMI"]);
    }

    /// Regression: commit 2b2726f dropped the Tab / BackTab arms from both
    /// list handlers, leaving `r` as the only way to switch views even though
    /// the view still renders a visible IRQ / SoftIRQ tab bar.
    #[test]
    fn tab_and_backtab_toggle_between_irq_and_softirq() {
        let mut v = view(false);
        assert!(!v.show_softirq);
        for code in [KeyCode::Tab, KeyCode::BackTab] {
            assert_eq!(v.handle_key(None, key(code)), ModuleAction::Redraw);
            assert!(v.show_softirq, "{code:?} must switch to SoftIRQ");
            assert_eq!(v.handle_key(None, key(code)), ModuleAction::Redraw);
            assert!(!v.show_softirq, "{code:?} must switch back to hard IRQ");
        }

        let mut v = view(true);
        assert_eq!(v.handle_key(None, key(KeyCode::Tab)), ModuleAction::Redraw);
        assert!(
            !v.show_softirq,
            "Tab must also return from the SoftIRQ side"
        );
    }

    #[test]
    fn r_remains_a_list_level_synonym() {
        let mut v = view(false);
        assert_eq!(
            v.handle_key(None, key(KeyCode::Char('r'))),
            ModuleAction::Redraw
        );
        assert!(v.show_softirq);
        assert_eq!(
            v.handle_key(None, key(KeyCode::Char('r'))),
            ModuleAction::Redraw
        );
        assert!(!v.show_softirq);
    }

    #[test]
    fn tab_works_from_detail_and_help_but_not_during_text_input() {
        // Detail overlay: Tab still toggles and clears stale detail state.
        let mut v = view(false);
        v.view.show_detail = true;
        v.view.detail_irq_name = Some("42".to_string());
        v.view.detail_scroll = 7;
        assert_eq!(v.handle_key(None, key(KeyCode::Tab)), ModuleAction::Redraw);
        assert!(v.show_softirq);
        assert!(!v.view.show_detail);
        assert!(v.view.detail_irq_name.is_none());
        assert_eq!(v.view.detail_scroll, 0);

        // Help overlay does not swallow other keys.
        let mut v = view(false);
        v.view.show_help = true;
        assert_eq!(v.handle_key(None, key(KeyCode::Tab)), ModuleAction::Redraw);
        assert!(v.show_softirq);

        // Text input owns the keyboard: Tab must not escape the CPU filter bar.
        let mut v = view(false);
        v.view.cpu_input_mode = true;
        v.handle_key(None, key(KeyCode::Tab));
        assert!(!v.show_softirq, "Tab must not toggle while typing a filter");
    }

    #[test]
    fn softirq_detail_tab_returns_to_hard_irq() {
        let mut v = view(true);
        v.softirq_view.show_detail = true;
        v.softirq_view.detail_name = Some("NET_RX".to_string());
        assert_eq!(
            v.handle_key(None, key(KeyCode::BackTab)),
            ModuleAction::Redraw
        );
        assert!(!v.show_softirq);
        assert!(!v.softirq_view.show_detail);
        assert!(v.softirq_view.detail_name.is_none());
    }

    /// irq leaves `q` to the runner. That only works because the runner has a
    /// fallback (`ModuleAction::or_quit_on_q`), which keys off `None` — so
    /// the contract irq must uphold is "return None", not "return Quit".
    #[test]
    fn the_list_view_leaves_q_to_the_runner() {
        for softirq in [false, true] {
            let mut v = view(softirq);
            assert_eq!(
                v.handle_key(None, key(KeyCode::Char('q'))),
                ModuleAction::None,
                "softirq={softirq}: `q` must fall through to the runner"
            );
        }
    }

    /// Every sub-state must fall through too, otherwise `q` would work in the
    /// list but silently die in a detail or help overlay.
    #[test]
    fn every_sub_state_also_lets_q_through() {
        let mut v = view(false);
        v.view.show_detail = true;
        v.view.detail_irq_name = Some("42".into());
        assert_eq!(
            v.handle_key(None, key(KeyCode::Char('q'))),
            ModuleAction::None,
            "detail view must not swallow `q`"
        );

        let mut v = view(false);
        v.view.show_help = true;
        assert_eq!(
            v.handle_key(None, key(KeyCode::Char('q'))),
            ModuleAction::None,
            "help overlay must not swallow `q`"
        );

        let mut v = view(true);
        v.softirq_view.show_detail = true;
        v.softirq_view.detail_name = Some("NET_RX".into());
        assert_eq!(
            v.handle_key(None, key(KeyCode::Char('q'))),
            ModuleAction::None,
            "softirq detail view must not swallow `q`"
        );
    }

    /// The reason `q` is resolved *after* the module rather than before: the
    /// CPU-filter bar takes any character, so a pre-emptive global `q` would
    /// quit the app instead of typing.
    #[test]
    fn the_cpu_filter_bar_keeps_q_as_text() {
        let mut v = view(false);
        assert_eq!(
            v.handle_key(None, key(KeyCode::Char('c'))),
            ModuleAction::Redraw
        );
        assert!(v.view.cpu_input_mode, "`c` opens the filter bar");

        for ch in ['0', '-', '3', 'q'] {
            assert_eq!(
                v.handle_key(None, key(KeyCode::Char(ch))),
                ModuleAction::Redraw,
                "the filter bar must consume {ch:?}"
            );
        }
        assert_eq!(
            v.view.cpu_input, "0-3q",
            "`q` belongs in the buffer, not to the runner"
        );

        // And once the bar is closed, `q` goes back to falling through.
        assert_eq!(v.handle_key(None, key(KeyCode::Esc)), ModuleAction::Redraw);
        assert!(!v.view.cpu_input_mode);
        assert_eq!(
            v.handle_key(None, key(KeyCode::Char('q'))),
            ModuleAction::None
        );
    }

    /// Same bar in the softirq view.
    #[test]
    fn the_softirq_cpu_filter_bar_keeps_q_as_text() {
        let mut v = view(true);
        assert_eq!(
            v.handle_key(None, key(KeyCode::Char('c'))),
            ModuleAction::Redraw
        );
        assert!(v.softirq_view.cpu_input_mode);
        assert_eq!(
            v.handle_key(None, key(KeyCode::Char('q'))),
            ModuleAction::Redraw
        );
        assert_eq!(v.softirq_view.cpu_input, "q");
    }

    /// A 768-core host where an IRQ is affine to a handful of CPUs is the
    /// case the sparse layout exists for: assert it round-trips, and that it
    /// is dramatically smaller than the dense encoding it replaced.
    #[test]
    fn v3_roundtrip_preserves_sparse_per_cpu_data() {
        const N_CPU: usize = 768;

        let mut counts = vec![0u64; N_CPU];
        counts[3] = 100;
        counts[7] = 200;
        counts[766] = 3;

        let mut deltas = vec![0u64; N_CPU];
        deltas[3] = 10;
        deltas[7] = 20;

        let mut irq_data = HashMap::new();
        irq_data.insert(
            "eth0".to_string(),
            IrqStats {
                counts: counts.clone(),
                name: "eth0".to_string(),
            },
        );
        let mut per_cpu_deltas = HashMap::new();
        per_cpu_deltas.insert("eth0".to_string(), deltas.clone());

        let snap = IrqSnapshot {
            irq: IrqData {
                deltas: vec![("eth0".to_string(), 30)],
                per_cpu_deltas,
                affinity_map: HashMap::new(),
                effective_affinity_map: HashMap::new(),
                irq_data,
            },
            softirq: SoftIrqData {
                deltas: Vec::new(),
                per_cpu_deltas: HashMap::new(),
                softirq_data: HashMap::new(),
            },
        };

        let collector = IrqCollectorBg::new(None);
        let bytes = collector.snapshot_bytes(&snap).expect("encode v3");
        assert_eq!(bytes.first(), Some(&IRQ_PAYLOAD_V3_TAG));

        let restored = collector
            .restore_snapshot(&bytes)
            .ok()
            .flatten()
            .expect("decode v3");

        let stats = &restored.irq.irq_data["eth0"];
        assert_eq!(stats.counts, counts, "cumulative per-CPU counts");
        assert_eq!(stats.name, "eth0");
        assert_eq!(
            restored.irq.per_cpu_deltas["eth0"], deltas,
            "per-CPU deltas"
        );
        assert_eq!(restored.irq.deltas, vec![("eth0".to_string(), 30)]);

        // The dense layout spent 768 * 8 bytes on each of these two vectors.
        assert!(
            bytes.len() < 256,
            "expected a compact payload, got {} bytes",
            bytes.len()
        );
    }

    /// Old recordings must still load: the dense payload has no tag byte.
    #[test]
    fn dense_payload_still_restores() {
        let dense = bincode::serialize(&(
            vec![("eth0".to_string(), 7u64)],
            HashMap::<String, Vec<u64>>::new(),
            HashMap::<String, String>::new(),
            HashMap::<String, String>::new(),
            HashMap::<String, IrqStats>::new(),
            Vec::<(String, u64)>::new(),
            HashMap::<String, Vec<u64>>::new(),
            HashMap::<String, SoftIrqStats>::new(),
        ))
        .expect("encode dense");

        let collector = IrqCollectorBg::new(None);
        let restored = collector
            .restore_snapshot(&dense)
            .ok()
            .flatten()
            .expect("decode dense");
        assert_eq!(restored.irq.deltas, vec![("eth0".to_string(), 7)]);
    }
}
