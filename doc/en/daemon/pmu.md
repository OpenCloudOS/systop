# PMU sampling and analysis

[简体中文](../../zh/daemon/pmu.md)

The PMU subsystem samples callchains with `perf_event_open`, stores them in one `.pmu`, and exports selected time/CPU/NUMA windows to `perf.data`, process-hotspot views, or interactive flame graphs. It runs independently of the module scheduler; `perf.data` does not need to exist during capture.

## Threads and data flow

```text
per-CPU sample ring + task ring
        │
        ▼
Ring Reader (percore or pernuma)
  ├─ SAMPLE → fingerprint → SharedNumaRingWriter → per-NUMA ring
  ├─ Bloom miss → bounded dict queue → Dict Writer → callchain region
  ├─ FORK / EXIT / COMM → TaskEventIndex (updated in Reader)
  └─ MMAP / LOST → bounded prepared/aux queues → Systop Writer
                         → MmapSlot FIFO + metadata filename ring
```

- `percore` creates one Reader per target CPU. `pernuma` creates one per NUMA node to reduce thread count on large machines.
- Readers write directly to their NUMA node's shared mmap ring. `ChunkBitmap` assigns nonoverlapping chunks, and `ring_head` is published after a chunk is filled.
- FORK/EXIT/COMM avoid cross-thread queues. MMAP requires filename interning and LOST requires accounting, so both use bounded cold-path queues.
- Sample fds use the kernel's default approximately half-ring byte watermark; task rings use an 8 KiB watermark. There is no configurable `wakeup_events = N` behavior.

