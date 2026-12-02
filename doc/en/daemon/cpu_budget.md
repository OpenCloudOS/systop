# Daemon CPU overhead control

[简体中文](../../zh/daemon/cpu_budget.md)

On hosts where most CPUs are assigned to vCPUs, the daemon should avoid long uninterrupted CPU runs. The current implementation combines per-module intervals, a collection budget, cooperative yielding, and external scheduling. It is not a hard real-time CPU limiter.

## Scheduling model

`TaskScheduler` runs due `CollectTask`s in order, records duration, errors, and completion, and notifies subscribers such as `BudgetGuard`. The Recorder is **not an ordinary subscriber**: snapshots are gathered after the scheduling cycle and handed to the recorder worker separately.

Successfully created modules receive priorities from 1 in their `[module].enabled` order. There is no `--modules` option and no fixed `PMU = -1`; PMU is an independent component.

```toml
[module]
enabled = ["cpu", "mem", "irq", "process"]
tick = 1000
max_collect_time_us = 500

[module.intervals]
cpu = 1
mem = 60
irq = 10
process = 60
```

## The budget is soft, not an interruption

`max_collect_time_us` defaults to 500 µs and is clamped to 10–1000 µs. The scheduler checks the cycle budget **before starting each task**:

- Budget remaining: call ordinary `collect()`.
- Budget exhausted: still run the full `collect_cooperative()`, allowing the task to yield at natural boundaries.
- A running task is neither cancelled nor skipped for exceeding the budget.

This reduces the likelihood of uninterrupted CPU runs and latency tails, but it cannot guarantee that every cycle finishes within 500 µs. Budget timing uses a monotonic clock so NTP adjustments do not change elapsed intervals.

## Two levels of yielding

1. **Between modules:** the scheduler yields between tasks.
2. **Within a module:** modules implementing `collect_cooperative()` can yield at natural boundaries such as batches during a large process walk. Modules without an override run ordinary `collect()` only.

Do not describe this as "yield after every write." Only selected module-recording paths use `write_with_yield`. Trigger writes from its own thread, PMU has separate yield budgets, and all three PMU budgets default to 0.

## External scheduling policies

systop does not impose SCHED_IDLE, cgroup, or taskset policy internally; the deployment system can choose what fits the host. For example, with systemd:

```ini
[Service]
ExecStart=/usr/local/bin/systop daemon start --config /etc/systop/daemon.toml --foreground
CPUSchedulingPolicy=idle
Nice=19
CPUQuota=5%
```

For an authorized manual test:

```bash
chrt --idle 0 nice -n 19 systop daemon start \
  --config /etc/systop/daemon.toml --foreground
```

These settings affect scheduling but do not fix expensive collection logic or replace `dryrun` permission and disk checks. Validate production changes in a test environment for their effect on both the host and workloads.

## Write-path and PMU boundaries

- The recorder worker handles block compression, writes, rotation, and final-block/fsync handling on shutdown. There is no current "flush every 10 cycles" flow.
- PMU uses independent readers/writers and bounded cold-path queues, not the module scheduler.
- Trigger is driven by the `trigger-monitor` thread. At high event rates, configure rate limits and measure the in-kernel eBPF hot path as well.

## Validation

```bash
systop bench --modules-only --iterations 100 --warmup 5
systop bench --modules-only --filter homepage --iterations 100
systop bench --modules-only --filter process --iterations 100
```

This benchmark covers collection, sorting, and snapshot construction/release only. It excludes TUI rendering, serialization, disk writes, and in-kernel eBPF cost. Consecutive warm-cache samples are not equivalent to long-term once-per-second collection.

For the daemon, also inspect actual sample/drop counts and disk usage in `daemon status`, and measure daemon CPU, RSS, workload throughput, and P99 under an authorized representative workload. VMM results without VMs and Trigger results without events do not describe a busy host.
