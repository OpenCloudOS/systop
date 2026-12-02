# NUMA monitor (`numa`)

[简体中文](../zh/numa.md)

`systop numa` shows NUMA topology, per-node memory, huge pages, and memory-allocation counters. Its Processes view also shows how a process's pages are distributed across nodes. Use it to investigate node memory pressure and possible cross-node allocation; it does **not** measure memory bandwidth or load/store locality.

## Sources and collection frequency

| Data | Source | Frequency |
|---|---|---|
| Topology | `/sys/devices/system/node/nodeN/cpulist`, `distance` | At initialization |
| Node memory | `/sys/devices/system/node/nodeN/meminfo` | Every tick |
| Allocation counters | `/sys/devices/system/node/nodeN/numastat` | Every tick |
| Huge pages | `/sys/devices/system/node/nodeN/hugepages/` | Every tick |
| Per-process page placement | `/proc/<pid>/numa_maps` | Every 10 ticks by default, only when the Processes view needs it |
| Process state and CPU affinity | `/proc/<pid>/stat`, `status` | With the process scan |

`numastat` reports event counts, not bytes. The UI labels `hit/s`, `miss/s`, `Local/s`, and `Other/s` currently display deltas between two collections, **without normalizing by elapsed time**. They are per-second rates only when the tick is one second.

Overall and per-node `local%` describe allocation counters:

```text
Δlocal_node / (Δlocal_node + Δother_node) × 100%
```

For a process, `Local%` is the fraction of its pages on nodes corresponding to its `Cpus_allowed_list`. Neither value is an observed memory-access hit ratio.

## Usage

```bash
systop numa
systop numa --numa-top-n 50
systop numa --numa-proc-interval 10
```

- `--numa-top-n` defaults to 20 and is clamped to 5–100.
- `--numa-proc-interval` defaults to 10 and is clamped to 1–3600 ticks.
- Press `u` on the homepage to open this module. Scanning `numa_maps` walks process VMAs and costs substantially more than reading node counters. Avoid the scan when the Processes view is not needed.

## Keys

| Key | Action |
|---|---|
| `Tab` / `1` / `2` / `3` | Switch between Overview, Hugepages, and Processes |
| `↑` / `↓` / `k` / `j` | Select a process |
| `PgUp` / `PgDn` / `Home` / `End` | Page or jump to the start/end |
| `h` / `H` | Toggle help |
| `r` / `R` | Redraw without forcing another collection |
| `Esc` / `Backspace` | Return to the homepage |
| `q` / `Q` | Quit standalone mode; return to the homepage when launched from it |

## Current limits

- No uncore PMU support, and no actual `/proc/vmstat` bandwidth fallback is implemented.
- `ModuleId::Numa = 9`, but the daemon factory has no NUMA branch and replay skips NUMA. Serialization helpers alone do not imply background recording support.
- Overview and Hugepages do not scan process `numa_maps`. Cost depends on process and VMA counts; timings from an old host are not a portable performance guarantee.
