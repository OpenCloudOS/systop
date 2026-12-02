# Daemon 配置（TOML）

[English](../../en/daemon/config.md)

`daemon start` 必须通过 `--config` 指定 TOML 文件。只有 `--foreground` 和 `--clean` 可由 CLI 覆盖；其余运行参数放在配置文件中。顶层未知 section 会被拒绝；`[pmu]` 和 `[timeline]` 内的未知字段也会直接导致解析失败，不能依靠“忽略无效配置”。

## 快速检查与启动

```bash
sudo systop daemon dryrun --config /etc/systop/daemon.toml
sudo systop daemon start --config /etc/systop/daemon.toml
sudo systop daemon status
sudo systop daemon stop
```

调试时可加 `--foreground`。`--clean` 会删除输出目录中受管的 `.dat`、`.pmu`、`timeline-*.taskstate`、日志和 trigger 历史，再创建新文件；它不是无损重启选项。

## 最小示例

```toml
[common]
output_dir = "/var/log/systop"
log_level = "info"
foreground = false

[module]
enabled = ["cpu", "mem", "irq", "net", "io", "process"]
tick = 1000
data_rotate_min = 30
max_age_hours = 24
max_total_mb = 4096
compress = true
block_size_kb = 1024
queue_capacity = 256

[module.intervals]
cpu = 1
mem = 60
irq = 10
net = 10
io = 10
process = 60

[pmu]
enabled = false

[trigger]
enabled = false

[timeline]
enabled = false
```

仓库根目录的 `config-perf.toml` 和 `config-virt.toml` 是更完整的场景示例。使用前先检查输出目录、PMU 预分配空间和保留策略；`config-virt.toml` 的 `[module].enabled` 默认为空。

## `[common]`

| 字段 | 默认值 | 说明 |
|---|---|---|
| `output_dir` | `/var/log/systop` | `.dat`、默认 PMU、timeline 和默认 trigger 输出目录 |
| `foreground` | `false` | 是否前台运行，CLI `--foreground` 可覆盖 |
| `log_level` | `info` | `error` / `warn` / `info` / `debug` / `trace` |
| `log_dir` | `output_dir` | 未显式设置时日志写入输出目录 |
| `clean` | `false` | 启动前清理受管旧数据，CLI `--clean` 可覆盖 |
| `arena_max_mb` | 不限 | mimalloc 总 arena 硬上限；超出会分配失败并中止 daemon |
| `max_collect_time_us` | `500` | 模块采集预算，10–1000 µs；也可放在 `[module]` |

`arena_max_mb` 必须高于实测稳态 RSS 并留足余量。开启 `live_dwarf_unwind` 时该硬上限会被忽略。采集预算不是强制超时：预算耗尽后，已开始任务仍会完整执行，不会中途取消。

## `[module]`

| 字段 | 默认值 | 说明 |
|---|---|---|
| `enabled` | `[]` | 模块列表；`["all"]` 展开为全部支持的 daemon 模块 |
| `tick` | `1000` | 调度基准，毫秒 |
| `intervals.<模块>` | 见下表 | 模块独立采集间隔，整数秒 |
| `data_rotate_min` | `30` | `.dat` 轮转间隔，分钟 |
| `max_age_hours` | `24` | 文件最大保留时长 |
| `max_total_mb` | `0` | 全部 `.dat` 总大小上限，0 表示不按容量删除 |
| `compress` | `true` | v2 LZ4 块；false 为 v1 裸记录 |
| `block_size_kb` | `1024` | 每个块的未压缩大小，16–65536 KiB |
| `queue_capacity` | `256` | 录制队列槽位，8–65536；满时丢最旧快照 |

默认模块间隔为：CPU 1 秒，Memory 60 秒，IRQ/Network/IO/MSR 10 秒，VMM/Process 60 秒。实际调度按 tick 倍数执行。没有 `[module].bind` 配置；写入该字段不会设置绑核。

`cgroup`、`lat`、`topo` 和 `numa` 不是当前 daemon 模块，加入 `enabled` 不会获得对应录制。

## `[pmu]`

**PMU 在配置缺省时也默认启用。** 不需要采样或不愿预分配磁盘时，必须显式写 `enabled = false`。

