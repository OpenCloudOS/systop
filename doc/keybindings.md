# systop Keyboard Interaction Standard

This document is the **single source of truth** for all keyboard shortcuts in
`systop`, covering both `systop top` (live monitoring) and `systop replay`
(recorded playback).

**Scope**: it governs the monitoring-module TUI (`top` / `replay`) and the
modules they share. The PMU analyzers (`systop pmu ps`, `systop pmu view`)
keep their own self-contained key maps and are out of scope here.

The core problem this standard solves: previously, key handling was a flat
`match` in each entry point — global keys hardcoded in `replay.rs` /
`app_runner.rs`, and module keys hardcoded in each `top/*/background.rs`.
Because the global `match` ran first, any module key that collided with a
global key was **silently swallowed** (`m`, `t`, `Home`, `End`, `Esc`, `q`),
and modules could never express intent back to the runner (their returned
`ModuleAction` was discarded with `let _ =`).

---

## 1. Conflict Resolution Rule

Keys belong to **layers**. When two layers claim the same key, the
higher-priority layer keeps it and the lower-priority layer renames.

```
L1 Time navigation   >  L0 Lifecycle  >  L2 Tab navigation  >  L3 Module common  >  L4 Module private  >  Global non-nav keys
```

This single rule resolves every historical collision without case-by-case
negotiation.

### Two invariants

1. **Time navigation keys are always live** — they work in list view, detail
   view, and help. The *only* exception is **text input mode** (`b` time jump,
   IRQ `c` CPU filter), where the input field must own the keyboard.
2. **`top` and `replay` share one key set** — modules are reused verbatim
   between them, so a change applies to both.

---

## 2. Complete Key Tables

### L1 — Time navigation (always live; replay only)

| Key | Action |
|---|---|
| `Space` | Play / Pause |
| `+` / `-` | Speed up / down |
| `t` / `T` | Next / prev collection point (for current module) |
| `Home` / `End` | Jump to file start / end |
| `b` | Jump to time (input mode) |
| `]` / `[` | Next / prev event marker (only when the file has markers) |

> Markers come from `trigger.log` (the eBPF alert log) and the `snapshots/`
> directory. Since `[trigger]` ships **disabled**, most files have none — in
> that case `]`/`[` have nothing to jump to and `x` toggles an empty overlay,
> so the hint bar omits all three rather than advertising dead keys.

### L0 — Lifecycle

| Key | Action |
|---|---|
| `q` / `Ctrl-C` | Quit |

### L2 — Tab navigation

| Key | Action |
|---|---|
| `1-9` | Jump to tab N (only advertised with more than one tab) |

**`Tab` is contextual — it always means "cycle what I am looking at".**

With more than one module the runner claims it and cycles the top-level tabs.
With a **single** module it falls through to that module, which cycles its own
views. **CPU and IRQ are the exceptions**: each renders a visible tab bar at
the top of its view (metric selector / hard-IRQ ↔ SoftIRQ), so `Tab` is always
delivered to those modules even when several modules are open (see
`keymap::module_owns_tab`). That is the point of keeping it out of the global
layer:

| Module | Tab cycles |
|---|---|
| CPU | Total% → User% → System% → … (bar-chart metric; `m` switches view mode) |
| MSR/PMC | overview ↔ per-CPU detail |
| IO | device list ↔ process IO top |
| Network | interface list ↔ protocol stats |
| IRQ | hard IRQ ↔ softirq |
| VMM | VM list ↔ VM detail |
| numa / cgroup / latency | their own view sets |

Memory and process expose a single view, so Tab is inert there. Private
bindings (`m`, `o`, `p`, `r`, `d` …) remain as synonyms.

### L3 — Module common interaction (shared by `top` and `replay`)

| Key | Action |
|---|---|
| `↑` / `k` , `↓` / `j` | Move selection / scroll one line |
| `PageUp` / `PageDown` | Page scroll |
| `g` / `G` | Scroll to top / bottom |
| `Enter` | Enter detail |
| `Esc` / `Backspace` | Exit one level (help → detail → list → quit) |
| `h` (alias `?`) | Unified help |
| `s` | Cycle the primary ordering (sort field). On CPU this reorders the per-CPU grid: CPU id → Metric ↓ → Metric ↑ |

