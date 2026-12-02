# tests/old — Longevity / ring-buffer recycling

End-to-end validation that the PMU ring buffer recycles correctly under
sustained write pressure: old sample slots get physically overwritten
by new ones, refcounts drop to zero, and the task-event region
reclaims its slots via the free-list.

The driver is **UnixBench** (the canonical fork/exec-heavy server
workload) — no ad-hoc `stress-ng` pipelines, just one workload shared
with `tests/perf/task_event_stress.sh`.

## What the test does

1. **Phase A — UnixBench baseline**  
   Runs `./Run -i 1 -c 2 spawn` (≈30 s on a busy host). Produces a
   deterministic fork-heavy initial burst; the daemon-side
   `process events.fork=...` counter at the end of this phase becomes
   the reference denominator for the Phase D recycling assertion.

2. **Phase B — sample burn**  
   Launches `./Run -i 1 -c $(nproc) fstime fsbuffer shell1 shell8
   spawn execl fsdisk` asynchronously (fork-heavy full subset), polls
   `daemon status` every 2 s until at least one NUMA ring reports
   `wrapped` (or fill ≥ 99 %). Forces the ring to cycle by sizing it
   at `ring_buffer_total_mb = 4` (~1 MB/NUMA on ≤4-NUMA hosts; tunable via `-r`). If UnixBench
   happens to finish before we wrap, another short `spawn execl`
   round is launched automatically to keep load flowing.

3. **Phase C — aging**  
   Keeps sampling for 60 s after the first wrap, snapshotting
   `daemon status` every 10 s. At each poll, if no UnixBench driver
   is running any more, launches another short fork-heavy round so
   the sample rate stays high. **Asserts that each NUMA's per-ring
   sample-time range MIN advances**, proving older slots are being
   reclaimed by newer samples.

4. **Phase D — convert + task-event recycling check**  
   Stops the daemon, runs `systop pmu convert`, pipes the output
   through `perf script --show-task-events`, and compares the
   post-convert FORK record count against the Phase A fork count
   using a two-tier budget (PASS ≤ 50 %, WARN 50–150 %, FAIL > 150 %).

## Usage

### Remote (recommended — the test is noisy and needs a physical host)

```bash
# 1) push latest binary
scp target/x86_64-unknown-linux-musl/release/systop user@your-test-host:/tmp/systop

# 2) run
bash tests/old/daemon_old.sh \
    -H user@your-test-host \
    -s /tmp/systop \
    -c config.toml \
    -u /root/UnixBench
```

### Local

```bash
sudo bash tests/old/daemon_old.sh -c config.toml -u /opt/UnixBench
```

