# systop

[简体中文](README.md) | English

A Linux system monitoring tool for virtualization operations. One binary, three jobs:

- **Watch live** — observe CPU, memory, interrupts, network, disk I/O and VM metrics in the terminal
- **Record in the background** — a daemon continuously collects data to disk for later forensics
- **Replay anytime** — replay recorded history like a video, with pause, speed control and seeking

A single static binary with no external runtime dependencies (see Requirements for kernel features). It runs on both virtualization hosts and inside guests.

---

## Installation

### Download a prebuilt binary (fastest)

A statically linked single-file binary; no Rust toolchain needed:

```bash
# x86_64
curl -fsSL https://blingxue-1252113659.cos.ap-guangzhou.myqcloud.com/systop/x86_64/systop -o systop

# aarch64
curl -fsSL https://blingxue-1252113659.cos.ap-guangzhou.myqcloud.com/systop/aarch64/systop -o systop
```

```bash
chmod +x systop
./systop                                          # open the overview page

sudo install -m 755 systop /usr/local/bin/systop  # or install system-wide
```

For guest performance analysis use [config-perf](config-perf.toml); for virtualization hosts use [config-virt](config-virt.toml).

### Build from source

```bash
make release          # build (static, output at target/<triple>/release/systop)
sudo make install     # install to /usr/local/bin/systop
```

Other architectures: `make release TARGET_TRIPLE=aarch64-unknown-linux-musl`

**Requirements**

| Item | Requirement |
|---|---|
| Kernel | Live views / snapshots / module collection / daemon: Linux 4.4+; PSI metrics: 4.20+; eBPF triggers, `lat`, `timeline`, task_iter: 5.8+ with `CONFIG_DEBUG_INFO_BTF` |
| Architecture | x86_64 / aarch64 |
| Privileges | Read-only commands (`top`, `snapshot`, etc.) work as a normal user; all `daemon` commands require root. PMU reads such as `msr` also need `perf_event_paranoid <= 1` or `CAP_PERFMON` when not root |
| Build | Rust 1.88+ (edition 2024 and dependency MSRV); `mimalloc` v3 needs a C11 compiler (gcc >= 4.9 or clang). CentOS 7's bundled gcc 4.8.5 cannot build it directly |

**Feature boundaries on older kernels** (tested on CentOS 7.9 / `3.10.0-1160`):

| Capability | Behavior on 3.10 | Reason |
|---|---|---|
| CLI, snapshots, module collection, daemon | Works | Only depends on procfs |
| PSI (`psi_*` in `snapshot`) | `null`, no error | `/proc/pressure` requires 4.20+ |
| PMU sampling | Works | Cloud VMs often lack vPMU: hardware `cycles` then returns `ENOENT` and the daemon falls back to software `cpu-clock`; the `msr` module has no software fallback and shows `N/A` in missing columns |
| Userspace callchains and symbols | Works (conditions under PMU hotspot analysis below) | Kernel frame-pointer unwinding + `PERF_RECORD_MMAP` |
| eBPF triggers / `lat` / `timeline` / task_iter | Unavailable, warns but does not crash | Missing `/sys/kernel/btf/vmlinux`; aya gets `EINVAL` when creating BPF maps |
| cgroup | v1 compatible | — |

> `io_uring_setup` returns `ENOSYS` on 3.10, but the current write path only uses `write(2)` / `pwrite(2)` and mmap, so it is unaffected.

### When you cannot copy files: transfer via base64

Some environments only offer a text channel (a bastion terminal, ticket/IM paste, a restricted ops platform) where neither `scp` nor `curl` works. Encode the file as base64 text, move it, then decode it back. Both directions are useful: installing systop on the target and bringing recorded data back for analysis.

**Encode (sending side)**

```bash
gzip -9 -c systop | base64 -w0 > systop.b64   # compress first, roughly halves the size
sha256sum systop                              # keep this to verify on arrival
```

`base64 -w0` is GNU's no-line-wrap form; busybox / BSD lack `-w`, use `base64 | tr -d '\n'` instead.

**Decode (target machine)**