> `Esc` is contextual: it pops the innermost overlay first (help, then detail)
> and only quits once the outermost list is reached (equivalent to `q`).

**L3 is common by convention, not by guarantee.** A module that lacks the
underlying capability simply does not bind the key, so the registry records the
exceptions (`KeyBinding::except`) and the help overlay omits them:

| Key | Not implemented by | Reason |
|---|---|---|
| `Enter` | CPU, Memory, process, Process detail | No detail/expand view. MSR omits it — enters detail with `d`. Process detail spends it on the callchain (`Enter/→`). |
| `Esc` / `Backspace` | CPU, Memory, process | No sub-view to pop back from (`Esc` only closes their help). |
| `s` | Memory, VMM, process, Process detail | Nothing to order. CPU **does** implement it (per-CPU grid ordering). process sorts with `c` / `m` / `i`; Process detail spends `s` on the sample buffer. |
| `h` / `?` | process | Renders no help overlay. |

### L4 — Module private keys (per-module; same-key-different-meaning is accepted)

| Module | Private keys |
|---|---|
| CPU | `Tab`/`Shift-Tab` bar-chart metric, `m` view mode, `S` previous sort, `←`/`→` page — metric cycling is **not** `s` |
| IO | `Tab`/`Shift-Tab` devices ↔ processes, `p` partitions, `o` process view |
| MSR | `Tab`/`Shift-Tab` overview ↔ per-CPU, `d` per-CPU detail (the heatmap view was removed) |
| Process | `m` sort by mem, `c` sort by CPU, `i` sort by IO |
| Process detail | `Enter`/`→` expand callchain, `←` collapse, `f` open files, `r` refresh, `s` reset samples |
| IRQ | `Tab`/`Shift-Tab` hard-IRQ ↔ SoftIRQ (matches the visible tab bar), `c` CPU filter, `r` softirq synonym |
| Net | `Tab`/`Shift-Tab` overview ↔ protocols, `v` virtual ifaces, `p` protocol stats |
| VMM | `Tab`/`Shift-Tab` enter/leave VM detail, `d` / `u` scroll |
| NUMA | `Tab` next view (help is hand-written, not registry-derived) |
| Cgroup | `Tab`/`Enter` list ↔ detail (help is hand-written, not registry-derived) |

> **`Tab` is registered per module, never globally.** With several tabs open the
> runner uses `Tab` to switch tabs, except when the active module is CPU or IRQ
> (each owns the key for its visible view tab bar). Other modules own it when
> standalone. The bottom hint bar therefore never advertises `Tab` — only `1-9`.

> **Process detail does not bind `h` / `l` as vim arrows.** `h` is L3 Help and
> outranks them, so the callchain walks with `Enter` / `←` / `→` only.

### Global non-navigation keys (lowest priority — yield on conflict)

| Key | Action |
|---|---|
| `x` | Toggle marker overlay (replay, only when the file has markers) |

---

## 3. Shortcut Hint UI Standard

1. **Single source of truth** — a `KeyBinding` registry (see
   `src/framework/keymap.rs`). The bottom hint bar, the help overlay, and the
   full key table all **derive from it**. Hardcoded key strings are forbidden.
2. **Bottom hint bar** — **exactly one line**, color-coded by layer
   (navigation = cyan, quit = gray). It lists **only keys that hold in every
   context**: `h` (help), quit, the replay time axis, and tab jumps. Overflow
   drops whole entries. Modules render **no footer of their own** — the bar is
   drawn once by `AppRunner` (and by the replay loop), so the bottom of the
   screen is never two lines.

   The caller passes a `HintContext` describing what the current view can do,
   and anything it cannot honour is dropped:

   | Key group | Shown when |
   |---|---|
   | `h` | the active module has a help overlay (not `process`) |
   | `Space`, `+/-`, `t/T`, `Home/End`, `b` | `replay` — the time axis exists |
   | `]`/`[`, `x` | `has_markers` — the file loaded `trigger.log` / `snapshots/` |
   | `1-9` | more than one tab |

   A key that would do nothing is never advertised: `systop cpu` has one tab so
   `1-9` is hidden, a file recorded with `[trigger]` disabled has no markers so
   `]`/`[`/`x` are hidden, and the `process` module has no overlay so `h` is
   hidden.
