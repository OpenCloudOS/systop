# 延迟分布监控（Latency Histograms + off-CPU）

> **设计动机**：systop 现有的 IO / NET 模块是**速率/计数/均值**型指标（iops、`r_await`/`w_await`
> 均值、重传率），但定位现网抖动问题真正需要的是**延迟分布**——均值会掩盖长尾，P99/max
> 才是用户实际感受到的"慢"。同样，`sched_delay` trigger 只在超阈值时上报**离散事件**，
> 无法回答"这台机器的 runqueue 延迟整体分布如何、是否在恶化"。
>
> 本模块用 eBPF 在内核态做**常态直方图聚合**（log2 桶），用户态零事件解析、定期读取桶计数，
> 提供三类能力：
> - **bio 延迟直方图**（biolatency 风格）：块设备 IO 端到端延迟分布，per-device。
> - **runqueue 延迟直方图**（runqlat 风格）：任务从可运行到上 CPU 的等待分布，per-cpu / 全局。
> - **off-CPU 分析**（offcputime 风格，可选）：任务阻塞在哪些内核栈、累计阻塞多久。
>
> 与 [trigger.md](daemon/trigger.md) 的关系：trigger 是"事件驱动告警（超阈值才上报）"，
> 本模块是"常态分布采集（持续聚合）"。两者共享 eBPF 加载 / kallsyms 符号 / aya 基建。

## 1. 核心思路：内核态桶聚合，用户态读 map

直方图在内核态完成累加，是低开销的关键——热路径只做一次 `log2(delta)` + per-CPU 数组自增，
**不写 ring buffer、不唤醒用户态**。用户态每隔 N 秒读一次 `BPF_MAP_TYPE_PERCPU_ARRAY`，
聚合各 CPU 的桶计数即可。

```
内核态热路径（每次 IO 完成 / 每次任务上 CPU）:
    delta_us = now - start
    slot = log2l(delta_us)            // 0..=63
    buckets[key][slot]++              // per-CPU array, 无锁

用户态（每 collect_interval 秒一次）:
    read PERCPU_ARRAY → fold over CPUs → Vec<u64; 64>
    delta vs prev snapshot → 本区间的分布
    渲染热力条 / 计算 P50/P99/max
```

桶定义（log2，与 bcc/bpftrace 一致，便于运维对照）：

| slot | 区间 | slot | 区间 |
|------|------|------|------|
| 0 | 0–1 µs | 10 | 1–2 ms |
| 1 | 1–2 µs | 13 | 8–16 ms |
| ... | ... | 20 | 1–2 s |
| ... | ... | 26+ | ≥64 s |

## 2. 三个 eBPF 程序

遵循现有预编译模式（C 编写 + clang 编译 + git 提交 `.o`，`include_bytes!` 嵌入），
与 `bpf/sched_delay.bpf.c` 风格一致。

### 2.1 `bio_latency.bpf.c` — 块设备 IO 延迟

| 属性 | 说明 |
|------|------|
| 挂载点 | `tracepoint/block/block_rq_issue`（记录起始）+ `tracepoint/block/block_rq_complete`（计算 delta） |
| key | `dev`（major:minor）×（可选）方向 read/write |
| 输出 | per-(dev,rw) 的 64 桶 log2 直方图（µs） |
| 关联 | dev → 设备名 复用 `io` 模块已有的 diskstats 设备表 |

```c
struct hist_key { __u32 dev; __u32 rwflag; };   // rwflag: 0=read 1=write

struct {                                          // 起始时间：req 指针 → ktime
    __uint(type, BPF_MAP_TYPE_HASH);
    __uint(max_entries, 65536);
    __type(key, __u64);                           // request pointer / sector id
    __type(value, __u64);
} start_ts SEC(".maps");

struct hist { __u64 slots[64]; };
struct {                                          // (dev,rw) → histogram
    __uint(type, BPF_MAP_TYPE_PERCPU_HASH);
    __uint(max_entries, 1024);
    __type(key, struct hist_key);
    __type(value, struct hist);
} hists SEC(".maps");
```

> 高内核（5.11+）可改用 `tracepoint/block/block_rq_complete` 自带的时间或 `fentry/blk_account_io_done`
> 直接拿到 driver 端到端时间，降级到 issue/complete tracepoint 配对。

### 2.2 `runq_latency.bpf.c` — 调度等待延迟

| 属性 | 说明 |
|------|------|
| 挂载点 | `sched_wakeup` + `sched_wakeup_new` + `sched_switch` |
| 逻辑 | wakeup 记 ts；switch 时对 next 任务算 `now - wakeup_ts`，落桶 |
| key | 全局单桶 + 可选 per-cpu / per-cgroup 维度 |
| 复用 | 与 `sched_delay.bpf.c` 同源 tracepoint，可共享 wakeup_ts map 思路 |

