# 配置文件（TOML）

> **设计目标**：daemon 模式的所有配置通过 TOML 配置文件管理，避免冗长的命令行参数，
> 便于版本管理和批量部署。启动时通过 `--config` 指定配置文件路径（必需）。

## 优先级规则

```
CLI 参数 (--foreground, --clean) > TOML 配置文件 > 内置默认值
```

> 仅 `--foreground` 和 `--clean` 支持 CLI 覆盖，其余所有配置项均通过配置文件设置。

## PMU 文件生命周期

默认行为已从“每次启动都创建新文件”反转为“复用最新的一对”：

* **默认（不加 `--clean`）**：`systop daemon start` 扫描 `[common].output_dir` 下所有 `pmu-*.pmu`，选择 `mtime` 最新的一个作为复用候选（单一 `.pmu` 内嵌两类 dict region，无同胞文件）。复用时：ring buffer 从 `header.ring_head[*]` 继续递增；callchain dict region 被 `scan_callchain_dict_for_reuse` 扫描重建 fp_index 与 `CountingBloomFilter`；metadata dict region 重新起始位置以 header 中的记录位为准。
* **`--clean`**：先删除 `output_dir` 下的 `systop-*.dat` / `pmu-*.pmu` / `systop.log` / `trigger.log*`，再创建全新的 `pmu-<时间戳>.pmu`。

复用时以下运行时配置必须与文件 header 逐项完全一致，否则 daemon **以非零退出码报错退出**（不会自动新建，也不会删除旧文件）：

* `sample_type` / `event_type` / `event_config` / `sample_freq`
* `flags` 中的 `PMU_FLAG_PERIOD_MODE`（频率 vs 周期模式）
* `ring_buffer_stride`（= `ring_buffer_total_mb / num_numa_nodes * 1 MiB`，向下取整、每节点最少 1 MiB）
* `num_numa_nodes` / `chunk_size_kb`

遇到文件损坏（magic / version 不匹配、内嵌 dict region 首条目不可读、文件被截断到 header 以下）也同样报错退出。错误信息同时走 `log::error!` 和 stderr：首行一句话说明字段不一致原因，次行提示 `to start fresh, re-run with --clean; existing files are kept untouched at <path>`。

启动横幅中的 `pmu · file` 行会额外打印 `[REUSED]` 或 `[NEW]` 标签。

## 使用方式

```bash
# 使用配置文件启动（推荐）
systop daemon start --config /etc/systop/daemon.toml

# 配置文件 + 前台运行（调试用）
systop daemon start --config /etc/systop/daemon.toml --foreground

# 配置文件 + 启动前清理旧数据
systop daemon start --config /etc/systop/daemon.toml --clean
# 默认会复用 output_dir 下最新的 pmu-*.pmu（内嵌两类 dict region），加 --clean 后才会重新创建。
```

## 配置文件结构

配置文件按功能分为 4 个 section：

| Section | 说明 |
|---------|------|
| `[common]` | 通用/全局设置（输出目录、日志、前台模式） |
| `[module]` | 模块数据采集（启用哪些模块、各模块独立采集间隔、轮转、绑核、预算） |
| `[pmu]` | PMU 热点采样（频率/周期模式、事件、NUMA 管道、DWARF、SLA） |
| `[trigger]` | eBPF 触发告警（规则配置、限流、日志轮转、脚本执行） |

## 配置文件格式

