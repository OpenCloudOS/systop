# 监控模块与指标

[English](../en/modules.md)

本文按模块说明当前数据来源、指标口径和主要交互。工具呈现观测值，不自动输出根因。命令行和 daemon 支持范围不同；daemon 模块见[总览](daemon/overview.md)。

## USE 摘要

`cpu`、`mem`、`io`、`net` 顶部按 Utilization → Saturation → Errors 展示，建议按 Errors → Saturation → Utilization 判读：先看错误或降级，再看排队/停顿，最后看忙碌程度。

| 模块 | Utilization | Saturation | Errors / 降级 |
|---|---|---|---|
| CPU | busy、usr/sys、irq/si、iowait、freq | load/cpu、psi-cpu、steal | 频率异常核数 |
| Memory | used、slab、hugetlb | PSI、直接回收、swap、compaction 失败 | OOM、THP 失败等内核计数 |
| IO | IOPS、吞吐、util | aqu-sz、await、inflight、PSI | 当前数据源没有可靠错误计数，显示不支持而非 0 |
| Network | 速率、链路带宽占比 | 重传、listen drop、timeout、orphan、tw、time_squeeze | 接口和协议错误/丢包、backlog 丢包 |

load、PSI 和接口详情的 qdisc 数据属于外部/live-only 信号，不写入模块 `.dat` payload；replay 中显示未录制而不是 0。配色只用于提醒，阈值不是通用 SLA。

## CPU（`cpu`）

来源：`/proc/stat`、`cpufreq` sysfs 和拓扑 sysfs。

- `user` / `nice` 按 `top` 口径保留 guest/guest_nice；guest 是其子集，不重复相加。
- 分母不重复加入 guest；`busy = 100% - idle`，因此包含 iowait，iowait 仍单独展示。
- 支持每核百分比、频率和 Socket/Core/NUMA/online 信息；**没有 `cstate_residency` 采集字段**。
- 热力图和表格用于大规模 CPU；`Tab` / `Shift-Tab` 切指标，`m` 切视图，`s` / `S` 改排序。方向键按当前布局移动选核光标，`PgUp` / `PgDn` 整页跳转；切换指标、排序或视图后仍选中同一个 CPU。
- 在总览中按 `Enter` 可查看最近一秒在该核运行过的进程，再按 `Enter` 进入进程详情。成员不再由 affinity 推断，而由 `sched/sched_switch` eBPF 程序在任务切出时累计 `TID × CPU` 的运行纳秒数；用户态每秒取目标 CPU 的累计差值，并补上当前仍在运行任务的未完成片段。
- `CPU%` 是该进程在该核上的精确运行时间占比，100% 等于占满一个逻辑核；同一进程的多个 TID 会相加。`RUN/TOTAL` 是本区间实际运行的 TID 数与进程总线程数，`PID` / `PPID` / `USER` / `STATE` / `NICE` / `COMMAND` 从 procfs 解析。当前不拆 usr/sys。引擎内部仍用同一采样窗口的 `TOTAL`（`/proc/stat` 的 `100% - idle`）与 `TASKS`（BPF 任务 CPU% 之和）做对账；`OTHER = TOTAL - TASKS` 主要来自 iowait、steal、jiffy 量化/采样边界、首次基线、LRU map 容量和 IRQ/SOFTIRQ 归属重叠。这些细节不再显示在页头。页头按 mpstat 风格展示同窗口的 user / nice / sys / irq / softirq / iowait / idle 百分比；TOTAL/TASKS/OTHER/GAP 仅保留在引擎和自测对账中，不再铺在界面上。自测用例分别验证无 iowait/steal 时两者相等，以及有 BPF 权限时的端到端对账。
- BPF 程序只在打开列表时加载和附着，离开后卸载，不写入录制；需要 BPF tracepoint 附着权限。加载或附着失败时显示明确错误，不回退到 affinity 列表。回放中 CPU 总览会提示该功能仅支持实时数据。

```bash
systop cpu
systop cpu --per-page 64
```

## Memory（`mem`）

来源包括 `/proc/meminfo`、NUMA 节点 `meminfo`、节点 `hugepages` 和 `/proc/vmstat`。

- 展示 total/free/available、swap、dirty/writeback、slab、页表、CMA、HugeTLB/THP 等可用字段。
- 饱和度来自直接回收、swap、compaction、PSI 等；OOM/THP 失败是累计内核计数。
- 大页按节点和尺寸显示。

