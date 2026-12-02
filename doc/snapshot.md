# 快照导出与回放事件标记（Snapshot & Replay Markers）

> **设计动机**：systop 目前偏"实时展示"，但现网问题定位需要完整的
> **展示 → 抓证据 → 复盘** 闭环。两个缺口：
> 1. 看到异常瞬间却**没有一键存证**的手段——等回去复盘时现场已经没了。
> 2. daemon 录了大量历史数据、trigger 也记了告警，但**回放时无法直接跳到"那次告警发生的瞬间"**，
>    只能手动按时间猜。
>
> 本设计补两件事：
> - **`systop snapshot`**：把"当前瞬间"的全量诊断上下文打成一个可归档的包（文本 + JSON）。
> - **Replay 事件标记**：把 trigger.log 的告警时间点叠加到回放时间轴，一键在告警帧之间跳转。

---

## A. 快照导出（Snapshot）

### A.1 目标

一条命令（或 TUI 内一个热键）抓取当前系统的关键诊断现场，输出**人类可读文本** +
**结构化 JSON**，便于附到工单 / 发给同事 / 接入日志平台。

### A.2 抓取内容

快照是各 collector **现有采集能力的一次性聚合**，不引入新数据源：

| 段 | 内容 | 来源 |
|----|------|------|
| `header` | 主机名 / 内核 / 时间 / uptime / load | SystemInfo（复用 homepage header） |
| `pressure` | CPU/MEM/IO PSI 三档均值 | PsiCollector（[modules.md](modules.md)） |
| `cpu` | 总览 + per-CPU busy top | CpuCollector |
| `memory` | meminfo 关键项 + swap + 大页 | MemCollector |
| `top_processes` | CPU/MEM/IO top-N 进程（默认 N=20） | ProcessCollector |
| `cgroups` | throttle>0 / oom>0 / 资源 top 的 cgroup | CgroupCollector（[cgroup.md](cgroup.md)） |
| `network` | 网卡速率 top + TCP 重传 + softnet drop + `netstat -s` 关键计数 | NetCollector |
| `disk` | 设备 iops/util top + bio 延迟 P99 | IoCollector + [latency.md](latency.md) |
| `vmm` | VM 列表 + exit 速率 top | VmmCollector |
| `kernel_stacks` | 若干 D 状态进程的 `/proc/{pid}/stack`（需权限） | 直读 |
| `recent_triggers` | 最近 N 条 trigger.log 告警（若 daemon 在跑） | trigger.log 尾部 |

> **D 状态进程内核栈**是定位"卡住"问题的高价值证据：快照会自动挑出当前处于 `D`
> （不可中断睡眠）状态的进程，读取其 `/proc/{pid}/stack`，揭示它阻塞在哪个内核函数。

### A.3 输出格式

两种格式同时产出（或按 `--format` 选其一）：

**(1) 文本（默认，便于直接 `cat` / 贴工单）**：

```
=== systop snapshot @ 2026-06-29 14:23:01.482 ===
host: prod-kvm-host-01  kernel: 5.15.0-91/x86_64  up 15d 3h  load 12.3 11.8 9.2
── PRESSURE ──────────────────────────────────────────
  cpu  some avg10=2.3%  avg60=1.8%
  mem  some avg10=0.0%  full avg10=0.0%
  io   some avg10=18.5% full avg10=12.1%   ◀ IO 停顿显著
── TOP PROCESSES (by CPU) ────────────────────────────
  PID    COMM            CPU%   RSS    IO_W   STATE
  4821   mysqld          198.4  9.8G   980K   R
  3821   qemu-system     89.2   32G    256K   S
── CGROUPS (throttled / oom) ─────────────────────────
  db-primary   throttle 18.7%   nr_throttled 1087   ◀
── D-STATE STACKS ────────────────────────────────────
  pid 5120 (jbd2/sda-8):  io_schedule <- wait_on_buffer <- ...
=== end snapshot ===
```

**(2) JSON / JSON Lines（机器可解析，接 ELK / 工单系统）**：

```json
{
  "ts": "2026-06-29T14:23:01.482Z",
  "host": "prod-kvm-host-01",
  "pressure": { "io": { "some_avg10": 18.5, "full_avg10": 12.1 } },
  "top_processes": [ {"pid":4821,"comm":"mysqld","cpu_pct":198.4,"state":"R"} ],
  "cgroups_alert": [ {"name":"db-primary","throttle_pct":18.7} ],
  "dstate_stacks": [ {"pid":5120,"comm":"jbd2/sda-8","stack":["io_schedule","wait_on_buffer"]} ]
}
```

### A.4 CLI

```bash
# 抓一次快照到默认目录（<output_dir>/snapshots/snapshot-<ts>.txt + .json）
systop snapshot

# 指定输出
systop snapshot --output /tmp/incident-1234.txt --format text
systop snapshot --format json --top-n 50

# 连续抓 N 次（间隔 S 秒），用于观察演变趋势
systop snapshot --repeat 5 --interval 3

# 包含 D 状态内核栈（需 root / CAP_SYS_ADMIN）
systop snapshot --stacks
```

新增 `Commands::Snapshot { output, format, top_n, repeat, interval, stacks }`，
路由到 `snapshot::run()`。snapshot 是**一次性命令**（非 TUI），快速采集后退出。

### A.5 TUI 内一键存证

> **实现状态**：首版交付一次性 `systop snapshot` 命令（含 `--dir`），TUI 内 `S` 热键存证
> 待后续补充。两者复用同一 `snapshot::collect` 路径。

在 homepage 及各模块的实时 TUI 中，新增热键 `S`（大写，避免与排序冲突）：