```toml
# /etc/systop/daemon.toml - systop daemon configuration

# ─── Common / global settings ───
[common]
log_level = "info"              # Log level: error, warn, info, debug, trace
output_dir = "/var/log/systop"  # Output directory for data files
foreground = false              # Run in foreground (don't daemonize)
# log_dir = "/var/log/systop/log"  # Log directory (logs to stderr when unset)

# ─── Module data collection ───
[module]
enabled = ["cpu", "mem", "irq", "net", "io", "vmm", "msr", "process"]
tick = 1000                     # Base collection interval in milliseconds (module scheduler tick)
max_collect_time_us = 500       # Maximum collection time per cycle in microseconds (10~1000)
data_rotate_min = 30            # Data file (.dat) rotation interval in minutes
max_age_hours = 24              # Maximum file age in hours before deletion
max_total_mb = 0                # Total size budget in MiB for all .dat files
                                # (oldest deleted first; 0 = unlimited)
# bind = "1,3,4,9-16"          # CPU affinity for module collection thread (CPU set format)

# Per-module collection interval overrides (seconds)
[module.intervals]
cpu = 1
mem = 60
irq = 10
net = 10
io = 10
vmm = 60
msr = 10
process = 60

# ─── PMU profiling ───
[pmu]
enabled = true                  # Set to false to disable PMU profiling
# Sampling mode: "freq" (default) or "period"
#   - freq:   frequency-based sampling, kernel uses hrtimer to maintain target Hz.
#             Note: may prevent CPU entering nohz tickless mode, causing extra timer interrupts.
#   - period: fixed event count interval sampling, no hrtimer overhead.
#             CPU can enter nohz tickless mode normally. Recommended for low-overhead profiling.
mode = "period"
# freq = 99                     # Sampling frequency in Hz (99~9999), used when mode = "freq"
period = 10000000               # Fixed event count interval, used when mode = "period"
                                # Default 10000000 ≈ 300Hz @ 3GHz for cycles event
event = "cycles"                # Sampling event (cycles/instructions/cache-misses/branch-misses)
record_symbols = true           # Set to false to skip symbol recording (minimal overhead)
exclude_idle = true             # Exclude idle (swapper) samples (exclude_idle=1)
live_dwarf_unwind = false       # Enable live DWARF unwind in reader threads
dwarf_stack_size = 8192         # Stack snapshot size in bytes for DWARF unwind (512~65536)
# output = "/var/log/systop/pmu.pmu"  # Optional: custom output path
ring_buffer_total_mb = 4096     # Total ring buffer size across all NUMA nodes in MB (min: 1, default: 512)
                                # Per-NUMA size = ring_buffer_total_mb / num_numa_nodes (floored, min 1MB/node)
perf_ringbuf_kb = 64            # Per-CPU perf ring buffer size in KB (auto-aligned to power of 2)
# CPU affinity for PMU writer threads (CPU set format, e.g. "0-15").
# Ring reader threads are always 1:1 pinned to their target CPU.
# bind = "0-15"
sla_threshold_us = 10           # SLA threshold in microseconds (0 = disabled, zero overhead)
sla_log_rate_limit_secs = 10    # SLA log rate limit in seconds, suppress repeated warnings
wakeup_events = 64              # Number of samples before kernel wakes reader (min: 1)
# Yield budget: number of samples / events to process before calling yield_now().
# 0 = disabled (no yield, zero overhead).
ring_yield_budget = 16   # Ring thread — samples per drain pass
task_yield_budget = 8    # Systop Writer — events inside dispatch_prepared
dict_yield_budget = 16   # Dict Writer — dict-entry writes per batch
chunk_size_kb = 16       # Chunk size for ring buffer allocation (KB, default 16)

# ─── eBPF trigger (event-driven alerting) ───
[trigger]
enabled = false                 # Master switch for trigger subsystem
output = "/var/log/systop/trigger.log"  # Trigger log output file
max_size = "10M"              # Max trigger log file size before rotation
max_files = 5                 # Max number of rotated trigger log files
rate_limit = 100              # Max events per minute per rule (0 = unlimited)
# script = "/etc/systop/scripts/trigger_handler.sh"  # Script to execute on events
# script_timeout_sec = 10     # Script execution timeout in seconds
# script_max_concurrent = 4   # Max concurrent script executions

# Per-rule configuration: each [[trigger.rules]] entry is an independent eBPF trigger rule
[[trigger.rules]]
name = "sched_delay"          # Rule name (must match a built-in eBPF program)
enabled = true                # Enable/disable this rule independently
threshold_us = 10000          # Trigger when runqueue latency > 10ms
# filter_comm = ""            # Optional: only alert for matching comm (empty = all)
# exclude_comm = ""           # Optional: exclude matching comm (comma-separated, e.g. "ksoftirqd,migration")
# rate_limit = 200            # Optional: per-rule override (events/min)
# script = "/etc/systop/scripts/sched_handler.sh"  # Per-rule script override

[[trigger.rules]]
name = "long_vmexit"          # Detect long VM exits with kernel stack trace
enabled = true
threshold_us = 10000          # Trigger when vmexit handling > 10ms
# filter_comm = "qemu-kvm"   # Optional: only alert for specific VM process
# exclude_comm = ""           # Optional: exclude matching comm (comma-separated)
# rate_limit = 50             # Optional: per-rule override (events/min)
# script = "/etc/systop/scripts/vmexit_handler.sh"  # Per-rule script override

[[trigger.rules]]
name = "long_dstate"          # Detect tasks that sat in D state too long
enabled = true
threshold_us = 10000          # Trigger when a D-state sleep lasted > 10ms
# filter_comm = ""            # Optional: only alert for matching comm
# exclude_comm = ""           # Optional: exclude matching comm (comma-separated)
# rate_limit = 50             # Optional: per-rule override (events/min)
# script = "/etc/systop/scripts/dstate_handler.sh"  # Per-rule script override

[[trigger.rules]]
name = "long_syscall"         # Detect slow system calls (filtered set only)
enabled = false               # Off by default: raw_syscalls is a hot path
threshold_us = 10000          # Trigger when a tracked call took > 10ms
# syscall_ids = [             # Optional: names or numbers; default = blocking calls
#   "read", "write", "fsync", "futex", "io_submit",
# ]
# filter_comm = ""            # Optional: only alert for matching comm
# exclude_comm = ""           # Optional: exclude matching comm (comma-separated)
# rate_limit = 50             # Optional: per-rule override (events/min)
# script = "/etc/systop/scripts/syscall_handler.sh"  # Per-rule script override
```

