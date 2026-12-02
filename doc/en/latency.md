# Latency histograms (`lat`)

[简体中文](../zh/latency.md)

`systop lat` uses eBPF to aggregate block-device I/O and run-queue latency in the kernel, while userspace periodically reads the histograms. Unlike triggers that record only threshold crossings, it exposes the full distribution and helps reveal tails or bimodal behavior hidden by averages.

## Current capabilities

| Histogram | Attach points | Dimensions |
|---|---|---|
| Block I/O | `block_rq_issue` records the start; `block_rq_complete` computes elapsed time | Device and read/write direction |
| Run queue | `sched_wakeup`, `sched_wakeup_new`, `sched_switch` | Global series only |

The bio start-time map and histogram are ordinary HASH maps; histogram updates use atomic increments. Run-queue buckets use a PERCPU_ARRAY. Do not assume both are lock-free per-CPU hashes. No fentry alternative is implemented, and there are no per-CPU or per-cgroup run-queue series.

## Buckets and statistics

Latency is measured in microseconds and divided into log2 buckets:

```text
slot 0:   [0, 1) µs
slot i:   [2^(i-1), 2^i) µs, i > 0
```

For example, slot 10 covers 512–1024 µs, slot 13 covers 4096–8192 µs, and slot 20 covers approximately 0.524–1.049 seconds.

- P50/P99 return the **upper bound of the selected bucket**, without interpolation within it.
- `max` is the upper bound of the highest non-empty bucket, not the largest observed sample. The top slot can be displayed as infinity.
- Userspace differences bucket counters between collections, so the current interval is not confused with the process-lifetime cumulative distribution.

## Usage and interface

```bash
systop lat
```

The command has no `--offcpu`, `--pid`, or other arguments. The build must enable both `top` and `ebpf`; the default feature set does. Press `l` / `L` on the homepage to open it.

One page shows bio histograms by device/direction and the global run-queue histogram. Heat bars, P50/P99, and the highest occupied bucket help identify tails. A bimodal distribution often indicates mixed request classes, but the graph alone does not prove a root cause.

| Key | Action |
|---|---|
| `r` / `R` | Redraw without forcing another sample |
| `Esc` / `Backspace` | Return to the homepage |
| `q` / `Q` | Quit standalone mode; return to the homepage when launched from it |

There are no `Tab` / `1/2/3` view selectors and no `o`, `z`, or `c` bindings.

## Privileges, kernels, and unimplemented features

Loading eBPF normally requires root or the kernel-appropriate `CAP_BPF` / `CAP_PERFMON` and lockdown permissions. Kernel BTF is required; the project documents Linux 5.8+ with `CONFIG_DEBUG_INFO_BTF` as the baseline. A failed load or attach marks that data source unavailable.

**Off-CPU stack aggregation is not implemented.** Also absent are:

- a `[latency]` TOML section;
- daemon recording and replay;
- embedded histograms in the IO module;
- homepage `iolat-p99` / `runq-p99` fields.

Do not treat `lat` as an existing rootless, always-on daemon capability. Although the hot path does not emit an event ring, tracepoints and map updates still cost CPU. Measure with the actual workload instead of reusing fixed nanosecond estimates from old design notes.
