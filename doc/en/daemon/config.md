# Daemon configuration (TOML)

[简体中文](../../zh/daemon/config.md)

`daemon start` requires a TOML file through `--config`. Only `--foreground` and `--clean` have CLI overrides; all other runtime settings live in the file. Unknown top-level sections are rejected. Unknown fields in `[pmu]` and `[timeline]` also fail parsing rather than being silently ignored.

## Preflight and lifecycle

```bash
sudo systop daemon dryrun --config /etc/systop/daemon.toml
sudo systop daemon start --config /etc/systop/daemon.toml
sudo systop daemon status
sudo systop daemon stop
```

Use `--foreground` for debugging. `--clean` deletes managed `.dat`, `.pmu`, `timeline-*.taskstate`, log, and trigger history in the output directory before creating fresh files. It is not a lossless restart option.

## Minimal example

```toml
[common]
output_dir = "/var/log/systop"
log_level = "info"
foreground = false

[module]
enabled = ["cpu", "mem", "irq", "net", "io", "process"]
tick = 1000
data_rotate_min = 30
max_age_hours = 24
max_total_mb = 4096
compress = true
block_size_kb = 1024
queue_capacity = 256

[module.intervals]
cpu = 1
mem = 60
irq = 10
net = 10
io = 10
process = 60

[pmu]
enabled = false

[trigger]
enabled = false

[timeline]
enabled = false
```

`config-perf.toml` and `config-virt.toml` in the repository root are fuller scenario profiles. Review the output directory, PMU preallocation, and retention policy before use. `config-virt.toml` ships with an empty `[module].enabled` list.

## `[common]`

| Field | Default | Meaning |
|---|---|---|
| `output_dir` | `/var/log/systop` | Destination for `.dat`, default PMU, timeline, and default trigger output |
| `foreground` | `false` | Run in the foreground; CLI `--foreground` overrides it |
| `log_level` | `info` | `error` / `warn` / `info` / `debug` / `trace` |
| `log_dir` | `output_dir` | Logs go to the output directory when unset |
| `clean` | `false` | Clean managed old data at startup; CLI `--clean` overrides it |
| `arena_max_mb` | Unlimited | Hard mimalloc arena limit; exceeding it aborts the daemon |
| `max_collect_time_us` | `500` | Module collection budget, 10–1000 µs; also accepted under `[module]` |

Keep `arena_max_mb` comfortably above observed steady-state RSS. The hard cap is ignored when `live_dwarf_unwind` is enabled. The collection budget is not a hard timeout: once an over-budget task starts, it runs to completion rather than being cancelled.

## `[module]`

| Field | Default | Meaning |
|---|---|---|
| `enabled` | `[]` | Modules to record; `["all"]` expands to every supported daemon module |
| `tick` | `1000` | Scheduler base interval in milliseconds |
| `intervals.<module>` | See below | Per-module integer-second interval |
| `data_rotate_min` | `30` | `.dat` rotation interval in minutes |
| `max_age_hours` | `24` | Maximum recording age |
| `max_total_mb` | `0` | Total `.dat` size limit; 0 disables size-based deletion |
| `compress` | `true` | v2 LZ4 blocks; false selects v1 raw records |
| `block_size_kb` | `1024` | Uncompressed block size, 16–65536 KiB |
| `queue_capacity` | `256` | Recording queue slots, 8–65536; the oldest snapshot is dropped when full |

Default intervals are 1 second for CPU, 60 seconds for Memory, 10 seconds for IRQ/Network/IO/MSR, and 60 seconds for VMM/Process. Scheduling uses multiples of the base tick. There is no `[module].bind` setting; adding it does not configure CPU affinity.

`cgroup`, `lat`, `topo`, and `numa` are not current daemon modules. Adding them to `enabled` does not produce recordings.

## `[pmu]`

**PMU is enabled by default even when the section is absent.** Set `enabled = false` explicitly if you do not want sampling or its disk preallocation.