## 配置项说明

### `[common]` — 通用设置

| 字段 | 类型 | 默认值 | 说明 |
|------|------|--------|------|
| `output_dir` | string | `/var/log/systop` | 数据文件输出目录 |
| `foreground` | bool | `false` | 是否前台运行（可被 CLI `--foreground` 覆盖） |
| `log_level` | string | `"info"` | 日志级别（error, warn, info, debug, trace） |
| `log_dir` | string | 无 | 日志目录（不设则默认写入 output_dir） |
| `clean` | bool | `false` | 启动前清理旧数据文件（可被 CLI `--clean` 覆盖）。不设置时，daemon 默认复用 `output_dir` 下最新的 `pmu-*.pmu`（单文件，内嵌两类 dict region）；设为 `true` 后表现与追加 `--clean` 一致 |
| `arena_max_mb` | u64 | 不设置（不限） | mimalloc 总 arena 内存硬上限（MB）。**超过即 allocation 失败 → `panic=abort`，daemon 直接死**；设之前必须先看实测稳态 RSS 并留足余量。与 `[pmu].live_dwarf_unwind = true` 互斥——开了 DWARF 时该上限被自动忽略 |

### `[module]` — 模块采集

| 字段 | 类型 | 默认值 | 说明 |
|------|------|--------|------|
| `enabled` | string[] | `[]` | 采集模块列表，`["all"]` 表示全部 |
| `tick` | u64 | `1000` | 基础采集间隔（毫秒），模块调度基准节拍 |
| `max_collect_time_us` | u64 | `500` | 单次采集最大执行时间（us，范围 10~1000） |
| `data_rotate_min` | u64 | `30` | 数据文件轮转间隔（分钟） |
| `max_age_hours` | u64 | `24` | 文件最大保留时长（小时） |
| `max_total_mb` | u64 | `0` | 数据文件总大小上限（MiB），超出后删除最旧文件；`0` = 不限 |
| `compress` | bool | `true` | 数据块是否 lz4 压缩写出（文件格式 v2） |
| `block_size_kb` | u64 | `1024` | 攒够多少未压缩 KiB 才落一个块，范围 `16~65536`（小于约 16 KiB 时被 32 字节块头支配、压缩率差；大于 64 MiB 会放大崩溃丢失窗口） |
| `queue_capacity` | u64 | `256` | 采集队列槽位数，范围 `8~65536` |
| `intervals.*` | u64 | 各模块默认值 | 模块独立采集间隔（秒） |
### `[pmu]` — PMU 采样

