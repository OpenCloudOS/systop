## 完整的 perf_event_type 列表

### 进程/线程生命周期事件

| 类型 | 值 | 触发时机 | attr 标志位 | 说明 |
|------|---|----------|------------|------|
| `PERF_RECORD_MMAP` | 1 | exec 时的初始映射 | `attr.mmap = 1` | 只包含可执行映射（`PROT_EXEC`），旧格式 |
| `PERF_RECORD_FORK` | 7 | `fork()`/`clone()` | `attr.task = 1` | 包含 parent pid/tid 和 child pid/tid |
| `PERF_RECORD_EXIT` | 4 | 进程/线程退出 | `attr.task = 1` | 包含 pid/tid 和退出时间 |
| `PERF_RECORD_COMM` | 3 | `exec()` 或 `prctl(PR_SET_NAME)` | `attr.comm = 1` | 进程名变更，包含新的 comm 字符串 |
| `PERF_RECORD_MMAP2` | 10 | 所有 `mmap()` 调用 | `attr.mmap2 = 1` | MMAP 的增强版，额外包含 maj/min/ino/prot/flags |
| `PERF_RECORD_NAMESPACES` | 16 | namespace 变化 | `attr.namespaces = 1` | 包含 cgroup/pid/user 等 namespace 信息 |
| `PERF_RECORD_CGROUP` | 19 | cgroup 创建 | `attr.cgroup = 1` | 包含 cgroup id 和路径（5.7+） |

### 采样与计数事件

| 类型 | 值 | 触发时机 | 说明 |
|------|---|----------|------|
| `PERF_RECORD_SAMPLE` | 9 | 采样周期到达 | sample ring 侧唯一处理的类型，包含 IP/TID/TIME/CALLCHAIN 等；task ring 侧另处理 FORK/EXIT/COMM/MMAP/MMAP2/LOST |
| `PERF_RECORD_READ` | 8 | 计数器读取 | 用于 `read_format` 组计数器的批量读取 |
| `PERF_RECORD_THROTTLE` | 5 | 采样被内核限流 | 采样频率过高时内核自动降频 |
| `PERF_RECORD_UNTHROTTLE` | 6 | 限流解除 | 恢复正常采样频率 |
| `PERF_RECORD_LOST` | 2 | ring buffer 溢出丢数据 | **非常重要**——告诉你丢了多少事件 |
| `PERF_RECORD_LOST_SAMPLES` | 13 | BPF 过滤丢弃 | 被 BPF 程序丢弃的采样数 |

### 高级/特殊事件

| 类型 | 值 | 触发时机 | 说明 |
|------|---|----------|------|
| `PERF_RECORD_AUX` | 11 | AUX buffer 数据就绪 | 用于 Intel PT / ARM CoreSight 等硬件 trace |
| `PERF_RECORD_ITRACE_START` | 12 | 指令 trace 开始 | 配合 Intel PT 使用 |
| `PERF_RECORD_SWITCH` | 14 | 上下文切换 | `attr.context_switch = 1`，包含切入/切出标志 |
| `PERF_RECORD_SWITCH_CPU_WIDE` | 15 | 上下文切换（CPU 维度） | 比 SWITCH 多包含切换对端的 pid/tid |
| `PERF_RECORD_KSYMBOL` | 17 | 内核动态符号注册/注销 | BPF JIT、kprobe 等动态代码的符号信息（5.0+） |
| `PERF_RECORD_BPF_EVENT` | 18 | BPF 程序加载/卸载 | 包含 BPF 程序 ID 和类型（5.0+） |
| `PERF_RECORD_TEXT_POKE` | 20 | 内核代码热补丁 | `ftrace`/`kprobe` 修改内核代码时触发（5.8+） |
| `PERF_RECORD_AUX_OUTPUT_HW_ID` | 21 | AUX 硬件 ID | 关联 AUX trace 数据与具体硬件 PMU（5.14+） |

### 用户空间自定义事件

