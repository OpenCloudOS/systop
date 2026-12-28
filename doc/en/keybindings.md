# Keyboard reference

[简体中文](../zh/keybindings.md)

This page covers live monitoring, `systop replay`, and their shared modules. `systop pmu ps` and `systop pmu view` have separate keymaps. The implementation starts in `src/framework/keymap.rs` and each module's `background.rs`; a module should not invent a binding for a capability it does not have.

## Common keys

| Key | Action |
|---|---|
| `q` / `Q` | Quit; see the dispatch differences below |
| `Ctrl-C` | Quit immediately |
| `h` / `H` | Open module help, if implemented |
| `↑` / `↓`, `k` / `j` | Move the selection or scroll, where supported |
| `PgUp` / `PgDn` | Page, where supported |
| `Enter` | Open details or expand the current item, where supported |
| `Esc` / `Backspace` | Close an overlay or go back one level, where supported |
| `r` / `R` | Redraw; this does not force an extra collection |
| `1`–`9` / `F1`–`F9` | Switch top-level modules in multi-module live mode |

`?` is **not** a global help alias. Only certain VMM detail views handle it explicitly. In live mode, the runner turns `q` / `Q` into Quit only when the module leaves the key unhandled, allowing text fields such as the IRQ CPU filter to accept the letter q.

## Top-level tabs and module-owned Tab

Multi-module live mode normally uses number or function keys for top-level navigation. Whether `Tab` / `Shift-Tab` changes the top-level module depends on the active module's visible view switcher: CPU and IRQ always own it, while other modules use it in standalone or single-module contexts.

| Module | Main module-specific keys |
|---|---|
| CPU | `Tab` / `Shift-Tab` metric, `m` view mode, `s` / `S` ordering; arrows move the CPU cursor, `PgUp` / `PgDn` pages, and `Enter` opens the CPU's pinned processes |
| CPU per-core processes | `Enter` opens process detail, `Esc` / `Backspace` returns to the CPU overview; arrows or `j` / `k` select a process, `PgUp` / `PgDn` page |
| IRQ | `Tab` / `Shift-Tab` hard/soft IRQ, `c` CPU-filter input, `r` soft IRQ alias |
| IO | `Tab` / `Shift-Tab` devices/processes, `p` partitions, `o` process view |
| Network | `Tab` / `Shift-Tab` interfaces/protocols/softnet, `v` virtual interfaces, `p` protocol statistics, `n` softnet, `s` softnet sort |
| MSR | `Tab` / `Shift-Tab` overview/per-CPU, `d` per-CPU detail |
| VMM | `Tab` / `Shift-Tab` enter/leave VM detail; in detail, `e` / `E` changes the exit source and `v` changes the scrolling panel |
| Process | `c` / `m` / `i` sort by CPU/memory/IO |
| Process detail | `Enter` / `→` expand a callchain, `←` collapse, `f` open files, `s` / `S` reset sampling |
| NUMA | `Tab`, `1` / `2` / `3` switch views |
| cgroup | `Tab` / `Enter` list/detail, `s` / `S` cycle sorting |
| Topo | `t` / `T` toggle live utilization |
| Latency | Common redraw/back/quit keys only; no private Tab views |

The source and each module's `h` help are authoritative for the latest key set.

## Replay keys

| Key | Action |
|---|---|
| `Space` | Play / pause |
| `+` / `-` | Increase / decrease speed |
| `t` / `T` | Move to the adjacent collection point containing data for the active module, applying intermediate records from other modules |
| `Home` / `End` | Jump to the start / end of the file |
| `b` | Enter a target time |
| `]` / `[` | Jump to the next / previous event marker |
| `x` | Toggle marker overlay |

The hint bar shows `]`, `[`, and `x` only when markers were loaded. Marker navigation selects the **first record whose timestamp is not earlier than the marker**, not the nearest record in either direction.

Replay differs from live mode in two important ways:

- `Tab` / `Shift-Tab` always belong to the current module; only number keys switch top-level modules.
- `q` / `Q` quit before module dispatch. An unhandled `Esc` also exits at the outermost level, but `Backspace` does not have equivalent global-exit behavior. Only the `b` time-input mode takes exclusive ownership before global matching.

## Hints and help implementation

The runner or replay loop draws one shared bottom hint bar with only the global keys available in the current context. Module-specific keys live in the `h` help overlay instead of being duplicated in the footer. Help is non-modal and should not cover all monitoring data.

A frame may have exactly one footer painter. When the outer shell already reserves and draws the bottom bar for a module, it passes `RenderCtx::HOST_OWNS_FOOTER`; when the shell draws no bar (for example the homepage `BackgroundRunner`), it passes `RenderCtx::VIEW_OWNS_FOOTER` and only the top-level view paints the footer once. Nested pages such as an in-module detail page or secondary list must forward the same context and paint only when `paint_footer` is true. Treating every nested page as an independent full-screen view produces two `h:Help q:Quit` rows. The homepage's custom sort-status and input bars follow the same ownership rule.

| Implementation | Location |
|---|---|
| Key registry and hint generation | `src/framework/keymap.rs` |
| Live dispatch | `src/framework/app_runner.rs`, `framework/background.rs` |
| Replay dispatch | `src/daemon/module/replay.rs` |
| Module-specific keys | `src/top/*/background.rs`, `src/daemon/module/process_collector.rs` |
