# Daemon 总览

[English](../../en/daemon/overview.md)

daemon 将周期指标录制、PMU 采样、eBPF 告警和可选 taskstate 时间线拆成独立组件。普通实时监控不需要启动 daemon。

## 专题索引

| 文档 | 内容 |
|---|---|
| [配置](config.md) | TOML 字段、默认值、轮转与保留 |
| [CPU 预算](cpu_budget.md) | 协作式采集、yield 和外部调度 |
| [PMU](pmu.md) | per-NUMA 采样、`.pmu`、导出与火焰图 |
| [Process](process.md) | 进程录制和后端选择 |
| [Replay](replay.md) | `.dat` 回放、时间导航和标记 |
| [Trigger](trigger.md) | 四种 eBPF 告警规则、日志和脚本 |
| [Timeline](timeline.md) | taskstate 环与调度时间线 SVG |
| [perf 与符号](perf.md) | 当前 perf 记录和用户态符号路径 |

## 组件和线程模型

```text
daemon
├─ Module scheduler
│   └─ enabled modules → snapshot collection
│       → systop-recorder worker → .dat rotation / retention
├─ PMU component
│   ├─ Ring Readers → per-NUMA sample rings
│   ├─ Dict Writer → embedded callchain dictionary
│   └─ Systop Writer → task identities + MmapSlot + filename ring
├─ trigger-monitor thread
│   └─ eBPF ring fds + shutdown eventfd + 1s timer → trigger.log
└─ optional taskstate writer
    └─ target-thread waits → timeline-*.taskstate ring
```

| 组件 | 输出 | 生命周期 |
|---|---|---|
| Module | 默认 v2 LZ4 `.dat` | 时间轮转、年龄和可选总容量清理 |
| PMU | 单一内嵌字典的 `.pmu` | 固定环和有界区域，默认复用兼容文件 |
| Trigger | 文本 `trigger.log` | 按大小轮转 |
| Timeline | `timeline-*.taskstate` | 固定环，复用时清理受管旧文件 |

当前 writer 只有 `SyscallFileWriter` 与 `MmapRingWriter`。模块录制由独立 recorder worker 压缩和落盘，不是主调度线程同步写整个文件。Trigger 在独立线程中直接写日志，PMU 和 timeline 也不走模块的统一写入路径。

## 进程生命周期

默认启动使用 double-fork 和 `setsid` 脱离终端，子进程通过 pipe 回传 PID。`--foreground` 用于调试或 systemd 托管。SIGTERM/SIGINT 触发优雅退出；`daemon stop` 等待收尾，`stop --force` 直接 SIGKILL 并跳过最终刷盘。

| 文件 | 路径 | 用途 |
|---|---|---|
| PID | `/var/run/systop.pid` | 防止重复启动，供 status/stop 定位 |
| 状态 | `/dev/shm/systop.status` | **TOML**，不是 JSON；位于 tmpfs |

强停时，尚未写出的 `.dat` 块会丢失；mmap 的 `.pmu` 页仍由内核管理，但 header 游标可能尚未覆盖最新样本。不要把强停当成常规停止方式。

## 支持的 daemon 模块

| ID | 模块 | 主要来源 |
|---|---|---|
| 0 | CPU | `/proc/stat` |
| 1 | VMM | QEMU/KVM 任务与宿主数据 |
| 2 | Process | 任务后端与 `/proc/<pid>` |
| 3 | IRQ | `/proc/interrupts`、softirqs |
| 4 | MSR | perf 性能计数器 |
| 5 | Network | `/proc/net/dev` 等 |
| 6 | IO | `/proc/diskstats` 等 |
| 7 | Memory | `/proc/meminfo`、NUMA |
| 8 | Home | 保留枚举值 |
| 9 | Numa | 保留枚举值；当前 daemon 工厂不创建它 |

cgroup、latency、topo 没有 Module ID 或 daemon 工厂分支。完整录制与回放支持范围见[回放文档](replay.md)。

## 常用命令

```bash
sudo systop daemon dryrun --config /etc/systop/daemon.toml
sudo systop daemon start --config /etc/systop/daemon.toml
sudo systop daemon status
sudo systop daemon stop

systop replay --from '2026-01-01 12:00:03' /var/log/systop/systop-20260101-120000.dat

systop pmu convert --input /var/log/systop/pmu-20260101-120000.pmu \
  --output perf.data --from '2026-01-01 12:00:00' --to '2026-01-01 12:01:00'
systop pmu ps --input /var/log/systop/pmu-20260101-120000.pmu \
  --from '2026-01-01 12:00:00'
systop pmu view --input /var/log/systop/pmu-20260101-120000.pmu
```

`daemon start` 的控制参数只有 `--config`、`--foreground`、`--clean`；模块和输出目录在 TOML 中配置。PMU `convert` 的 `--from` 必填，`--to` 默认向后 60 秒；`ps` 的输入参数是 `--input`，没有 `-i` 短别名。

## 实现入口

| 职责 | 位置 |
|---|---|
| 组件注册与主循环 | `src/daemon/mod.rs`、`runtime.rs` |
| 配置解析 | `src/daemon/config.rs`、`module/config.rs`、`pmu/config.rs` |
| 模块调度 | `src/daemon/scheduler.rs`、`module/runtime.rs` |
| 录制与回放 | `src/daemon/module/{recorder,pipeline,storage,player,replay}.rs` |
| PMU 数据面 | `src/daemon/pmu/core/` |
| PMU 转换与分析 | `src/daemon/pmu/{convert,flame,ps,view}/` |
| Trigger | `src/daemon/trigger/` |
| Timeline | `src/daemon/timeline/taskstate/` |

总体模块边界见[架构文档](../architecture.md)。
