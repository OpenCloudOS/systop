# systop Daemon 二进制数据格式

本文档描述 `systop daemon` 模式产生的 `.dat` 二进制数据文件的格式，以及如何使用 Python 解析这些文件。

## 文件概述

systop daemon 模式会周期性采集系统监控数据，将各模块的快照序列化后写入二进制文件。文件使用**滚动存储**机制，达到大小上限后自动轮转。

- **默认路径**：`/var/log/systop/systop-<index>.dat`
- **默认大小上限**：100 MB
- **默认最大文件数**：10
- **序列化格式**：Rust [bincode](https://docs.rs/bincode/1.3/bincode/) v1.3（Little-Endian，变长整数编码）

## 文件布局

```
┌──────────────────────────────────────────────────┐
│ File Header (32 bytes, fixed)                    │
├──────────────────────────────────────────────────┤
│ Record 0                                         │
│   Record Header (13 bytes)                       │
│   Data Payload  (variable length)                │
├──────────────────────────────────────────────────┤
│ Record 1                                         │
│   Record Header (13 bytes)                       │
│   Data Payload  (variable length)                │
├──────────────────────────────────────────────────┤
│ Record 2 ...                                     │
├──────────────────────────────────────────────────┤
│ ...                                              │
└──────────────────────────────────────────────────┘
```

## File Header（32 字节）

文件头固定 32 字节，使用 `#[repr(C, packed)]` 布局（无对齐填充）。

| 偏移 | 字段 | 类型 | 大小 | 说明 |
|------|------|------|------|------|
| 0 | `magic` | `[u8; 4]` | 4 | 魔数，固定为 `b"STRC"` (0x53, 0x54, 0x52, 0x43) |
| 4 | `version` | `u16` | 2 | 格式版本号，当前为 `1`，Little-Endian |
| 6 | `flags` | `u16` | 2 | 预留标志位，当前为 `0` |
| 8 | `start_timestamp` | `u64` | 8 | 文件创建时间，Unix 毫秒时间戳，Little-Endian |
| 16 | `tick` | `u32` | 4 | 采集间隔（毫秒），如 `1000` 表示每秒采集一次 |
| 20 | `module_mask` | `u32` | 4 | 启用模块的位掩码（见下方模块 ID 表）|
| 24 | `reserved` | `[u8; 8]` | 8 | 预留字段，填充 `0` |

**模块位掩码**：`module_mask` 的第 N 位为 1 表示 ModuleId=N 的模块已启用。

## Record Header（13 字节）

每条记录前固定 13 字节头部，同样使用 `#[repr(C, packed)]` 布局。

| 偏移 | 字段 | 类型 | 大小 | 说明 |
|------|------|------|------|------|
| 0 | `timestamp` | `u64` | 8 | 记录时间戳，Unix 毫秒，Little-Endian |
| 8 | `module_id` | `u8` | 1 | 模块标识符（见下方模块 ID 表）|
| 9 | `data_len` | `u32` | 4 | 数据载荷长度（字节数），Little-Endian |

紧跟 Record Header 之后是 `data_len` 字节的数据载荷（Data Payload）。

## 模块 ID 表

| ModuleId | 值 | 名称 | 说明 |
|----------|-----|------|------|
| Cpu | 0 | `cpu` | CPU 使用率（各核心） |
| Vmm | 1 | `vmm` | 虚拟机监控（KVM/QEMU）|
| Process | 2 | `process` | 进程级 CPU/内存/IO 统计 |
| Irq | 3 | `irq` | 中断统计 |
| Msr | 4 | `msr` | CPU 性能计数器（PMC）|
| Net | 5 | `net` | 网络接口和协议统计 |
| Io | 6 | `io` | 块设备 IO 统计 |
| Memory | 7 | `mem` | 内存/NUMA 统计 |
| Home | 8 | `home` | 首页聚合数据 |
| Numa | 9 | `numa` | NUMA 拓扑与带宽统计 |

## Data Payload 格式

每条记录的 Data Payload 是对应模块调用 `bincode::serialize()` 序列化后的二进制数据。

### bincode v1.3 编码规则

systop 使用 **bincode 1.3** 的默认配置（`bincode::serialize` / `bincode::deserialize`），其编码规则为：

| 类型 | 编码方式 |
|------|---------|
| `u8` / `i8` | 1 字节 |
| `u16` / `i16` | 2 字节 Little-Endian |
| `u32` / `i32` / `f32` | 4 字节 Little-Endian |
| `u64` / `i64` / `f64` | 8 字节 Little-Endian |
| `usize` | 8 字节 Little-Endian（64 位平台）|
| `bool` | 1 字节（0x00 = false, 0x01 = true）|
| `String` / `Vec<T>` | 8 字节长度前缀（u64 LE）+ 元素数据 |
| `Option<T>` | 1 字节标签（0x00 = None, 0x01 = Some）+ T 的数据 |
| `HashMap<K, V>` | 8 字节条目数（u64 LE）+ 每个条目 (K, V) |
| `(A, B, ...)` | 按顺序依次编码各字段 |
| struct（derive Serialize）| 按字段声明顺序依次编码 |
| enum（derive Serialize）| 4 字节变体索引（u32 LE）+ 变体数据 |

### 各模块 Payload 结构

#### ModuleId::Cpu (0) — CPU 使用率

序列化类型：`Vec<CpuUsage>`

```
CpuUsage {
    cpu_id: usize,           // CPU 核心编号
    total: f64,              // 总使用率 %
    user: f64,               // 用户态 %
    nice: f64,               // nice %
    system: f64,             // 内核态 %
    irq: f64,                // 硬中断 %
    softirq: f64,            // 软中断 %
    iowait: f64,             // IO 等待 %
    steal: f64,              // steal %
    guest: f64,              // guest %
    guest_nice: f64,         // guest nice %
    idle: f64,               // 空闲 %
    freq_mhz: f64,           // 当前频率 (MHz)
    max_freq_mhz: f64,       // 最大频率 (MHz)
    topology: Option<CpuTopologyInfo>,  // 拓扑信息
}

CpuTopologyInfo {
    socket_id: usize,        // Socket 编号
    core_id: usize,          // Core 编号
    numa_node: usize,        // NUMA 节点编号
    online: bool,            // 是否在线
}
```

#### ModuleId::Vmm (1) — 虚拟机监控

当前序列化类型：`VmmPayloadV2`，前面带 1 字节 tag `0x5A`。历史文件可能是
旧布局（见文末「格式演进」），解码时按 tag 判断，无 tag 则回退旧布局。

布局：`[0x5A] + bincode(VmmPayloadV2)`

```
VmmPayloadV2 {
    vm_stats: Vec<VmStats>,                        // 见下方
    names: Vec<String>,                            // debug 文件名表，全 VM 共享
    files: Vec<(Pid, Vec<(u32, u64, u64, f64)>)>,  // 每 VM：(名字索引, 当前值, 增量, 速率)
}
```

`files` 通过索引引用 `names`，因此 debug 文件名不再逐 VM、逐 tick 重复存
储——KVM 每个 VM 约有 102 个 debug 文件，旧布局每 tick 每个 VM 都要重复
一遍这些文件名。

```
VmStats {
    pid: u32,                               // QEMU 进程 PID
    uuid: String,                           // VM UUID
    name: String,                           // VM 名称
    vcpu_count: usize,                      // vCPU 数量
    user_cpu: f32,                          // 用户态 CPU %
    kernel_cpu: f32,                        // 内核态 CPU %
    vcpu_usage: f32,                        // vCPU 线程利用率 %（utime + stime）
    vcpu_guest_usage: f32,                  // vCPU 线程在 guest 内的时间 %（gtime）
    memory_bytes: u64,                      // 分配内存
    rss_kb: u64,                            // RSS 内存
    hugepage_total_kb: u64,                 // 大页总量
    hugetlb_kb: u64,                        // HugeTLB 使用量
    exit_stats_delta: HashMap<String, u64>, // KVM 退出统计增量
    exit_rate: f64,                         // 退出速率 (exits/s)
    vcpu_threads: Vec<VcpuThread>,          // vCPU 线程信息
    other_threads: Vec<VcpuThread>,         // 非 vCPU 线程（主线程/iothread/worker 等）
    exit_reasons: Vec<ExitReasonStat>,      // BPF 退出原因分解（tracer 不可用时为空）
}

pub struct ExitReasonStat {                 // tracepoint/kvm/kvm_exit 统计
    name: String,                           // 退出原因，如 IRQ / SYS64 / WFx
    delta: u64,                             // 本周期内的退出次数
    rate: f64,                              // 每秒退出次数
}

VcpuThread {
    tid: u32,                // 线程 TID
    name: String,            // 线程名
    cpu_affinity: String,    // CPU 亲和性（Cpus_allowed_list，如 "0-7"）
    cpu_usage: f32,          // CPU 使用率 %（utime + stime）
    guest_usage: f32,        // guest 内运行时间 %（gtime）
    is_vcpu: bool,           // 是否 vCPU 线程
}
```

#### ModuleId::Process (2) — 进程统计

序列化类型：`DaemonProcessSnapshot`

```
DaemonProcessSnapshot {
    processes: Vec<DaemonProcessInfo>,  // 进程列表
    total_count: u32,                   // 总进程数
    running_count: u32,                 // 运行中进程数
}

DaemonProcessInfo {
    pid: u32,              // 进程 PID
    uid: u32,              // 用户 ID
    cpu_utime_ticks: u64,  // 用户态 CPU ticks
    cpu_stime_ticks: u64,  // 内核态 CPU ticks
    guest_time_ticks: u64, // Guest CPU ticks
    rss_pages: u64,        // RSS 内存 (页)
    vsize_bytes: u64,      // 虚拟内存 (字节)
    io_read_bytes: u64,    // IO 读取字节
    io_write_bytes: u64,   // IO 写入字节
    state: u8,             // 进程状态 (char as u8)
    nice: i32,             // nice 值
    threads: u32,          // 线程数
    processor: u32,        // 最近运行的 CPU
    starttime: u64,        // 进程启动时间
    comm: String,          // 命令名
    cpu_pct: f64,          // 总 CPU% (预计算)
    cpu_user_pct: f64,     // 用户态 CPU% (预计算)
    cpu_sys_pct: f64,      // 内核态 CPU% (预计算)
    cpu_guest_pct: f64,    // Guest CPU% (预计算)
    mem_pct: f64,          // 内存使用百分比 (预计算)
    user: String,          // 用户名
}
```

#### ModuleId::Irq (3) — 中断统计

当前序列化类型：`IrqPayloadV3`，前面带 1 字节 tag `0xA5`。历史文件可能是
旧布局（见文末「格式演进」），解码时按 tag 判断，无 tag 则回退旧布局。

布局：`[0xA5] + bincode(IrqPayloadV3)`

```
IrqPayloadV3 {
    n_cpu: u32,                          // 每个稀疏向量的逻辑长度（CPU 数）
    names: Vec<String>,                  // 中断名表，按索引引用
    entries: Vec<IrqEntryV3>,
    deltas: Vec<(u32, u64)>,             // (名字索引, 总增量)，保持显示顺序
    affinity: Vec<(u32, String)>,        // (名字索引, affinity_mask)
    effective_affinity: Vec<(u32, String)>,
    soft_names: Vec<String>,             // SoftIRQ 名表，按索引引用
    soft_entries: Vec<SoftIrqEntryV3>,
    soft_deltas: Vec<(u32, u64)>,
}

IrqEntryV3 {
    name_idx: u32,    // 索引到 names
    counts: Vec<u8>,  // 稀疏编码的 per-CPU 累计计数
    deltas: Vec<u8>,  // 稀疏编码的 per-CPU 增量
}

SoftIrqEntryV3 {
    name_idx: u32,    // 索引到 soft_names
    counts: Vec<u8>,
    deltas: Vec<u8>,
}
```

**稀疏向量编码**（`src/daemon/module/encoding.rs`）：

```
count:varint, 然后 count 组 (index:varint, value:varint)
```

只保存非零槽位，varint 为 LEB128。这是 IRQ 体积的关键：中断通常绑定少数
几个 CPU，768 核机器上绝大多数槽位是 0，而旧布局用定长 `Vec<u64>` 存满
768 个槽（每向量约 6 KB）。实测同一段 35 秒录制从 97,603,389 字节降到
942,964 字节（约 103 倍）。

编码是自包含的（不依赖上一 tick），因此 replay 仍可任意跳转 tick。

#### ModuleId::Msr (4) — CPU 性能计数器

序列化类型：`(metrics, summary, cpu_info, source)`

4 元组，包含 MSR/PMC 性能计数器的度量数据、摘要、CPU 信息和数据来源。

#### ModuleId::Net (5) — 网络统计

序列化类型：`(interfaces, tcp_stats, udp_stats, ip_stats, sock_stats, tcp_ext_stats, rx_bps, tx_bps, rx_pps, tx_pps)`

10 元组，前 6 个为各统计结构体列表，后 4 个为 `f64` 类型的全局速率。

#### ModuleId::Io (6) — IO 统计

序列化类型：`(Vec<DeviceStats>, Vec<ProcessIo>, f64, f64, f64, f64)`

6 元组各字段含义：
1. 设备统计列表
2. 进程 IO 列表
3. 总读 IOPS
4. 总写 IOPS
5. 总读速率 (bytes/s)
6. 总写速率 (bytes/s)

#### ModuleId::Memory (7) — 内存统计

序列化类型：`(Vec<NumaNodeMemory>, GlobalHugepages, VmstatInfo, u64)`

元组各字段含义：
1. NUMA 节点内存信息列表
2. 全局大页统计（HugePages_Total/Free/Rsvd/Surp、AnonHugePages 等）
3. /proc/vmstat 页错误与回收统计（pgfault/pgmajfault delta、swap、THP、compaction 等）
4. 总内存大小 (KB)

#### ModuleId::Numa (9) — NUMA 统计

序列化类型：`NumaSnapshot` 结构体

```
NumaSnapshot {
    topology: NumaTopology,              // NUMA 拓扑
    node_mem: Vec<NodeMemInfo>,          // 各节点内存信息
    node_rates: Vec<NodeNumaRate>,       // 各节点访问速率
    node_hugepages: Vec<Vec<NodeHugepages>>,  // 各节点大页信息
    proc_numa: Vec<ProcessNumaInfo>,     // 进程 NUMA 分布
    summary: NumaSummary,                // NUMA 摘要
    bw_source: BandwidthSource,          // 带宽数据来源
}
```

## Python 解析示例

以下 Python 脚本可以解析 `.dat` 文件的 File Header 和 Record Header，提取每条记录的元信息。由于 Data Payload 使用 Rust bincode 格式序列化，完整反序列化需要了解对应的 Rust 结构体布局。

### 使用方法

```bash
# 基础解析：查看文件头 + 记录概览
python3 doc/parse_systop.py /var/log/systop/systop-0.dat

# 解码 CPU 模块数据
python3 doc/parse_systop.py /var/log/systop/systop-0.dat --dump-cpu

# 解码 VMM 模块数据
python3 doc/parse_systop.py /var/log/systop/systop-0.dat --dump-vmm

# 同时解码多个模块
python3 doc/parse_systop.py /var/log/systop/systop-0.dat --dump-cpu --dump-vmm
```

### 示例输出

```
File: /var/log/systop/systop-0.dat
Size: 52,428,800 bytes

=== File Header ===
  magic: STRC
  version: 1
  flags: 0
  start_timestamp: 1705312800000
  start_time: 2024-01-15 10:00:00.000
  tick: 1000
  module_mask: 0x000001ff
  enabled_modules: ['cpu', 'memory', 'irq', 'net', 'io', 'vmm', 'msr', 'home', 'numa']

=== Records ===
  #    1  2024-01-15 10:00:01.023  module=cpu       data_len=   14576
  #    2  2024-01-15 10:00:01.025  module=memory    data_len=    3842
  #    3  2024-01-15 10:00:01.026  module=irq       data_len=   12304
  ...

=== Summary ===
  Total records: 43,200
  Time range: 2024-01-15 10:00:01.023 → 2024-01-15 22:00:00.998
  Duration: 43200.0s

  Per-module breakdown:
    cpu       :   5400 records,   78,710,400 bytes total,   14,576 bytes/record avg
    io        :   5400 records,    5,832,000 bytes total,    1,080 bytes/record avg
    irq       :   5400 records,   66,441,600 bytes total,   12,304 bytes/record avg
    memory    :   5400 records,   20,746,800 bytes total,    3,842 bytes/record avg
    ...
```

## 块压缩格式（version=2）

`FileHeader.version == 2` 的文件不再是裸记录流，而是压缩块的序列：

```text
[FileHeader 32B][BlockHeader 32B][lz4 数据][BlockHeader 32B][lz4 数据]...
```

### BlockHeader（32 字节，不压缩）

| 字段 | 类型 | 说明 |
|---|---|---|
| magic | [u8; 4] | `SBLK`（lz4 压缩）或 `SRAW`（原文存储，压缩无收益时） |
| uncompressed_len | u32 | 解压后字节数 |
| compressed_len | u32 | 磁盘上的字节数 |
| record_count | u32 | 块内记录数 |
| first_ts | u64 | 块内首条记录时间戳（unix millis） |
| last_ts | u64 | 块内末条记录时间戳（unix millis） |

块内 payload 解压后就是标准的记录流（`[RecordHeader 13B][data]` 的连
续拼接），因此模块层 payload 的解析逻辑完全不变。

### 关键规则

- **块边界与文件边界对齐**：轮转前先补齐当前块，块绝不跨文件。
- **建索引时逐块解压**：replay 打开文件时按块解压并提取记录头，时
  间戳与模块 ID 都进入索引，后续 tick 扫描不再触碰文件。lz4 解压
  （数 GB/s）比旧的逐记录 seek 更快。
- **顺序回放缓存单块**：`next_record()` 只持有当前解压块（默认
  1MB）；顺序播放每块恰好解压一次，跳转只解压目标块。
- **崩溃窗口**：未落盘的块（至多一个块，默认 1MB）在进程崩溃时丢
  失。每块写完即 flush，文件始终可读到最近一个完整块；截断的尾部块
  会被跳过，之前的记录仍然可读。

### 线程模型与背压

录制拆成两个线程：采集线程只做采集与序列化，把快照投进有界队列；
后台线程负责组块、压缩、落盘与轮转。**队列满时丢弃最旧快照并计数**
——保采集周期稳定优先于数据完整，丢弃数通过日志和 `daemon status`
暴露，采集线程永不阻塞。

### 配置

```toml
[module]
compress = true        # false 时写回 version=1 的裸记录流
block_size_kb = 1024   # 未压缩字节阈值，达到即成块（clamp 16..65536）
queue_capacity = 256   # 队列容量，超出丢弃最旧（clamp 8..65536）
```

配置项均为可选，老配置文件无需改动即可获得压缩（默认开启）。

## 格式演进与兼容

文件层由 `FileHeader.version` 区分布局：

| 文件版本 | 布局 | 写入条件 |
|---|---|---|
| 1 | 裸记录流 | 旧版本；或 `[module] compress = false` |
| 2 | lz4 分块压缩（见上文） | 默认（`compress = true`） |

模块层 payload 没有统一的自描述头部，因此新布局在 payload 首字节加 tag 以
便区分：

| 模块 | 当前 tag | 无 tag 时的回退顺序 |
|---|---|---|
| Vmm (1) | `0x5A` — `VmmPayloadV2` | `(Vec<VmStats>, HashMap<Pid, Vec<DebugFileInfo>>)` → `Vec<VmStats>` |
| Irq (3) | `0xA5` — `IrqPayloadV3` | 8 元组（含 `irq_data` / `softirq_data`）→ 4 元组（不含） |

要点：

- **新文件旧版本读不了**：旧版二进制遇到带 tag 的 payload 会解析失败，该
  模块的回放数据为空，但不会崩溃，其余模块不受影响。
- **旧文件新版本能读**：tag 缺失时按上表顺序回退，旧录制仍可回放（只是
  4 元组那种最老的记录没有 per-CPU 明细，详情页会缺少中断明细）。
- 稀疏编码自包含，不依赖跨 tick 状态，所以跳转任意 tick 都能独立解码。

## 扩展其他模块的 Payload 解码

如果你需要解码其他模块的 Payload，可以扩展 `BincodeReader` 类。关键步骤：

1. **查看对应模块的 `snapshot()` 实现**，了解序列化的 Rust 类型
2. **查看数据结构定义**（通常在 `src/<module>/collector.rs` 中），了解字段类型和顺序
3. **使用 `BincodeReader` 按字段顺序依次读取**

### 常见模式

```python
# 读取 enum（bincode v1.3 用 u32 变体索引）
def read_enum_variant(r: BincodeReader) -> int:
    return r.read_u32()

# 读取嵌套结构体 — 按字段顺序读取
def read_my_struct(r: BincodeReader) -> dict:
    return {
        "field_a": r.read_u64(),
        "field_b": r.read_string(),
        "field_c": r.read_f64(),
    }

# 读取 Vec<MyStruct>
items = r.read_vec(lambda: read_my_struct(r))
```

## 注意事项

1. **字节序**：所有多字节整数均为 Little-Endian
2. **对齐**：File Header 和 Record Header 使用 `#[repr(C, packed)]`，**无对齐填充**
3. **bincode 版本**：当前使用 bincode 1.3，其 `String`/`Vec` 长度前缀为 **u64**（8 字节）。bincode 2.x 使用不同的编码，不兼容
4. **前向兼容**：如果 `version` 字段增加，Payload 结构可能变化。建议解析时检查版本号
5. **文件轮转**：每个 `.dat` 文件独立，有完整的 File Header。读取时按文件名排序即可重建时间线
6. **时间戳**：所有时间戳均为 Unix 毫秒数（UTC epoch），显示时转换为系统本地时区
7. **同一 tick 的记录**：同一个采集周期内，各模块的记录时间戳非常接近（通常差距 < 10ms），player 会将它们归为同一 tick
