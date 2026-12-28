//! Single source of truth for keyboard shortcuts.
//!
//! See `doc/zh/keybindings.md` for the full standard. Every user-visible key hint
//! (bottom hint bar, module help overlay) derives from the [`BINDINGS`] table
//! here, so changing a key updates every hint automatically.
//!
//! Layering rule: when two layers claim the same key, the higher-priority
//! layer keeps it and the lower-priority layer renames.
//!
//! ```text
//! L1 TimeNav > L0 Lifecycle > L2 TabNav > L3 Common > L4 Module > GlobalMisc
//! ```

use ratatui::style::{Color, Style};
use ratatui::text::{Line, Span};

/// Key ownership layer, ordered from highest to lowest priority.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Layer {
    /// L1 — replay time navigation. Always live in every view.
    TimeNav,
    /// L0 — application lifecycle (quit).
    Lifecycle,
    /// L2 — tab navigation.
    TabNav,
    /// L3 — interaction shared by all modules.
    Common,
    /// L4 — module-private keys (same key may differ per module).
    Module,
    /// Global non-navigation keys — lowest priority, yield on conflict.
    GlobalMisc,
}

impl Layer {
    fn style(self) -> Style {
        match self {
            Layer::TimeNav => Style::default().fg(Color::Cyan),
            Layer::Module => Style::default().fg(Color::Yellow),
            Layer::Lifecycle | Layer::GlobalMisc => Style::default().fg(Color::DarkGray),
            _ => Style::default().fg(Color::Gray),
        }
    }
}

/// One entry in the key registry.
#[derive(Debug, Clone, Copy)]
pub struct KeyBinding {
    /// Display text for the key(s), e.g. `"t/T"`.
    pub keys: &'static str,
    /// English description, e.g. `"Next/prev tick"`.
    pub desc: &'static str,
    pub layer: Layer,
    /// Owning module for [`Layer::Module`] entries; `None` for global keys.
    pub module: Option<&'static str>,
    /// True when the key only exists in replay mode (time axis).
    pub replay_only: bool,
    /// Modules that do **not** implement this [`Layer::Common`] key.
    ///
    /// L3 is "common" by convention only — a module with no detail view has no
    /// `Enter`, one without sortable columns has no `s`. Listing the exceptions
    /// keeps module help honest instead of advertising keys that do nothing.
    pub except: &'static [&'static str],
    /// Whether the bottom hint bar advertises this key.
    ///
    /// The hint bar only lists keys that work in *every* context, so it covers
    /// quitting, the replay time axis and tab jumps. Module interaction keys
    /// (L3/L4) belong to each module's own help overlay, and redundant
    /// spellings of an already-listed binding set this to `false`.
    pub hint: bool,
    /// True for keys that navigate event markers (`]`/`[`) or toggle their
    /// overlay (`x`). These are meaningless on a file with no markers — which
    /// is the default, since `[trigger]` ships disabled — so the hint bar drops
    /// them rather than advertising keys that do nothing.
    pub marker_only: bool,
}

const fn kb(keys: &'static str, desc: &'static str, layer: Layer) -> KeyBinding {
    KeyBinding {
        keys,
        desc,
        layer,
        module: None,
        replay_only: false,
        except: &[],
        hint: true,
        marker_only: false,
    }
}

const fn kb_replay(keys: &'static str, desc: &'static str, layer: Layer) -> KeyBinding {
    KeyBinding {
        keys,
        desc,
        layer,
        module: None,
        replay_only: true,
        except: &[],
        hint: true,
        marker_only: false,
    }
}

/// A replay key that only exists when the file has event markers loaded.
const fn kb_marker(keys: &'static str, desc: &'static str, layer: Layer) -> KeyBinding {
    KeyBinding {
        keys,
        desc,
        layer,
        module: None,
        replay_only: true,
        except: &[],
        hint: true,
        marker_only: true,
    }
}

/// A [`Layer::Common`] key that some modules do not implement.
const fn kb_except(
    keys: &'static str,
    desc: &'static str,
    layer: Layer,
    except: &'static [&'static str],
) -> KeyBinding {
    KeyBinding {
        keys,
        desc,
        layer,
        module: None,
        replay_only: false,
        except,
        hint: true,
        marker_only: false,
    }
}

