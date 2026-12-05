# Daemon `.dat` recording format

[简体中文](../zh/data_format.md)

`.dat` files contain snapshots from supported daemon modules. Files rotate by time and are subject to age and optional total-size retention; there is no fixed "100 MB, 10 files" policy. See the [configuration reference](daemon/config.md) for paths and retention settings.

## File and record headers

Every file starts with a 32-byte `FileHeader`. Multi-byte fields are little-endian. Headers use `#[repr(C, packed)]`, with no alignment padding.

| Offset | Field | Type | Meaning |
|---|---|---|---|
| 0 | `magic` | `[u8;4]` | Always `STRC` |
| 4 | `version` | `u16` | 1 = raw records; 2 = blocks |
| 6 | `flags` | `u16` | Reserved |
| 8 | `start_timestamp` | `u64` | Unix milliseconds |
| 16 | `tick` | `u32` | Scheduler tick in milliseconds |
| 20 | `module_mask` | `u32` | Module-ID bitmask |
| 24 | `reserved` | `[u8;8]` | Reserved |

Version 1 concatenates records directly after the file header. Each record starts with a 13-byte `RecordHeader`:

| Offset | Field | Type | Meaning |
|---|---|---|---|
| 0 | `timestamp` | `u64` | Unix milliseconds |
| 8 | `module_id` | `u8` | Module ID |
| 9 | `data_len` | `u32` | Bytes in the following payload |

## Version 2 block format

The default `compress = true` writes:

```text
[FileHeader 32B][BlockHeader 32B][payload][BlockHeader 32B][payload]...
```

`BlockHeader` is also 32 bytes:

| Field | Type | Meaning |
|---|---|---|
| `magic` | `[u8;4]` | `SBLK` = LZ4; `SRAW` = stored verbatim |
| `uncompressed_len` | `u32` | Payload size after decompression |
| `compressed_len` | `u32` | Payload size on disk |
| `record_count` | `u32` | Records in the block |
| `first_ts` / `last_ts` | `u64` | First and last record timestamps |

A decompressed `SBLK` payload is still a stream of `[RecordHeader][data]` records. `SRAW` is used when compression does not help, so the reader never guesses.

Block headers are uncompressed and carry first/last timestamps. DataPlayer can therefore build its index from headers **without decompressing every block**. Sequential reads decompress only the current block, and a seek decompresses the target block. Blocks never cross rotated files. A crash or forced stop can lose the current unfinished block; a truncated tail is skipped while earlier complete blocks remain readable.

## Module IDs

| ID | Module | Contents |
|---|---|---|
| 0 | CPU | Per-CPU usage, frequency, and topology |
| 1 | VMM | VMs, vCPU threads, exits, and memory fields |
| 2 | Process | Process display and precomputed metrics |
| 3 | IRQ | Hard and soft interrupts |
| 4 | MSR | perf/PMC metrics |
| 5 | Network | Interfaces, protocols, global rates, and per-CPU softnet diagnostics |
| 6 | IO | Devices, process I/O, and global rates |
| 7 | Memory | NUMA node memory, huge pages, and vmstat |
| 8 | Home | Reserved enum value |
| 9 | Numa | Has serialization types, but the current daemon factory does not create it |

## bincode encoding

Payloads use the bincode 1.3 legacy configuration selected by `bincode::serialize()`: little-endian, **fixed-width integers**. This differs from `DefaultOptions` with varint encoding; a parser must not mix the two.

| Rust type | Encoding |
|---|---|
| Integer / float | Corresponding fixed width, little-endian |
| `bool` | One byte |
| `String` / `Vec<T>` | `u64` length followed by contiguous elements |
| `Option<T>` | One-byte tag followed by the optional value |
| struct / tuple | Fields in declaration order |
| enum | `u32` variant index followed by variant data |

Payloads are not self-describing. Decode them using the corresponding Rust type and format version, not field names inferred from prose.

## Main payloads

| Module | Current serialized structure |
|---|---|
| CPU | `Vec<CpuUsage>` |
| VMM | Leading `0x5A` byte plus `VmmPayloadV2` |
| Process | `DaemonProcessSnapshot` |
| IRQ | Leading `0xA5` byte plus `IrqPayloadV3` |
| MSR | `(metrics, summary, cpu_info, source, availability, platform)` |
| Network | An 11-tuple of interface/protocol lists, four global rates, and `SoftnetStats` |
| IO | A 6-tuple of devices, process I/O, and four global IOPS/byte rates |
| Memory | `(Vec<NumaNodeMemory>, GlobalHugepages, VmstatInfo, total_kb)` |

MSR and Network are untagged bincode tuples; after a field change, `.dat` files recorded by an older build are not decodable by the new build. Qdisc detail data is live-only and is not part of the Network payload.

In Process, `uid`, raw CPU ticks, guest ticks, and `starttime` are currently reserved zero values. Replay primarily uses precomputed percentages; see the [Process guide](daemon/process.md).

VMM `memory_bytes` is virtual address-space size from `statm`, not QEMU `-m` configured memory. THP, HugeTLB, and RSS come from `smaps_rollup`, `status`, and `statm`, respectively.

IRQ v3 uses shared name tables and sparse nonzero vectors:

```text
count:LEB128, then count × (index:LEB128, value:LEB128)
```

The encoding is self-contained and does not depend on the previous tick, so arbitrary seeks remain possible. One historical 768-core, 35-second sample shrank from 97,603,389 to 942,964 bytes. That measurement compares sparse IRQ storage with the old layout; it is not a universal compression ratio for all recordings.

## Compatibility and parsing

- `FileHeader.version` distinguishes v1 from v2.
- VMM/IRQ payload tags identify current layouts. Without a tag, the code tries documented legacy layouts in order. Older binaries may fail to decode newer payloads.
- Every `.dat` has its own header. Reconstruct long histories using timestamps and rotation relationships, not filename sorting alone.
- Timestamps are UTC epoch milliseconds; the TUI displays them in the system timezone.

The repository contains **no** `doc/parse_systop.py` or generic `BincodeReader`. Do not run parsing commands from old documents. Prefer `systop replay` for inspection. For an offline parser, start with the actual Rust types in `src/daemon/module/{recorder,block,player}.rs` and each module's `snapshot()`, and validate against synthetic samples.
