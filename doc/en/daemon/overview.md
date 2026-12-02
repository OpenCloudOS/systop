# Daemon overview

[简体中文](../../zh/daemon/overview.md)

The daemon separates periodic metric recording, PMU sampling, eBPF alerts, and optional taskstate timelines into independent components. Ordinary live monitoring does not require a daemon.

## Topic index

| Document | Contents |
|---|---|
| [Configuration](config.md) | TOML fields, defaults, rotation, and retention |
| [CPU budgeting](cpu_budget.md) | Cooperative collection, yielding, and external scheduling |
| [PMU](pmu.md) | Per-NUMA sampling, `.pmu`, export, and flame graphs |
| [Process](process.md) | Process recording and backend selection |
| [Replay](replay.md) | `.dat` playback, time navigation, and markers |
| [Trigger](trigger.md) | Four eBPF alert rules, logging, and scripts |
| [Timeline](timeline.md) | taskstate rings and scheduling timeline SVGs |
| [perf and symbols](perf.md) | Current perf records and userspace symbol paths |

## Components and thread model

```text
daemon
├─ Module scheduler
│   └─ enabled modules → snapshot collection
│       → systop-recorder worker → .dat rotation / retention
├─ PMU component
│   ├─ Ring Readers → per-NUMA sample rings
│   ├─ Dict Writer → embedded callchain dictionary
│   └─ Systop Writer → task identities + MmapSlot + filename ring
├─ trigger-monitor thread
│   └─ eBPF ring fds + shutdown eventfd + 1s timer → trigger.log
└─ optional taskstate writer
    └─ target-thread waits → timeline-*.taskstate ring
```

| Component | Output | Lifecycle |
|---|---|---|
| Module | v2 LZ4 `.dat` by default | Time rotation, age expiry, and optional total-size cleanup |
| PMU | One `.pmu` with embedded dictionaries | Fixed rings and bounded regions, with compatible-file reuse by default |
| Trigger | Text `trigger.log` | Size-based rotation |
| Timeline | `timeline-*.taskstate` | Fixed ring with managed old-file cleanup on reuse |

The current writers are `SyscallFileWriter` and `MmapRingWriter`. A separate recorder worker compresses and writes module data instead of synchronously writing the entire file in the scheduler thread. Trigger writes directly from its own thread, and neither PMU nor timeline uses the module's common write path.

## Process lifecycle

The default startup uses double-fork and `setsid`, with the child returning its PID through a pipe. Use `--foreground` for debugging or systemd supervision. SIGTERM/SIGINT initiate graceful shutdown. `daemon stop` waits for cleanup; `stop --force` sends SIGKILL and skips the final flush.

| File | Path | Purpose |
|---|---|---|
| PID | `/var/run/systop.pid` | Prevents duplicate startup and locates the process for status/stop |
| Status | `/dev/shm/systop.status` | **TOML**, not JSON; stored in tmpfs |

A forced stop can lose the `.dat` block currently being assembled. mmap'd `.pmu` pages remain kernel-managed, but the header cursor may not yet cover the latest samples. Do not use forced stop as the normal lifecycle operation.

## Supported daemon modules

| ID | Module | Main source |
|---|---|---|
| 0 | CPU | `/proc/stat` |
| 1 | VMM | QEMU/KVM tasks and host data |
| 2 | Process | Task backends and `/proc/<pid>` |
| 3 | IRQ | `/proc/interrupts`, softirqs |
| 4 | MSR | perf performance counters |
| 5 | Network | `/proc/net/dev` and related sources |
| 6 | IO | `/proc/diskstats` and related sources |
| 7 | Memory | `/proc/meminfo`, NUMA |
| 8 | Home | Reserved enum value |
| 9 | Numa | Reserved enum value; the current daemon factory does not create it |

cgroup, latency, and topo have no Module ID or daemon factory branch. See the [replay guide](replay.md) for recording and playback coverage.

## Common commands

```bash
sudo systop daemon dryrun --config /etc/systop/daemon.toml
sudo systop daemon start --config /etc/systop/daemon.toml
sudo systop daemon status
sudo systop daemon stop

systop replay --from '2026-01-01 12:00:03' /var/log/systop/systop-20260101-120000.dat

systop pmu convert --input /var/log/systop/pmu-20260101-120000.pmu \
  --output perf.data --from '2026-01-01 12:00:00' --to '2026-01-01 12:01:00'
systop pmu ps --input /var/log/systop/pmu-20260101-120000.pmu \
  --from '2026-01-01 12:00:00'
systop pmu view --input /var/log/systop/pmu-20260101-120000.pmu
```

`daemon start` accepts only `--config`, `--foreground`, and `--clean` as control options; modules and output directories belong in TOML. PMU `convert` requires `--from`, with `--to` defaulting to 60 seconds later. `ps` accepts `--input`, not a `-i` short alias.

## Implementation map

| Responsibility | Location |
|---|---|
| Component registration and main loop | `src/daemon/mod.rs`, `runtime.rs` |
| Configuration parsing | `src/daemon/config.rs`, `module/config.rs`, `pmu/config.rs` |
| Module scheduling | `src/daemon/scheduler.rs`, `module/runtime.rs` |
| Recording and replay | `src/daemon/module/{recorder,pipeline,storage,player,replay}.rs` |
| PMU data plane | `src/daemon/pmu/core/` |
| PMU conversion and analysis | `src/daemon/pmu/{convert,flame,ps,view}/` |
| Trigger | `src/daemon/trigger/` |
| Timeline | `src/daemon/timeline/taskstate/` |

See the [architecture guide](../architecture.md) for overall module boundaries.