> 与 `sched_delay` trigger 的区别：trigger 删除 wakeup_ts 后只在超阈值时上报事件；
> 本程序**对每一次调度都落桶**，得到完整分布。两者可同时加载（独立 map）。

### 2.3 `offcpu.bpf.c` — off-CPU 阻塞分析（可选，开销较高）

> **实现状态**：off-CPU 在首版中**未落地**（设计保留）。首版交付 bio + runq 两个常态低开销
> 直方图（`systop lat`），off-CPU 待后续按需补充。

| 属性 | 说明 |
|------|------|
| 挂载点 | `tracepoint/sched/sched_switch` |
| 逻辑 | prev 任务换出时记 (tid, ktime, kstack_id)；换入时累加阻塞时长到 stack |
| 栈捕获 | `bpf_get_stackid()` 入 `BPF_MAP_TYPE_STACK_TRACE`，按 stack_id 聚合阻塞 µs |
| 输出 | stack_id → 累计阻塞时长 + 次数；用户态 kallsyms 符号化 |
| 过滤 | 支持 `target_pid` / `min_block_us` 阈值，避免海量短阻塞淹没 |

> off-CPU 默认**关闭**：sched_switch 上抓栈开销显著，仅在主动诊断"进程 CPU 不高但慢"
> 时按需开启（`systop lat --offcpu --pid <pid>`）。

## 3. 用户态抽象：HistogramSource trait

参考 `TriggerRule` 的生命周期设计：

```rust
/// A latency histogram backed by an eBPF program reading a PERCPU map.
pub trait HistogramSource: Send {
    fn name(&self) -> &str;                       // "bio" / "runq" / "offcpu"
    fn init(&mut self) -> anyhow::Result<()>;     // load bpf, attach tracepoints
    fn available(&self) -> bool;
    /// Read current map state, fold per-CPU, return delta vs last snapshot.
    fn sample(&mut self) -> Vec<HistSeries>;
    fn cleanup(&mut self);
}

/// One labelled histogram series for a sampling interval.
pub struct HistSeries {
    pub label: String,            // e.g. "sda read", "cpu7", "global"
    pub unit: HistUnit,           // Microseconds
    pub buckets: [u64; 64],       // log2 slots, delta over interval
    // derived (computed lazily):
    pub p50: u64, pub p99: u64, pub max_slot_us: u64, pub count: u64,
}
```

- **percentile 计算**：在桶上做累计分布插值，得到 P50/P99（桶粒度近似，足够定位用）。
- off-CPU 的 series 额外携带 `stack: Vec<String>`（kallsyms 符号化后的栈帧）。

## 4. TUI 展示

### 4.1 直方图热力条 widget（新增到 framework/widgets.rs）

单行 log2 直方图渲染，用 Unicode 块字符高度表示该桶计数（对数高度），并标注 P50/P99：

```
sda read   │ ▁▁▂▃▅▇██▇▅▃▂▁▁▁▁▁▁▁▁ │ p50=420µs p99=12ms max=85ms  (14.2K ios)
sda write  │ ▁▂▄▆████▆▄▂▁▁▃▅▇▅▂▁▁▁ │ p50=1.1ms p99=45ms max=210ms (8.1K ios) ◀双峰
           0   8µs  64µs 512µs 4ms 32ms 256ms 2s
```

> 双峰分布（如 write 行）通常意味着两类请求混合（如缓存命中 vs 落盘），是直方图相对均值
> 的核心价值——均值会把双峰平均成一个具有误导性的中间值。

### 4.2 `lat` 子命令视图

```
┌─ Latency Distributions ── bio + runq ── interval 2s ──────────────────────────┐
│ ── Block IO latency (by device) ──────────────────────────────────────────────│
│ sda read   │ ▁▁▂▃▅▇██▇▅▃▂▁ │ p50=420µs p99=12ms                               │
│ sda write  │ ▁▂▄▆████▆▄▂▁▁ │ p50=1.1ms p99=45ms ◀                             │
│ nvme0n1 r  │ ▃▅█▇▅▂▁▁▁▁▁▁▁ │ p50=85µs  p99=900µs                              │
│ ── Run queue latency ──────────────────────────────────────────────────────────│
│ global     │ █▇▅▃▂▁▁▁▁▁▁▁▁ │ p50=8µs   p99=2.1ms max=42ms                     │
│ ── off-CPU (top blocked stacks, pid 4821) ────  [press o to enable] ──────────│
│ 3.42s  mysqld  io_schedule <- wait_on_page_bit <- ...                          │
│ 1.18s  mysqld  futex_wait <- do_futex <- ...                                   │
└────────────────────────────────────────────────────────────────────────────────┘
```

### 4.3 集成到 `io` 模块

`io` 模块详情视图（选中设备后）追加该设备的 bio 延迟直方图，把现有的 `r_await`/`w_await`
均值升级为分布——无需切换工具即可看到长尾。