const fn kb_mod(keys: &'static str, desc: &'static str, module: &'static str) -> KeyBinding {
    KeyBinding {
        keys,
        desc,
        layer: Layer::Module,
        module: Some(module),
        replay_only: false,
        except: &[],
        hint: true,
        marker_only: false,
    }
}

/// The complete key registry — the only place key text is written down.
///
/// Ordered by layer priority so hint rendering can simply walk it.
pub const BINDINGS: &[KeyBinding] = &[
    // ---- L1 time navigation (replay only, always live) ----
    kb_replay("Space", "Play/Pause", Layer::TimeNav),
    kb_replay("+/-", "Speed", Layer::TimeNav),
    kb_replay("t/T", "Tick", Layer::TimeNav),
    kb_replay("Home/End", "Start/End", Layer::TimeNav),
    kb_marker("]/[", "Event", Layer::TimeNav),
    kb_replay("b", "JumpTo", Layer::TimeNav),
    // ---- L0 lifecycle ----
    kb("q", "Quit", Layer::Lifecycle),
    // ---- L2 tab navigation ----
    // Switching tabs is bound to the number keys. `Tab` / `Shift-Tab` are
    // deliberately NOT global: they belong to the modules, several of which
    // cycle their own views with them. They are therefore absent here rather
    // than listed-then-hidden.
    kb("1-9", "Tab", Layer::TabNav),
    // ---- L3 module interaction (module help only, never the hint bar) ----
    kb("↑↓/j k", "Move", Layer::Common),
    kb("PgUp/PgDn", "Page", Layer::Common),
    kb("g/G", "Top/Bottom", Layer::Common),
    // Memory and the standalone process list have no detail view; MSR enters
    // detail with `d`. Inside the process detail view `Enter` expands a
    // callchain instead.
    kb_except(
        "Enter",
        "Detail",
        Layer::Common,
        &["Memory", "process", "MSR/PMC", "Process detail"],
    ),
    // These have no sub-view to pop back from. Inside CPU's pinned-process
    // pages the module consumes Esc before it can quit the module.
    kb_except(
        "Esc/Backspace",
        "Back",
        Layer::Common,
        &["Memory", "process"],
    ),
    // Memory and VMM have nothing to order; process sorts via c/m/i; the
    // process detail view has no columns to order and spends `s` on the
    // sample buffer instead. CPU sorts its per-CPU grid, so it is NOT excepted.
    kb_except(
        "s",
        "Sort",
        Layer::Common,
        &[
            "Memory",
            "VMM",
            "process",
            "Process detail",
            "CPU pinned process",
        ],
    ),
    // process renders no help overlay.
    kb_except("h", "Help", Layer::Common, &["process"]),
    // ---- L4 module-private keys ----
    // `Tab` / `Shift-Tab` are registered per module, never globally (see the
    // L2 note above). CPU (bar-chart metric) and IRQ (hard-IRQ / SoftIRQ) own
    // them even with several tabs open (see `module_owns_tab`); other modules
    // use them for their own view switches when running standalone.
    kb_mod("Tab/BackTab", "Metric", "CPU"),
    kb_mod("m", "View mode", "CPU"),
    kb_mod("S", "Prev sort", "CPU"),
    kb_mod("←/→", "Select in layout", "CPU"),
    kb_mod("Tab/BackTab", "Devices/processes", "IO"),
    kb_mod("p", "Partitions", "IO"),
    kb_mod("o", "Process view", "IO"),
    kb_mod("Tab/BackTab", "Overview/per-CPU", "MSR/PMC"),
    kb_mod("d", "Per-CPU detail", "MSR/PMC"),
    // IRQ's visible tab bar matches the Tab / BackTab toggle at every view
    // level; `r` remains a list-level synonym.
    kb_mod("Tab/BackTab", "IRQ/SoftIRQ", "IRQ"),
    kb_mod("c", "CPU filter", "IRQ"),
    kb_mod("r", "Softirq", "IRQ"),
    kb_mod("Tab/BackTab", "Overview/protocols/softnet", "Network"),
    kb_mod("v", "Virtual ifaces", "Network"),
    kb_mod("p", "Protocol stats", "Network"),
    kb_mod("n", "Softnet (per-CPU RX path)", "Network"),
    kb_mod("Tab/BackTab", "VM detail/back", "VMM"),
    kb_mod("d/u", "Scroll", "VMM"),
    kb_mod("e", "Exit reasons / debug files", "VMM"),
    kb_mod("m", "Sort by mem", "process"),
    kb_mod("c", "Sort by CPU", "process"),
    kb_mod("i", "Sort by IO", "process"),
    // Homepage process detail: a callchain tree plus an fd list, so `Enter`/
    // arrows walk the tree rather than pushing another level.
    kb_mod("Enter/→", "Expand callchain", "Process detail"),
    kb_mod("←", "Collapse callchain", "Process detail"),
    kb_mod("f", "Open files", "Process detail"),
    kb_mod("r", "Refresh", "Process detail"),
    kb_mod("s", "Reset samples", "Process detail"),
    // ---- global non-navigation (lowest priority) ----
    kb_marker("x", "Markers", Layer::GlobalMisc),
];