当前 `mem` 模块**没有独立的按 RSS 进程视图或 Enter 进程详情**。需要进程内存时使用总览页 Process 列表。

## VMM（`vmm`）

适用于 KVM/QEMU 宿主机，普通 Linux 主机没有 VM 时显示无 VM，不影响其他模块。

| 指标 | 当前来源与口径 |
|---|---|
| VM 名称 / UUID / vCPU 数 | QEMU 命令行的 `-name` / `-uuid` / `-smp` |
| 内存虚拟大小 | `/proc/<pid>/statm` 的 `size`；不是 `-m` 配置内存 |
| RSS | `statm` 的 resident 字段 |
| THP | `smaps_rollup` 的 `AnonHugePages` 汇总 |
| HugeTLB | `status` 的 `HugetlbPages` |
| QEMU 总 CPU | 进程和线程 `/proc` 时间差 |
| vCPU guest / host | 线程 `gtime` 与总时间的分解；多 vCPU 可超过 100% |
| 其他线程 | 主循环、iothread、worker 等非 vCPU 线程 |
| exit 原因 | 可用时通过 `kvm:kvm_exit` eBPF 统计；否则回退到可见 debugfs 计数 |

没有 `hugepage_2m_count`、`hugepage_1g_count` 或 `thp_enabled` 录制字段。exit 原因和速率依赖 tracepoint、权限与架构；回退到 debugfs 时不要期待同样完整的原因分解。

列表显示 VM、CPU/GUE/HYP/OTHER、内存和 exit；详情可查看 debugfs 文件、exit 原因和线程。`Tab` / Enter 进入详情，`e` / `E` 切换 exit 数据源，`v` 切换滚动面板。

## IRQ（`irq`）

来源为 `/proc/interrupts`、`/proc/softirqs`、`/proc/irq/<N>/smp_affinity_list` 和 `effective_affinity_list`。

- 显示每 CPU 累计计数、本区间增量、总增量和亲和性。
- 列表可按增量等排序，重排后光标尽量跟随同一 IRQ 身份。
- CPU 过滤只统计指定 CPU；输入模式独占文本字符。

```bash
systop irq
systop irq --softirq
systop irq --cpu 0-15
```

`Tab` / `Shift-Tab` 切硬/软中断，`c` 输入 CPU 过滤，`r` 是软中断别名。各模块增量与速率的时间口径见[总览页](homepage.md)。

## Network（`net`）

来源为 `/proc/net/dev`、`/sys/class/net/<dev>/statistics/`、接口 speed/type、`/proc/net/snmp`、`netstat`、`sockstat`、`/proc/net/softnet_stat`、`/proc/softirqs`、`/proc/stat`、`net.core` sysctl、NAPI/RPS sysfs 配置，以及 `RTM_GETQDISC` netlink dump。

- 接口字节、包、错误、丢弃、FIFO、collision 等计数和速率；
- TCP/UDP/IP 与 socket 状态，包括重传、listen drop、timeout、orphan、tw 等可用字段；
- 物理和虚拟接口按类型区分，虚拟接口可隐藏。
- 默认 Overview 顶部有 `softnet` 摘要行，展示 proc/drop/squeeze/NET_RX 总速率和 `[n]` 入口提示；`Softnet` 视图按 CPU 展示 processed、dropped、time_squeeze、RPS IPI、flow limit、backlog 速率，以及 NET_RX 软中断、si% 和 ksoftirqd / threaded NAPI 线程 CPU%。这里 RPS 是 Receive Packet Steering，`received_rps` 计的是 RPS IPI / backlog 唤醒次数而不是包数。旧内核缺少的列显示 `n/a`；首页只读取 softnet_stat 汇总。
- 接口详情列出该设备的 qdisc 实例（`TCA_KIND`、parent/handle）及 sent 字节/包数、drops、overlimits、requeues、qlen、backlog。优先用 `TCA_STATS2`，旧内核回退到 `TCA_STATS`（此时 requeues 显示 `n/a`）。只 dump 当前详情设备，每 2 秒刷新；这是 live-only 数据，不录制到 `.dat`，回放时显示未采集。`j`/`k` 滚动 qdisc 列表。
- 诊断规则包括 backlog 丢包、持续预算耗尽、软中断过载、flow limit、RX 负载不均和 ksoftirqd / NAPI 线程打满。不使用 eBPF，也不联动 trigger。