| 类型 | 值 | 说明 |
|------|---|------|
| `PERF_RECORD_USER_TYPE_START` | 64 | 用户自定义事件类型的起始值 |

这是 `perf inject` 等工具注入自定义记录的保留范围。

## 对 systop 有实际价值的事件

从 systop 的使用场景出发，以下几个事件最值得关注：

### 🔴 必须关注

- **`PERF_RECORD_LOST`** — 直接反映数据丢失：ring buffer 溢出时若不知道丢了多少采样，统计结果就不可信。**已实现**：task ring 侧的 LOST 被打包成 `PreparedTaskEvent::Lost`，由 Systop Writer 累加进 header 的 `stats_task_events_lost`，`daemon status` 可读。

### 🟡 有价值

- **`PERF_RECORD_MMAP2`** — 前面讨论过的，用于跟踪运行时 maps 变化
- **`PERF_RECORD_SWITCH_CPU_WIDE`** — 如果 systop 想做 off-CPU 分析（进程在等什么），这个事件能告诉你每次上下文切换的对端是谁
- **`PERF_RECORD_KSYMBOL`** — 如果要解析 BPF JIT 代码的符号，需要这个事件

### 🟢 锦上添花

- **`PERF_RECORD_CGROUP`** — 容器场景下，能自动关联采样到 cgroup/容器
- **`PERF_RECORD_NAMESPACES`** — 容器内进程的 namespace 信息
- **`PERF_RECORD_THROTTLE/UNTHROTTLE`** — 知道内核是否在限制你的采样频率

### 事件启用关系图

```mermaid
graph TD
    A[perf_event_attr] --> |mmap=1| B[PERF_RECORD_MMAP]
    A --> |mmap2=1| C[PERF_RECORD_MMAP2]
    A --> |task=1| D[PERF_RECORD_FORK]
    A --> |task=1| E[PERF_RECORD_EXIT]
    A --> |comm=1| F[PERF_RECORD_COMM]
    A --> |context_switch=1| G[PERF_RECORD_SWITCH]
    A --> |namespaces=1| H[PERF_RECORD_NAMESPACES]
    A --> |cgroup=1| I[PERF_RECORD_CGROUP]
    A --> |ksymbol=1| J[PERF_RECORD_KSYMBOL]
    A --> |bpf_event=1| K[PERF_RECORD_BPF_EVENT]
    A --> |text_poke=1| L[PERF_RECORD_TEXT_POKE]
    
    M[自动产生<br>无需设置] --> N[PERF_RECORD_SAMPLE]
    M --> O[PERF_RECORD_LOST]
    M --> P[PERF_RECORD_THROTTLE]
    M --> Q[PERF_RECORD_UNTHROTTLE]
    
    style O fill:#ff6666,stroke:#333
    style N fill:#66ff66,stroke:#333
```

注意 `PERF_RECORD_LOST`、`THROTTLE`、`UNTHROTTLE` 是**自动产生的**，不需要设置任何标志位——只要 ring buffer 溢出或采样被限流就会出现。

task ring 中的 LOST 现在会被统计：Reader 把它打包成 `PreparedTaskEvent::Lost`，Systop Writer 累加到 `stats_task_events_lost`（`daemon status` 可见）。THROTTLE / UNTHROTTLE 仍未处理。






## perf 用户态符号解析机制

### 核心答案：不是每个 sample 都读 maps

无论是 Linux 原生 `perf` 工具还是 systop，**都不会每个 sample 去读 `/proc/{pid}/maps`**。符号解析是一个**两阶段分离**的过程：

```mermaid
graph TB
    subgraph "阶段1: 采集时 (Recording)"
        A[perf_event_open] --> B[ring buffer 产生 SAMPLE]
        B --> C{新 PID?}
        C -->|是| D["读 /proc/{pid}/maps<br>(仅一次)"]
        C -->|否| E[跳过]
        D --> F[写入 MMAP2 记录]
        E --> G[写入 SAMPLE 记录]
        F --> H[perf.data]
        G --> H
    end
    
    subgraph "阶段2: 分析时 (Reporting)"
        H --> I[perf report / perf script]
        I --> J[读取 MMAP2 → 构建内存映射表]
        I --> K[读取 SAMPLE → 获取 IP 地址]
        J --> L["IP → VMA 查找<br>(二分搜索)"]
        K --> L
        L --> M["VMA → ELF 文件<br>→ .symtab/.dynsym<br>→ 符号名"]
    end
```