The script forwards `ring_buffer_total_mb` via a temporary config
(written to `$REPORT_DIR/config-old.toml` on the controller, then
`scp`'d to the remote work dir), so you don't have to hand-edit the
real `config.toml`.

## Options

| Flag | Default | Purpose |
|---|---|---|
| `-H HOST` | *(local)* | SSH target `user@ip` |
| `-s SYSTOP_BIN` | `systop` | `systop` path on the target |
| `-c CONFIG_SRC` | `config.toml` | controller-side template config |
| `-p PERF_BIN` | `perf` | `perf` binary on the **controller** (parses the fetched perf.data) |
| `-u UB_DIR` | `/root/UnixBench` | UnixBench checkout on the target |
| `-I UB_ITER` | `1` | UnixBench `-i N` iterations per test |
| `-A TESTS` | `spawn` | Phase A UnixBench test list |
| `-B TESTS` | `fstime fsbuffer shell1 shell8 spawn execl fsdisk` | Phase B test list |
| `-C TESTS` | `spawn execl` | Phase C refill test list (used when B finishes early) |
| `-r RING_MB` | `4` | forced `ring_buffer_total_mb` |
| `-W WRAP_WAIT_MAX` | `180` | max wall-clock seconds to wait for wrap |
| `-a AGING_SECS` | `60` | Phase C observation window |
| `-o REPORT_DIR` | `test-reports/old-<ts>` | where to put artifacts |

## Exit codes

- `0` — all assertions passed (WARN allowed)
- `1` — at least one FAIL

## Hard assertions (FAIL)

- `dropped == 0` in the final status snapshot
- `samples > 0` in the final status snapshot
- At least one NUMA ring reached `wrapped` within `WRAP_WAIT_MAX`
- Every NUMA that had a per-range MIN at wrap moment must advance that
  MIN during Phase C
- Post-convert FORK record count ≤ 150 % of the Phase A fork count
  (completely stalled recycling)

## Soft thresholds (WARN)

- Post-convert FORK record count between 50 % and 150 % of the Phase A
  fork count → recycling happening but sluggish; inspect `dict
  eviction: tracked/evicted/rebuilds` in the aging snapshots and the
  `PidEventTracker` dead-map behaviour

Why the wide band? Phase B/C keep running fork-heavy UnixBench, whose
workers themselves fork children, so the post-convert FORK count is
the sum of
(Phase A residue that was **not** recycled) + (forks produced while we
were waiting for wrap / aging). The 50 / 150 % tiers are calibrated
against the dominant term (Phase A), not trying to isolate the residue
exactly — isolating exactly requires capturing the fork PID range
before/after Phase A, which needs a kernel-side primitive
(`/proc/sys/kernel/ns_last_pid`) and is out of scope here.

Also note: `task event` slots only get recycled when the last sample
pointing at that pid is physically overwritten in the ring buffer
(see `PidEventTracker::dec_ref_by` in `src/daemon/pmu/allocator.rs`).
Fork-heavy workloads like UnixBench spawn/execl **naturally pile up**
short-lived pids whose FORK/EXIT records never had a sample pointing
at them (the child exited before the next sample tick), so their
refcount is 0 from birth and `dec_ref_by` never gets called for them.
That residue is what the WARN tier surfaces — not a bug, a design
trade-off documented in the source.

## Artifacts

The report dir contains:

- `config-old.toml` — the derived config actually used
- `status-initial.txt`, `status-after-forkstorm.txt`,
  `status-phase-b.txt`, `status-at-wrap.txt`, `status-final.txt`
- `status-aging-00.txt` ... `status-aging-NN.txt` — one per poll during Phase C
- `ub-phaseA.log`, `ub-phaseB.log`, `ub-phaseB-refill.log`,
  `ub-phaseC-*.log` — UnixBench driver output per phase (for debugging
  workload coverage)
- `old.perf.data` — converted from `.pmu`
- `old.script.txt` — `perf script --show-task-events` output
- `summary.md` — machine-readable / human-readable rollup

## Troubleshooting

**Phase A finished but fork count < 100.**  
Means UnixBench didn't actually exercise the fork path. Check
`ub-phaseA.log` and confirm `spawn` appeared in the output; some
systems lack `spawn`/`execl` pgms (`Can't find any of the benchmark
programs`) — rebuild UnixBench with `make`.

**Phase B never wraps.**  
The ring is probably too big for the sample rate. Lower `-r` to 1 (the
default) and confirm the system is actually busy (`samples/sec` in
`status-phase-b.txt`). If `samples/sec` is tiny, `period` in
`config.toml` is too coarse for an idle host — reduce `period` or
switch to `mode = "freq"`. You can also widen the Phase B test list
via `-B` to include CPU-heavy sub-tests like `dhry2reg whetstone`.

**Phase C "range MIN did NOT advance".**  
Means writers are advancing `ring_head` but not overwriting on-disk
slots (or the status-read path reads stale data). Grab the
`status-aging-*.txt` sequence and diff them — if the per-NUMA MIN
literally does not change between snapshots, the recycling path is
broken.

**Phase D "FORK recycling" FAIL / WARN.**  
Post-convert FORK records didn't drop below the ceiling. See the
"Soft thresholds" section above for why the WARN tier is expected
with fork-heavy workloads. For a true FAIL (> 150 %) either the
refcount pipeline is not releasing (check `dict eviction:
tracked/evicted/rebuilds` across snapshots) or the free-list is not
rehosting task-event slots. Re-run with a longer `-a` (e.g. `-a 180`)
to give more recycling time before the verdict.
