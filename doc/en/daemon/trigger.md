# Event-driven eBPF alerts (Trigger)

[简体中文](../../zh/daemon/trigger.md)

Trigger uses eBPF in the daemon to detect scheduling, virtualization, and syscall events above thresholds, write logs, and optionally invoke trusted handler scripts. It is not "zero overhead without alerts": tracepoints, map lookups, and stack capture still run in kernel hot paths.

## Current rules

| Rule | Attach points | Trigger and output |
|---|---|---|
| `sched_delay` | `sched_wakeup`, `sched_switch` | Run-queue wait above threshold; PID, comm, delay, CPU, and the `prev` task then occupying the CPU |
| `long_vmexit` | `kvm_exit`, `kvm_entry` | VM-exit handling above threshold; vCPU, exit reason, duration, guest RIP, info fields, and kernel stack |
| `long_dstate` | `sched_switch`, `sched_wakeup` | D-state duration above threshold **when wakeup ends the wait**; PID/TID, comm, duration, CPU, and entry kernel stack |
| `long_syscall` | `raw_syscalls/sys_enter`, `sys_exit` | Selected syscalls above threshold; name/number, return value, duration, CPU, and kernel stack |

`hardclock_stuck`, `oom_kill`, and other future rules from old notes are **not implemented**. Unknown names are skipped with a warning.

`long_dstate` does not proactively alert while a task remains stuck; there is no current "alert while still blocked" polling path. `long_vmexit` requires KVM tracepoints and privileges, with kernel stacks resolved through kallsyms. Restricted addresses or failed stack capture retain a visible degradation reason.

`long_syscall` accepts syscall names or numbers in `syscall_ids`, with architecture-specific name tables for x86_64/aarch64. Raw syscall tracepoints can fire at very high rates. Even rejected events pay filtering cost, so narrow the syscall/process scope and measure.

## Configuration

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
filter_comm = ""
exclude_comm = "ksoftirqd,migration"
rate_limit = 100

[[trigger.rules]]
name = "long_syscall"
enabled = false
threshold_us = 10000
syscall_ids = ["read", "write", "fsync", "futex"]
```

- `[trigger].enabled` defaults to false; enabling it still requires at least one valid rule.
- A rule with omitted `enabled` defaults to **true**, including `long_syscall`. Explicitly set false when unwanted; there is no implicit hot-path opt-out.
- `threshold_us` defaults to 10000. `filter_comm` retains matching task names, while `exclude_comm` is a comma-separated exclusion list.
- Rules can override `rate_limit` and `script`; `rate_limit = 0` disables limiting.
- For `max_files >= 1`, the current file plus at most `max_files - 1` rotated files are kept, for at most `max_files` total.

Trigger has no separate CLI switches. `daemon start` accepts `--config`, `--foreground`, and `--clean`; rules belong in TOML.

## Thread and log format

A dedicated `trigger-monitor` thread uses epoll on rule ring fds, a shutdown eventfd, and a one-second timerfd, then calls `drain_and_write()`. This is not the old main-thread `poll_and_write()` model. The timer's current flush/finalization role does not imply D-state stuck polling exists.

Each log line has this form:

```text
[YYYY-MM-DD HH:MM:SS.mmm] WARN|CRIT <rule>: key=value ...
```

sched_delay uses `WARN` or `CRIT`; there is no `Trigger sched_delay:` severity. ktime is converted to wall-clock time. Exact fields depend on the rule. Replay can load `trigger.log` beside a `.dat` file as markers; see the [replay guide](replay.md).

## Rate limiting

Each rule has an independent token bucket, defaulting to 100 events per minute and overridable per rule. Excess events are counted rather than all being written.

After a drain processes a **nonempty event batch** for a rule, it may immediately emit a suppression summary. There is no independent "summary every 30 seconds" task. The logged duration is the actual interval from the first suppression to the current drain.

## Handler scripts and security

Configure only administrator-reviewed scripts. The daemon normally runs as root, so handlers have equivalent privileges. Do not connect unreviewed automatic remediation, arbitrary external commands, or webhooks containing sensitive data to production.

A script starts only after its event passes rate limiting and is written to the log. A per-rule `script` overrides the global script; without either, no script runs. stdin is `/dev/null`, and stdout/stderr are discarded. Scripts must be executable and finish within `script_timeout_sec`; a watchdog uses SIGKILL on timeout. At `script_max_concurrent`, new invocations are skipped while event logging continues.

Common environment variables:

| Variable | Contents |
|---|---|
| `SYSTOP_TRIGGER_RULE` | Rule name |
| `SYSTOP_TRIGGER_SEVERITY` | `WARN` / `CRIT` |
| `SYSTOP_TRIGGER_TIMESTAMP` | Wall-clock timestamp |
| `SYSTOP_TRIGGER_FIELDS` | Space-separated key=value summary |
| `SYSTOP_TRIGGER_<KEY>` | Individual field with an uppercase key |

Fields vary by rule. sched_delay provides `PID`, `COMM`, `DELAY`, `CPU`, and `PREV`; **there is no `TID`, and the variable is `PREV`, not `PREV_INFO`**. Common long_vmexit fields are `PID`, `COMM`, `VCPU`, `EXIT_REASON`, `DURATION`, `CPU`, and `KSTACK`. Confirm any required field against a test event and the rule source instead of guessing.

Minimal logging handler:

```bash
#!/bin/bash
printf '%s %s %s: %s\n' "$SYSTOP_TRIGGER_TIMESTAMP" \
  "$SYSTOP_TRIGGER_SEVERITY" "$SYSTOP_TRIGGER_RULE" \
  "$SYSTOP_TRIGGER_FIELDS" >> /var/log/systop/custom-alerts.log
```

A nonzero exit logs a warning. `total_failed` counts only spawn or watchdog-thread creation failures; **nonzero script exits and timeout kills do not increment failed**. During daemon shutdown, pending scripts are awaited for about three seconds before a warning and exit; this is not an unlimited wait.

## Build, compatibility, and validation

```bash
make bpf-trigger
```

The four precompiled objects are embedded with `aligned_bpf!`. After changing BPF C, rebuild and commit the corresponding `.o`, or `include_bytes!` fails at compile time.

Only Aya `RingBuf` is currently used. There is no automatic PERF_EVENT_ARRAY fallback for Linux 5.4. Load, verifier, attach, or permission failures skip the affected rule with a warning; preserve the underlying error to distinguish kernel capability from privilege problems.

Fixed nanosecond figures in old documents are not performance conclusions. Validate normal load, target anomalies, rate limiting, script timeout/concurrency, log rotation, replay markers, and graceful shutdown. `long_syscall` additionally requires workload-overhead measurement at a high syscall rate. Kernel map memory and BPF hot-path cost are not fully represented by daemon RSS/CPU.
