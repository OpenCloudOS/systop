# PMU 热点采集 (`pmu`)

> 通过 `perf_event_open` 系统调用采样系统热点函数，生成自定义 `.pmu` 二进制文件，可转换为 `perf.data` 格式供 `perf report` / `perf script` 分析。

## 目录

- [架构总览](#架构总览)
- [线程模型](#线程模型)
- [数据流](#数据流)
- [.pmu 文件格式](#pmu-文件格式)
- [核心模块](#核心模块)
- [NUMA 感知设计](#numa-感知设计)
- [SLA 与 CPU 开销控制](#sla-与-cpu-开销控制)
- [DWARF 栈回溯](#dwarf-栈回溯)
- [符号解析机制](#符号解析机制)
- [配置参考](#配置参考)
- [CLI 接口](#cli-接口)
- [源码结构](#源码结构)

---

## 架构总览

PMU profiler 采用 **Per-NUMA 多线程管道架构**（Ring Reader 直写 ring buffer），独立于 daemon 的其它模块运行。

核心设计要点：

- **单一 `.pmu` 文件**：ring buffer、task event region、callchain dict region、metadata dict region 全部内嵌在同一个 `.pmu` 文件中，不再有独立的 `.dict` 配对文件。
- **Reader 直写 ring buffer**：每个 NUMA 节点的所有 Ring Reader 共享一个 `SharedNumaRingWriter`，通过 `ChunkBitmap` 获取互不相交的 chunk 后并发 `ptr::copy_nonoverlapping` 写 mmap，填满后原子 publish `ring_head[numa]`。32B 采样不跨线程流动。
- **Reader 拥有 task ring**：每个 Ring Reader 同时持有 per-CPU `PERF_COUNT_SW_DUMMY` fd（task/comm/mmap/mmap2 = 1），在 epoll 中混合监听 sample fd 与 task ring fd；FORK/EXIT/COMM 在 Reader 线程内**就地**调用 `TaskEventIndex::on_*` 更新；MMAP2 经 `parse_kernel_mmap2_body` 解析后推入 `PreparedTaskEvent` 队列，并把 filename 字节旁路推入 `MmapAuxData` 队列。
- **CountingBloomFilter 单一字典查询路径**：Reader 热路径仅做单 cache-line load 的计数布隆过滤探测；bloom miss 时 push 一条 `DictWriteRequest` 到全局 MPSC，由 Dict Writer 写入内嵌 callchain dict region。计数特性允许 fp 被环形覆盖时显式递减，避免布隆饱和。
- **CircularDictAllocator 环形字节缓冲**：callchain dict region 是一段定长字节缓冲，由单调递增 `write_pos` 驱动；当 tail 不够放下下一条时回绕到 0 覆盖最旧条目，并通过 `OverwrittenEntry` 通知 Dict Writer 同步从 `fp_index` 与 `CountingBloomFilter` 中移除被覆盖的 fp。

```
┌──────────────────────────────────────────────────────────────────────────────┐
│                          PMU Profiler (PmuProfiler)                           │
│                                                                               │
│  ┌─── NUMA Node 0 ─────────────────┐    ┌─── NUMA Node 1 ─────────────────┐   │
│  │                                  │    │                                  │   │
│  │  Ring Reader #0 ─┐               │    │  Ring Reader #0 ─┐               │   │
│  │  Ring Reader #1 ─┤ acquire_chunk │    │  Ring Reader #1 ─┤               │   │
│  │  Ring Reader #N ─┤ write_slot_at │    │  Ring Reader #N ─┤               │   │
│  │              ▼                  │    │              ▼                  │   │
│  │  SharedNumaRingWriter (Arc)     │    │  SharedNumaRingWriter (Arc)     │   │
│  │   - write_pos: AtomicU64        │    │                                  │   │
│  │   - mmap ring buffer            │    │                                  │   │
│  │   - ChunkBitmap                 │    │                                  │   │
│  └──────────────────────────────────┘    └──────────────────────────────────┘   │
│     │                  │                           │                          │
│     │                  └──── DictWriteRequest MPSC (global) ────► Dict Writer │
│     │                                                                  │      │
│     │                                                                  ▼      │
│     │                                       CountingBloomFilter ◄── increment │
│     │                                       (Arc, shared by all)              │
│     │                                                                         │
│     ├── PreparedTaskEvent + MmapAuxData (per-CPU queue) ──► Systop Writer     │
│     │                                                          │              │
│     │                                                          ▼              │
│     │                                       TaskEventIndex / MetadataDict     │
│     │                                                                         │
│     └── 本地处理：FORK/EXIT/COMM → TaskEventIndex（不跨线程）                  │
│                                                                               │
│  ┌──────────────────────────────────────────────────────────────────────┐    │
│  │                     .pmu File (single, mmap)                          │    │
│  │  [Header 1024B] [Chunk Index] [NUMA Ring × N] [Task Event Region]    │    │
│  │  [Callchain Dict Region]      [Metadata Dict Hash + Data Region]     │    │
│  └──────────────────────────────────────────────────────────────────────┘    │
└──────────────────────────────────────────────────────────────────────────────┘
```

### 设计约束

| 约束 | 目标 | 实现方式 |
|------|------|----------|
| **10μs SLA** | 单次循环迭代不超过 10μs | Yield budget + SLA 监控 |
| **零跨线程邮寄** | 采样热路径不过 channel | `SharedNumaRingWriter` 直写 mmap + chunk-based 分配 |
| **号段原子发布** | 消费端观察到的 `ring_head` 总指向已填满边界 | `publish_ring_head` 仅在 chunk 填满后调用 |
| **NUMA 本地** | 所有内存分配在线程所属 NUMA 节点 | `MPOL_BIND` + `sched_setaffinity` |
| **Cache-line 对齐** | 避免 false sharing | `CachePadded<T>` (64 字节对齐) |
| **无锁** | 最小化线程间竞争 | per-CPU bounded `ConcurrentQueue` + lock-free MPSC + `CountingBloomFilter` 原子槽 |

---

## 线程模型

PMU profiler 启动后创建以下线程：

```mermaid
graph LR
    subgraph "Per-CPU Kernel Rings"
        SR0["Sample Ring #0<br>(perf mmap, per-CPU)"]
        SRN["Sample Ring #N<br>(perf mmap, per-CPU)"]
        TR0["Task Ring #0<br>(DUMMY fd, per-CPU)"]
        TRN["Task Ring #N<br>(DUMMY fd, per-CPU)"]
    end

    subgraph "Per-NUMA Reader threads"
        R0["pmu-r-0-0"]
        RN["pmu-r-n0"]
    end

    DW["pmu-dict<br>(global singleton)"]
    SW["pmu-task<br>(global singleton)"]
    SNRW[("SharedNumaRingWriter<br>per-NUMA Arc<br>mmap ring buffer")]
    CBF[("CountingBloomFilter<br>global Arc")]
    TEI[("TaskEventIndex<br>global Arc")]

    SR0 -->|epoll_wait + drain| R0
    SRN -->|epoll_wait + drain| RN
    TR0 -->|drain_task_ring_pass| R0
    TRN -->|drain_task_ring_pass| RN

    R0 -->|acquire_chunk + memcpy| SNRW
    RN -->|acquire_chunk + memcpy| SNRW

    R0 -->|probably_contains| CBF
    RN -->|probably_contains| CBF

    R0 -->|"on_fork/on_exit/on_comm (local)"| TEI
    RN -->|on_fork/on_exit/on_comm| TEI

    R0 -.->|DictWriteRequest bloom-miss| DW
    RN -.-> DW

    R0 -.->|"PreparedTaskEvent + MmapAuxData"| SW
    RN -.-> SW

    DW -->|increment / decrement| CBF
    SW -->|on_mmap2 / Mmap2Slot ring| TEI
```

### 线程模式

`config.toml` 通过 `pmu.ring_reader_threads` 选择 Reader 拓扑：

| 模式 | 取值 | 拓扑 | 适用场景 |
|------|------|------|----------|
| **PerCore**（默认） | `"percore"` | 每个目标 CPU 一个 Reader 线程，1:1 绑定本 CPU 的 sample fd 和 task ring fd | 高核数大量采样、希望极限并发 drain |
| **PerNuma** | `"pernuma"` | 每个 NUMA 节点一个 Reader 线程，多路复用本节点全部目标 CPU 的 sample fd 和 task ring fd | 极高核数机器希望减少线程开销，可接受单节点串行 drain |

### 线程职责

| 线程 | 数量 | 绑定 | 职责 |
|------|------|------|------|
| **Ring Reader** | `PerCore`：每 CPU 1 个；`PerNuma`：每 NUMA 1 个 | 单 CPU 或本 NUMA 全部 CPU | drain perf sample ring → 计算 fingerprint → `CountingBloomFilter::probably_contains` 探测 → bloom miss 时 push `DictWriteRequest` → `SharedNumaRingWriter::write_slot_at` 直写 mmap → drain task ring → FORK/EXIT/COMM 直接更新本地 `TaskEventIndex`、MMAP2/LOST 推入 per-CPU `PreparedTaskEvent` 队列（MMAP2 同时把 filename 字节 push 进 `MmapAuxData`） |
| **Dict Writer** (`pmu-dict`) | 1（全局） | `target_cpus` | 从全局 `task_channel: ConcurrentQueue<DictWriteRequest>` 消费 → `CircularDictAllocator` 分配 region 偏移 → mmap memcpy 写入内嵌 callchain dict region → 更新私有 `fp_index: HashMap<fp, offset>` 并 `CountingBloomFilter::increment` → 环形覆盖最旧条目时收到 `OverwrittenEntry` 并对应 `decrement` |
| **Systop Writer** (`pmu-task`) | 1（全局） | `target_cpus` | 启动时扫描 `/proc` 做进程快照（一次性灌入 `TaskEventIndex` + metadata dict） → 运行期消费 `PreparedTaskEvent`（仅 `Mmap2` / `Lost`） → 先从 `MmapAuxData` 旁路队列把 filename intern 进内嵌 metadata dict（filename 单级，无 template 层） → 更新 `TaskEventIndex` 的全局 MMAP2 FIFO ring |

### 唤醒机制

| 方向 | 机制 | 备注 |
|------|------|------|
| **内核 → Ring Reader** | sample fd: `wakeup_events = N`；task ring fd: `wakeup_watermark`。Reader `epoll_wait` 同时监听两者 | sample fd 增量阈值语义；task ring 水位唤醒；每次 wake 先 drain sample ring 再 drain task ring |
| **Ring Reader → Dict Writer** | bloom miss 时 push `DictWriteRequest` 后 `dict_writer_wakeup.notify()` | Dict Writer 通过 `WriterWaker` 在该 eventfd 上 epoll_wait |
| **Ring Reader → Systop Writer** | push `PreparedTaskEvent` 后 `task_writer_wakeup.notify()` | Systop Writer 通过 `WriterWaker` 在该 eventfd 上 epoll_wait |
| **Shutdown** | 主线程置位 `running = false` + 写各 shutdown eventfd | `EpollWaker` / `WriterWaker` 划分 fd 通道，收到 shutdown eventfd 后各线程逐个退出 |

`task_writer_wakeup` 与 `dict_writer_wakeup` 是两条独立 eventfd 通道，避免两个消费线程互相干扰唤醒计数。

---

## 数据流

### 采样数据流（热路径）

```mermaid
sequenceDiagram
    participant K as Kernel PMU
    participant RB as Perf Ring Buffer<br>(per-CPU mmap)
    participant R as Ring Reader Thread
    participant SNRW as SharedNumaRingWriter<br>(per-NUMA, Arc)
    participant CBF as CountingBloomFilter<br>(global Arc)
    participant DC as DictWriteRequest<br>(global MPSC)
    participant DW as Dict Writer
    participant PMU as .pmu Ring Buffer<br>(mmap)
    participant CDR as Callchain Dict Region<br>(in-.pmu)

    Note over R: epoll_wait → 获取 chunk
    R->>SNRW: acquire_chunk() → chunk_start_seq
    loop 填满 chunk 或 ring 读空
        K->>RB: PERF_RECORD_SAMPLE
        R->>RB: read_event() (zero-copy callchain ref)
        R->>R: compute fingerprint (FxHash on raw IPs)
        R->>CBF: probably_contains(fp)?
        alt Bloom Hit (fp 已在 dict)
            Note over R: skip — 不发 DictWriteRequest
        else Bloom Miss
            R->>DC: push DictWriteRequest::Callchain { fp, nr, ips }
            R->>DW: dict_writer_wakeup.notify()
        end
        R->>SNRW: write_slot_at(seq0+i, slot) [32B memcpy]
    end
    alt chunk 填满 (i == chunk_size)
        R->>RB: set_data_tail()
        R->>SNRW: publish_ring_head(chunk_end) [Release]
    else ring 读空 (i < chunk_size)
        R->>RB: set_data_tail()
        Note over R: pending = Some{chunk_start, next_i:i} 跨唤醒保留
    end
    DW->>DC: pop DictWriteRequest
    DW->>CDR: CircularDictAllocator.alloc(entry_size)<br>+ mmap memcpy [magic|nr|fp|ips]
    DW->>CBF: increment(fp)
    DW->>DW: fp_index.insert(fp, offset)
    Note over DW,CDR: 当环形写满回绕时,旧条目通过 OverwrittenEntry 被驱逐<br>DW 对其调用 CBF.decrement(fp) + fp_index.remove(fp)
    Note over SNRW,PMU: 不同 Ring Reader 的 chunk 互不相交 → 直接并发 memcpy 到 mmap
```

### 进程元数据流（冷路径）

每个 Ring Reader 持有 per-CPU `PERF_COUNT_SW_DUMMY` fd，内核把进程生命周期事件投递到该 fd 的 ring。Reader 在 epoll wake 后 drain 该 ring：

- **FORK / EXIT / COMM**：在 Reader 线程内**就地**调用 `TaskEventIndex::on_fork` / `on_exit` / `on_comm` 更新共享索引，**不入队**。
- **MMAP2 / LOST**：序列化为 64B `PreparedTaskEvent` POD 推入本 CPU 的 bounded `ConcurrentQueue`；MMAP2 还会把 filename 字节（含 trailing NUL）连同 `filename_fp` 推入旁路 `MmapAuxData` 队列（**只有 filename，没有 template 层**），供 Systop Writer 在 metadata dict miss 时回填。`MmapAuxData` 与 `PreparedTaskEvent` 通过 `filename_fp` 关联，不依赖位置配对。

```mermaid
sequenceDiagram
    participant K as Kernel
    participant TR as Task-Ring<br>(per-CPU DUMMY fd)
    participant R as Ring Reader
    participant TEI as TaskEventIndex<br>(SharedTaskEventIndex)
    participant PQ as PreparedTaskEvent Queue<br>(per-CPU bounded)
    participant AUX as MmapAuxData Queue<br>(per-CPU bounded)
    participant SW as Systop Writer (pmu-task)
    participant MD as MetadataDict<br>(in-.pmu hash + data)

    K->>TR: PERF_RECORD_FORK / EXIT / COMM / MMAP2 / LOST
    R->>TR: drain_task_ring_pass()
    alt FORK / EXIT / COMM
        R->>TEI: on_fork / on_exit / on_comm (local update)
    else MMAP2
        R->>R: parse_kernel_mmap2_body + 计算 tmpl_fp / filename_fp
        R->>PQ: push PreparedTaskEvent::Mmap2(Mmap2Body)
        R->>AUX: push MmapAuxData (filename_fp + filename bytes)
        R->>SW: task_writer_wakeup.notify()
    else LOST
        R->>PQ: push PreparedTaskEvent::Lost(LostBody)
        R->>SW: task_writer_wakeup.notify()
    end
    SW->>PQ: pop PreparedTaskEvent
    alt Mmap2
        SW->>MD: SharedFilenameDict::intern(filename_bytes)
        Note over SW,MD: intern 未命中时由 MetadataRingAllocator 在 metadata dict region 中分配槽位并持久化<br>（只有 filename 一级，无 template 层）
        SW->>TEI: on_mmap2 → 写入全局 Mmap2Slot FIFO ring
    else Lost
        SW->>SW: header_stats.add stats_task_events_lost
    end
```

### 时间戳约定

`creation_timestamp_ns` 为文件创建时的 `CLOCK_REALTIME`（用于 reuse 校验），所有 ring 内事件的时间戳为 `CLOCK_MONOTONIC`，header 中的 `realtime_offset_ns = CLOCK_REALTIME - CLOCK_MONOTONIC` 由转换器在生成 `perf.data` 时加回。

---

## .pmu 文件格式

### 文件布局

PMU 数据持久化到**单一** `.pmu` 文件，所有 region 通过 header 中的 offset/size 寻址。版本号 `PMU_FORMAT_VERSION = 19`，`PMU_MIN_SUPPORTED_FORMAT_VERSION = 19`（不再向下兼容旧版）。

```
Offset 0
┌──────────────────────────────────────────────────────────┐
│ PmuFileHeader (1024 bytes, fixed)                        │
│   magic: "SYSTOPMU" (8B)                                 │
│   version: u32 = 19                                      │
│   flags: u32 (CALLCHAIN_DICT | PERIOD_MODE | RAW_EVENTS) │
│   sample_type: u64 (PERF_SAMPLE_* bitmask)               │
│   event_config: u64 (cycles/instructions/...)            │
│   sample_freq: u64 (Hz, 或 PERIOD_MODE 下的 period)      │
│   realtime_offset_ns: u64 (CLOCK_REALTIME - MONOTONIC)   │
│   task_event_offset / task_event_size: u64               │
│   ring_buffers_offset / ring_buffer_stride: u64          │
│   num_numa_nodes: u32, event_type: u32                   │
│   ring_head[16]: u64 (per-NUMA write position, slot idx) │
│   stats_samples_per_numa[16]: u64                        │
│   stats_*: u64 × 30+ (运行期统计, mmap atomic 更新)      │
│   chunk_size_kb: u32                                     │
│   chunk_index_offset / chunk_index_stride: u64           │
│   creation_timestamp_ns: u64                             │
│   callchain_dict_region_offset / size: u64               │
│   callchain_dict_write_pos: u64 (CircularDictAllocator)  │
│   metadata_dict_hash_offset / size: u64                  │
│   metadata_dict_region_offset / size: u64                │
│   metadata_dict_hash_capacity: u32                       │
│   task_index_*: u32 (TaskEventIndex 几何参数)            │
│   reserved_trailing: [u8; 216]                           │
├──────────────────────────────────────────────────────────┤
│ Chunk Index Region (per-NUMA, page-aligned)              │
│   [(first_time, last_time): (u64, u64)] × chunks_count   │
│   (pmu convert 时间切片快速跳过不相关 chunk)             │
├──────────────────────────────────────────────────────────┤
│ NUMA Ring Buffer 0 .. N (ring_buffer_total_mb / N × 1MB)  │
│   [RingSampleSlot: 32 bytes] × N                         │
│   chunk-based circular overwrite, head 在 header.ring_head│
├──────────────────────────────────────────────────────────┤
│ Task Event Region / TaskEventIndex                       │
│   per-PID/TID 64B TaskRecord 数组 + 全局 Mmap2Slot FIFO  │
├──────────────────────────────────────────────────────────┤
│ Callchain Dict Region (CircularDictAllocator 字节缓冲)   │
│   [DICT_ENTRY_MAGIC | nr: u32 | fp: u64 | ips: u64×nr]   │
│   单调 write_pos，写满回绕覆盖最旧条目                   │
├──────────────────────────────────────────────────────────┤
│ Metadata Dict Region (MetadataRingAllocator)             │
│   [FILENAME_MAGIC | ...]    MMAP2 filename intern entry  │
│   线性追加；无持久化 hash 索引，读取时 full-scan          │
└──────────────────────────────────────────────────────────┘
```

> **callchain dict region**：用 `CircularDictAllocator` 管理的环形字节缓冲。所有变长 callchain 条目从 `write_pos` 起追加；尾部不够时回绕到 0 并覆盖最旧条目。Dict Writer 私有 `fp_index: HashMap<fp, offset>`，daemon 重启时通过 `reuse::scan_callchain_dict_for_reuse` 扫描整个 region 重建 `fp_index` 与 `CountingBloomFilter`。
>
> **metadata dict region**：只持久化 MMAP2 的 **filename 单级 intern**（`SharedFilenameDict`），**没有 template 层**。分配由 `MetadataRingAllocator` 线性追加；查询走整段 region 的顺序扫描（`read_filename_dict`），不维护任何持久化 hash 索引——`MmapHashTable` 已移除，去重完全由 `SharedFilenameDict` 的内存态承担，重启时通过扫描 region 重建。
>
> **chunk-based ring buffer**：每个 Ring Reader 通过 `ChunkBitmap` 获取固定大小的 chunk（默认 16KB，见 `[pmu].chunk_size_kb`），填满后 publish。chunk index 记录每个 chunk 的时间范围，`pmu convert --from/--to` 可跳过不相关 chunk。

### RingSampleSlot（32 字节）

每个采样在 ring buffer 中占 32 字节：

```
Offset  Size  Field
  0      8    time: u64            — CLOCK_MONOTONIC 时间戳 (ns)
  8      8    fingerprint: u64     — 调用栈 FxHash 指纹 (0 = 无调用栈)
 16      4    pid: u32
 20      4    tid: u32
 24      4    cpu: u32
 28      2    callchain_len: u16   — 调用栈条目数 (含 PERF_CONTEXT_* 标记)
 30      2    _reserved: u16       — 保留 (必须为 0)
```

> `ip`（采样指令地址）不单独存储，而是作为 callchain 的第一个条目包含在字典里，使 slot 大小恰好 32B（2 的幂次），对齐友好。`fingerprint = 0` 表示该采样未携带 callchain。

### 调用栈去重（Callchain Dict + CountingBloomFilter）

调用栈通过 **fingerprint 去重** 避免重复存储：

1. Ring Reader 对 callchain IPs 计算 FxHash 指纹（`CallchainFingerprint::from_raw_ips` 或 `from_ring_buffer` 零拷贝版）。
2. 探测 `CountingBloomFilter::probably_contains(fp)`，单 cache-line load。
3. **Bloom 命中**：认为字典已有该 fp，跳过——不发 `DictWriteRequest`。
4. **Bloom 未命中**：push `DictWriteRequest::Callchain { fingerprint, nr, ips }` 到全局 MPSC 并 notify Dict Writer。
5. Dict Writer 通过 `CircularDictAllocator` 在 callchain dict region 中分配偏移，`memcpy` 写入 `[magic|nr|fp|ips]`，更新私有 `fp_index` 与 `CountingBloomFilter::increment(fp)`。
6. 当环形写满回绕覆盖最旧条目时，`CircularDictAllocator` 通过 `OverwrittenEntry` 反馈被覆盖的 fp 列表，Dict Writer 对每条调用 `CountingBloomFilter::decrement(fp)` 并从 `fp_index` 删除——这是计数布隆过滤器相对普通布隆的核心优势。

转换为 `perf.data` 时，通过 fingerprint 在 `fp_index` 中查找对应 region offset 还原完整 callchain。

> **设计取舍**：Reader 热路径**不查任何 HashMap**，仅做 bloom 探测。Bloom false positive 会导致该 fp 的 `DictWriteRequest` 被静默跳过，对应采样在离线分析时调用栈显示为空。这是显式接受的代价——换取热路径的零分配、零原子争用、零 cache miss。即便发生 false positive，**重启时通过区域扫描重建** `fp_index` 与 bloom，不会跨重启永久丢失。
>
> **`CountingBloomFilter` 饱和保护**：当某 slot 计数已达 `u8::MAX` 时，`decrement` 会被跳过（视该 slot 永久 saturated），并增加 `stats_callchain_dict_bloom_decrement_skipped`。运维可据此判断是否需要扩大 region。

### 关键 header `stats_*` 字段

`HeaderStatsWriter` 以 mmap + 原子操作实时更新；`daemon status` 通过同样的 mmap 视图零开销读取。

| 字段 | 说明 |
|------|------|
| `stats_samples_per_numa[16]` | 每个 NUMA 节点累计成功 publish 的采样条数 |
| `stats_dropped` | kernel ring `PERF_RECORD_LOST` 累计 |
| `stats_fork_count` / `stats_exec_count` / `stats_exit_count` / `stats_mmap_count` | task ring 各类事件计数 |
| `stats_dict_hits` / `stats_dict_misses` / `stats_dict_inserts` | callchain dict 命中/未命中/插入次数 |
| `stats_sample_process_wake_count` | Reader epoll 唤醒次数（按外层 epoll，不按内部 drain 轮） |
| `stats_task_wake_count` / `stats_dict_wake_count` | Systop / Dict Writer 唤醒次数 |
| `stats_task_events_read` / `stats_task_events_lost` | task ring 累计读取数 / `PERF_RECORD_LOST` 数 |
| `stats_ring_last_scheduled_wall_ns` / `stats_task_last_scheduled_wall_ns` / `stats_dict_last_scheduled_wall_ns` | 三类线程最后一次调度的墙钟时间（UNIX-epoch ns） |
| `stats_callchain_dict_wrap_count` | `CircularDictAllocator` 回绕次数 |
| `stats_callchain_dict_overwrite_count` | 被覆盖条目总数 |
| `stats_callchain_dict_oversize_drop_count` | 超大条目（`nr > MAX_CALLCHAIN_DEPTH`）丢弃数 |
| `stats_callchain_dict_active_count` | 当前 `fp_index` 长度（gauge） |
| `stats_callchain_dict_duplicate_skipped` | 重复 `DictWriteRequest` 被跳过次数 |
| `stats_callchain_dict_bloom_decrement_skipped` | bloom 饱和时跳过 decrement 次数 |
| `stats_fp_evicted` / `stats_fp_tracked` | fp 驱逐累计 / 当前追踪数（gauge） |
| `creation_timestamp_ns` | 文件创建时 `CLOCK_REALTIME`（reuse 校验） |
| `callchain_dict_write_pos` | `CircularDictAllocator` 持久化的写入游标，重启时配合区域扫描恢复状态 |

> 旧字段 `_reserved_task_mmap2_orphan_drops` 是历史遗留位，全局 MMAP2 FIFO ring 重设计后已不再写入，仅保留位置以便后续扩展。

---

## 核心模块

### 源码文件与职责

| 文件 | 职责 |
|------|------|
| `core/profiler.rs` | 入口：`PmuProfiler::init()` 初始化 perf_event、NUMA 拓扑、共享资源、所有线程；包含 `MmapRingBuffer`、`TaskRing` / `TaskRingCpu`（per-CPU DUMMY fd 容器） |
| `core/pipeline.rs` | Per-NUMA 管道编排：`NumaPipeline::start()` 根据 `RingReaderMode` 启动 Reader；`DictWriteRequest` / `DiskSlotInfo` / `CachePadded<T>` / `CallchainIps` 等共享类型定义 |
| `core/ring.rs` | Ring Reader 主循环：chunk-based drain + `SharedNumaRingWriter` 直写；fingerprint 计算；`CountingBloomFilter` 探测；bloom miss 时 push `DictWriteRequest`；drain per-CPU task ring → 本地更新 `TaskEventIndex` 或 push `PreparedTaskEvent` + `MmapAuxData`（`MmapAuxData` 定义在此） |
| `core/callchain.rs` | Dict Writer 线程：从 `task_channel` 消费 `DictWriteRequest` → `CircularDictAllocator` 分配 → mmap memcpy 写入内嵌 callchain dict region → 维护 `fp_index` 与 `CountingBloomFilter`；处理 `OverwrittenEntry` 驱逐 |
| `core/counting_bloom.rs` | `CountingBloomFilter`：u8 counter 阵列布隆过滤器，单 cache-line probe，支持 `increment` / `decrement` / `probably_contains`，饱和时跳过 decrement |
| `core/mmap2.rs` | `MetadataDict`：MMAP2 filename 单级 intern 的持久化（`MetadataRingAllocator` 分配槽位 + `SharedFilenameDict` 去重），以及从 region 字节 full-scan 重建 filename dict |
| `core/task.rs` | Systop Writer 线程 (`pmu-task`)：启动期 `/proc` 快照 → 运行期两段 drain：先 `drain_aux_into_dict` 消费 `MmapAuxData` 把 filename intern 进 metadata dict，再 `drain_prepared` 消费 `PreparedTaskEvent`（`Mmap2` / `Lost`） → 更新 `TaskEventIndex` 全局 MMAP2 FIFO ring |
| `core/pmu_file.rs` | `.pmu` 文件格式：`PmuFileHeader` (1024B)、`RingSampleSlot` (32B)、`PmuFile`、`HeaderStatsWriter`、`SharedNumaRingWriter`、`ChunkBitmap`、`EmbeddedDictReader` |
| `pmu/allocator.rs` | `ExactDictFreeList`、`CircularDictAllocator`、`MetadataRingAllocator`、`OverwrittenEntry`、`TaskEventRegion`、`DICT_ENTRY_MAGIC` / `FILENAME_MAGIC` |
| `pmu/intern.rs` | `SharedFilenameDict`：MMAP2 filename 单级 intern（`lookup` / `record` / `force_record_primary`），序列化为内嵌 metadata dict 的 `FILENAME_MAGIC` 条目 |
| `pmu/task_event_index.rs` | `TaskEventIndex` / `SharedTaskEventIndex`：per-PID/TID 固定 64B `TaskRecord` 数组（PID/TID 统一命名空间）+ 全局 `Mmap2Slot` FIFO ring |
| `pmu/perf.rs` | perf_event ABI 常量、`PerfEventAttr`、`StackSample`、`DwarfSampleData`、`PERF_RECORD_*` 解析、`synthesize_fork_exit_compact` 等 |
| `pmu/eventfd.rs` | `EventFd`、`EpollWaker`（Reader 多 fd 监听）、`WriterWaker`（Dict / Systop Writer 多 eventfd 分通道唤醒） |
| `pmu/thread.rs` | `spawn_on_cpus` / `ThreadHandle` / `NumaStack`：NUMA 栈分配（mmap + mbind）+ 绑核 + 验证 |
| `pmu/unwinder.rs` | `DwarfUnwinder`：gimli 解析 `.eh_frame`，ELF 缓存，`UnwindContext` 复用，黑名单 |
| `pmu/reuse.rs` | `find_latest_pmu_pair` / `check_reuse_compat` / `scan_callchain_dict_for_reuse`：跨重启复用 `.pmu` 文件并扫描重建 dict 状态 |
| `pmu/startup.rs` | `decide_startup_mode` / `start_profiler` / `PmuStartupMode`：daemonize 后的启动编排 + 复用判定 |
| `pmu/status.rs` | `daemon status` 渲染逻辑：从 mmap header 读取 `stats_*` 并按 NUMA / 线程分组打印 |
| `pmu/config.rs` | `PmuConfig` / `PmuTomlConfig` / `RingReaderMode` / `resolve_pmu_config` |
| `pmu/util.rs` | 辅助函数：`read_proc_maps`、`read_u32_le` / `read_u64_le`、`parse_time_spec` |
| `pmu/convert/` | `.pmu` → `perf.data` 转换器：`core.rs`（编排 + compact 展开 + 拓扑排序）、`comm_synth.rs`（COMM 合成 + 内核 text range 发现）、`tests.rs` |
| `pmu/ps/*` | `pmu ps` TUI 进程级热点分析 |
| `pmu/view/*` | `pmu view` 离线浏览器：`parser.rs` 按页解析内嵌 dict 条目，`viewer.rs` ratatui 渲染 |

### `SharedNumaRingWriter`（Reader 直写 ring buffer）

每个 NUMA 节点共享一个 `Arc<SharedNumaRingWriter>`，被本 NUMA 的全部 Reader 共用：

```rust
pub struct SharedNumaRingWriter {
    write_pos: AtomicU64,          // 单调递增的 slot 序号
    slots_count: u64,              // 本 NUMA ring 容量（slot 数）
    numa_node: u32,                // 写回 header.ring_head[numa_node]
    ring_mmap: MmapRingWriter,     // 本 NUMA ring buffer 的 mmap 句柄
    header_mmap: MmapRegion,       // header 的 mmap 句柄
    chunk_bitmap: ChunkBitmap,     // chunk 分配位图
}
```

| 方法 | 语义 | 内存序 |
|------|------|--------|
| `acquire_chunk()` | 从 `ChunkBitmap` 获取一个固定大小 chunk，返回起始 slot 序号 | `Acquire` |
| `write_slot_at(seq, slot)` | 算 `slot_idx = seq % slots_count`，`byte_offset = slot_idx * 32`，纯 `ptr::copy_nonoverlapping` 32B | 无同步 |
| `read_old_pid_at(seq)` | 读取即将被覆盖槽位的旧 pid（diagnostic） | 无同步 |
| `publish_ring_head(seq_end)` | 原子 `store(seq_end)` 到 `header.ring_head[numa]` | `Release` |
| `sync_async()` | `MS_ASYNC` 提示内核开始 writeback | N/A |

正确性直觉：不同 Reader 通过 `acquire_chunk()` 获取互不相交的 chunk；每个 chunk 内 slot 序号连续，取模后字节范围永不重叠 → `ptr::copy_nonoverlapping` 并发安全。`publish_ring_head` 是公开给消费端的唯一同步点，**仅在 chunk 完整填满后调用**。

### `MmapRingBuffer`（零拷贝 perf 读取）

封装 `perf_event` 的 mmap ring buffer：

```
┌─────────────────────────────────────────┐
│ perf_event_mmap_page (metadata)         │
│   data_head: u64 (kernel writes, atomic)│
│   data_tail: u64 (user writes, atomic)  │
├─────────────────────────────────────────┤
│ Data Pages (mmap_pages × PAGE_SIZE)     │
│   [perf_event_header + sample data] ... │
│   (circular)                            │
└─────────────────────────────────────────┘
```

关键优化：

- **Bitmask 替代 modulo**：`data_mask = data_size - 1`，节省 ~3ns/读取
- **Bulk memcpy**：callchain 未跨越 ring buffer 边界时（~99.99%），`copy_nonoverlapping` 批量拷贝
- **Callchain 截断**：`truncate_callchain` 在数据入口截断无效 IP，保证 dict 不被污染
- **水平触发 epoll**：`PerCore` 模式下每个 Reader 只有一个 sample fd + 一个 task ring fd，drain 完后 fd 不再可读，`epoll_wait` 自然阻塞，`wakeup_events` 批量语义完全生效

### 跨线程通信拓扑

采样数据不跨线程流动；只有以下低频/冷路径消息走 channel：

```
Ring Reader ──► SharedNumaRingWriter   (per-NUMA Arc; 直接 mmap memcpy, 零 channel)
       │
       ├──► CountingBloomFilter         (全局 Arc; 单 cache-line probe, Reader 唯一字典查询入口)
       │
       ├──► DictWriteRequest MPSC       (全局无界 ConcurrentQueue, 仅 bloom miss)
       │        └─► Dict Writer: eventfd 唤醒 + memcpy 到内嵌 callchain dict region
       │
       ├──► PreparedTaskEvent Queue     (per-CPU bounded ConcurrentQueue → Systop Writer)
       │   + MmapAuxData Queue          (per-CPU bounded, 旁路携带 filename_fp + filename 字节)
       │        └─► Systop Writer: eventfd 唤醒 + memcpy 到内嵌 metadata dict + TaskEventIndex 更新
       │
       └──► TaskEventIndex              (全局 Arc; FORK/EXIT/COMM 由 Reader 本地直接更新, 不入队)

Kernel task-ring (per-CPU DUMMY fd) ──► Ring Reader (epoll 同时监听 sample + task ring)
```

拆分动机：

- **Reader 热路径零邮寄**：32B 小样本 memcpy 进 mmap，字典查询仅靠 bloom（单 cache-line load），省下 `Vec` 分配、`ConcurrentQueue` 节点、eventfd notify 全部跨线程开销。
- **Dict 独占一线**：dict miss 是 per-sample 触发，需要低延迟持久化；Systop Writer 的 prepared event 频率较低，两者放一线会互相拖慢。
- **task ring 由 Reader 拥有**：每个 Reader 在 epoll 中混合 drain sample fd + task ring fd，FORK/EXIT/COMM 在 Reader 端本地更新 `TaskEventIndex`（共享 Arc，无锁原子），仅 MMAP2/LOST 跨线程移交，避免 Systop Writer 周期遍历所有 CPU 的 ring。

---

## NUMA 感知设计

### 线程绑定策略

Reader 线程绑核策略由 `pmu.ring_reader_threads` 决定：

| 模式 | 绑定 |
|------|------|
| **PerCore** | 每个 Reader 绑到本 NUMA 的一个具体 CPU（`spawn_on_cpus(cpus = [cpu])`） |
| **PerNuma** | 每个 Reader 绑到本 NUMA 的全部目标 CPU（`spawn_on_cpus(cpus = numa_cpus)`），允许内核在节点内调度 |

Dict Writer 与 Systop Writer 均为全局单例，绑定到 `target_cpus`（与 NUMA 无关）。配置了 `target_cpus` 时所有线程绑核范围与 `target_cpus` 一致；未配置时使用所有在线 CPU。

### 内存分配保证

采用 `pthread_attr_setstack + mbind` 方案，百分百保证线程栈和 CPU 绑核都在指定 NUMA 节点：

#### 线程创建阶段（`spawn_on_cpus`）

1. `mmap(MAP_PRIVATE | MAP_ANONYMOUS | MAP_STACK)`：手动分配栈内存（默认 128KB + 1 页 guard page）
2. `mbind(MPOL_BIND, nodemask)`：把栈绑定到目标 NUMA 节点
3. 预 fault：逐页写零字节，确保物理页在 mbind 策略下分配
4. `pthread_attr_setstack`：让 `pthread_create` 使用自定义栈

#### 线程启动阶段（trampoline）

5. `pthread_setaffinity_np`：第一条指令绑定 CPU 亲和性
6. `pthread_setname_np`：设置线程名

#### 线程入口

7. `set_mempolicy(MPOL_BIND)`：保证后续所有堆分配落在本地 NUMA
8. `verify_stack_numa_node`：读 `/proc/self/numa_maps` 验证栈所在节点

#### 栈生命周期

`ThreadHandle<T>` 持有 `NumaStack` 所有权。`ThreadHandle::join()` 先 `pthread_join`，然后 `NumaStack::drop` 自动 `munmap`。`ThreadHandle` 被 drop 而未 join 时，`Drop` 自动 join 防泄漏。

---

## SLA 与 CPU 开销控制

### Yield Budget 机制

取代传统时间检查（`Instant::now()` ≈ 50ns），使用零开销计数器：

```
Ring Reader:    每处理 ring_yield_budget 个采样 → yield_now()
Systop Writer:  每消费 task_yield_budget 个 PreparedTaskEvent → yield_now()
Dict Writer:    每处理 dict_yield_budget 个 DictWriteRequest → yield_now()
```

- `yield_budget = 0`：编译器常量传播消除整个分支，零开销
- `yield_budget > 0`：单次 wake 最多吃 N 个事件就主动 yield，避免一次 wake 吞光 backlog 阻塞 co-located Reader

### 硬件 PMU 回退

```
尝试 Hardware PMU (cycles/instructions)
  ↓ 失败（虚拟机无 vPMU）
尝试关闭 exclude_idle 重试
  ↓ 失败
回退到 Software cpu-clock (PERF_COUNT_SW_CPU_CLOCK)
```

---

## DWARF 栈回溯

`live_dwarf_unwind = true` 时，Ring Reader 在用户态执行 DWARF 栈回溯，替代内核 FP 回溯。

### 工作流程

```mermaid
graph TD
    A["perf_event_open<br>+ PERF_SAMPLE_REGS_USER<br>+ PERF_SAMPLE_STACK_USER"] --> B["Kernel 采样"]
    B --> C["Ring Buffer:<br>IP + TID + TIME + CALLCHAIN<br>+ regs(RBP,RSP,RIP)<br>+ stack snapshot (8KB)"]
    C --> D["Ring Reader: read_event_with_dwarf()"]
    D --> E{"DwarfUnwinder.unwind()"}
    E -->|成功| F["合并 kernel FP chain + DWARF user chain"]
    E -->|失败| G["回退使用 kernel FP callchain"]
    F --> H["compute fingerprint → RingSampleSlot"]
    G --> H
```

### 实现要点

| 组件 | 说明 |
|------|------|
| **ELF 缓存** | `HashMap<(PathBuf, inode), EhFrameData>`，LRU 上限 1024 |
| **进程映射缓存** | `HashMap<pid, ProcessMappings>`，首次遇到时读 `/proc/{pid}/maps` |
| **gimli `UnwindContext`** | 跨采样复用，避免每次分配 |
| **黑名单** | 多次失败的 PID 自动加入黑名单跳过 |

### 调用栈合并

```
Kernel FP chain:  [PERF_CONTEXT_KERNEL, kfunc1, kfunc2, PERF_CONTEXT_USER, fp_user1, ...]
DWARF user chain: [dwarf_user1, dwarf_user2, dwarf_user3, ...]

合并结果:         [PERF_CONTEXT_KERNEL, kfunc1, kfunc2, PERF_CONTEXT_USER, dwarf_user1, dwarf_user2, dwarf_user3]
```

内核帧保留 FP 结果，用户帧替换为 DWARF 结果（不依赖 `-fno-omit-frame-pointer`）。

---

## 符号解析机制

PMU profiler 采用**两阶段分离**策略：

### 阶段 1：采集时（Recording）

- 每个 Ring Reader 持有 per-CPU `PERF_COUNT_SW_DUMMY` fd（`task = 1` / `comm = 1` / `mmap = 1` / `mmap2 = 1`），内核把进程生命周期事件投递到该 fd 的 ring。
- Reader 在 epoll wake 后 drain task ring：FORK/EXIT/COMM 在 Reader 线程内**就地**调用 `TaskEventIndex::on_*` 更新；MMAP2 经 `parse_kernel_mmap2_body` 解析后推入 `PreparedTaskEvent` 队列，并把 filename 字节旁路推入 `MmapAuxData` 队列。
- Systop Writer 先 drain `MmapAuxData` 把 filename intern 进内嵌 metadata dict（`SharedFilenameDict` 未命中时由 `MetadataRingAllocator` 分配槽位并持久化），再消费 `PreparedTaskEvent` 的 MMAP2/LOST，同时把 `Mmap2Slot` 写入 `TaskEventIndex` 全局 FIFO ring。
- Reader 侧 sample fd 仅含 SAMPLE，task/comm/mmap/mmap2 全部为 0，降低 ring buffer 写入压力。
- **不在采集时做符号解析**，仅记录地址 + 内存映射 + intern dict。

### 阶段 2：分析时（Reporting）

```bash
# 转换 .pmu → perf.data
systop pmu convert --input /var/log/systop/pmu.pmu \
  --output perf.data \
  --from "2024-01-15 10:00:00"

# 用标准 perf 工具分析
perf report -i perf.data
perf script -i perf.data | stackcollapse-perf.pl | flamegraph.pl > flame.svg
```

转换流程：

1. 扫描内嵌 callchain dict region，建立 fp → IPs 反查表。
2. 扫描内嵌 metadata dict region，建立 filename / template intern 反查表。
3. 从 `TaskEventIndex` 重建 PID/TID 时序（FORK/EXIT/COMM 顺序）+ MMAP2 FIFO。
4. 对 raw records 做拓扑排序（确保 FORK 先于子进程 SAMPLE）+ COMM 合成（`comm_synth`）。
5. 从 ring buffer 读取 `RingSampleSlot`，通过 fingerprint 还原 callchain。
6. ktime 时间戳加上 `realtime_offset_ns` 转为 `CLOCK_REALTIME`。
7. 输出标准 `perf.data`，`perf report` / `perf script` 可直接解析。

### CLI 接口中装载路径选项

- `pmu convert` 和 `pmu ps` 均支持 `--input/-i` 显式指定 `.pmu`，或省略并通过 `--config/-c` 从 TOML 中解析（优先 `[pmu].output`，其次取 `[common].output_dir` 下最新 `pmu-*.pmu`）。
- `pmu convert` 中 `--from` 为必填参数；`--to` 省略时默认为 `--from + 60s`。过滤另可叠加 `--cpus "0,1,4-7"` 或 `--numa "0,1"`。
- `--from` / `--to` 的时间格式为 `YYYY-MM-DD HH:MM:SS[.mmm]`，**毫秒部分可选**（3 位，省略时按 `.000` 处理）。
- `pmu view --input <path>` 是只读的 `.pmu` TUI，不依赖运行中的 daemon。

### 时间切片（`pmu convert --from/--to`）

```bash
systop pmu convert --input /var/log/systop/pmu.pmu \
  --output slice.perf.data \
  --from "2024-01-15 10:00:00" \
  --to   "2024-01-15 10:05:00" \
  --cpus "0-15"
```

毫秒精度用于切分秒级以内的毛刺——例如只导出某个 200ms 的尖峰：

```bash
systop pmu convert --input /var/log/systop/pmu.pmu \
  --output spike.perf.data \
  --from "2024-01-15 10:00:00.250" \
  --to   "2024-01-15 10:00:00.450"
```

转换器先利用 chunk index region 跳过时间窗外的 chunk，再仅对窗内 chunk 做 slot 解析，避免扫描整个 ring。

> 时间精度仅 `pmu convert` 支持到毫秒；`replay --from/--to` 目前只接受秒级精度
> （`YYYY-MM-DD HH:MM:SS`），带毫秒会被拒绝。

---

## 配置参考

### TOML 配置 (`[pmu]` section)

```toml
[pmu]
enabled = true                      # 启用 PMU 采集
mode = "freq"                       # "freq" 或 "period"
freq = 99                           # 采样频率 Hz (99~9999), freq 模式
# period = 10000000                 # 固定事件计数间隔, period 模式 (10000000 ≈ 300Hz @ 3GHz)
event = "cycles"                    # cycles / instructions / cache-misses / branch-misses
# output = "/var/log/systop/pmu-xxx.pmu"   # 显式输出路径，省略则自动 pmu-<时间戳>.pmu

# Reader 拓扑（默认 percore）
ring_reader_threads = "percore"     # "percore" | "pernuma"

# 区域大小
ring_buffer_total_mb = 512          # 全 NUMA ring buffer 总大小 (MB)，per-NUMA = total / num_numa_nodes
callchain_dict_region_mb = 512      # 内嵌 callchain dict 数据区大小 (MB)
metadata_filename_ring_mb = 4       # 内嵌 metadata FILENAME ring 大小 (MB)，默认 4
mmap_events = true                  # 是否订阅 PERF_RECORD_MMAP task 事件
perf_ringbuf_kb = 64                # Per-CPU perf sample ring 大小 (KB)
chunk_size_kb = 16                  # Reader 每次 acquire_chunk 大小 (KB)

# DWARF 用户态回溯
live_dwarf_unwind = false
dwarf_stack_size = 8192             # 栈快照字节数 (512~65536)

# 排除项
exclude_idle = true
exclude_kernel = false
exclude_user = false
exclude_hv = false
exclude_guest = false
exclude_host = false
# target_cpus = "0-15"
# target_pids = [1234, 5678]

# Yield budget（0 = 禁用）
ring_yield_budget = 0
task_yield_budget = 0
dict_yield_budget = 0

# 容量上限（注意：这里 0 表示“回落到内置默认值”，不是“不限”）
mmap_pool_mb = 0                    # mmap 事件池上限 (MB)，0 = 内置默认 512 MB
                                    # 这是 .pmu 内的一个 region，计入磁盘占用
task_pid_generation_depth = 4       # 每个 PID/TID 保留的生命周期代数

# 队列容量（per-CPU 槽位数，最小 1）
task_queue_capacity_per_cpu = 128   # 任务事件交接队列（prepared / mmap aux 各一份）
dict_queue_capacity_per_cpu = 128   # callchain dict 写队列
```

### 采样模式对比

| 模式 | 配置 | 原理 | 优点 | 缺点 |
|------|------|------|------|------|
| **freq** | `mode = "freq"` | 内核 hrtimer 维持目标频率 | 采样率稳定 | 阻止 CPU 进入 nohz tickless |
| **period** | `mode = "period"` | 固定事件计数间隔触发 | 无 hrtimer 开销，CPU 可进入 nohz | 实际采样率随 CPU 频率变化 |

虚拟化全售卖场景推荐 `period` 模式。

### 支持的采样事件

| 事件名 | `perf_event_attr.config` | 说明 |
|--------|--------------------------|------|
| `cycles` / `cpu-cycles` | `PERF_COUNT_HW_CPU_CYCLES` | CPU 周期数（默认） |
| `instructions` | `PERF_COUNT_HW_INSTRUCTIONS` | 指令数 |
| `cache-misses` | `PERF_COUNT_HW_CACHE_MISSES` | 缓存未命中 |
| `branch-misses` | `PERF_COUNT_HW_BRANCH_MISSES` | 分支预测失败 |
| *(fallback)* | `PERF_COUNT_SW_CPU_CLOCK` | 软件 cpu-clock（虚拟机无 vPMU 时自动回退） |

---

## CLI 接口

```bash
# 启动 daemon（PMU 采集由 config.toml 中 [pmu].enabled 控制）
# 默认会复用 [common].output_dir 下最新的 pmu-*.pmu，跨重启接续历史。
systop daemon start -c /etc/systop/config.toml

# 强制丢弃历史并新建
systop daemon start -c /etc/systop/config.toml --clean

# 查看实时状态（读取 mmap'd header stats，零开销）
systop daemon status

# 离线浏览 .pmu（ratatui TUI，可逐页查看 dict 条目 / ring slot / header）
systop pmu view --input /var/log/systop/pmu-20260101-120000.pmu

# 转换 .pmu → perf.data（--from 必填；--to 缺省为 --from + 1 分钟）
systop pmu convert --input /var/log/systop/pmu-20260101-120000.pmu \
  --output perf.data \
  --from "2024-01-15 10:00:00"

# 时间切片导出（可叠加 --cpus / --numa）
systop pmu convert --input /var/log/systop/pmu-20260101-120000.pmu \
  --output slice.perf.data \
  --from "2024-01-15 10:00:00" --to "2024-01-15 10:05:00" \
  --cpus "0-15"

# 进程级热点 TUI
systop pmu ps --input /var/log/systop/pmu-20260101-120000.pmu \
  --from "2024-01-15 10:00:00" --to "2024-01-15 10:05:00"

# 用 perf 工具分析
perf report -i perf.data
perf script -i perf.data | stackcollapse-perf.pl | flamegraph.pl > flame.svg
```

### 文件复用 / `--clean` 语义

- **默认复用**：daemon 启动时 `startup::decide_startup_mode` 调 `reuse::find_latest_pmu_pair` 选择 `output_dir` 下 `mtime` 最新的 `pmu-*.pmu`。打开后用 header 中固化的 `sample_type` / `event_type` / `event_config` / `sample_freq` / `PMU_FLAG_PERIOD_MODE` / `ring_buffer_stride` / `num_numa_nodes` / `chunk_size_kb` 做 `check_reuse_compat` 校验。
- **运行期状态恢复**：每个 NUMA 的 `SharedNumaRingWriter` 从 `header.ring_head[numa]` 接续；`TaskEventIndex` 直接 mmap 复用其内嵌 region；callchain dict 调用 `reuse::scan_callchain_dict_for_reuse` 扫描整个 region 重建 `fp_index` 并重填 `CountingBloomFilter`，`callchain_dict_write_pos` 从 header 读出后做范围校验（越界则视为 corrupt 重置为 0）；metadata dict 通过扫描整个 region 重建 `SharedFilenameDict`（`MmapHashTable` 已移除，没有可复用的持久化索引）。所有 `stats_*` 累计字段在原值上继续累加；`creation_timestamp_ns` / `realtime_offset_ns` 保持不变。
- **失败硬退出**：兼容性校验失败、header 损坏、文件被截断 ⇒ 打印 `error` 日志（同时走 stderr）并以非零退出码终止 daemon。**不**自动新建、**不**删除/重命名旧文件。错误信息提示 `to start fresh, re-run with --clean; existing files are kept untouched at <path>`。
- **`--clean`**：先调用 `clean_output_dir`（删除 `systop-*.dat` / `pmu-*.pmu` / `systop.log` / `trigger.log*`，注意已无 `.dict` 文件），再创建一个新的 `pmu-<时间戳>.pmu`。
- **横幅标记**：启动横幅 PMU 段落新增 `file <path> [REUSED]` 或 `file <path> [NEW]`，便于运维快速判断本次会话是接续还是从零开始。

---

## 源码结构

```
src/daemon/pmu/
├── mod.rs                  # 模块入口 + Pmu DaemonComponent + StatusReporter
├── allocator.rs            # ExactDictFreeList / CircularDictAllocator / TaskEventRegion / *_MAGIC
├── config.rs               # PmuConfig / PmuTomlConfig / RingReaderMode / resolve_pmu_config
├── eventfd.rs              # EventFd / EpollWaker / WriterWaker（多通道线程唤醒）
├── intern.rs               # SharedFilenameDict（MMAP2 filename 单级 intern，无 template 层）
├── perf.rs                 # perf_event ABI: PerfEventAttr / StackSample / DwarfSampleData / 常量
├── reuse.rs                # find_latest_pmu_pair / check_reuse_compat / scan_callchain_dict_for_reuse
├── startup.rs              # decide_startup_mode / start_profiler / PmuStartupMode
├── status.rs               # daemon status 渲染（按 NUMA / 线程读取 mmap header stats）
├── task_event_index.rs     # TaskEventIndex / TaskRecord (64B) / Mmap2Slot FIFO ring
├── thread.rs               # spawn_on_cpus / ThreadHandle / NumaStack（mmap + mbind）
├── unwinder.rs             # DwarfUnwinder（gimli + ELF 缓存 + UnwindContext 复用）
├── util.rs                 # read_proc_maps / read_u32_le / parse_time_spec
├── ps/                     # `pmu ps` TUI 进程级热点分析
│   ├── mod.rs
│   ├── app.rs
│   ├── process.rs
│   └── ui.rs
├── view/                   # `pmu view` 离线浏览器
│   ├── mod.rs
│   ├── parser.rs           # 按页解析内嵌 dict 条目
│   ├── state.rs            # DictEntry / 视图状态
│   └── viewer.rs           # ratatui 渲染
├── convert/                # .pmu → perf.data 转换
│   ├── mod.rs              # 公开 API re-exports
│   ├── core.rs             # 顶层编排 + compact 展开 + 拓扑排序
│   ├── comm_synth.rs       # COMM 合成 + 内核 text range 发现
│   └── tests.rs            # 转换集成测试
└── core/                   # 核心数据面
    ├── mod.rs
    ├── profiler.rs         # PmuProfiler 入口 + MmapRingBuffer + TaskRing / TaskRingCpu
    ├── pipeline.rs         # NumaPipeline + DictWriteRequest + CachePadded
    ├── ring.rs             # Ring Reader 主循环：drain + 直写 ring + task ring 处理
    ├── callchain.rs        # Dict Writer 线程 + CallchainFingerprint
    ├── counting_bloom.rs   # CountingBloomFilter (u8 counter, supports decrement)
    ├── mmap2.rs            # MetadataDict + MetadataRefTracker
    ├── task.rs             # Systop Writer 线程 (pmu-task)
    └── pmu_file.rs         # PmuFileHeader (1024B) / RingSampleSlot (32B) / SharedNumaRingWriter / ChunkBitmap / EmbeddedDictReader
```