| 字段 | 类型 | 默认值 | 说明 |
|------|------|--------|------|
| `enabled` | bool | `true` | 是否启用 PMU 采集 |
| `mode` | string | `"freq"` | 采样模式：`"freq"`（频率）或 `"period"`（固定事件计数间隔） |
| `freq` | u64 | `99` | 采样频率 Hz（99~9999），freq 模式使用 |
| `period` | u64 | `10000000` | 固定事件计数间隔，period 模式使用（~300Hz @ 3GHz cycles） |
| `event` | string | `"cycles"` | 采样事件（cycles/instructions/cache-misses/branch-misses） |
| `record_symbols` | bool | `true` | 是否记录符号信息（COMM/MMAP2） |
| `exclude_idle` | bool | `true` | 过滤 idle 采样（`perf_event_attr.exclude_idle=1`） |
| `output` | string | 自动生成 | .pmu 输出路径 |
| `ring_buffer_total_mb` | u64 | `512` | 全 NUMA ring buffer 总大小（MB，最小 1）。Per-NUMA = `total / num_numa_nodes`（向下取整，每节点最少 1 MB） |
| `perf_ringbuf_kb` | u32 | `64` | Per-CPU perf ring buffer 大小（KB，自动对齐到 2 的幂） |
| `sla_threshold_us` | u64 | `10` | SLA 阈值（μs，0=禁用，零开销） |
| `sla_log_rate_limit_secs` | u64 | `10` | SLA 日志限流（秒），抑制重复告警 |
| `wakeup_events` | u32 | `1` | 内核唤醒 Ring Reader 的采样数阈值（最小 1） |
| `ring_yield_budget` | u32 | `0` | Ring Reader yield budget（每 N 个采样 yield_now；0=禁用） |
| `task_yield_budget` | u32 | `0` | Systop Writer yield budget（`dispatch_prepared` 每 N 个事件 yield_now；0=禁用） |
| `dict_yield_budget` | u32 | `0` | Dict Writer yield budget（0=禁用，零开销） |
| `chunk_size_kb` | u64 | `16` | Ring buffer chunk 分配大小（KB，最小 1，控制 publish 粒度） |
| `live_dwarf_unwind` | bool | `false` | 启用 DWARF 用户态栈回溯 |
| `dwarf_stack_size` | u32 | `8192` | 栈快照大小（512~65536 bytes） |
| `callchain_dict_region_mb` | u64 | `512` | 内嵌调用栈字典区（MB，最小 1，按 2 MiB 向下对齐）。**计入 `.pmu` 磁盘占用** |
| `metadata_filename_ring_mb` | u64 | `4` | 内嵌元数据文件名环（MB，最小 1）。**计入 `.pmu` 磁盘占用** |
| `mmap_pool_mb` | u64 | `0` | mmap 事件池上限（MB）。**是 `.pmu` 内的 region，计入磁盘占用**；`0` = 回落到内置默认 512 MB（**不是不限**） |
| `mmap_events` | bool | `true` | 是否记录 `PERF_RECORD_MMAP` 任务事件；fork/mmap 风暴下可设 `false` |
| `task_pid_generation_depth` | u32 | `4` | 每个 PID/TID 保留的生命周期代数 |
| `ring_reader_threads` | string | `"percore"` | Reader 线程布局：`"percore"`（每 CPU 一个）/ `"pernuma"`（每 NUMA 一个）；其他值启动告警并回落 `"percore"` |
| `task_queue_capacity_per_cpu` | u64 | `128` | 任务事件交接队列 per-CPU 槽位数（最小 1） |
| `dict_queue_capacity_per_cpu` | u64 | `128` | 调用栈字典写队列 per-CPU 槽位数（最小 1） |
| `exclude_user` | bool | `false` | 排除用户态（CPL=3）采样 |
| `exclude_kernel` | bool | `false` | 排除内核态（CPL=0）采样 |
| `exclude_hv` | bool | `false` | 排除 hypervisor 采样 |
| `exclude_host` | bool | `false` | 排除 host 采样（只采 guest/VM） |
| `exclude_guest` | bool | `false` | 排除 guest 采样（只采 host）。**两个基线配置均设为 `true`，部署时保持 `true`**。注意与 `exclude_host` 语义互斥，同时为 `true` 会采不到任何样本 |
| `target_cpus` | string | 无 | 仅采集指定 CPU（CPU set 格式，如 `"0-3"`）；留空=全部 |
| `target_pids` | u64[] | 无 | 仅采集指定 PID |

> **`.pmu` 磁盘占用 ≠ `ring_buffer_total_mb`**，还要加上 `callchain_dict_region_mb`、
> `metadata_filename_ring_mb`、`mmap_pool_mb` 和 PID 记录数组
> （`pid_max × 64B × task_pid_generation_depth`，`pid_max=4194304` 时约 1 GiB）。
> `daemon dryrun` 的 `pre-allocated` 已计入以上全部区域，可直接用来核对磁盘；
> 启动后也可用 `systop daemon status` 的 region 表核对真实占用。

> PMU 的架构、线程模型、文件格式与 CLI 详见 [pmu.md](pmu.md)。

### `[trigger]` — eBPF 触发告警