/// Render the bottom hint bar.
///
/// Only keys that hold in **every** context are advertised: quitting, the
/// replay time axis, and tab jumps. Module interaction keys (L3/L4) are
/// deliberately excluded — support varies per module, and each module already
/// documents its own keys in the help overlay that `h` opens.
///
/// What the current view can actually do.
///
/// The hint bar drops any key this context cannot honour, so it never
/// advertises a dead key: time-axis keys need `replay`, marker keys need
/// loaded markers, and tab-switch keys need more than one tab.
#[derive(Debug, Clone, Copy, Default)]
pub struct HintContext<'a> {
    /// Replay mode — the time axis exists.
    pub replay: bool,
    /// The replayed file loaded event markers (`trigger.log` / `snapshots/`).
    pub has_markers: bool,
    /// Number of module tabs.
    pub tabs: usize,
    /// Name of the active module ([`crate::framework::MonitorModule::name`]).
    ///
    /// Used to drop hints the module cannot honour — a module with no help
    /// overlay must not advertise `h`.
    pub module: Option<&'a str>,
}

impl<'a> HintContext<'a> {
    /// Context for the live `top` UI, which has no time axis and no markers.
    pub fn live(tabs: usize) -> Self {
        Self {
            replay: false,
            has_markers: false,
            tabs,
            module: None,
        }
    }

    /// Same as [`Self::live`], but for the hint bar of a known module.
    pub fn for_module(tabs: usize, module: Option<&'a str>) -> Self {
        Self {
            module,
            ..Self::live(tabs)
        }
    }

    /// Same view, but with no event markers loaded.
    pub fn without_markers(self) -> Self {
        Self {
            has_markers: false,
            ..self
        }
    }
}

/// The `h` entry — the pointer at each module's help overlay.
fn help_binding() -> Option<&'static KeyBinding> {
    BINDINGS.iter().find(|b| b.keys == "h" && b.desc == "Help")
}

/// Append one hint (plus its separator) unless `width` is exhausted.
fn push_hint(
    spans: &mut Vec<Span<'static>>,
    used: &mut usize,
    b: &KeyBinding,
    width: usize,
) -> bool {
    let text = format!("{}:{}", b.keys, b.desc);
    // +2 for the trailing separator.
    let len = text.len();
    if *used + len + 2 > width {
        return false;
    }
    spans.push(Span::styled(text, b.layer.style()));
    spans.push(Span::raw("  "));
    *used += len + 2;
    true
}