### 一、Linux 原生 perf 的做法

`perf record` 有两种获取 maps 信息的方式：

#### 1. 内核自动推送（主要方式）

```c
// perf_event_open 时设置：
attr.mmap  = 1;   // 接收 PERF_RECORD_MMAP 事件
attr.mmap2 = 1;   // 接收 PERF_RECORD_MMAP2 事件（更详细）
attr.task  = 1;   // 接收 FORK/EXIT 事件
attr.comm  = 1;   // 接收 COMM 事件
```

设置这些标志后，内核会在以下时机**自动**向 ring buffer 推送 MMAP2 记录：
- `perf_event_open` 时：内核遍历目标进程的所有 VMA，一次性合成全部 MMAP2 记录
- `mmap()` 系统调用时：新映射自动产生 MMAP2 记录
- `exec()` 时：新的内存映射自动推送
- `dlopen()` 时：动态库加载的 `mmap()` 也会被捕获

**关键点**：这些 MMAP2 记录和 SAMPLE 记录混在**同一个 ring buffer** 中，`perf record` 只需要顺序读取 ring buffer 并写入 perf.data，**完全不需要读 `/proc/{pid}/maps`**。

#### 2. 用户态合成（补充方式）

对于 `perf_event_open` 之前就已经存在的进程，内核会在 open 时合成历史 MMAP 记录。但对于系统级采样（`-a` 模式），perf 还会在启动时主动扫描 `/proc` 来合成已有进程的 MMAP2 记录，这是一次性操作。

#### 分析时的符号解析

`perf report` / `perf script` 读取 perf.data 时：

1. **第一遍扫描**：读取所有 MMAP2 记录，为每个进程构建 `addr_range → (file, offset)` 的映射表（红黑树）
2. **第二遍扫描**：读取每个 SAMPLE 的 IP 地址，在映射表中查找对应的 ELF 文件和偏移
3. **符号查找**：打开 ELF 文件（或 debuginfo），解析 `.symtab` / `.dynsym`，通过偏移找到函数名

```
SAMPLE { ip = 0x7f1234567890, pid = 1234 }
    ↓ 查映射表
MMAP2 { pid=1234, addr=0x7f1234500000, len=0x100000, file="/usr/lib/libc.so.6", pgoff=0 }
    ↓ 计算文件偏移
file_offset = 0x7f1234567890 - 0x7f1234500000 + 0 = 0x67890
    ↓ 查 ELF 符号表
__random_r (offset 0x67800, size 0x120) → 命中！
```

### 二、systop 的做法

systop 有四个不同的符号解析场景，策略各不相同：

#### 场景 1：daemon 采集（实时 DWARF 回溯）

在 `DwarfUnwinder` 中，maps 是**按 PID 首次遇到时读取一次，然后缓存**：

```rust
fn ensure_mappings_loaded(&mut self, pid: u32) -> Result<()> {
    if !self.proc_cache.contains_key(&pid) {
        let maps = read_proc_maps(pid)?;  // 仅首次读取
        let mappings = ProcessMappings::from_mem_mappings(&maps);
        self.proc_cache.insert(pid, mappings);  // 缓存
    }
    Ok(())
}
```

每个 sample 只做 `HashMap::contains_key()` 检查（~10ns），不会重复读 `/proc`。

#### 场景 2：daemon 采集（进程表记录）

每个 Ring Reader 持有所属 CPU 的 DUMMY perf_event fd（`task/comm/mmap2 = 1`），内核
自动推送 FORK/EXIT/COMM/MMAP/MMAP2/LOST 事件到 task ring。Reader 在 epoll wake 后
drain task ring，根据事件类型分两条路径处理：