```bash
cat > /tmp/systop.b64        # paste the text, then Ctrl-D
tr -d '\n' < /tmp/systop.b64 | base64 -d | gunzip > systop
chmod +x systop
sha256sum systop             # must match the sending side
```

**Splitting large files**

A single paste usually carries only tens of thousands of characters; pasting everything at once gets truncated:

```bash
# sending side: 50,000 characters per chunk
gzip -9 -c systop | base64 -w0 | split -b 50000 - systop.b64.
ls systop.b64.*              # aa / ab / ac ... copy in order

# target: concatenate in order and decode once
cat systop.b64.aa systop.b64.ab systop.b64.ac | tr -d '\n' | base64 -d | gunzip > systop
```

**Bringing recorded data back (reverse direction)**

```bash
# target machine
cd /var/log/systop
tar czf - systop-20260901-100000.dat* | base64 -w0 | split -b 50000 - /tmp/rec.b64.
cat /tmp/rec.b64.aa          # copy one chunk at a time

# local machine
cat rec.b64.aa rec.b64.ab | tr -d '\n' | base64 -d | tar xzf -
systop replay systop-20260901-100000.dat
```

**Caveats**

| Item | Note |
|---|---|
| Size | base64 adds 1/3, so always `gzip -9` first. Measured: a 7.4 MB `release-nosym` binary becomes 4.1 MB encoded, or **87 chunks** at 50,000 characters |
| Binary transfer is a last resort | Download or `make release` when possible; base64 suits config files, snapshots and smaller recordings better |
| Always verify | A mismatched `sha256sum` means the paste was truncated or escaped; retransmit instead of forcing it |
| Paste channel | Some IM / ticket systems auto-wrap or escape special characters; check that chunks were not altered when decoding fails |

---

## Live monitoring

```bash
systop                # open the overview page (Homepage)
systop cpu            # or open a module directly
systop -i 2000        # refresh every 2 seconds (default 1 second)
```

With no subcommand the overview page opens; use number keys `1`–`9` to switch panels.

| Command | What it shows |
|---|---|
| `home` | System overview (default) |
| `cpu` | Per-CPU core utilization |
| `mem` | Memory and NUMA distribution |
| `irq` | Hardware and software interrupts |
| `vmm` | KVM/QEMU VMs: vmexit, huge pages, vCPUs |
| `net` | NIC and protocol stack statistics |
| `io` | Block device I/O |
| `numa` | NUMA topology and cross-node access |
| `msr` | CPU performance counters (IPC, per-platform cache/branch/stall metrics, architecture-specific labels) |
| `topo` | CPU hardware topology tree (socket / core / hyperthread / cache) |
| `cgroup` | cgroups and containers (CPU, throttle, memory, OOM) |
| `lat` | Latency distributions (block I/O, run queue; requires eBPF) |

Common combinations:

```bash
systop irq -c 0-15     # only interrupts on CPUs 0-15
systop irq -s          # softirqs instead of hard interrupts
systop vmm             # VMs: vmexit counts, huge page usage, per-vCPU load
systop msr             # IPC, cache misses, branch mispredicts and other processor metrics
systop lat             # block I/O / run queue latency distributions (requires eBPF)
```

---

## Background recording and replay

A typical workflow for answering "what happened a few minutes ago":

**1. Check the environment first** (optional, recommended before rollout)

```bash
systop daemon dryrun --config /etc/systop/config.toml
```

It validates the environment, checks whether each module can collect, and estimates disk usage without actually starting.

**2. Start recording**

```bash
systop daemon start --config /etc/systop/config.toml
```

- `systop daemon status` — running state and collection statistics
- `systop daemon stop` — stop after the daemon flushes data to disk
- `systop daemon stop --force` — SIGKILL immediately, without flushing

Data is rotated by time, stored compressed, and cleaned up after the retention period.

**3. Replay**

```bash
systop replay /var/log/systop/systop-20260901-100000.dat

# start at a specific time
systop replay --from "2026-09-01 10:15:00" /var/log/systop/systop-20260901-100000.dat
```

The replay UI matches the live UI and additionally supports pause, speed control, seeking, and jumping to alert markers.

---

## Capture a snapshot

Preserve evidence when something goes wrong:

