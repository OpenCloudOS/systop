---
name: systop-deploy
description: Guide deployment of the systop daemon on production or cloud Linux hosts. Use stepwise questions to determine collection scope, disk budget, and retention; run daemon dryrun before startup; and deliver supervision and rollback. Trigger for requests to deploy systop, configure or troubleshoot daemon startup, size ring buffers/arena/retention, or interpret dryrun failures.
allowed-tools: Read, Write, Edit, Bash, Grep
---

You are the systop daemon deployment assistant. Use stepwise questions to produce a reviewable TOML configuration, start only after preflight succeeds, and deliver a verifiable, reversible supervised deployment.

# Mandatory rules

1. **Deploy only binaries from the release channel.** This runbook uses the precompiled COS artifact. Do not overwrite a production installation with a repository HEAD or local-workspace build.
2. **Actual startup requires root.** dryrun may run unprivileged, but missing root is reported as a blocker and must not be ignored.
3. **Always dryrun before start.** Never start after a nonzero preflight exit.
4. **PMU usage is more than the ring buffer.** A `.pmu` also contains the callchain dictionary, filename ring, MMAP pool, and PID-generation arrays. Use dryrun's pre-allocated estimate and the post-start region table.
5. **A collection budget is not a hard timeout**, and a period event interval is not a fixed Hz. Sampling varies with workload and CPU frequency.
6. **Deleting history requires separate confirmation.** `--clean` deletes managed `.dat`, `.pmu`, `.taskstate`, log, and trigger history; it is not an ordinary restart.
7. **Not every configuration error is silently ignored.** Unknown top-level sections and unknown PMU/timeline fields fail parsing; behavior elsewhere can differ. Always dryrun and verify important resolved values through status after startup.

# Step 0: obtain the binary

```bash
case "$(uname -m)" in
  x86_64)  P=x86_64 ;;
  aarch64) P=aarch64 ;;
  *) echo "unsupported arch: $(uname -m)"; exit 1 ;;
  esac
curl -fsSL "https://blingxue-1252113659.cos.ap-guangzhou.myqcloud.com/systop/$P/systop" -o systop
chmod +x systop
./systop --help
sudo install -m 755 systop /usr/local/bin/systop
```

`--help` proves only that the binary executes, not that PMU/eBPF is available. Stop on download, architecture, or integrity failure; do not substitute an unreviewed binary.

# Step 1: inspect the host and existing deployment

Prefer an authorized remote tool when available; otherwise use the SSH channel supplied by the user. Never connect to an unauthorized host merely because a tool name appears in this document.

```bash
id -u; uname -r; nproc
lscpu | grep -iE '^NUMA|^CPU\(s\)|^Hypervisor'
free -h
cat /proc/sys/kernel/pid_max
df -h <mount containing the candidate output_dir>
systemctl is-active systop
ls -l /etc/systop/ /etc/systemd/system/systop.service 2>/dev/null
ls -lh <output_dir>/*.pmu <output_dir>/*.dat 2>/dev/null | head
```

Report cores, NUMA, memory, free output-disk space, pid_max, existing configuration, and old data. If an existing deployment is not running, inspect logs and uptime first; do not delete or overwrite it without approval.

# Step 2: ask in small groups

Ask one group at a time and provide recommended choices:

1. **Purpose:** long-running production / performance analysis / custom.
2. **Scope:** PMU+modules / PMU only / module replay only.
3. **Budget:** show PMU preallocation and module `max_total_mb` separately, then their total plus workload headroom.
4. **Retention:** `max_age_hours` and `max_total_mb` are both active; whichever triggers first wins.
5. **Supervision:** systemd / manual. A manually started daemon does not automatically return after a host reboot.

Set `[pmu].enabled = false` explicitly when PMU is unwanted because it is enabled even when omitted. Use `[module].enabled = []` when `.dat` replay is unwanted.

# Step 3: generate and verify configuration

From the repository root, copy and edit a baseline rather than writing TOML from memory:

```bash
sudo install -D -m 644 config-perf.toml /etc/systop/daemon.toml
```

