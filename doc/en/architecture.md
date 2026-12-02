# Architecture

[简体中文](../zh/architecture.md)

`systop` has four main parts: CLI dispatch, the terminal module framework, data collection, and optional background recording and analysis. Live monitoring works on ordinary Linux hosts; KVM, PMU, eBPF, and timelines are opt-in capabilities.

```text
CLI (clap)
  ├─ live TUI: home / cpu / mem / irq / net / io / vmm / msr / numa / topo / cgroup / lat
  ├─ one-shot snapshot
  ├─ replay of an existing .dat recording
  └─ daemon
       ├─ module scheduler → recorder worker → compressed .dat files
       ├─ PMU readers → per-NUMA .pmu state → perf.data / flame graph tools
       ├─ trigger-monitor thread → trigger.log
       └─ optional taskstate writer → timeline-*.taskstate
```

## Module interface

Live monitoring modules implement `MonitorModule: Send`. The framework owns the terminal lifecycle, event loop, background collection, and drawing; modules own their data sources, views, and module-specific keys.

```rust
pub trait MonitorModule: Send {
    fn name(&self) -> &str;
    fn collect(&mut self) -> anyhow::Result<()>;
    fn render(&self, frame: &mut ratatui::Frame, area: ratatui::layout::Rect);
    fn handle_key(&mut self, key: crossterm::event::KeyEvent) -> ModuleAction;
    fn snapshot(&self) -> Option<Vec<u8>> { None }
    fn restore(&mut self, _data: &[u8]) -> anyhow::Result<()> { Ok(()) }
    fn collect_cooperative(
        &mut self,
        yield_fn: &mut dyn FnMut(),
    ) -> anyhow::Result<()> {
        self.collect()
    }
}
```

In addition to `None`, `Quit`, `Redraw`, and `SwitchTab`, `ModuleAction` includes `LaunchModule` and `BackToHome` for navigation between the homepage and submodules. The live runner applies `q` / `Q` only after the module leaves the key unhandled, so typing those letters into an input field does not quit the application.

## Collection and recording boundaries

- **Homepage process backend:** automatically selects `task_iter` (Linux 5.8+) or procfs.
- **Daemon Process backend:** shares the live homepage's actual backend selection: `task_iter > procfs`.
- **Recording format:** `compress = true` writes v2 LZ4 blocks by default; `compress = false` selects v1 raw records. The recorder worker handles compression, block writes, rotation, and flushing during shutdown.
- **Replay:** deserializes a `.dat` file and reuses supported module views. Not every live module supports recording or replay; see the [replay guide](daemon/replay.md).
- **PMU:** runs independently of the module scheduler, with per-NUMA rings, bounded cold-path queues, and embedded dictionaries. Conversion and symbol resolution stay out of the sampling hot path.
- **Trigger:** a separate `trigger-monitor` thread watches eBPF rings, a shutdown eventfd, and a timer instead of running in the module collection loop.

## Source layout

```text
src/
├── main.rs             CLI entry point and subcommand dispatch
├── cli.rs              clap argument definitions
├── framework/          Event loop, runners, keymap, and shared widgets
├── collector/          /proc, /sys, perf, process backends, and PSI
├── top/                Interactive modules: home, cpu, mem, vmm, irq, net, io, numa, msr, topo, cg, lat
├── snapshot/           One-shot text / JSON snapshots
└── daemon/
    ├── module/         Module scheduling, recording, rotation, and replay
    ├── pmu/            PMU sampling, perf.data conversion, and flame graphs
    ├── trigger/        Event-driven eBPF alerts
    └── timeline/       taskstate recording and scheduling timeline queries
bpf/                    eBPF sources and committed object files
doc/
├── zh/                 Chinese documentation
├── en/                 English documentation
└── assets/             Images and recordings shared by both languages
```

## Recording files

| File | Responsibility |
|---|---|
| `src/daemon/module/recorder.rs` | File header, record framing, and compression selection |
| `src/daemon/module/pipeline.rs` | Bounded queue and background recorder worker |
| `src/daemon/module/block.rs` | v2 block format and LZ4 codec |
| `src/daemon/module/storage.rs` | File rotation and expiry |
| `src/daemon/module/player.rs` | Block index, lazy decompression, and time seeking |

## Main dependencies

| Dependency | Purpose |
|---|---|
| `ratatui` / `crossterm` | Terminal UI |
| `clap` | CLI parsing |
| `bincode` / `serde` / `toml` | Recording serialization and configuration |
| `lz4_flex` | Recording compression |
| `libc` / `perf-event-open-sys` | System calls and perf_event |
| `aya` / `aya-obj` / `object` (optional) | eBPF loading and object parsing |
| `blazesym` (optional) | Userspace DWARF stack unwinding |

`Cargo.toml` is authoritative for features, MSRV, and versions. See the [user guide](usage.md#deployment-development-and-benchmarks) for overhead measurement and the [recording format](data_format.md) for on-disk details.