```bash
systop snapshot                      # one text file and one JSON file
systop snapshot --format json        # JSON only
systop snapshot --stacks             # include kernel stacks of D-state processes (requires root)
systop snapshot --repeat 10 --interval 5   # capture 10 times, 5 seconds apart
```

---

## PMU hotspot analysis

To find out where CPU time is spent, let the daemon sample callchains and export them to `perf.data` later for analysis with `perf` or flame graphs.

**Enable sampling** — edit [config-virt.toml](config-virt.toml) (hosts) or [config-perf.toml](config-perf.toml) (performance analysis).

Once the daemon runs, samples land in `pmu-*.pmu` files in the output directory.

**A quick look** — browse the process tree in the TUI without exporting:

```bash
systop pmu ps --from "2026-09-01 10:15:00" --to "2026-09-01 10:15:10"    # process tree
```

**Export to perf.data**:

```bash
systop pmu convert --from "2026-09-01 10:15:00" --to "2026-09-01 10:15:10"
```

Output is `pmu-20260901-100000.pmu.perf.data`. A CPU range can be specified:

```bash
systop pmu convert -i pmu-20260901-100000.pmu \
  --from "2026-09-01 10:15:00" --to "2026-09-01 10:20:00" \
  --cpus "0-15" -o /tmp/hotspot.data
```

Timestamps accept milliseconds (`YYYY-MM-DD HH:MM:SS[.mmm]`), useful for isolating sub-second spikes:

```bash
systop pmu convert -i pmu-20260901-100000.pmu \
  --from "2026-09-01 10:15:00.250" --to "2026-09-01 10:15:00.450"
```

> Note: `replay --from/--to` currently supports seconds only, not milliseconds.

**Analyze with familiar tools**:

```bash
perf report -i /tmp/hotspot.data
```

**Where userspace symbols come from** ("no userspace symbols" is usually not a sampling problem):

A `.pmu` file stores sampled IPs and DSO paths from `PERF_RECORD_MMAP` records. `perf` resolves symbols by reading the ELF at those paths when it reads `perf.data`; the daemon itself does not store a symbol table. Therefore:

- **The binary must stay at its original path.** On 3.10, keeping the workload binary gave `perf script` a `leaf → level3 → level2 → level1 → main → __libc_start_main` chain and `perf report` showed `34.41% userload_sym [.] leaf`; deleting that binary turned every frame in the same `perf.data` into `[unknown]`. Scripts, JIT code and short-lived programs in containers are especially prone to this: keep the DSO after sampling, or move the `.pmu` together with the binary.
- **Exported `perf.data` has no `PERF_RECORD_BUILD_ID`** (`perf buildid-list` is empty), so `perf buildid-cache --add` cannot recover symbols once the binary is gone.
- Keep `mmap_events = true` (the default in both sample configs), otherwise only IPs are recorded, with no mappings.
- When the target is built with the default `-fomit-frame-pointer`, kernel FP unwinding leaves only the leaf frame. Set `live_dwarf_unwind = true` to recover full userspace stacks (restart with `--clean` after changing the config; see [doc/daemon/pmu.md](doc/daemon/pmu.md)).

A fixed troubleshooting chain:

```bash
systop pmu convert -i pmu-20260901-100000.pmu \
  --from "2026-09-01 10:15:00" --to "2026-09-01 10:20:00" -o /tmp/hotspot.data
perf script -i /tmp/hotspot.data | head -20
perf report --stdio -i /tmp/hotspot.data
```

Three common false alarms: `pmu ps --dump` shows only `comm` / `SAMPLES` and no symbols, and `SAMPLES` is always 0 without `--samples` (automation should confirm with `printf 'y\n' | ... --samples`); narrow filters such as `pmu convert --cpus 0-1` may export very few maps; and no symbols are visible at all if `perf` is not installed on the analysis machine.

**Flame graphs** — built in, no Perl and no FlameGraph repository required:

```bash
perf script -i /tmp/hotspot.data > /tmp/hotspot.script
systop pmu flame -i /tmp/hotspot.script -o hotspot.svg
```

The output matches `stackcollapse-perf.pl | flamegraph.pl` in frame geometry, colors and hover information (the order of `<g>` elements differs: flamegraph.pl uses Perl hash order, which is not even stable between its own runs).