| Field | Default | Meaning |
|---|---|---|
| `enabled` | `true` | PMU master switch |
| `mode` | `freq` | `freq` or `period`; period is generally preferable for long-running profiling |
| `freq` | `99` | Frequency-mode sampling rate, 99–9999 Hz |
| `period` | `10000000` | Period-mode event interval, 1000–1000000000 |
| `event` | `cycles` | `cycles` / `instructions` / `cache-misses` / `branch-misses` |
| `output` | Automatically named | Explicit `.pmu` path |
| `ring_buffer_total_mb` | `512` | Total per-NUMA ring allocation, at least 1 MiB |
| `callchain_dict_region_mb` | `512` | Embedded callchain dictionary, rounded down to 2 MiB units |
| `metadata_filename_ring_mb` | `4` | Embedded bounded filename ring |
| `mmap_pool_mb` | `0` | 0 selects the built-in limit, not an unlimited pool |
| `mmap_events` | `true` | Record runtime `PERF_RECORD_MMAP`; required for user symbols |
| `perf_ringbuf_kb` | `64` | Per-CPU perf ring size |
| `live_dwarf_unwind` | `false` | Live DWARF user-stack unwinding, with additional CPU cost |
| `dwarf_stack_size` | `8192` | Stack snapshot size, 512–65536 bytes |
| `exclude_idle` | `true` | Exclude idle samples |
| `exclude_user/kernel/hv` | `false` | Filter execution contexts |
| `exclude_host/guest` | `false` | Host/guest filters; enabling both produces no samples |
| `target_cpus` | All | CPU set such as `"0-3,8"`; not `bind` |
| `target_pids` | All | List of `i32` PIDs |
| `ring_reader_threads` | `percore` | `percore` or `pernuma`; invalid values warn and fall back |
| Three `*_yield_budget` fields | `0` | 0 disables explicit yielding |
| `chunk_size_kb` | `16` | Ring publication chunk size |
| `task_pid_generation_depth` | `4` | Lifecycle generations retained per PID/TID |
| `task_queue_capacity_per_cpu` | `128` | Per-CPU capacity of bounded task-event queues |
| `dict_queue_capacity_per_cpu` | `128` | Per-CPU capacity of bounded dictionary-write queues |

`.pmu` disk usage also includes dictionaries, the filename ring, the MMAP pool, and PID-generation arrays; it is not equal to `ring_buffer_total_mb`. Use `daemon dryrun` preallocation estimates and `daemon status` region sizes.

By default the daemon reuses the newest compatible PMU file. Compatibility includes event/ring settings, format version, both dictionary region sizes, MMAP-pool capacity, and PID-record capacity. Incompatible files cause startup to fail rather than being silently deleted. Reuse rebuilds Bloom filters and persistent cursors, while many per-session counters are reset.

`record_symbols`, `sla_threshold_us`, `sla_log_rate_limit_secs`, `wakeup_events`, and `bind` do not exist. Adding them to `[pmu]` causes parsing to fail.

## `[trigger]`

```toml
[trigger]
enabled = true
output = "/var/log/systop/trigger.log"
max_size = "10M"
max_files = 5
rate_limit = 100
script_timeout_sec = 10
script_max_concurrent = 4

[[trigger.rules]]
name = "sched_delay"
enabled = true
threshold_us = 10000
```

Built-in rules are `sched_delay`, `long_vmexit`, `long_dstate`, and `long_syscall`. A rule with omitted `enabled` defaults to true; explicitly disable the hot-path `long_syscall` rule if you do not want it. For `max_files >= 1`, the current file plus at most `max_files - 1` rotated files are retained, for at most `max_files` files in total. See the [trigger guide](trigger.md) for rules and script variables.

## `[timeline]`

```toml
[timeline]
enabled = true
target_pids = [1234]
capacity_mb = 64
sleep_threshold_us = 10000
dstate_threshold_us = 10000
runnable_threshold_us = 10000
```

`target_pids` is required when enabled, with at most 1024 nonzero TGIDs. `capacity_mb` must be 1–4096, and thresholds must be positive. Timeline also requires PMU with `mmap_events = true`. See the [timeline guide](timeline.md) for pairing and cleanup.
