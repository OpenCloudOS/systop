# Daemon Process collection

[简体中文](../../zh/daemon/process.md)

The `process` module writes per-process CPU, memory, I/O, and state into `.dat` recordings, allowing replay to reuse the same process view. `ModuleId::Process = 2`.

## Backend selection

The actual backend order is `task_iter > procfs`:

- `task_iter` enumerates tasks through the kernel iterator;
- procfs walks `/proc` as the general fallback.

Some comments still mention an early standalone eBPF process backend, but the current `BackendPreference` enum and selector contain only these two backends.

Backends optimize task enumeration and part of the data path. Fields such as RSS, VIRT, state, and I/O can still require `/proc/<pid>/...` reads. Access to another user's I/O and similar fields is permission-dependent; missing values must not be interpreted as zero.

## Recorded data

`DaemonProcessSnapshot` contains `processes`, `total_count`, and `running_count`. Each `DaemonProcessInfo` stores the PID, RSS/VIRT, I/O counters, state, nice value, thread count, last CPU, command name, precomputed user/system/guest/total CPU percentages, memory percentage, and user label.

For bincode layout compatibility, `uid`, raw `cpu_utime_ticks`, `cpu_stime_ticks`, `guest_time_ticks`, and `starttime` are currently reserved and written as zero. Do not consume them as historical counters. Replay primarily uses the precomputed percentages and display fields.

Data is serialized with bincode and written by the recorder worker using the common `.dat` format. `restore()` deserializes the snapshot and rebuilds the display list, so Process supports both daemon recording and replay.

## Configuration and scheduling

```toml
[module]
enabled = ["cpu", "mem", "process"]

[module.intervals]
process = 5
```

```bash
sudo systop daemon dryrun --config /etc/systop/daemon.toml
sudo systop daemon start --config /etc/systop/daemon.toml
```

There is no fixed "priority 6." Successfully created modules receive priorities from 1 in their `[module].enabled` order. PMU is an independent component, not a scheduler task with a fixed priority of -1.

## Measuring overhead

```bash
systop bench --modules-only --filter process --iterations 100 --warmup 5
```

This benchmark covers collection, sorting, and snapshot construction for the module. It excludes daemon writes, in-kernel eBPF cost, and long-term runtime behavior. Results vary with process count, backend, and `/proc` permissions; fixed microsecond figures from old documents are not capacity guarantees.