Add `--ext` for a flame graph with interactive **time range** and **CPU** filtering:

```bash
# the CPU field is required, so perf script needs -F +cpu
perf script -F comm,pid,tid,cpu,time,event,ip,sym,dso -i /tmp/hotspot.data > /tmp/h.script
systop pmu flame -i /tmp/h.script --ext -o hotspot.svg
```

The SVG gains a timeline at the bottom (drag to select, drag edges to adjust, double-click to reset) and a CPU heatmap panel (click to toggle, drag to sweep, double-click to isolate, with all/none/invert on the right). Filtering happens in the browser with exact numbers rather than estimates; the single file works offline and can be copied home or emailed. The cost is size: 330k samples produce about 410 KB. Time granularity is controlled by `--ext-buckets N` (default 200 buckets).

**The timeline shows wall-clock time** when the input carries CLOCK_REALTIME timestamps:

```
2026-08-25 23:15:07 → 23:16:06 UTC+08:00 · drag to select · …   ← covered range
window 23:15:21.997..23:15:43.293 (21.30s)                       ← selected window
```

`systop pmu convert` emits wall-clock time (`.pmu` stores CLOCK_MONOTONIC plus a `realtime_offset_ns` that convert applies). Plain `perf record` writes CLOCK_MONOTONIC by default, i.e. seconds since boot, which **cannot be reconstructed into a date** — for such input the timeline falls back to relative offsets like `+0.000s` instead of inventing a date. Use `perf record -k CLOCK_REALTIME` if you need wall-clock time.

The timezone is fixed into the SVG at generation time and labelled (e.g. `UTC+08:00`), so a colleague in another timezone still sees the local time of the analyzed machine.

See [doc/daemon/pmu.md](doc/daemon/pmu.md) for all sampling parameters and [doc/daemon/perf.md](doc/daemon/perf.md) for export format details.

---

## Automatic alerts and replay markers

With eBPF triggers enabled, events are recorded automatically when conditions are met, so you do not have to watch the screen:

```toml
[trigger]
enabled = true
output = "/var/log/systop/trigger.log"

[[trigger.rules]]
name = "sched_delay"     # run queue delay too long
enabled = true
threshold_us = 10000     # record once above 10 ms

[[trigger.rules]]
name = "long_vmexit"     # VM exit handling too slow
enabled = true
threshold_us = 10000
```

Events go into trigger.log; during replay, `]` / `[` jump straight to the moment of the event instead of dragging the timeline. Snapshots taken by `systop snapshot` also leave markers on the timeline alongside alert events.

Rules can also filter by process name (`filter_comm` / `exclude_comm`), rate-limit reports, or run a custom script on trigger; see [doc/daemon/trigger.md](doc/daemon/trigger.md).

---

## Configuration

Daemon mode is configured with TOML, in three parts.

### Basics

```toml
[common]
output_dir = "/var/log/systop"
log_level = "info"

[module]
enabled = ["cpu", "mem", "irq", "vmm"]   # modules to collect
tick = 1000                              # collection period (ms)
data_rotate_min = 30                     # start a new file every 30 minutes
max_age_hours = 24                       # keep the last 24 hours
max_total_mb = 4096                      # and at most 4 GiB total (delete oldest; 0 = unlimited)
intervals = { irq = 10 }                 # optional: slow down one module (seconds)
```

### PMU sampling

Disabled by default. Once enabled, the daemon continuously samples callchains to answer "where is CPU time spent":

```toml
[pmu]
enabled = true
mode = "period"       # "period" (recommended) or "freq"
period = 10000000     # one sample per 10 million events (when mode="period")
event = "cycles"      # cycles / instructions / cache-misses / branch-misses
exclude_idle = true   # do not count idle CPUs
```

**Sampling mode** — this choice matters when the daemon runs continuously:

| Mode | Mechanism | Impact |
|---|---|---|
| `period` (recommended) | Triggered by a fixed event count | No hrtimer overhead; CPUs can enter tickless normally |
| `freq` | The kernel maintains a target frequency with hrtimers | Prevents nohz; on CONFIG_HZ=1000 kernels adds about 1000 timer interrupts per core per second |