## 5. 交互

> **键位规范**：`Tab` 是本模块私有键（L4，全局 tab 切换只用 `1-9`，见
> [keybindings.md](keybindings.md)）。`1` `2` `3` 与 L2 的 `1-9` 重叠，按裁决规则 L2 优先；
> 本模块不参与回放（`replay` 未为其创建实例），交互模式下仍生效。

| 按键 | 功能 |
|------|------|
| `Tab` / `1` `2` `3` | 切换 bio / runq / off-cpu 视图 |
| `o` | 开启/关闭 off-CPU 采集（开销提示） |
| `r` | 立即重采样 |
| `z` | 切换桶单位显示（µs/ms 边界标注） |
| `c` | bio 直方图按设备/方向折叠展开 |
| `Esc` / `Backspace` | 返回 Homepage |

## 6. Daemon 集成与回放

- 作为 **module_id = 9 (latency)** 加入 Module 子系统（[daemon/overview.md](daemon/overview.md)）。
- `snapshot()`：序列化各 HistSeries 的 64 桶计数（紧凑 varint，桶多为 0）。
- `restore()`：回放时重建直方图，复用 widget 渲染——可回溯"故障时段磁盘延迟分布如何劣化"。
- off-CPU 因栈数据较大，默认**不进入 daemon 周期采集**，仅交互式 `lat --offcpu` 使用。
- 默认采集间隔 `latency = 10`（秒）。

## 7. Homepage 集成

复用现有 DSK / CPL 面板，追加两个分布摘要字段（不新增整行，避免行数膨胀）：

- DSK 面板追加 `iolat-p99`（所有设备 bio P99 的最大值，>50ms 红）。
- CPL 面板追加 `runq-p99`（全局 runqueue 延迟 P99，>5ms 黄 >20ms 红）。

## 8. 配置

```toml
[latency]
enabled = true          # eBPF 直方图采集总开关
bio = true              # 块设备 IO 延迟直方图
runq = true             # runqueue 延迟直方图
offcpu = false          # off-CPU 分析（开销较高，默认关）
collect_interval = 10   # 读取 map 聚合的间隔（秒）
# offcpu_min_block_us = 1000   # off-CPU 仅累计阻塞 > 此值的事件
# offcpu_target_pid = 0        # 0 = 全系统；指定 pid 仅采该进程
```

## 9. 内核兼容性与降级

| 特性 | 最低内核 | 降级策略 |
|------|----------|----------|
| `BPF_MAP_TYPE_PERCPU_HASH` / `PERCPU_ARRAY` | 4.6+ | 单 CPU array 回退（精度降低） |
| `tracepoint/block/block_rq_*` | 4.x | 始终可用；字段偏移按内核 BTF/格式探测 |
| `bpf_get_stackid` + `STACK_TRACE` map | 4.6+ | off-CPU 不可用时禁用该视图 |
| `fentry/blk_account_io_done`（精确时延） | 5.5+ BTF | 降级 issue/complete tracepoint 配对 |
| BPF global vars（阈值/过滤注入） | 5.2+ | 5.4 支持 |

权限：需 `CAP_BPF` / `CAP_PERFMON`（5.8+）或 root；不可用时 `lat` 视图显示
`eBPF unavailable (need root/CAP_BPF)`，homepage 的 p99 字段显示 `-`。

## 10. 开销分析

| 场景 | 开销 | 说明 |
|------|------|------|
| bio 热路径 | ~30ns/IO | hash lookup + log2 + percpu 自增，无 ring buffer |
| runq 热路径 | ~40ns/switch | 同上；sched_switch 频率高，故只落桶不抓栈 |
| off-CPU 热路径 | ~300ns/switch | 含 `bpf_get_stackid` 栈采集，故默认关闭 |
| 用户态采样 | ~50µs/interval | 读 percpu map + fold，每 10s 一次 |
| map 内存 | bio ~256KB, runq ~64KB, offcpu ~2MB | percpu × 桶数 / 栈表 |

**结论**：bio / runq 直方图常态开销可忽略（无事件上报、无唤醒），适合 daemon 长期开启；
off-CPU 开销显著，定位时按需开启。

## 11. 源码结构（规划）

```
bpf/
├── bio_latency.bpf.c        # 块设备 IO 延迟直方图
├── runq_latency.bpf.c       # runqueue 延迟直方图
└── offcpu.bpf.c             # off-CPU 阻塞栈聚合（可选）

src/top/lat/
├── mod.rs           # LatModule 实现 MonitorModule + 视图状态机
├── source.rs        # HistogramSource trait + bio/runq/offcpu 三个实现（aya 加载）
├── hist.rs          # 桶聚合 / percentile 插值 / delta 计算
└── view.rs          # 直方图热力条渲染

src/daemon/module/
└── latency_collector.rs   # daemon 模式直方图周期快照
```
