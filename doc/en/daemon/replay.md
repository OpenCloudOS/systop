# Historical replay (`replay`)

[简体中文](../../zh/daemon/replay.md)

`systop replay` reads snapshots from a `.dat` recording and reuses module views through `MonitorModule::restore()` and `render()`. Replay has its own event loop and never recollects live data from the local host.

## Supported modules

Replay currently creates CPU, Memory, IRQ, Network, IO, VMM, MSR, and Process modules. NUMA, cgroup, Topo, and Latency have no replay factory branch; the existence of a live view does not imply replay support.

DataPlayer indexes v2 blocks and decompresses them lazily for the default `compress = true` format. It also reads v1 raw records. Only recorded modules supported by replay are displayed.

## Starting replay

```bash
systop replay /data/systop/systop-20260101-120000.dat
systop replay --from '2026-01-01 12:00:03' /data/systop/systop-20260101-120000.dat
```

`--from` and `--to` accept second-resolution `YYYY-MM-DD HH:MM:SS`. `--from` seeks to the first record not earlier than the target. `--to` is currently **not a strict playback boundary**: it prevents restoring a record group when that group's first timestamp exceeds the value, but it neither stops the player nor filters every later record in the group. For a strict analysis window, use the PMU tools' time filters and inspect the resulting content.

## Navigation

| Key | Action |
|---|---|
| `t` / `T` | Move to the adjacent collection point containing data for the active module, applying intermediate records from other modules |
| `Space` | Play / pause; replay starts paused |
| `+` / `-` | Change playback speed |
| `Home` / `End` | Jump to the start / end of the file |
| `b` | Enter a target time |
| `1`–`9` | Switch replay modules |
| `]` / `[` | Jump to the next / previous marker |
| `x` | Toggle marker overlay |
| `q` / `Q` / `Ctrl-C` | Quit |

Autoplay advances through ordinary record groups, unlike `t`, which finds data for the active module. `Tab` / `Shift-Tab` always belong to the current module; only number keys change top-level modules. `q` / `Q` quit before module dispatch. An unhandled `Esc` also exits at the outermost level, while `Backspace` has no equivalent global-exit behavior. The `b` time-input mode takes exclusive keyboard ownership first.

## Markers

Replay looks for `trigger.log` and `snapshots/` beside the `.dat` file. Override them with `--trigger-log <file>` and `--markers <directory>`. `--markers` is not an external event text file.

```bash
systop replay recording.dat --trigger-log /path/trigger.log
systop replay recording.dat --markers /path/to/snapshots
```

A marker selects the first record with `timestamp >= marker`, not the nearest timestamp. The `]`, `[`, and `x` hints are hidden when no markers are loaded. See [snapshots and markers](../snapshot.md) for their formats.

## Implementation map

| Responsibility | Location |
|---|---|
| v1/v2 reads, indexing, and time seeking | `src/daemon/module/player.rs` |
| Module creation, restore, and the replay loop | `src/daemon/module/replay.rs` |
| Trigger / snapshot markers | `src/daemon/module/markers.rs` |
| Shared keyboard conventions | [Keyboard reference](../keybindings.md) |
