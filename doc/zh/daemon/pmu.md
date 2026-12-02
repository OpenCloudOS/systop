# PMU 热点采样与分析

[English](../../en/daemon/pmu.md)

PMU 子系统通过 `perf_event_open` 采集调用栈，写入单一 `.pmu`，再按时间/CPU/NUMA 导出为 `perf.data`、进程热点视图或交互式火焰图。它独立于模块 scheduler，不需要先生成 `perf.data` 才能保存现场。

## 线程与数据流

```text
per-CPU sample ring + task ring
        │
        ▼
Ring Reader (percore 或 pernuma)
  ├─ SAMPLE → fingerprint → SharedNumaRingWriter → per-NUMA ring
  ├─ Bloom miss → bounded dict queue → Dict Writer → callchain region
  ├─ FORK / EXIT / COMM → TaskEventIndex（Reader 内更新）
  └─ MMAP / LOST → bounded prepared/aux queues → Systop Writer
                         → MmapSlot FIFO + metadata filename ring
```

- `percore` 每个目标 CPU 一个 Reader；`pernuma` 每个 NUMA 节点一个 Reader，减少高核数机器线程数。
- Reader 直接写本 NUMA 的共享 mmap ring。`ChunkBitmap` 分配互不重叠的 chunk，填满后发布 `ring_head`。
- FORK/EXIT/COMM 不跨线程排队；MMAP 需要 intern 文件名，LOST 需要汇总，因此走有界冷路径队列。
- sample fd 的唤醒使用内核默认约半 ring 字节水位，task ring 使用 8 KiB watermark；没有可配置的 `wakeup_events = N` 语义。

