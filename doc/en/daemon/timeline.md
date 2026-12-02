# Scheduling timelines (`timeline`)

[简体中文](../../zh/daemon/timeline.md)

`timeline` combines long sleep, D-state, and runnable waits for selected processes with PMU call stacks from the same capture into one interactive SVG. It presents observed state intervals; it does not infer lock owners or a root cause.

## Configuration

```toml
[timeline]
enabled = true
target_pids = [1234]
capacity_mb = 64
sleep_threshold_us = 10000
dstate_threshold_us = 10000
runnable_threshold_us = 10000
```

- `enabled` defaults to false. `target_pids` is required and contains nonzero TGIDs no greater than `i32::MAX`, with at most 1024 unique entries.
- New threads in a selected TGID are included; child processes with different TGIDs are not followed automatically.
- `capacity_mb` must be 1–4096. All three thresholds must be greater than zero and representable as nanoseconds without overflow.
- Enable both `[pmu].enabled = true` and `mmap_events = true` for historical task identities, mappings, and symbols.
- The build needs the default-enabled `timeline` feature. `make bpf-taskstate` builds the embedded BPF object. The old `[pmu].timeline`, `[pmu].timeline_pids`, and `[taskstate]` sections have been removed.

Collection uses ordinary sched tracepoints, tracefs field configuration, a perf event array, and stack-ID maps. It does not rely on CO-RE or read `task_struct`. Actual events, map/helper availability, verifier checks, and privileges determine support; neither a kernel version number nor the mere presence of BTF is a guarantee.

## Export

```bash
systop timeline --input /data/systop/pmu-example.pmu \
  --taskstate /data/systop/timeline-example.taskstate --pid 1234 \
  --from '2026-10-14 16:00:00.000' --to '2026-10-14 16:00:02.000' \
  --output timeline.svg
```

Both inputs must come from the same capture; export validates the boot ID and PMU layout pairing. `.taskstate` files are written under `[common].output_dir`, while `[pmu].output` can explicitly relocate the PMU file. When `--config` resolves omitted inputs, PMU first uses `[pmu].output` and otherwise the newest `pmu-*.pmu`; taskstate uses the newest `timeline-*.taskstate`.

`--tid` restricts the output to one thread. Without `--to`, the window is 60 seconds. The output must be a new file (`create_new`, mode 0600) and cannot share an inode with either input. Limits are 64 MiB, 250000 events/state intervals, and 4096 lanes per SVG. Narrow the window or use `--tid` when a limit is exceeded.

## Ring file and cleanup

Each v2 slot has a fixed size of 712 bytes:

```text
32B common prefix + 40B observed identity + 608B record
+ 8B checksum + 8B commit + 16B zero padding = 712B
```

Once full, sequence numbers wrap and overwrite the oldest records. `capacity_mb` bounds the active writer's single ring file. It bounds directory usage only when normal cleanup succeeds and only managed regular files are present. Cleanup failures, symlinks, directories, or hard links can leave additional files, so this is not an unconditional directory-wide hard limit.

Startup reuses the newest compatible ring and retains its write sequence. Other managed matching files are deleted. Deletion failure is logged without blocking startup, and there is no switch to disable cleanup. **The first startup may discard historical wait records; back them up first if needed.** A changed boot ID, PMU pairing, or incompatible layout causes the current ring to be rebuilt. `daemon dryrun` reports reuse, creation, and planned cleanup without deleting anything.

## Reading the SVG and symbol limits

- Only S, D, and Runnable waits reaching their thresholds are emitted. Empty space does not mean Running.
- Click a wait interval for its entry stack, or Running for its CPU-sample flame graph. Dragging within a lane zooms only that lane; Reset restores only that lane.
- Ring overwrite, lost events, unfinished waits, and missing identities remain unknown or missing rather than being reconstructed as facts.
- Kernel stacks use the current boot's kallsyms. User stacks use historical MMAPs and local ELF files. Replaced ELF files, conflicting mappings, or overwritten history conservatively retain addresses and a reason instead.
- S/D user entry stacks depend on the frame-pointer helper and may be missing. Runnable waits have no entry stack. DWARF unwinding, Java/Python/JIT, and guest symbols are not provided.
- CPU flame-graph width counts samples, not function milliseconds. A scheduler Running interval is not a precise function execution interval.

## Verification entry points

```bash
cargo test --test native_symbols
cargo test --lib daemon::pmu::symbol
cargo test --lib daemon::pmu::metadata
node tests/timeline/svg_check.js
python3 tests/timeline/symbol_check.py --perf
```

Live capture validation uses `tests/timeline/taskstate_live.sh` in a separately authorized root environment with explicit absolute paths. Simulated Node interactions and synthetic fixtures do not replace real-browser, D-state, or production-workload validation. Timings and throughput in historical test logs are not performance promises for the current version.
