# Snapshots and replay markers

[简体中文](../zh/snapshot.md)

`systop snapshot` preserves the current diagnostic context. `systop replay` can overlay trigger alerts and existing snapshots as time markers. The two workflows complement each other, but a snapshot is not a complete per-metric historical recording.

## What a snapshot contains

| Section | Contents |
|---|---|
| Header | Hostname, kernel, architecture, local time, uptime, and load |
| PSI | `avg10` some/full for CPU, memory, and I/O, subject to resource type and kernel support |
| Memory | Three memory summaries |
| cgroups | Groups with current `throttle_pct > 0` or cumulative `oom_kill > 0` |
| Processes | Top N processes sorted by CPU |
| Kernel stacks | Optional stacks for D-state processes within the already-truncated process list |

Snapshots currently **do not include** per-CPU rankings, separate memory/IO process leaderboards, full network/disk/VMM metrics, recent trigger-log entries, or PSI avg60/avg300. JSON output is pretty-printed JSON, not JSON Lines. Top-level fields include `timestamp`, `psi_cpu`, `psi_mem`, and `psi_io`; the old `ts` / `pressure` example schema is not valid.

D-state stack capture has an important scope limit: processes are sorted by CPU and truncated to `--top-n` **before** stacks are read. With the default `--top-n 20`, a D-state process outside the CPU top 20 is not included.

## Commands and output

```bash
# Write both text and JSON under /data/systop/snapshots/
systop snapshot

# Write JSON to stdout without requiring the default directory to be writable
systop snapshot --format json -o -

# Change the process/cgroup truncation limit
systop snapshot --format json --top-n 50

# Try to read D-state kernel stacks; requires root or equivalent permission
systop snapshot --stacks

# Produce multiple snapshots
systop snapshot --repeat 5 --interval 3
```

`--format` defaults to `both`; the other choices are `text` and `json`. `--dir` overrides the default directory. `--output` sets the output base path, with `-` meaning stdout. The default directory is fixed at `/data/systop/snapshots` and **does not inherit the daemon's `[common].output_dir`**.

`--repeat 0` still performs one collection, and the effective sampling interval has a 0.1-second minimum. Each collection sleeps once for delta calculation, and consecutive repeats sleep again between collections. Therefore the cadence is not simply "one snapshot every S seconds." There is no `[snapshot]` TOML section, in-TUI `S` capture key, or `max_files` cleanup.

## Replay marker sources

| Source | Default location | Override |
|---|---|---|
| Trigger alerts | `trigger.log` beside the `.dat` file | `--trigger-log <file>` |
| Snapshots | `snapshots/` beside the `.dat` file | `--markers <directory>` |

`--markers` accepts a **snapshot directory**, not an external event text file. Only Trigger and Snapshot marker kinds exist; there is no External kind and no `--seek-first` option.

```bash
systop replay /data/systop/systop-20260101-120000.dat
systop replay recording.dat --trigger-log /path/trigger.log
systop replay recording.dat --markers /path/to/snapshots
```

When snapshots are written to a custom `--dir`, pass that directory explicitly to make them visible in replay. A marker selects the first record with `timestamp >= marker`, not the nearest record by absolute time distance.

| Key | Action |
|---|---|
| `]` / `[` | Jump to the next / previous marker |
| `x` | Toggle the marker overlay |

Without markers, replay behaves as a normal recording. See the [keyboard reference](keybindings.md) and [replay guide](daemon/replay.md) for details.