配置字段和默认值见[配置参考](config.md#pmu)。

## 调用栈字典

Reader 对原始 IP 序列计算 fingerprint，热路径只探测共享 `CountingBloomFilter`。未命中时，Dict Writer 将 `[magic | nr | fingerprint | ips...]` 写入内嵌环形区域并 increment Bloom；覆盖旧条目时 decrement 对应计数。

当前 **没有 Dict Writer 私有 `fp_index: HashMap<fp, offset>`**。Bloom 是写入端唯一去重索引，`stats_callchain_dict_active_count` 表示活跃条目 gauge，不是 `fp_index.len()`。环形覆盖通过计数递减避免 Bloom 无限饱和，饱和计数无法递减时会留下统计信号。

Bloom false positive 可能让某条新栈未写入，对应旧样本不能靠之后重启“补回”。重启扫描只能重建 Bloom、写游标和 live entry 数，后续相同栈有机会重新写入。离线 convert 会扫描内嵌 callchain region，为窗口内所需 fingerprint 建反查表，不读取 Writer 私有状态。

metadata filename region 是**有界环**，尾部不足会回绕覆盖旧内容；没有持久化 hash region 或 template 层。Reader 通过 fingerprint 检查条目是否仍有效。

## `.pmu` 格式

| 项 | 当前约定 |
|---|---|
| magic | `SYSTOPMU` |
| 当前格式 | **v20** |
| 可离线读取 | v19 / v20 |
| 可续写 / reuse | v20；v19 只读 |
| Header | 固定 1024 字节，尾部保留区当前 144 字节 |
| 主要区域 | chunk index、per-NUMA rings、任务代际/MMAP FIFO、callchain dict、metadata filename ring |

Header 保存事件、采样方式、ring 几何、`realtime_offset_ns`、创建时间、各区域 offset/size、写游标和统计。当前没有 `metadata_dict_hash_offset/size/capacity` 字段，并含 v20 timeline 配对字段。扩展格式时必须同时更新 `PmuFileHeader`、reader、writer、reuse 和兼容性测试。

每个样本 ring slot 为 32 字节：

| 偏移 | 字段 | 说明 |
|---|---|---|
| 0 | `time: u64` | CLOCK_MONOTONIC 纳秒 |
| 8 | `fingerprint: u64` | 0 表示无调用栈 |
| 16 / 20 | `pid` / `tid: u32` | 任务身份 |
| 24 | `cpu: u32` | CPU |
| 28 | `callchain_len: u16` | 包含 context marker 的栈条目数 |
| 30 | 扩展/保留字段 | 由具体记录类型解释，不应强制写成 0 |

采样 IP 不单独占 slot 字段，而是调用栈中**第一个非 `PERF_CONTEXT_*` 标记的帧**。第一个原始条目可能是 context marker。

时间转换使用 `sample_time + realtime_offset_ns` 得到墙钟时间。chunk index 记录时间范围，使 convert 可跳过窗口外 chunk。

## 状态、丢失与复用

`daemon status` 读取 mmap header 和状态文件。重点检查：

- `stats_samples_per_numa`、sample ring 的 `stats_dropped`；
- task ring 读取和 `stats_task_events_lost`；
- 字典命中/插入、回绕、覆盖、过大条目和活跃条目；
- 三类线程最近调度时间与 wake 计数。

默认复用最新兼容 PMU：ring 游标、任务区域、字典区域和文件名环继续使用。复用校验还包括格式版本、两个字典区大小、MMAP 池和 PID 记录容量等，不只是采样事件和 ring 大小。

复用时重建 Bloom 和文件名内存索引，恢复持久游标与 gauge，但大量 per-session 计数器/时间戳会清零；不要写成所有 `stats_*` 都跨重启继续累加。不兼容或损坏会拒绝启动且不删除旧文件。`--clean` 会删除受管录制和 timeline 历史后才新建，详见[配置生命周期](config.md#快速检查与启动)。

## 硬件回退与 DWARF

硬件 cycles/instructions 等事件不可用时，daemon 可回退到软件 `cpu-clock`；这只属于 PMU 采样子系统，**MSR 实时模块没有同样回退**。

`live_dwarf_unwind = true` 时，perf 还收集用户寄存器和栈快照，Reader 用 gimli/blazesym 展开用户栈，并与内核 FP 栈合并。失败时回退到已有 FP 栈，不伪造缺失帧。

- 栈快照大小由 `dwarf_stack_size` 控制，512–65536 字节；
- ELF `.eh_frame` 缓存键是 `PathBuf`，LRU 上限 1024；
- 进程映射缓存无法自动证明所有运行时映射都最新；
- 该功能有额外 CPU/内存成本，并忽略 `arena_max_mb` 硬上限。

## 导出与分析

```bash
# 离线查看 header、ring 和字典
systop pmu view --input /var/log/systop/pmu-20260101-120000.pmu

# 导出 60 秒；convert 支持 -i/--input
systop pmu convert -i /var/log/systop/pmu-20260101-120000.pmu \
  --from '2026-01-01 12:00:00' -o perf.data

# 严格时间窗 + CPU/NUMA 过滤
systop pmu convert -i /var/log/systop/pmu-20260101-120000.pmu \
  --from '2026-01-01 12:00:00.250' --to '2026-01-01 12:00:00.450' \
  --cpus 0-15 -o spike.data

# 进程热点；ps 的输入只有 --input 长参数
systop pmu ps --input /var/log/systop/pmu-20260101-120000.pmu \
  --from '2026-01-01 12:00:00'
```

省略输入并用 `--config` 时，优先 `[pmu].output`，否则取输出目录最新 `pmu-*.pmu`。`convert` 的 `--from` 必填，`--to` 默认向后 60 秒，支持三位毫秒。`replay` 只接受秒级时间。

转换器扫描所需调用栈和 filename 字典，按任务代际重建身份，处理 FORK/COMM/MMAP 顺序，再输出 `perf.data`。分析机需要 Linux `perf` 和原路径上的 ELF/共享库；没有 BUILD_ID 记录，移走 ELF 后不能靠 build-id 缓存补回。

扩展火焰图完整命令见[使用指南](../usage.md#pmu-导出与扩展火焰图)，事件与符号边界见[perf 文档](perf.md)。

## 开销与验证

`freq` 模式由内核 hrtimer 维持频率，可能影响 tickless；`period` 按事件计数触发，实际频率随负载和 CPU 频率变化。长期部署通常优先 period，但仍需实测。

`ring_yield_budget`、`task_yield_budget`、`dict_yield_budget` 默认 0；大于 0 时按处理条数主动 yield。它们不是硬时间 SLA。验证应包含 daemon 自身 CPU/RSS、样本丢失、业务吞吐和长尾，不能只测 Reader 单次循环。

实现入口为 `src/daemon/pmu/core/`（采集与格式）、`convert/`（perf.data）、`flame/`（SVG）、`ps/` 和 `view/`（TUI）。仓库测试可用 `cargo test --lib daemon::pmu` 作为起点；合成 fixture 不等同于真实 PMU 或 vPMU 验收。