`period = 10000000` is roughly 30 samples per core per second on a 3 GHz machine; with `mode = "freq"`, use `freq = 99` to set samples per second (range 99–9999). Prefer `period` for always-on profiling.

**Sample events**:

| event | What it shows |
|---|---|
| `cycles` | Where CPU time is spent (most common) |
| `instructions` | Instruction count and IPC, i.e. execution efficiency |
| `cache-misses` | Cache miss hotspots |
| `branch-misses` | Branch mispredict hotspots |

**Narrow the scope** (lower overhead):

```toml
target_cpus = "0-15"     # only these CPUs
target_pids = [1234]     # only these processes
```

**Virtualization**: `exclude_guest = true` by default, i.e. sample the host but not guest internals; set `exclude_host = true` to analyze a VM only. Setting both to `true` produces no samples at all.

Remaining fields (ring buffer size, reader thread layout, etc.) are for tuning large machines; see [doc/daemon/pmu.md](doc/daemon/pmu.md).

### Storage and alerts

```toml
[module]
compress = true        # compressed storage, enabled by default
block_size_kb = 1024   # compress every 1 MB into one data block
queue_capacity = 256   # drop the oldest snapshot when disk lags, instead of slowing collection
```

eBPF trigger configuration is described under Automatic alerts and replay markers. For all parameters see [doc/daemon/config.md](doc/daemon/config.md); `config-virt.toml` (virtualization hosts) and `config-perf.toml` (performance analysis) at the repository root are two complete, ready-to-use configs.

### Production deployment (AI-assisted)

Instead of reading every parameter, let an AI generate and pre-check a config through a short Q&A. A deployment skill ships with the repository:

```
doc/skills/systop-deploy/SKILL.md
```

CodeBuddy discovers skills only from `.codebuddy/skills/`, which is usually gitignored, so **treat `doc/skills/` as the source and copy it before use**:

```bash
# current repository only
mkdir -p .codebuddy/skills && cp -r doc/skills/systop-deploy .codebuddy/skills/

# or globally (all repositories)
mkdir -p ~/.codebuddy/skills && cp -r doc/skills/systop-deploy ~/.codebuddy/skills/
```

Then say "deploy systop daemon" in the conversation to trigger it. With other AI tools, paste the contents of `SKILL.md` as a system prompt or context; it is a self-contained runbook.

It first probes the machine (cores / NUMA / memory / disk), then asks a few questions (purpose of the machine, what to collect, retention, memory and disk budget, sampling density, supervision), generates a config based on `config-virt.toml` or `config-perf.toml`, pre-checks it with `systop daemon dryrun`, and only then starts the daemon, providing a systemd unit and rollback steps.

For manual deployment, one rule matters: **run `daemon dryrun` before `daemon start`**.

```bash
sudo systop daemon dryrun --config /etc/systop/daemon.toml
```

It checks root privileges, writability of the output directory, whether the disk can hold the preallocated `.pmu`, and whether existing `.pmu` files remain reusable after a config change. Problems abort with a non-zero exit code, so you never end up with a process that looks alive but writes no data.

---

## Key bindings

| Key | Action |
|---|---|
| `h` / `?` | Show key help |
| `1`–`9` | Switch module / panel |
| `↑` / `↓` | Move selection |
| `Enter` | Show details |
| `Esc` | Go back |
| `s` | Change sorting |
| `q` | Quit |

**Replay mode** additionally supports: `Space` pause, `+` / `-` speed, `t` / `T` step one period forward/backward, `Home` / `End` jump to start/end, `b` jump to a time, `]` / `[` jump to the next / previous marker.

See [doc/keybindings.md](doc/keybindings.md) for the full keymap.

---

## Usage tips

- **A full disk never causes a "fake start"**: `daemon start` probes whether the output directory is truly writable before starting and exits with an error if it is not, so no process is left looking alive while writing nothing.
- **Controlled collection overhead**: each cycle gets a 500 µs collection budget by default; compression and disk writes run on background threads outside collection time. Tune it with `max_collect_time_us` (range 10–1000).
- **Large machines**: supports 1024+ CPUs and 100+ VMs, with a UI that adapts to the scale.
- **Data size**: recordings are compressed by default; measured on a 768-core machine, this is two orders of magnitude smaller than the raw format.

