# 总览页（`home`）

[English](../en/homepage.md)

不带子命令运行 `systop` 即进入总览页。页面将资源摘要和进程/线程列表放在同一屏，用颜色提示负载，并可直接进入子模块。它用于发现线索，不自动给出根因结论。

## 启动

```bash
systop
systop home
systop --interval 2000
systop --interval 2000 home
```

`--interval` 是根参数，必须放在 `home` 之前；`systop home --interval 2000` 无效。默认间隔为 1000 ms。

## 页面组成

上半区是随可用数据变化的资源摘要，下半区是进程列表，底部是帮助或输入状态。终端宽度不足时会省略低优先级字段，而不是换行破坏布局。

| 面板 | 主要内容与口径 |
|---|---|
| Header | 主机名、内核/架构、uptime、load、当前时间；配置了 crashkernel 时可显示 kdump 状态 |
| PRC | 进程/线程状态、运行/睡眠/僵尸数、fork 等计数；没有已实现的全系统 exit 计数 |
| CPL | load1/5/15、上下文切换、中断、CPU 数；`csw` / `intr` 是本采集间隔的计数差 |
| CPU | 按所有 CPU 总容量显示 user/system/irq/softirq/idle/iowait/steal/guest，以及频率；多核总百分比可超过 100% |
| MEM | total/available/used、buffer/cache/slab/dirty 等；used 为 total - available |
| IRQ | 硬中断和主要 SoftIRQ 的本区间增量 |
| NUMA | 多节点时显示节点数、分配计数差、本地分配比例、节点内存和大页 |
| NET | 接口数、收发字节/包速率、TCP 连接与重传、最忙接口 |
| DSK | 设备数、读写 IOPS/吞吐、按 util 选出的最忙设备 |
| PMC | perf_event 可用时显示 IPC 和平台支持的 cache/branch/stall 指标；不可用时明确标记 |
| VMM | VM/vCPU 数、聚合 RSS、大页 VM 数和**所有 VM 聚合 exit 速率**；不是前两名 VM 列表 |
| PSI | CPU/内存/IO 的 `avg10` 压力摘要，支持情况取决于内核 |

两个容易误读的地方：

- IRQ 和 NUMA 摘要中的 `/s` 当前只是相邻采集的计数差，未按实际间隔归一化；tick 为 1 秒时才等于每秒速率。
- NUMA `local%` 是 `Δlocal_node / (Δlocal_node + Δother_node)` 的**分配计数比例**，不是实测内存访问命中率或带宽比例。

PMC 的当前数据源只有 `perf_event` 或 unavailable；`/dev/msr` 只是遗留标签，不是可用回退。

## 进程与线程列表

主要列包括 PID/TID、USER、CPU%、SYSCPU、USRCPU、GUEST、MEM%、RSS、VIRT、状态、nice、线程数、最近 CPU、IO_R/IO_W 和 COMMAND。

CPU% 使用 `/proc/stat` 的聚合 tick 差：

```text
per_cpu_delta = Δtotal_cpu_ticks / nrcpu
CPU%          = Δ(utime + stime) / per_cpu_delta × 100
```

`USRCPU` 与 `top` 一样保留内核已计入 utime 的 guest 时间，`GUEST` 是其中的子集，不再额外相加。进程视图按 TGID 聚合线程；线程视图显示每个 TID。首次出现或 PID 生命周期变化时不伪造差值，异常差值有范围和线程数上限检查。

实时总览对完整候选列表排序，不是“只保留 top 200”。`s` 循环排序列，`S` 反转方向；`y` / `Y` 切换进程/线程。`I` 打开命令名子串或 PID 前缀过滤，Enter 应用、Esc 取消输入。`a` 按进程最近运行 CPU 过滤。

## 进程详情

选中进程或线程后按 Enter 进入，详情包含：

- 身份、CPU/内存/IO、完整命令行、cgroup、wchan 和调度信息；
- 可展开的 `/proc/<pid>/fd` 列表，socket 可补充 TCP 地址；fd 列表在进入或手动刷新时读取，不随每 tick 全量扫描；
- 基于 `perf_event_open` 的实时热点函数和调用栈，目标进程退出后保留最后数据并标记为过期。

当前 profiler 绑定目标 PID/TID，`inherit = 0`，不自动覆盖所有子线程；要分析不同线程可从线程视图分别进入。采样类型包含 IP、TID 和 CALLCHAIN，默认 999 Hz，perf ring 为 128 个数据页。硬件 `cycles` 打不开或探测到无法实际运行时回退软件 `cpu-clock`；界面的 `event` 只显示实际打开并生效的事件，不会声称未请求的 `:ppp` 精度。

| 按键 | 功能 |
|---|---|
| `Enter` / `→`、`←` | 展开 / 折叠调用栈 |
| `f` / `F` | 展开 / 折叠打开文件 |
| `r` / `R` | 重新读取 fd 和 maps |
| `s` / `S` | 清空采样重新累计 |
| `h` / `H` | 帮助 |
| `Esc` / `Backspace` | 关闭帮助或返回列表 |
| `q` / `Q` | 退出 |

热点采集受 `perf_event_paranoid`、root/CAP 和 `kptr_restrict` 等限制；不可用时仍可查看进程信息与 fd。映射和 ELF 缓存不保证覆盖所有运行时 JIT/新库变化。

## 总览导航

| 按键 | 模块 |
|---|---|
| `c` / `C` | CPU |
| `m` / `M` | Memory |
| `v` / `V` | VMM |
| `i` | IRQ |
| `n` / `N` | Network |
| `d` / `D` | IO |
| `p` / `P` | MSR/PMC |
| `u` / `U` | NUMA |
| `g` / `G` | cgroup |
| `t` / `T` | Topo |
| `l` / `L` | Latency（构建启用 eBPF 时） |
| `Enter` | 进程详情 |
| `r` / `R` | 只重绘，不强制额外采集 |
| `q` / `Q` | 退出 |

## 采集实现

总览进程后端自动选择 `task_iter`（Linux 5.8+ 及可用性检查）或 procfs，当前 selector 没有独立 taskstats/eBPF 后端。进程和其他 collector 一样每个 tick 更新；进程 I/O 数据可复用到 IO collector，避免重复读取。

实现位于 `src/top/home/`：collector 负责聚合，process/process_detail 负责进程视图，process_profiler 负责 perf 采样，background/view 负责键位和渲染。通用键位见[键位规范](keybindings.md)，各模块指标见[模块参考](modules.md)。