See the [configuration reference](config.md#pmu) for fields and defaults.

## Callchain dictionary

Readers fingerprint raw IP sequences. The hot path only probes a shared `CountingBloomFilter`. On a miss, the Dict Writer stores `[magic | nr | fingerprint | ips...]` in the embedded circular region and increments the Bloom filter. Overwriting old entries decrements their counts.

There is currently **no private Dict Writer `fp_index: HashMap<fp, offset>`**. Bloom is the writer's only deduplication index, and `stats_callchain_dict_active_count` is a live-entry gauge, not `fp_index.len()`. Count decrements on circular overwrite prevent unbounded Bloom saturation; saturated counters that cannot be decremented are surfaced in stats.

A Bloom false positive can prevent a new stack from being written, and an old sample cannot be repaired by a later restart. Reuse scans can rebuild Bloom, the write cursor, and live-entry counts; subsequent occurrences of the same stack may then be written. Offline convert scans the embedded callchain region to build reverse lookups for fingerprints needed by the selected window, rather than reading writer-private state.

The metadata filename region is a **bounded ring** that wraps and overwrites old content when the tail is too small. There is no persistent hash region or template layer. Readers use fingerprints to detect invalidated entries.

## `.pmu` format

| Item | Current convention |
|---|---|
| Magic | `SYSTOPMU` |
| Current format | **v20** |
| Offline readable | v19 / v20 |
| Writable / reusable | v20; v19 is read-only |
| Header | Fixed 1024 bytes; current trailing reserve is 144 bytes |
| Main regions | Chunk index, per-NUMA rings, task generations/MMAP FIFO, callchain dictionary, metadata filename ring |

The header stores event and sampling settings, ring geometry, `realtime_offset_ns`, creation time, region offsets/sizes, cursors, and statistics. It has no `metadata_dict_hash_offset/size/capacity` fields and includes v20 timeline pairing fields. Format changes must update `PmuFileHeader`, readers, writers, reuse, and compatibility tests together.

Each sample ring slot is 32 bytes:

| Offset | Field | Meaning |
|---|---|---|
| 0 | `time: u64` | CLOCK_MONOTONIC nanoseconds |
| 8 | `fingerprint: u64` | 0 means no callchain |
| 16 / 20 | `pid` / `tid: u32` | Task identity |
| 24 | `cpu: u32` | CPU |
| 28 | `callchain_len: u16` | Stack entries including context markers |
| 30 | Extension/reserved field | Interpreted by record type; must not be required to equal zero |

The sampled IP has no separate slot field. It is the **first frame that is not a `PERF_CONTEXT_*` marker** in the callchain; the first raw entry may be a marker.

Wall-clock conversion is `sample_time + realtime_offset_ns`. The chunk index records time ranges so convert can skip out-of-window chunks.

## Status, loss, and reuse

`daemon status` reads the mmap'd header and status file. Check:

- `stats_samples_per_numa` and sample-ring `stats_dropped`;
- task-ring reads and `stats_task_events_lost`;
- dictionary hits/inserts, wraps, overwrites, oversize entries, and live entries;
- recent scheduling timestamps and wake counts for the three thread classes.

The newest compatible PMU file is reused by default. Ring cursors, task regions, dictionary regions, and filename rings remain in use. Compatibility also covers format version, both dictionary region sizes, MMAP-pool capacity, and PID-record capacity, not just event and ring settings.

Reuse rebuilds Bloom and in-memory filename indexes and restores persistent cursors and gauges, but many per-session counters/timestamps reset. Do not claim that every `stats_*` field keeps accumulating across restarts. Incompatible or corrupt files reject startup without deleting old data. `--clean` deletes managed recording and timeline history before creating new files; see [configuration lifecycle](config.md#preflight-and-lifecycle).

## Hardware fallback and DWARF

When hardware cycles/instructions and similar events are unavailable, the daemon can fall back to software `cpu-clock`. This belongs only to PMU sampling; **the live MSR module has no equivalent fallback**.

With `live_dwarf_unwind = true`, perf also captures user registers and stack snapshots. Readers unwind userspace stacks with gimli/blazesym and merge them with the kernel FP chain. Failure retains the available FP chain instead of fabricating missing frames.

- `dwarf_stack_size` controls snapshot size from 512 to 65536 bytes;
- the ELF `.eh_frame` cache is keyed by `PathBuf`, with an LRU limit of 1024;
- cached process mappings do not prove that every runtime mapping is current;
- this feature adds CPU/memory cost and disables the `arena_max_mb` hard cap.

## Export and analysis

```bash
# Inspect the header, rings, and dictionaries offline
systop pmu view --input /var/log/systop/pmu-20260101-120000.pmu

# Export 60 seconds; convert accepts -i/--input
systop pmu convert -i /var/log/systop/pmu-20260101-120000.pmu \
  --from '2026-01-01 12:00:00' -o perf.data

# Strict time window + CPU/NUMA filters
systop pmu convert -i /var/log/systop/pmu-20260101-120000.pmu \
  --from '2026-01-01 12:00:00.250' --to '2026-01-01 12:00:00.450' \
  --cpus 0-15 -o spike.data

# Process hotspots; ps accepts only the long --input option
systop pmu ps --input /var/log/systop/pmu-20260101-120000.pmu \
  --from '2026-01-01 12:00:00'
```

When input is omitted in favor of `--config`, `[pmu].output` wins, otherwise the newest `pmu-*.pmu` in the output directory is used. `convert` requires `--from`, defaults `--to` to 60 seconds later, and accepts three-digit milliseconds. `replay` accepts second-resolution timestamps only.

Conversion scans required callchains and filename dictionaries, reconstructs identities across task generations, orders FORK/COMM/MMAP correctly, and writes `perf.data`. The analysis host needs Linux `perf` and the original ELF/shared-library paths. No BUILD_ID record is emitted, so moving an ELF away cannot be repaired by merely adding a build-id cache entry.

See the [user guide](../usage.md#pmu-export-and-extended-flame-graphs) for extended flame graphs and the [perf guide](perf.md) for event and symbol boundaries.

## Overhead and validation

`freq` uses kernel hrtimers to maintain a sampling frequency and may interfere with tickless operation. `period` triggers after event counts, so its actual frequency varies with load and CPU frequency. Period is generally preferable for long-running profiling, but measurement is still required.

`ring_yield_budget`, `task_yield_budget`, and `dict_yield_budget` default to 0. Positive values yield after a number of processed items; they are not hard time SLAs. Validation should include daemon CPU/RSS, sample loss, workload throughput, and tail latency, not just one Reader-loop timing.

Implementation entry points are `src/daemon/pmu/core/` for capture/format, `convert/` for perf.data, `flame/` for SVG, and `ps/` / `view/` for TUIs. Start repository validation with `cargo test --lib daemon::pmu`; synthetic fixtures are not a substitute for real PMU or vPMU validation.