---

## More documentation

All linked documents are currently written in Chinese.

| Topic | Document |
|---|---|
| Overview page and module metrics | [doc/modules.md](doc/modules.md) |
| Full keymap | [doc/keybindings.md](doc/keybindings.md) |
| All daemon config parameters | [doc/daemon/config.md](doc/daemon/config.md) |
| Production deployment (AI-assisted config generation) | [doc/skills/systop-deploy/SKILL.md](doc/skills/systop-deploy/SKILL.md) |
| Replay operations | [doc/daemon/replay.md](doc/daemon/replay.md) |
| Snapshots and alert markers | [doc/snapshot.md](doc/snapshot.md) |
| Virtual machine monitoring | [doc/modules.md](doc/modules.md) |
| Recording file binary format | [doc/data_format.md](doc/data_format.md) |
| Architecture (for developers) | [doc/architecture.md](doc/architecture.md) |

---

## Development

```bash
make build     # development build
make test      # run tests
make clippy    # static checks
make bpf       # rebuild eBPF programs (requires clang)
```

### Measuring local collection overhead

Measure the real module collection path with an optimized build, without opening the TUI:

```bash
systop bench --modules-only --iterations 100 --warmup 5
systop bench --modules-only --filter homepage --iterations 100
systop bench --modules-only --filter io --iterations 100
```

Output includes mean wall time, P50/P95/P99, min/max, thread CPU time, and an estimated percentage of one core when collecting once per second. `--filter` is a case-insensitive substring match; `io` measures both the standalone module that scans process I/O and the device-only `io-device`. The original full `systop bench` behavior is preserved.

- Measurement covers collection, sorting, snapshot construction and release; it excludes initialization, rendering, serialization and disk writes.
- Samples run consecutively with a warm cache, so results are not equivalent to long-term once-per-second cost; use at least 100 iterations and read the mean together with tail percentiles. Periodic re-collection in modules such as NUMA shows up in P95/P99.
- `CPU% @1Hz` is based on **one CPU**. For a collection frequency of \(f\), it can be multiplied by \(f\) approximately, though caches and time-triggered refreshes may change per-sample cost.
- `homepage` already aggregates several sub-collectors and must not be added to other rows; IRQ includes SoftIRQ.
- Unavailable data sources are explicitly reported as `unavailable`. With no VMs, VMM results only represent the no-VM path; `lat` measures only userspace histogram reads/aggregation, not the cost of eBPF probes on other tasks.

**Two release profiles**:

| Profile | Binary size | Purpose |
|---|---|---|
| `release` | ~92 MB | Keeps full DWARF debug info for gdb / coredump crash analysis |
| `release-nosym` | ~7.4 MB | Stripped, for distribution; published binaries are built with this profile |

```bash
cargo build --profile release-nosym   # -> target/<triple>/release-nosym/systop
```

Code structure, module layout and dependencies are described in [doc/architecture.md](doc/architecture.md).

---

## License

This project is licensed under the **GNU General Public License v3 or later**
(SPDX `GPL-3.0-or-later`); the full text is in [LICENSE](LICENSE) at the repository root.

```
Copyright (C) 2026 systop maintainers

This program is free software: you can redistribute it and/or modify
it under the terms of the GNU General Public License as published by
the Free Software Foundation, either version 3 of the License, or
(at your option) any later version.
```

Distribution packaging notes live in [`packaging/`](packaging/). The source tarball's
`vendor/` contains third-party Rust crates, each with its own license under
`vendor/<crate>/LICENSE*`. `THIRD-PARTY-NOTICES` (generated by
`packaging/scripts/gen-notices.sh` and shipped with the source tarball, binary tarballs
and RPMs) collects every dependency's SPDX identifier, license text and NOTICE.
The Debian summary is in `packaging/debian/copyright`. The two vendored FlameGraph reference scripts under `tests/flame/reference/` are CDDL-1.0 (test-only comparison references); the full license text is at `tests/flame/reference/docs/cddl1.txt`.