| 字段 | 类型 | 默认值 | 说明 |
|------|------|--------|------|
| `enabled` | bool | `false` | 是否启用 eBPF 告警子系统 |
| `output` | string | `<output_dir>/trigger.log` | 告警日志输出路径 |
| `max_size` | string | `"10M"` | 告警日志文件最大大小 |
| `max_files` | u32 | `5` | 告警日志最大保留文件数 |
| `rate_limit` | u64 | `100` | 全局限流：每个规则每分钟最大事件数（0=无限） |
| `script` | string | 无 | 事件触发后执行的脚本路径（可被 per-rule 覆盖） |
| `script_timeout_sec` | u64 | `10` | 脚本执行超时（秒），超时后 SIGKILL |
| `script_max_concurrent` | usize | `4` | 最大并发脚本执行数 |
| `rules[].name` | string | 必填 | 告警规则名称（对应内置 eBPF 程序） |
| `rules[].enabled` | bool | `true` | 该规则是否启用 |
| `rules[].threshold_us` | u64 | 规则默认值 | 规则阈值（us），含义因规则而异 |
| `rules[].filter_comm` | string | `""` | 进程名过滤（空=全部） |
| `rules[].exclude_comm` | string | `""` | 进程名排除过滤（逗号分隔，如 `"ksoftirqd,migration"`） |
| `rules[].rate_limit` | u64 | 继承全局 | Per-rule 限流覆盖（事件数/分钟） |
| `rules[].script` | string | 继承全局 | Per-rule 脚本覆盖（优先于全局 script） |
| `rules[].syscall_ids` | string[] | 内置默认集合 | 仅 `long_syscall`：要计时的系统调用（名称或编号，如 `["read", "333"]`）。名称表按架构选择（x86_64 / aarch64）；其它架构只能写编号 |

内置规则名：`sched_delay`、`long_vmexit`、`long_dstate`、`long_syscall`。
其他名字会被判为 unknown rule 并跳过（仅打一条 warn 日志）。详见 [trigger.md](trigger.md)。

## 各模块独立采集频率（Per-Module Interval）

> **设计目标**：不同模块的数据变化频率和采集开销差异很大。例如 CPU 指标变化快且采集轻量，
> 适合每秒采集；而 VMM/Process 模块需要遍历大量进程，开销较重，每 60 秒采集一次即可。
> 每个模块有合理的内置默认采集间隔，用户也可以通过配置文件 `[module.intervals]` 自定义覆盖。

### 各模块默认采集间隔

| 模块 | 默认 interval | 说明 |
|------|--------------|------|
| `cpu` | 1s | 核心指标，变化快，采集轻量 |
| `mem` | 60s | 内存变化慢 |
| `irq` | 10s | 中断变化适中 |
| `net` | 10s | 网络统计 |
| `io` | 10s | 磁盘统计 |
| `vmm` | 60s | 需遍历 QEMU 进程，开销重 |
| `msr` | 10s | 性能计数器 |
| `process` | 60s | 需遍历所有 PID，开销重 |

### 配置方式

```toml
# 在配置文件中设置各模块采集间隔
[module]
enabled = ["cpu", "mem", "irq", "process"]

[module.intervals]
cpu = 1       # 每 1 秒
mem = 5       # 每 5 秒（覆盖默认 60 秒）
irq = 10      # 每 10 秒
process = 30  # 每 30 秒（覆盖默认 60 秒）
```

**规则**：
- 值为整数秒（最小 1 秒）
- 模块名与 `[module].enabled` 中的名称一致（如 `cpu`、`mem`、`irq`、`net`、`io`、`vmm`、`msr`、`process`）
- 未指定的模块使用各模块内置默认值（见上表），而非全局 `tick`
- 内部实现为 tick 倍数：`interval_ticks = module_interval_sec × 1000 / base_interval_ms`

### 调度机制

```
基础 interval = 1000ms (1 tick = 1s)
[module.intervals]: cpu=1, mem=3, irq=5

tick:  0   1   2   3   4   5   6   7   8   ...
cpu:   ✓   ✓   ✓   ✓   ✓   ✓   ✓   ✓   ✓   每 1 tick
mem:   ✓           ✓           ✓           每 3 ticks
irq:   ✓                   ✓               每 5 ticks
```

`TaskScheduler` 维护内部 `cycle_count` 计数器，每个 cycle 中只执行
`cycle_count % interval_ticks == 0` 的任务。未执行的任务不消耗任何 CPU，
也不会产生 snapshot 记录。