| 字段 | 默认值 | 说明 |
|---|---|---|
| `enabled` | `true` | PMU 总开关 |
| `mode` | `freq` | `freq` 或 `period`；长期 profiling 通常优先 period |
| `freq` | `99` | freq 模式采样频率，99–9999 Hz |
| `period` | `10000000` | period 模式事件间隔，1000–1000000000 |
| `event` | `cycles` | `cycles` / `instructions` / `cache-misses` / `branch-misses` |
| `output` | 自动命名 | 可显式指定 `.pmu` 路径 |
| `ring_buffer_total_mb` | `512` | 全 NUMA ring 总量，至少 1 MiB |
| `callchain_dict_region_mb` | `512` | 内嵌调用栈字典，按 2 MiB 向下对齐 |
| `metadata_filename_ring_mb` | `4` | 内嵌文件名有界环 |
| `mmap_pool_mb` | `0` | 0 使用内置上限，并非无限制 |
| `mmap_events` | `true` | 记录运行时 `PERF_RECORD_MMAP`，用户符号需要它 |
| `perf_ringbuf_kb` | `64` | 每 CPU perf ring 大小 |
| `live_dwarf_unwind` | `false` | 采集时 DWARF 用户栈展开，有额外 CPU 成本 |
| `dwarf_stack_size` | `8192` | 栈快照大小，512–65536 字节 |
| `exclude_idle` | `true` | 排除 idle 样本 |
| `exclude_user/kernel/hv` | `false` | 按执行上下文过滤 |
| `exclude_host/guest` | `false` | host/guest 过滤；两者同时 true 会没有样本 |
| `target_cpus` | 全部 | CPU set，如 `"0-3,8"`；不是 `bind` |
| `target_pids` | 全部 | `i32` PID 列表 |
| `ring_reader_threads` | `percore` | `percore` 或 `pernuma`，非法值回退并告警 |
| `ring_yield_budget` 等三个 budget | `0` | 0 表示不主动 yield |
| `chunk_size_kb` | `16` | ring 发布 chunk 大小 |
| `task_pid_generation_depth` | `4` | 每个 PID/TID 保留的生命周期代数 |
| `task_queue_capacity_per_cpu` | `128` | 有界任务事件队列的每 CPU 容量 |
| `dict_queue_capacity_per_cpu` | `128` | 有界字典写队列的每 CPU 容量 |

`.pmu` 磁盘占用还包括字典、文件名环、MMAP 池和 PID 代际数组，不等于 `ring_buffer_total_mb`。以 `daemon dryrun` 的 pre-allocated 估算和 `daemon status` 的实际 region 为准。

默认复用输出目录中最新的兼容 PMU 文件。除事件和 ring 参数外，还会校验格式版本、两个字典区大小、MMAP 池和 PID 记录容量等布局字段；不兼容会拒绝启动，不会静默删除旧文件。复用只重建 Bloom 和写游标等持久状态，大量 per-session 统计会清零。

不存在 `record_symbols`、`sla_threshold_us`、`sla_log_rate_limit_secs`、`wakeup_events` 或 `bind` 配置项。写入这些字段会使 PMU 配置解析失败。

## `[trigger]`

```toml
[trigger]
enabled = true
output = "/var/log/systop/trigger.log"
max_size = "10M"
max_files = 5
rate_limit = 100
script_timeout_sec = 10
script_max_concurrent = 4

[[trigger.rules]]
name = "sched_delay"
enabled = true
threshold_us = 10000
```

内置规则为 `sched_delay`、`long_vmexit`、`long_dstate`、`long_syscall`。规则省略 `enabled` 时默认 true；若希望关闭热路径上的 `long_syscall`，必须显式写 false。`max_files >= 1` 表示当前文件加最多 `max_files - 1` 个轮转文件，即总数最多 `max_files`。规则细节和脚本环境变量见[触发器文档](trigger.md)。

## `[timeline]`

```toml
[timeline]
enabled = true
target_pids = [1234]
capacity_mb = 64
sleep_threshold_us = 10000
dstate_threshold_us = 10000
runnable_threshold_us = 10000
```

`target_pids` 在启用时必填；最多 1024 个非零 TGID。`capacity_mb` 为 1–4096，阈值必须为正。启用 timeline 还要求 PMU 和 `mmap_events = true`。配对和清理规则见[timeline 文档](timeline.md)。
