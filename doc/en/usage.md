# systop user guide

[Project home](../../README.md) · [简体中文](../zh/usage.md)

## Installation and requirements

Download the static binary for your Linux architecture from the [quick start](../../README.md#quick-start). Run `./systop` in place or use `sudo install -m 755 systop /usr/local/bin/systop` to put it on your `PATH`. The examples below assume the latter and use configuration files from the repository root.

Building from source requires Rust 1.88+, a C11 compiler, and the musl toolchain for the target. The stock GCC 4.8.5 on CentOS 7 cannot build `mimalloc`. `make release` targets x86_64 by default; for another target use, for example, `make release TARGET_TRIPLE=aarch64-unknown-linux-musl`. The binary is written to `target/<triple>/release/systop`.

| Feature | Requirement |
|---|---|
| Live overview, basic snapshots and replay | The baseline is Linux 4.4+. A regular user can view readable host metrics and replay files they can read |
| Background recording | `daemon start/stop/status` require root. `dryrun` can run unprivileged but reports missing root privileges as a blocker |
| PSI | Linux 4.20+ with `CONFIG_PSI` |
| eBPF features | The documented baseline for `lat`, triggers, and task_iter is Linux 5.8+. Timeline uses ordinary tracepoints with BTF explicitly disabled; actual events, helpers, verifier checks, and privileges determine availability |
| Hardware counters | Depend on the CPU, vPMU and kernel perf permissions. Unprivileged reads are gated by `perf_event_paranoid` or `CAP_PERFMON` |

**Older kernels:** basic collection, snapshots, the daemon and cgroup v1 worked on CentOS 7.9 (`3.10.0-1160`); this is not a blanket support guarantee. PSI was `null`. Without a vPMU the daemon can fall back from hardware `cycles` to software `cpu-clock`; `msr` shows `N/A` for unavailable counters. Userspace stacks can be resolved using frame pointers and MMAP records. Do not rely on eBPF features without BTF.

### Transferring files over a text-only channel

Prefer a direct download or `scp`. If the only approved channel is text, checksum and split the file on the sender. Copy the checksum and every chunk under its original name into an **empty directory** on the receiver. These examples use GNU tools.

```bash
sha256sum systop > systop.sha256
gzip -c systop | base64 -w0 | split -b 50000 - part.
```

```bash
export LC_ALL=C
cat part.* | base64 -d | gzip -dc > systop
sha256sum -c systop.sha256 && chmod +x systop
```

Retransmit on a checksum mismatch. If `base64 -w0` is unavailable, use `base64 | tr -d '\n'`. To bring a recording back, reverse the direction and substitute the `.dat` or `.pmu` filename for `systop`; skip `chmod`. Base64 adds about a third to the compressed size, so this is impractical for large files.

## Recording and replay

Live views need no daemon: `systop` shows the overview, `systop cpu` shows individual CPUs, and `systop vmm` shows KVM host metrics. Press `q` to quit. See the [module reference](modules.md) and [key bindings](keybindings.md).

1. Save a configuration file. The [performance profile](../../config-perf.toml) enables both module recording and PMU sampling. The [KVM host profile](../../config-virt.toml) ships with an empty `[module].enabled`; set it to `["cpu", "vmm"]` if you want those metrics in replay. Review `[common].output_dir`, `.dat` retention limits and the disk space reserved for PMU data. Both examples write to `/data/systop`.
2. Preflight and start with the same configuration. For the performance profile:

   ```bash
   sudo systop daemon dryrun --config config-perf.toml &&
     sudo systop daemon start --config config-perf.toml
   sudo systop daemon status
   ```

3. Once a test recording covers the interval you need, `sudo systop daemon stop` stops and flushes the daemon. Replay an actual file, using a time within it. For example:

   ```bash
   systop replay --from '2026-01-01 12:00:03' /data/systop/systop-20260101-120000.dat
   ```

Press `t` / `T` to step forward or back, `Space` to play or pause, and `b` to jump to a time. If trigger or snapshot markers are present, `]` / `[` jump between them. See [configuration and retention](daemon/config.md) and the [replay reference](daemon/replay.md). Avoid `stop --force` in normal use: it skips the final flush.

For a one-off snapshot instead, use `systop snapshot --format json -o -` to write JSON to stdout; `--stacks` also collects kernel stacks for tasks in uninterruptible sleep and needs root. See [snapshots](snapshot.md), [trigger rules](daemon/trigger.md) and [thread scheduling timelines](daemon/timeline.md).

## PMU export and extended flame graphs

Enable `[pmu].enabled` and record call stacks **before** the incident. A module `.dat` recording alone cannot tell you which functions ran. On an analysis machine with Linux `perf`, export the same time window you saw in replay. Substitute the actual input path and timestamps:

```bash
systop pmu convert -i /data/systop/pmu-20260101-120000.pmu \
  --from '2026-01-01 12:00:03' --to '2026-01-01 12:00:10' -o peak.data
perf script -F comm,pid,tid,cpu,time,event,ip,sym,dso -i peak.data > peak.script
systop pmu flame -i peak.script --ext -o peak.svg
```

Open `peak.svg` directly in a browser. Drag on the timeline to select a window; double-click to reset. Click a CPU to toggle it, or double-click to isolate it. The SVG works offline. `--ext-buckets N` sets time resolution (default: 200 buckets). The axis labels the timezone used at generation; input without wall-clock timestamps uses relative offsets. Omit `--ext` for a plain flame graph, or run `perf report -i peak.data` for a ranked list.

- **Narrow the export:** `pmu convert` supports millisecond timestamps, `--cpus 0-3` and `--numa`; `replay` takes whole seconds. To browse the process tree without exporting, use `systop pmu ps --input <file> --from '<start time>'`.
- **Samples show `[unknown]`:** record with `mmap_events = true` and keep the original ELF binaries and shared libraries at their recorded paths. The `.pmu` stores addresses and mappings; the exported `perf.data` has no `PERF_RECORD_BUILD_ID`. Adding a build-id cache entry does not restore a missing binary.
- **Only leaf frames appear:** check whether the program omits frame pointers. If needed, enable `live_dwarf_unwind` for a future recording. Use `dryrun` to check whether existing files can be reused; `--clean` deletes recordings and is not a harmless restart option.
- **Counts seem empty:** `pmu ps --dump` does not count `SAMPLES` unless you pass `--samples`. A narrow CPU filter can also yield very few samples or mappings. Inspect the actual export with `perf script -i peak.data`.

See the [PMU guide](daemon/pmu.md) for sampling, guest filters and ring buffers, and the [perf reference](daemon/perf.md) for events and userspace symbols.

## Deployment, development and benchmarks

- **Deployment:** the [deployment runbook](skills/systop-deploy/SKILL.md) covers preflight checks, disk sizing, systemd and rollback. For CodeBuddy, copy `doc/en/skills/systop-deploy` from the repository root to `.codebuddy/skills/` (project) or `~/.codebuddy/skills/` (user). Manual deployment does not require an AI tool.
- **Development:** `make build`, `make test` and `make clippy` build, test and lint the project. After editing eBPF programs use `make bpf` with a BPF-capable clang. The `release` profile retains debugging information; `release-nosym` is stripped for distribution. See [architecture](architecture.md), [recording format](data_format.md) and [tests](../../tests/README.md).
- **Measurement:** with an optimized build, run `systop bench --modules-only --iterations 100 --warmup 5`. Use `--filter homepage` or `--filter io` to narrow the benchmark. Compare thread CPU time, the mean and P95/P99. `CPU% @1Hz` is an estimate for one core, not total host or daemon overhead.

The benchmark measures collection, sorting, and snapshot construction and release. It **excludes rendering, serialization, disk I/O and kernel probe overhead**. Consecutive warm-cache samples are not equivalent to long-term sampling once a second. Do not add `homepage` to its subcollectors; IRQ includes SoftIRQ, and `io` and `io-device` measure different paths. VMM results without guests do not describe a busy host. See [runtime CPU budgeting](daemon/cpu_budget.md).

Distribution archives ship `THIRD-PARTY-NOTICES`, generated by the [packaging script](../../packaging/scripts/gen-notices.sh); vendored crates retain their own licenses. See the [Debian copyright summary](../../packaging/debian/copyright) and the [license for the test-only FlameGraph reference scripts](../../tests/flame/reference/docs/cddl1.txt).