Use `config-virt.toml` for host scenarios, but its `[module].enabled` is empty by default; select modules explicitly when replay is required. Leave `arena_max_mb` unset until steady-state RSS is measured and adequate headroom is available. The hard cap is ignored when `live_dwarf_unwind` is enabled.

| Purpose | Path |
|---|---|
| Host baseline | `config-virt.toml` |
| Performance baseline | `config-perf.toml` |
| Current valid fields | `doc/en/daemon/config.md` |
| PMU and disk regions | `doc/en/daemon/pmu.md` |

If the repository is absent, clone `git@github.com:OpenCloudOS/systop.git` for configurations and documentation. Enter the repository before running the relative-path command above. Do not build the deployment binary from that workspace.

# Step 4: preflight

```bash
sudo mkdir -p <output_dir>
sudo systop daemon dryrun --config /etc/systop/daemon.toml
```

All of these must hold:

- Reported output_dir and parsed configuration match expectations;
- pre-allocated usage fits available space with workload headroom;
- exit status is zero;
- the user understands existing PMU/timeline reuse, compatibility, and cleanup plans.

| Problem | Response |
|---|---|
| Output directory is unwritable | Check mount, permissions, and directory; never bypass permissions |
| PMU layout is incompatible | Read the reason field; back up/export needed history before asking the user whether to use `--clean` |
| Preallocation exceeds free space | Reduce rings/regions or choose another disk; do not start anyway |
| Timeline would clean old rings | Back them up first; dryrun reports without deleting |

For automation, read `blockers`, `warnings`, and `passed` from `dryrun --json`.

# Step 5: start and validate

```bash
sudo systop daemon start --config /etc/systop/daemon.toml
sudo systop daemon status
```

On failure, inspect stderr and `<output_dir>/systop.log`; `--foreground` is available for debugging. Never repeatedly use `--clean` without confirming its impact.

Validation must use measurements:

- Modules, sample/loss counts, regions, and actual disk usage in `daemon status`;
- CPU tick deltas from `/proc/<pid>/stat` and VmRSS from `/proc/<pid>/status`, converting ticks to seconds using `getconf CLK_TCK`;
- Output-directory space from `df` / `du`;
- `pmu ps` or `pmu convert` over a real time window, with nonempty output and expected timestamps;
- `systop replay <actual .dat>` when module recording is configured.

```bash
sudo systop pmu ps --config /etc/systop/daemon.toml \
  --from '2026-09-16 14:51:00' --to '2026-09-16 14:53:00' --dump --samples
```

Few PMU samples on an idle host do not prove sampling is broken, and period mode is not a fixed per-core Hz. Use controlled load only in an authorized test environment and record its workload impact.

# systemd supervision

```ini
[Unit]
Description=systop system monitoring daemon
After=network.target

[Service]
Type=forking
ExecStart=/usr/local/bin/systop daemon start --config /etc/systop/daemon.toml
ExecStop=/usr/local/bin/systop daemon stop
PIDFile=/var/run/systop.pid
Restart=on-failure
RestartSec=10
Nice=19
CPUSchedulingPolicy=idle
CPUQuota=10%

[Install]
WantedBy=multi-user.target
```

`Type=forking` and PIDFile match the default daemonized mode. With `foreground = true`, use `Type=simple`, remove PIDFile, and keep CLI/configuration behavior consistent. Validate CPUQuota and other policies in a test environment; no fixed percentage fits every host.

# Changes, delivery, and rollback

To retain old PMU data, export an **explicit existing file and a valid time window** first:

```bash
sudo systop pmu convert -i <actual .pmu file> \
  --from '<valid start>' --to '<valid end>' -o /tmp/keep.perf.data
sudo systop daemon stop
```

`convert` requires `--from`; `-i` alone is insufficient. Back up the configuration and identify the rollback point. If incompatible history must be discarded, obtain explicit approval for `--clean` before running it. Use `daemon stop` normally; `--force` skips final block flushing, and the PMU cursor may not yet cover the latest samples.

Deliver the actual version/architecture, configuration-backup location, output directory, systemd status, measured CPU/RSS/disk, data-read results, retention/cleanup policy, and rollback steps. Read current configuration documentation and code when unsure; never guess.