/// Hints are emitted in priority order and dropped once `width` is exhausted.
pub fn hint_line(ctx: HintContext<'_>, width: usize) -> Line<'static> {
    let multi_tab = ctx.tabs > 1;
    let mut spans: Vec<Span<'static>> = Vec::new();
    let mut used = 0usize;

    // `h` leads the bar: the overlay it opens is where every other key lives.
    // Modules listed in its `except` have no overlay, so it is dropped there
    // rather than advertised as a dead key.
    if let Some(help) = help_binding() {
        let shown = match ctx.module {
            Some(module) => !help.except.contains(&module),
            None => true,
        };
        if shown {
            push_hint(&mut spans, &mut used, help, width);
        }
    }

    for b in BINDINGS {
        if b.replay_only && !ctx.replay {
            continue;
        }
        if b.marker_only && !ctx.has_markers {
            continue;
        }
        // Switching tabs is a no-op with a single tab.
        if b.layer == Layer::TabNav && !multi_tab {
            continue;
        }
        let in_hint = match b.layer {
            Layer::TimeNav | Layer::Lifecycle | Layer::TabNav | Layer::GlobalMisc => b.hint,
            Layer::Common | Layer::Module => false,
        };
        if !in_hint {
            continue;
        }

        if !push_hint(&mut spans, &mut used, b, width) {
            break;
        }
    }

    Line::from(spans)
}

/// Static spelling of the `h` hint, for views that draw no hint bar of their
/// own and embed the text in a status line (the homepage). The registry entry
/// above stays the source of truth for the hint bar and the overlays.
pub const HELP_HINT: &str = "h:Help";

/// Key rows for a module's help overlay: the L3 keys that module actually
/// implements (see [`KeyBinding::except`]), plus its L4 private keys.
/// Modules that keep `Tab` / `BackTab` even when several top-level tabs are
/// open. The runner normally claims those keys to switch tabs; CPU and IRQ
/// are the exceptions because each renders a visible tab bar at the top of
/// its view (metric selector / hard-IRQ ↔ SoftIRQ), so `Tab` must reach the
/// module for the bar to be usable.
///
/// This is deliberately a separate list rather than "any module with a Tab
/// binding": IO / MSR / Network / VMM bind Tab only in standalone mode, where
/// there are no top-level tabs to switch.
const TAB_OWNING_MODULES: &[&str] = &["CPU", "IRQ"];

pub fn module_owns_tab(module: &str) -> bool {
    TAB_OWNING_MODULES.contains(&module)
}

pub fn module_help_rows(module: &str) -> Vec<(&'static str, &'static str)> {
    BINDINGS
        .iter()
        .filter(|b| match b.layer {
            Layer::Common => !b.except.contains(&module),
            Layer::Module => b.module == Some(module),
            _ => false,
        })
        .map(|b| (b.keys, b.desc))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text_of(line: &Line<'static>) -> String {
        line.spans.iter().map(|s| s.content.as_ref()).collect()
    }

    /// Replay with several tabs and markers loaded — everything applicable.
    fn replay_ctx() -> HintContext<'static> {
        HintContext {
            replay: true,
            has_markers: true,
            tabs: 4,
            module: None,
        }
    }

    #[test]
    fn time_navigation_keys_appear_only_in_replay() {
        let replay = text_of(&hint_line(replay_ctx(), 500));
        assert!(replay.contains("t/T:Tick"), "got: {replay}");
        assert!(replay.contains("Space:Play/Pause"), "got: {replay}");

        let top = text_of(&hint_line(HintContext::live(4), 500));
        assert!(!top.contains("t/T:Tick"), "got: {top}");
        assert!(!top.contains("Space:Play/Pause"), "got: {top}");
    }

    /// The hint bar must only advertise keys valid in *every* context, so it
    /// must not list module interaction keys; advertising them there would be
    /// a lie for modules that do not implement them.
    #[test]
    fn hint_bar_omits_module_interaction_keys() {
        let replay = text_of(&hint_line(replay_ctx(), 500));
        for key in [
            "Enter:Detail",
            "Esc/Backspace:Back",
            "g/G:Top/Bottom",
            "↑↓/j k:Move",
            "PgUp/PgDn:Page",
            "s:Sort",
        ] {
            assert!(!replay.contains(key), "unexpected {key} in: {replay}");
        }
        // ...but it still carries the keys that always work.
        assert!(replay.contains("q:Quit"), "got: {replay}");
        assert!(replay.contains("1-9:Tab"), "got: {replay}");
    }

    /// `h` opens the module's own overlay, so the bar points at it — except
    /// for modules that have no overlay, where it would be a dead key.
    #[test]
    fn hint_bar_points_at_help_except_where_there_is_none() {
        let cpu = text_of(&hint_line(HintContext::for_module(1, Some("CPU")), 500));
        assert!(cpu.starts_with("h:Help"), "got: {cpu}");

        let process = text_of(&hint_line(HintContext::for_module(1, Some("process")), 500));
        assert!(!process.contains("h:Help"), "got: {process}");
        assert!(process.contains("q:Quit"), "got: {process}");
    }

    /// `Tab` / `Shift-Tab` switch top-level tabs when several are open, so the
    /// hint bar must never advertise them; a standalone module owns them and
    /// documents its own meaning in the help overlay.
    #[test]
    fn tab_key_is_module_private_not_global() {
        let replay = text_of(&hint_line(replay_ctx(), 500));
        assert!(!replay.contains("Tab/Shift-Tab"), "got: {replay}");
        assert!(!replay.contains("Tab:Next"), "got: {replay}");
        // The number keys are the global way to switch tabs.
        assert!(replay.contains("1-9:Tab"), "got: {replay}");

        // Tab may be claimed only per module — never as a global binding.
        assert!(
            BINDINGS
                .iter()
                .filter(|b| b.keys.starts_with("Tab"))
                .all(|b| b.layer == Layer::Module),
            "Tab must stay out of the global layers"
        );
    }

    /// CPU owns `Tab` / `BackTab` for metric cycling and keeps `s` / `S` for
    /// sorting its per-CPU grid. IRQ owns Tab for its visible IRQ / SoftIRQ
    /// tab bar, with `r` as a synonym. Both must work in multi-tab mode.
    #[test]
    fn cpu_and_irq_bind_tab_and_cpu_keeps_s_for_sorting() {
        let cpu: Vec<&str> = module_help_rows("CPU").iter().map(|(k, _)| *k).collect();
        assert!(
            cpu.iter().any(|k| k.starts_with("Tab")),
            "CPU must document Tab: {cpu:?}"
        );
        assert!(cpu.contains(&"s"), "CPU must document sort: {cpu:?}");
        assert!(
            cpu.contains(&"S"),
            "CPU must document reverse sort: {cpu:?}"
        );
        assert!(
            module_owns_tab("CPU"),
            "CPU must keep Tab in multi-tab mode"
        );
        assert!(
            module_owns_tab("IRQ"),
            "IRQ must keep Tab for its view tabs"
        );
        assert!(!module_owns_tab("IO"), "IO only uses Tab standalone");

        let irq: Vec<&str> = module_help_rows("IRQ").iter().map(|(k, _)| *k).collect();
        assert!(
            irq.iter().any(|k| k.starts_with("Tab")),
            "IRQ must document Tab: {irq:?}"
        );
        assert!(irq.contains(&"r"), "IRQ keeps the r synonym: {irq:?}");
    }

    /// A module that cycles views with `Tab` must say so in its help, or the
    /// key is invisible to the user.
    #[test]
    fn modules_using_tab_document_it() {
        for module in ["CPU", "IRQ", "IO", "MSR/PMC", "Network", "VMM"] {
            let keys: Vec<&str> = module_help_rows(module).iter().map(|(k, _)| *k).collect();
            assert!(
                keys.iter().any(|k| k.starts_with("Tab")),
                "{module} uses Tab but its help omits it: {keys:?}"
            );
        }
    }

    #[test]
    fn marker_toggle_uses_x_after_yielding_m_to_modules() {
        let replay = text_of(&hint_line(replay_ctx(), 500));
        assert!(replay.contains("x:Markers"), "got: {replay}");
    }

    /// Switching tabs is bound to 1-9 and is a no-op with a single tab, so a
    /// lone module must not be told to press them.
    #[test]
    fn tab_keys_hidden_when_there_is_only_one_tab() {
        let single = text_of(&hint_line(HintContext::live(1), 500));
        assert!(!single.contains("1-9:Tab"), "got: {single}");

        let multi = text_of(&hint_line(HintContext::live(3), 500));
        assert!(multi.contains("1-9:Tab"), "got: {multi}");

        // Same for replay: a .dat with one module has no tabs to switch.
        let one = text_of(&hint_line(
            HintContext {
                replay: true,
                has_markers: false,
                tabs: 1,
                module: None,
            },
            500,
        ));
        assert!(!one.contains("1-9:Tab"), "got: {one}");
        assert!(one.contains("t/T:Tick"), "got: {one}");
    }

    /// Marker keys navigate an overlay that does not exist when the file has no
    /// markers — the default, since `[trigger]` ships disabled. Advertising them
    /// there would be the same lie as CPU's `Enter:Detail`.
    #[test]
    fn marker_keys_hidden_when_the_file_has_no_markers() {
        let with = text_of(&hint_line(replay_ctx(), 500));
        assert!(with.contains("]/[:Event"), "got: {with}");
        assert!(with.contains("x:Markers"), "got: {with}");

        let without = text_of(&hint_line(replay_ctx().without_markers(), 500));
        assert!(!without.contains("]/[:Event"), "got: {without}");
        assert!(!without.contains("x:Markers"), "got: {without}");
        // The rest of the time axis is unaffected.
        assert!(without.contains("t/T:Tick"), "got: {without}");
        assert!(without.contains("b:JumpTo"), "got: {without}");
    }

    #[test]
    fn help_rows_cover_common_plus_that_module_only() {
        let keys: Vec<&str> = module_help_rows("IO").iter().map(|(k, _)| *k).collect();
        assert!(keys.contains(&"s"), "got: {keys:?}");
        assert!(keys.contains(&"o"), "got: {keys:?}");
        // A CPU-private key must not leak into IO's help.
        assert!(!keys.contains(&"←/→"), "got: {keys:?}");
    }

    /// L3 is common by convention only: modules that do not implement a key
    /// must not advertise it. CPU now has detail and back levels; process still
    /// sorts with c/m/i and renders no help overlay.
    #[test]
    fn module_help_omits_keys_the_module_does_not_implement() {
        let cpu: Vec<&str> = module_help_rows("CPU").iter().map(|(k, _)| *k).collect();
        assert!(cpu.contains(&"Enter"), "CPU drills into a CPU: {cpu:?}");
        assert!(
            cpu.contains(&"Esc/Backspace"),
            "CPU pages pop before quitting: {cpu:?}"
        );
        assert!(cpu.contains(&"s"), "CPU does sort: {cpu:?}");
        assert!(cpu.contains(&"m"), "CPU does cycle view mode: {cpu:?}");

        // process sorts with c/m/i rather than `s`, and renders no help overlay.
        let proc: Vec<&str> = module_help_rows("process")
            .iter()
            .map(|(k, _)| *k)
            .collect();
        assert!(!proc.contains(&"s"), "process uses c/m/i: {proc:?}");
        assert!(
            !proc.contains(&"h"),
            "process has no help overlay: {proc:?}"
        );

        // IO does implement detail and sort.
        let io: Vec<&str> = module_help_rows("IO").iter().map(|(k, _)| *k).collect();
        assert!(io.contains(&"Enter"), "IO has a detail view: {io:?}");
        assert!(io.contains(&"s"), "IO sorts: {io:?}");
    }

    /// The process detail view spends `Enter` and `s` on its own actions, so
    /// its help must advertise those rather than the L3 meanings.
    #[test]
    fn process_detail_help_lists_its_own_enter_and_s() {
        let rows = module_help_rows("Process detail");
        let keys: Vec<&str> = rows.iter().map(|(k, _)| *k).collect();

        // L3 keys it does implement.
        for key in ["↑↓/j k", "PgUp/PgDn", "g/G", "Esc/Backspace", "h"] {
            assert!(keys.contains(&key), "missing {key}: {keys:?}");
        }
        // Bare `Enter`/`s` would describe the L3 meaning, which is wrong here.
        assert!(!keys.contains(&"Enter"), "should be Enter/→: {keys:?}");
        assert!(
            !rows.iter().any(|(k, d)| *k == "s" && *d == "Sort"),
            "detail has nothing to sort: {rows:?}"
        );
        // Its own keys, including the `s` override.
        for key in ["Enter/→", "←", "f", "r", "s"] {
            assert!(keys.contains(&key), "missing {key}: {keys:?}");
        }
    }

    #[test]
    fn narrow_terminals_truncate_without_overflowing() {
        let narrow = text_of(&hint_line(replay_ctx(), 24));
        assert!(narrow.len() <= 24, "hint overflowed: {narrow:?}");
        // Truncation drops whole entries rather than emitting a broken one.
        assert!(!narrow.contains("?:All"), "got: {narrow}");
    }
}
