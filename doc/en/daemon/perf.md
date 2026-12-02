# perf events and userspace symbols

[简体中文](../../zh/daemon/perf.md)

This page describes the perf records and symbol paths currently used by systop. It is not an exhaustive Linux `perf_event_type` ABI list. Use the running kernel's UAPI and `src/daemon/pmu/perf.rs` for complete constants and layouts.

## Records used by systop

| Record | Produced by | Current purpose |
|---|---|---|
| `PERF_RECORD_SAMPLE` | Sampling events | IP, PID/TID, time, and callchain in sample rings |
| `PERF_RECORD_FORK` / `EXIT` | `attr.task = 1` | Task lifecycle and PID generations |
| `PERF_RECORD_COMM` | `attr.comm = 1` | Task-name changes |
| `PERF_RECORD_MMAP` | `attr.mmap = 1` | Initial and runtime mappings for address-to-ELF translation |
| `PERF_RECORD_LOST` | Automatically on ring overflow | Makes data loss visible instead of presenting incomplete samples as complete |

The task ring **subscribes to MMAP, not MMAP2**. FORK/EXIT/COMM update `TaskEventIndex` in the Reader. MMAP and LOST use bounded queues to reach the Systop Writer. MMAP filenames enter the embedded metadata filename ring, and mappings enter the global `MmapSlot` FIFO; task-ring LOST increments `stats_task_events_lost`.

Sample rings also process LOST and increment `stats_dropped`. It is therefore incorrect to describe sample rings as SAMPLE-only or to claim that only task rings account for loss. THROTTLE/UNTHROTTLE, NAMESPACES, CGROUP, KSYMBOL, BPF_EVENT, and other record types do not currently have complete product data paths.

## From an address to a function name

Symbol resolution has two stages:

```text
At capture time:
  SAMPLE(IP, PID/TID, TIME, CALLCHAIN)
  + FORK/EXIT/COMM
  + MMAP(addr, len, pgoff, filename)
  → one .pmu file

At analysis time:
  Resolve ELF + file offset using historical identity and MMAP
  → read local ELF symbols
  → perf script / report or the built-in flame graph
```

No `/proc/<pid>/maps` read is repeated for every sample. Task identities and mappings come from capture records, and offline conversion reads only the `.pmu`. Actual symbol names are normally resolved from ELF files during analysis. The `.pmu` does not embed a complete symbol table.

## Four current paths

- **Normal daemon sampling:** stores SAMPLEs, callchains, task identities, and MMAPs without resolving every function name in the capture hot path.
- **Optional daemon DWARF:** `live_dwarf_unwind = true` caches per-process mappings and unwinds user stacks, with additional CPU and memory cost.
- **Offline `pmu convert`:** reads embedded dictionaries, task generations, and `MmapSlot` entries from one `.pmu`, then writes standard `perf.data`. It does not need the captured system's `/proc` at conversion time.
- **Live process details:** builds mapping/symbol caches when the detail view opens. Such one-shot caches do not track newly loaded runtime libraries in the same way as the daemon's continuous MMAP records.

## Common symbol problems

- **Keep ELF files at their original paths:** exported `perf.data` has no `PERF_RECORD_BUILD_ID`. Once a binary or shared library is removed, adding a build-id cache entry cannot recover its contents.
- **Runtime mappings:** keep `mmap_events = true`. Without it, only addresses remain and userspace modules cannot be resolved reliably.
- **Frame pointers:** targets built without frame pointers may produce only leaf frames. Consider `live_dwarf_unwind` for a future recording when full user stacks are needed.
- **Guests and JIT:** do not apply host ELF symbols to guest addresses. JIT, interpreted-language stacks, and runtime-generated symbols are outside the complete support scope of this ordinary ELF path.

See the [user guide](../usage.md#pmu-export-and-extended-flame-graphs) for export commands and the [PMU guide](pmu.md) for sampling internals.