当前**没有** `tx_queue_len`、`tx_timeout`、`vhost_net_*` 或 `bridge_fdb_entries` 的统一采集字段。`Tab` 循环切换接口/协议/softnet，`v` 切虚拟接口，`p` 进入协议统计，`n` 进入按 CPU 的 softnet 视图。

## IO（`io`）

来源为 `/proc/diskstats` 或块设备 sysfs，以及 `/proc/<pid>/io`。

| 指标 | 口径 |
|---|---|
| `r/s`、`w/s` | I/O 次数差 / 实际间隔 |
| 读写字节速率 | 扇区差 × 512 / 间隔 |
| merge 速率 | merge 计数差 / 间隔 |
| `r_await`、`w_await` | 对应 I/O ticks 差 / I/O 次数差，ms |
| `aqu-sz` | 加权队列时间差 / 间隔 |
| `%util` | `io_ticks` 差 / 间隔 |
| 进程 I/O | `rchar/wchar`、系统调用、实际 `read_bytes/write_bytes`、cancelled write |

当前没有 `svctm` 派生指标。`%util` 不是“磁盘饱和度百分比”，多队列设备也不能仅凭它判断瓶颈。`Tab` 切设备/进程，`p` 切分区，`o` 进入进程 I/O。

## MSR / PMC（`msr`）

模块名沿用历史称呼，**当前实际通过 `perf_event_open` 采集硬件性能计数，不直接读取 MSR**。数据源不可用或事件未打开时显示 `N/A`，不是 0；没有软件 `cpu-clock` 回退。

| 指标 | 说明 |
|---|---|
| cycles / instructions / IPC | 指令差 / cycles 差 |
| cache 引用与 miss | x86 和 arm64 使用平台相关事件，标签不能混用 |
| branch / branch miss | 分支与预测失败计数 |
| frontend/backend stall | 分母和合计是否有效由平台模型决定 |
| L1D/DTLB/ITLB/L1I | 与 LLC 不同的独立计数器 |

按真实墙钟间隔换算速率，组读使用 `time_enabled/time_running` 处理 multiplex。在线 CPU 从 sysfs 实际列表获取，不用最大值加一。fd 数受 `RLIMIT_NOFILE` 影响，超过预算会裁剪并报告。

arm64 上通用 cache 事件可能映射到 L1D refill，不能标成 LLC miss。某些平台的 `ll_cache` / `ll_cache_miss` 口径也不能形成合法百分比，此时比值显示 `N/A`，但绝对事件速率仍可展示。旧录制缺少这些语义标记，建议用当前版本重新录制。

`Tab` / `Shift-Tab` 切总览/每核，`d` 进入每核详情。平台实现位于 `src/top/msr/platform/`。

## NUMA（`numa`）

展示节点内存、大页、分配计数和进程页分布。`local%` 不是 PMU 局部性，`/s` 默认不是时间归一化速率；进程扫描默认每 10 tick 且只在 Processes 视图需要时执行。

完整参数、键位和 daemon 边界见 [NUMA 文档](numa.md)。

## PSI（横切指标）

读取 `/proc/pressure/{cpu,memory,io}`，需要 Linux 4.20+ 且启用 `CONFIG_PSI`。任一资源文件可打开即可提供该资源，不是 CPU 文件失败就关闭全部 PSI。

- `some`：至少一个任务因等待资源而停顿的时间比例。
- `full`：可运行任务整体受资源阻塞的比例；CPU full 在 Linux 5.13+ 可能由内核提供，但当前对外 summary/UI 不使用它。
- 当前模块摘要主要使用 `avg10`；采集结构虽计算其他均值或 stall delta，不应写成 UI 已展示完整三档曲线。

PSI 嵌入总览和 CPU/Memory/IO 摘要，没有独立子命令。没有 `[psi]` TOML 配置段；per-cgroup PSI 也未在 cgroup 模块落地。不可用时显示未支持，不影响其他模块。

## Topo（`topo`）

展示 Socket → NUMA → Die → CCX(L3) → Core → Thread 和缓存归属，默认叠加实时利用率。Socket 始终保留，只有无额外分组价值的深层级折叠。`t` / `T` 切静态/实时。详见 [Topo 文档](topo.md)。

## 其他模块

- [cgroup](cgroup.md)：CPU quota/throttle、内存、累计 OOM 和 PID；不支持 daemon 录制。
- [Latency](latency.md)：eBPF bio/runq 直方图；off-CPU 和 daemon 录制未实现。
- [Process 录制](daemon/process.md)：daemon 的进程后端、保留字段和回放。
