# cgroup and container monitoring (`cgroup`)

[简体中文](../zh/cgroup.md)

`systop cgroup` uses control groups as resource-accounting units to investigate container CPU throttling, memory limits, OOM kills, and PID exhaustion. It reads each cgroup's own statistics rather than reaggregating every process metric.

## Supported data

The collector prefers the cgroup v2 unified hierarchy and falls back to v1. There is no mixed v1+v2 collection mode.

| Field | v2 source | v1 source |
|---|---|---|
| CPU usage | `usage_usec` in `cpu.stat` | `cpuacct.usage`, converted from ns to µs |
| Throttle count and duration | `nr_throttled`, `throttled_usec` in `cpu.stat` | `nr_throttled`, `throttled_time` in `cpu.stat` |
| CPU quota / period | `cpu.max` | `cpu.cfs_quota_us`, `cpu.cfs_period_us` |
| Memory usage / limit | `memory.current` / `memory.max` | `memory.usage_in_bytes` / `memory.limit_in_bytes` |
| Cumulative OOM kills | `oom_kill` in `memory.events` | `oom_kill` in `memory.oom_control` |
| PID count / limit | `pids.current` / `pids.max` | Files with the same names |
| Process count | Lines in `cgroup.procs` | Lines in `cgroup.procs` |

**Not implemented:** `io.stat`, per-cgroup PSI, cpusets, `memory.events` high/max, or process-summed CPU/RSS/IO. Do not build automation around those fields.

## Metric semantics

- `THrtl%` is the interval's throttled-time delta divided by actual elapsed wall time, multiplied by 100. It is not `nr_throttled / nr_periods`.
- Despite its column name, `RSS` shows the cgroup's `memory.current` or v1 `memory.usage_in_bytes`, **not a sum of process RSS**.
- `OOM` is the kernel's cumulative `oom_kill` counter, not a one-hour window.
- Missing CFS quota or unreadable fields are reported as unavailable rather than fabricated as zero.

Runtime, short container ID, Kubernetes QoS, and systemd unit names are inferred from cgroup paths on a best-effort basis. The collector does not connect to Docker/containerd sockets, so a short ID or path component may be all that is available.

## Usage and keys

```bash
systop cgroup
systop --interval 2000 cgroup
systop cgroup --top-n 50
```

`--top-n` defaults to 100 and limits the list size. Press `g` / `G` on the homepage to open the module.

| Key | Action |
|---|---|
| `Tab` / `Enter` | Switch between List and Detail |
| `↑` / `↓` / `k` / `j` | Select a cgroup |
| `s` / `S` | Cycle `CPU% → THrtl% → RSS → PIDS` ordering |
| `r` / `R` | Redraw without forcing another collection |
| `Esc` / `Backspace` | Go back |
| `q` / `Q` | Quit standalone mode; return to the homepage when launched from it |

Only List and Detail views exist. There is no ownership tree, direct `1/2/3` selection, name filter, or separate sort-direction key. List columns are `NAME / RUNTIME / PROC / CPU% / THrtl% / RSS / MEMmax / PIDS / OOM`.

## Integration limits and cost

The homepage can summarize active cgroups, throttling, and cumulative OOM kills. Snapshots retain only groups with current throttling or OOM kills. The daemon factory has no cgroup branch or Module ID, so **daemon recording and replay are unsupported**.

There is no `[cgroup]` TOML section; `top_n` is a CLI option. Cost comes mainly from walking active cgroups and reading control files. Process count comes from `cgroup.procs` without collecting full details for every process.