3. **Module keys are not advertised in the hint bar.** L3/L4 belong to each
   module's own help overlay, for two reasons: support varies per module (CPU
   has no `Enter` detail view and no `Esc` back — listing them would be a lie),
   and every module already documents its own keys under `h`. The single
   exception is `h` itself, which the bar shows as the pointer at that overlay.
4. **No module footers.** A footer that spelled out its keys duplicated the
   overlay and drifted out of sync with it; a footer that only said `h:Help`
   still cost a second line under the shared bar. Both are gone. A view may
   still show **state** in its own single-line status area (current sort field,
   active CPU filter, the CPU-filter input …) — that is not key documentation.
   The homepage draws no shared bar (it owns the whole screen), so its status
   line still embeds the `h` hint (`keymap::HELP_HINT`).
4. **Unified help** — `h` (alias `?`) opens one context-adaptive help:
   current-module keys + metric explanations + global keys, in sections.
   A module's help lists only the L3 keys it actually implements (see
   `KeyBinding::except`) plus its L4 private keys.
5. **Help is non-modal** — rendered as a side/bottom panel that does **not**
   cover the content, so time navigation keys stay usable and visible
   (invariant 1).
6. **Language** — all user-facing key hints are English.

---

## 4. Implementation Map

| Concern | Location |
|---|---|
| `KeyBinding` registry + hint rendering | `src/framework/keymap.rs` |
| Layered dispatch, `ModuleAction` handling, hint bar | `src/daemon/module/replay.rs` |
| `top` dispatch + shared hint bar | `src/framework/app_runner.rs` |
| Per-module key handling | `src/top/*/background.rs`, `src/daemon/module/process_collector.rs` |
| Help overlay (derived, non-modal) | `src/top/*/view.rs` |

### Dispatch contract

The runner resolves a key in layer order and stops at the first match:

```
Ctrl-C  →  L1 time nav  →  L2 tab nav  →  module handle_key  →  L0 quit (`q`)
```

`q` is listed last on purpose, even though it is L0. It is a *fallback*: the
module sees the key first, and `q` only quits when the module left it
unhandled (returned `ModuleAction::None`). A text-entry mode owns every
printable character while it is open — irq's CPU-filter bar pushes any
`Char` into its buffer — so resolving `q` before the module would quit the
app instead of typing a `q`. `Ctrl-C` has no such conflict and stays
pre-emptive.

The practical consequence for a module author: to leave `q` working, simply
do not match it. Returning `None` is what hands it to the runner; a module
that wants `q` for itself consumes it and the fallback stands down.

Whatever `handle_key` returns is now honored by the runner
(`Quit` / `BackToHome` / `Redraw`) instead of being discarded.

---

## 5. Migration Impact

`top` mode changes together with `replay` (shared module code):

| Key | Before | After |
|---|---|---|
| `Home` / `End` | scroll to top / bottom (module) | jump to file start / end (replay nav); module scroll → `g` / `G` |
| `Tab` | cycle sort field (module) | next tab; sort → `s`. CPU and IRQ later restored `Tab` for their visible view tab bars |
| `m` | toggle marker overlay (replay global) | module view mode / sort; marker → `x` |
| `t` | IO process view (module) | next collection point (replay nav); IO process view → `o` |
| `s` | IRQ softirq (module) | cycle sort field; IRQ softirq → `r` |
| `Esc` | quit replay | exit one level |
| `q` | quit (also module "exit detail") | quit only; exit detail → `Esc` / `Backspace` |