- 按 `S` → 立即把**当前帧的聚合数据**落盘为快照（无需另起进程，复用已在内存的 collector 数据）。
- 底部状态栏短暂提示：`snapshot saved: snapshot-20260629-142301.txt`。
- 适用场景：盯屏时看到异常瞬间，一键留底，事后复盘。

更新 [homepage.md](homepage.md) 交互表新增 `S` 行。

### A.6 配置

```toml
[snapshot]
dir = "/data/systop/snapshots"   # 快照输出目录（默认 <output_dir>/snapshots）
default_format = "both"          # text / json / both
top_n = 20                       # top 进程数
include_stacks = false           # 默认是否抓 D 状态内核栈（TUI 'S' 键沿用此默认）
max_files = 200                  # 快照文件保留上限（FIFO 清理）
```

---

## B. 回放事件标记（Replay Markers）

### B.1 目标

让 daemon 录制的历史数据与 trigger 告警**在时间轴上对齐**：回放时不必手动猜时间，
直接在告警发生的帧之间跳转，并在进度条上看到事件密度。

### B.2 标记来源

| 来源 | 说明 |
|------|------|
| trigger.log | 解析每行的时间戳 + rule + severity，映射到最近的 tick |
| snapshot 文件 | snapshots 目录里的快照时间戳（标记"我当时存证过这一刻"） |
| （可选）外部标记文件 | `--markers events.txt`，每行 `<ISO时间> <标签>`，对接外部告警系统 |

### B.3 DataPlayer 扩展

在现有 `DataPlayer`（[daemon/replay.md](daemon/replay.md)）的 tick 索引之上，新增事件标记索引：

```rust
pub struct ReplayMarker {
    pub tick_idx: usize,          // 对齐到的 tick 编号
    pub timestamp_ns: u64,
    pub kind: MarkerKind,         // Trigger / Snapshot / External
    pub severity: Option<Severity>,
    pub label: String,            // "sched_delay pid=4821" / "snapshot" / 外部标签
}

impl DataPlayer {
    /// Load markers from trigger.log / snapshot dir / external file,
    /// align each to the nearest tick by timestamp (binary search on tick index).
    pub fn load_markers(&mut self, sources: &MarkerSources) -> Result<()>;
    pub fn next_marker(&self, from_tick: usize) -> Option<&ReplayMarker>;
    pub fn prev_marker(&self, from_tick: usize) -> Option<&ReplayMarker>;
}
```

- 每个标记按时间戳二分到最近 tick（与 `seek_to_time` 同一索引）。
- 一个 tick 可对应多个标记（密集告警），状态栏显示计数。

### B.4 回放 UI 增强

底部状态栏的进度条叠加事件标记点（按 severity 着色：WARN 黄 / CRIT 红）：

```
│ ▶ 2026-06-29 14:23:01  tick 305/1200  1x  ███▮██░░░▮░░░░ 25%                  │
│   markers: ▮WARN×3 ▮CRIT×1   [now: sched_delay pid=4821 delay=15.2ms]         │
│ t:Next T:Prev ]:NextEvt [:PrevEvt x:Markers Space:Play +/-:Speed q:Quit ?:All │
```

- 进度条上的 `▮` 标出有告警的位置；当前 tick 命中标记时，状态栏第二行显示标记详情。
- 跳转到某告警帧后，可直接 `Tab` 切到相关模块看当时的系统全景（如 sched_delay 告警 →
  切到 CPU/进程看当时谁在抢核）。

### B.5 回放快捷键新增

| 按键 | 功能 |
|------|------|
| `]` | 跳到下一个事件标记帧 |
| `[` | 跳到上一个事件标记帧 |
| `x` | 切换标记叠加显示开/关 |

> 标记叠加开关原为 `m`，现已让位给各模块（`m` = CPU 显示模式 / process 按内存排序）。
> 完整键位规范见 [keybindings.md](../keybindings.md)。

已同步更新 [daemon/replay.md](daemon/replay.md) 的快捷键表与状态栏说明。

### B.6 CLI

```bash
# 回放时自动加载同目录的 trigger.log 与 snapshots 作为标记
systop replay /data/systop/systop-20260629-100000.dat

# 显式指定标记来源
systop replay <file> --trigger-log /var/log/systop/trigger.log
systop replay <file> --markers /tmp/external-events.txt

# 直接跳到第一个 CRIT 告警（启动即定位）
systop replay <file> --seek-first crit
```

`Commands::Replay` 新增可选参数 `trigger_log` / `markers` / `seek_first`；未显式指定时，
默认探测 `.dat` 同目录下的 `trigger.log` 和 `snapshots/`。

---

## C. 实现要点

1. **零新数据源**：snapshot 完全复用各 collector 的现有采集结果，TUI 的 `S` 键直接序列化
   内存中已有的 summary 结构，开销极低。
2. **命令行 snapshot 走轻量采集**：`systop snapshot` 不进 TUI，按需创建各 collector、采一轮、
   输出、退出；`--repeat` 时复用同一组 collector 多轮采集。
3. **标记对齐复用 tick 索引**：marker → tick 的映射复用 DataPlayer 已有的时间二分索引，
   不增加额外 O(n) 扫描。
4. **向后兼容**：replay 未提供标记来源 / 找不到 trigger.log 时，行为与现状完全一致
   （进度条无标记点，`]`/`[` 无操作）。

## D. 源码结构（规划）

```
src/snapshot/
├── mod.rs           # snapshot::run() 一次性采集编排
├── collect.rs       # 聚合各 collector + D-state 栈读取
└── format.rs        # 文本 / JSON / JSON Lines 序列化

src/daemon/module/
└── replay.rs        # 扩展：ReplayMarker / load_markers / next_marker / prev_marker
                     #       + 回放 UI 进度条标记叠加（在现有 replay TUI 内）
```