* **FORK / EXIT / COMM**：在 Reader 线程内直接通过 `task_event_index.with_mut(...)`
  本地更新 `TaskEventIndex`（per-PID/TID 64B `TaskRecord` + 全局 `Mmap2Slot` FIFO ring），
  完全不入队、零跨线程开销。
* **MMAP2 / LOST**：因为需要在 metadata dict 中 intern filename，必须由
  唯一持锁者处理，所以打包成 `PreparedTaskEvent` 推入 per-Reader `prepared_queue`
  （MMAP2 的可变长 filename 走并行的 `mmap_aux_queue`，条目类型是 `MmapAuxData`），
  由全局唯一的 Systop Writer 线程消费、查/写 metadata dict region、更新
  `TaskEventIndex` 中的 mmap 槽位。LOST 则直接累加进 `stats_task_events_lost`。

```
Kernel per-CPU DUMMY fd → Ring Reader (drain task ring)
   ├─ FORK/EXIT/COMM ─→ TaskEventIndex.with_mut() (local, no queue)
   └─ MMAP2/LOST ────→ prepared_queue + mmap_aux_queue
                          → Systop Writer
                              ├─ MetadataDict (filename intern，单级无 template)
                              └─ TaskEventIndex.on_mmap2() (Mmap2Slot ring)
```

#### 场景 3：导出 perf.data（离线分析）

转换时只读单一 `.pmu` 文件——`TaskEventIndex` 中的 FORK/EXIT/COMM 与 `Mmap2Slot` 记录、
metadata dict region 中的 filename、以及 callchain dict region 中的调用栈
全部就在同一文件内：

```rust
// 单一 .pmu 文件即可，无同胞文件
let pmu_file = PmuFile::open_readonly(pmu_path)?;
// 读取 ring sample slots + 内嵌 callchain/metadata dict region
// COMM 合成（依据 TaskEventIndex 派生）+ 拓扑排序后写入 perf.data
```

此时完全不需要访问 `/proc`，数据来自之前采集时的快照。

#### 场景 4：top 模式（进程详情页）

`ProcessSymbolizer` 在进入进程详情时**一次性**读取 maps 和 ELF 符号表：

```rust
fn new(pid: u32) -> Self {
    let vmas = Self::parse_proc_maps(pid);  // 进入时读一次
    let kallsyms = Self::load_kallsyms();   // 启动时读一次
    // Pre-load ELF symbols for all mapped executables
    ...
}
```

之后每个 sample 的解析只是内存中的二分查找（~50ns）。

### 三、开销对比总结

| 操作 | 频率 | 开销 |
|------|------|------|
| 读 `/proc/{pid}/maps` | 每个 PID 一次 | ~50-200μs（取决于 VMA 数量） |
| HashMap 查找（已缓存？） | 每个 sample | ~10-20ns |
| VMA 二分查找（IP → 模块） | 每个 sample | ~30-50ns |
| ELF 符号二分查找（偏移 → 函数名） | 每个 sample | ~50-100ns |

如果每个 sample 都读 `/proc/{pid}/maps`，按 999Hz × 128 CPU = ~128K samples/s 计算，光读 maps 就需要 128K × 100μs = **12.8 秒/秒**——显然不可能。所以无论是 perf 还是 systop，都采用**一次读取 + 缓存**的策略。

### 四、这个设计的代价

正如之前讨论过的，一次性快照的代价是**无法感知运行时 maps 变化**：

- `dlopen()` 加载的新库 → 无法解析
- `JIT` 编译的代码（Java/V8）→ 无法解析
- `mmap()` 新的可执行区域 → 无法解析

Linux 原生 perf 通过内核自动推送 MMAP2 事件解决了这个问题。systop 当前通过每个 Ring Reader
的 per-CPU DUMMY fd（`attr.mmap2 = 1`）接收内核推送的 MMAP2 事件，因此能感知运行时 maps 变化。