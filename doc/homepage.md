# Homepage 总览模块 (`home`)

## 设计理念

参考 atop 的全系统总览页面设计思路，systop 的 homepage 作为**默认入口页面**，一屏展示系统全貌摘要信息，并可通过快捷键快速跳转到各子功能模块的详细视图。

atop 风格的核心特点：
- 固定高度的多行摘要区域，每行展示一个子系统的关键指标
- 信息密度高，一屏即可掌握系统全貌
- 颜色高亮异常/高负载指标，便于快速定位问题

systop homepage 在此基础上增加：
- 快捷键导航到子模块详情页
- **上下分区布局**：上半部分为资源利用率摘要（CPU/MEM/IRQ/NUMA/NET/DISK/MSR/VMM），下半部分为系统进程 TOP 列表
- 进程列表的每一列都可排序：`s` 循环切列，`S` 反转升降序；支持进程/线程视图切换
- 进程过滤功能：按 `I`（大写）打开过滤输入框，通过 command 或 PID 过滤进程
- **进程详情功能**：选中进程/线程后按 `Enter` 进入详情界面，展示进程信息+热点函数

## 布局设计

整体分为**上下两区**：
- **上半区（资源摘要）**：紧凑的多行摘要，每个子系统 1 行，各面板无间隔紧密排列
- **下半区（进程列表）**：系统进程 TOP 列表，填充剩余终端空间，支持滚动
- **底部帮助栏**：固定 1 行，显示快捷键提示；过滤模式下替换为过滤输入框

```
┌─ systop ────────────────────────────────────────────────────────────────────┐
│ prod-kvm-host-01  5.15.0-91/x86_64  up 15d 3h 42m  load 2.31 1.87 1.65  12:34:56  kdump:active resv:256M │
│ PRC   | sys         2.92s | user        4.09s | #proc        3238 | #trun           1 | #tslpi       1011 | #tslpu          1 | #zombie         0 | clones       2205 | #exit        1974 |
│ CPL   | avg1         2.60 | avg5         2.99 | avg15        3.02 | csw           203K | intr         101K | numcpu        128 |
│ [C]PU | sys           57% | user          64% | nice           1% | irq            4% | softirq        2% | idle       12675% | wait           0% | steal          0% | guest          4% | curf       2.6GHz | curscal     100% |
│ [M]EM | tot        512.0G | free        98.5G | used       384.2G | buf          2.1G | cache       89.3G | slab         4.2G | dirty       12.5M |
│ [I]RQ | total     125.4K/s | top     virtio0  | virtio0     23.5K | si_rx     45.2K/s | si_tmr    32.1K/s | si_sched  28.4K/s |
│ N[U]MA| nodes          4 | local          95% | hit       1.2M/s | miss        1.2K/s | N0mem        75% | N1mem        62% | N2mem        88% | N3mem        45% |
│   HP  | N02M       64/128 | N12M       48/128 | N22M      112/128 | N32M       32/128 |
│ [N]ET | ifaces         8 | rx        1.2G/s | tx        456M/s | rxp       125K/s | txp        98K/s | tcpest       1024 | retrans     0.2/s | top          eth0 |
│ [D]SK | devs           6 | r_iops     12K/s | w_iops      8K/s | read       456M/s | write      128M/s | top     sda(42%) |
│ [P]MC | src     perf_ev | ipc          1.23 | llcmiss       2.3% | br_miss      0.5% | stallfe      5.2% | stallbe     12.3% |
│ [V]MM | vms           24 | vcpus        192 | rss       320.5G | hp_vm       24/24 | web-01    4523/s | db-03     2891/s |
│ ─── Process Top (sort: CPU%↓, view: process) ──── 142 tasks, 3 running ────
│  PID     USER     CPU%↓   SYSCPU  USRCPU   GUEST   MEM%     RSS     VIRT    S  NI   THR   CPUNR   IO_R     IO_W  COMMAND
│ 3821  qemu       89.2    4.3   84.9    0.0   6.3   32.5G   64.0G   S   0   16    73   1.2M    256K qemu-system-x86_64
│ 3822  qemu       72.1    3.1   69.0    0.0   6.1   31.2G   64.0G   S   0   16    21   512K    128K qemu-system-x86_64
│ 1024  mysql      45.3    2.0   43.3    0.0   2.1   10.8G   12.0G   S   0    8    65   2.5M    1.0M mysqld
│  892  root        8.7    1.2    7.5    0.0   0.3    1.5G    2.2G   S   0    4   100    10K     20K kubelet
│  401  root        3.2    0.5    2.7    0.0   0.1   512M     1.0G   S   0   12    88    50K     10K containerd
│  ...  ...        ...   ...    ...    ...    ...   ..  .. ...
├─────────────────────────────────────────────────────────────────────────────┤
│ c/m/v/i/n/d/p/u: module │ s: sort column, S: reverse [CPU%↓] │ y: →thread │ I: filter │ Enter: detail │ ↑↓: scroll │ r: refresh │ q: quit │
└─────────────────────────────────────────────────────────────────────────────┘
```

**布局分割策略**：
- 上半区（资源摘要）：动态高度，由 `build_upper_zone()` 计算实际行数（约 10-14 行，取决于 NUMA 节点数和 VMM 状态）
- 下半区（进程列表）：分隔标题行 1 行 + 表头 1 行 + 剩余空间动态填充进程行
- Help 栏：固定底部 1 行

**统一列宽布局**：每个 cell 共占 `CELL_W=15` 字符宽度，key 左对齐、value 右对齐共享空间，用 `" | "` 分隔。当 key 短时 value 自动获得更多空间，避免浪费。

## 面板详细设计

### 系统信息栏（Header）— 1 行

| 字段 | 数据源 | 说明 |
|------|--------|------|
| `hostname` | `/proc/sys/kernel/hostname` | 主机名（白色加粗） |
| `kernel/arch` | `/proc/version` + `std::env::consts::ARCH` | 内核版本/架构 |
| `uptime` | `/proc/uptime`（每次刷新重新读取） | 系统运行时间（Xd Xh Xm 格式） |
| `load_avg` | `/proc/loadavg` | 1/5/15 分钟负载（颜色随 load/cpu_count 比值变化） |
| `current_time` | `libc::localtime_r` | 当前时间 HH:MM:SS |
| `kdump` | sysfs + systemctl（启动时一次性探测） | kdump 状态和预留内存（仅在配置了 crashkernel 时显示） |

**kdump 状态颜色**：
- `active`（绿色）：crash_loaded=1 且 kdump 服务 active
- `loaded`（黄色）：crash_loaded=1 但服务未 active
- `inactive`（红色）：crash 未加载

### PRC 面板 — 1 行

进程汇总统计（atop 风格），数据来自 `/proc/stat` delta 计算和进程列表状态统计。

| 字段 | 来源 | 说明 |
|------|------|------|
| `sys` | `/proc/stat` cpu 行 system ticks delta / tick_hz | 系统 CPU 时间（秒） |
| `user` | `/proc/stat` cpu 行 user+nice ticks delta / tick_hz | 用户 CPU 时间（秒） |
| `#proc` | `proc_collector.task_total` | 总进程数 |
| `#trun` | `proc_collector.task_running` | 运行状态进程数（绿色高亮） |
| `#tslpi` | 进程列表 state='S' 计数 | 可中断睡眠进程数 |
| `#tslpu` | 进程列表 state='D' 计数 | 不可中断睡眠进程数（红色高亮） |
| `#zombie` | 进程列表 state='Z' 计数 | 僵尸进程数（红色高亮） |
| `clones` | `/proc/stat` processes delta | 进程 fork 数/间隔 |
| `#exit` | （预留） | 退出进程数（暂未实现） |

### CPL 面板 — 1 行

CPU 负载摘要（atop 风格），含负载均值、上下文切换和中断计数。

| 字段 | 来源 | 说明 |
|------|------|------|
| `avg1` | `/proc/loadavg` | 1 分钟负载均值 |
| `avg5` | `/proc/loadavg` | 5 分钟负载均值 |
| `avg15` | `/proc/loadavg` | 15 分钟负载均值 |
| `csw` | `/proc/stat` ctxt delta | 上下文切换数/间隔 |
| `intr` | `/proc/stat` intr delta | 总中断数/间隔 |
| `numcpu` | `cpu_collector.cpu_count()` | CPU 总数 |

**负载颜色规则**：load/cpu_count < 0.5 绿色，< 0.75 黄色，< 1.0 浅红，≥ 1.0 红色。

### CPU 面板 — 1 行

所有百分比值以**总 CPU 时间**展示（avg × cpu_count），与 atop 一致。

| 字段 | 来源 | 说明 |
|------|------|------|
| `sys` | avg_system × cpu_count | 系统态 CPU 总百分比 |
| `user` | avg_user × cpu_count | 用户态 CPU 总百分比（含 guest，同 `top` 的 `us`） |
| `nice` | avg_nice × cpu_count | nice 进程 CPU 总百分比（含 guest_nice） |
| `irq` | avg_irq × cpu_count | 硬中断 CPU 总百分比 |
| `softirq` | avg_softirq × cpu_count | 软中断 CPU 总百分比 |
| `idle` | avg_idle × cpu_count | 空闲 CPU 总百分比 |
| `wait` | avg_iowait × cpu_count | IO 等待 CPU 总百分比 |
| `steal` | avg_steal × cpu_count | steal CPU 总百分比 |
| `guest` | avg_guest × cpu_count | guest CPU 总百分比（`user` 的子集） |
| `curf` | avg_freq_mhz | 平均频率（GHz/MHz） |
| `curscal` | avg_freq / max_freq × 100 | 频率缩放百分比 |

### MEM 面板 — 1 行

| 字段 | 来源 | 说明 |
|------|------|------|
| `tot` | 所有 NUMA 节点 MemTotal 之和 | 总内存 |
| `free` | 所有 NUMA 节点 MemAvailable 之和 | 可用内存 |
| `used` | total - available | 已用内存（颜色随使用率变化） |
| `buf` | Buffers | 缓冲区 |
| `cache` | Cached | 缓存 |
| `slab` | Slab | Slab 内存 |
| `dirty` | Dirty | 脏页（>1GB 时黄色高亮） |

### IRQ 面板 — 1 行

| 字段 | 来源 | 说明 |
|------|------|------|
| `total` | 所有 IRQ delta 之和 | 总中断速率/s |
| `top` | 按 delta 降序取第 1 个 | 最热中断名称 |
| `si_rx/si_tx/si_tmr/si_sched/...` | SoftIRQ 各类型 delta | 软中断速率 top 4-6 |

### NUMA 面板 — 1-2 行

仅在多 NUMA 节点时显示。

**第 1 行**：

| 字段 | 来源 | 说明 |
|------|------|------|
| `nodes` | NumaCollector | NUMA 节点数 |
| `local` | numa_collector.summary.local_pct | 本地内存访问百分比（≥95% 绿色，≥80% 黄色，<80% 红色） |
| `hit` | total_hit_per_sec | NUMA hit 速率 |
| `miss` | total_miss_per_sec | NUMA miss 速率（>0 时红色） |
| `N{id}mem` | 每个节点的 usage_pct() | 各节点内存使用率 |

**第 2 行**（仅在有大页数据时）：

| 字段 | 来源 | 说明 |
|------|------|------|
| `N{id}{size}` | numa_collector.node_hugepages | 每个节点各大页 size 的 used/total |

### NET 面板 — 1 行

| 字段 | 来源 | 说明 |
|------|------|------|
| `ifaces` | 网卡数量（排除 lo） | 接口数 |
| `rx` | total_rx_bytes_per_sec | 聚合接收速率 |
| `tx` | total_tx_bytes_per_sec | 聚合发送速率 |
| `rxp` | total_rx_pkts_per_sec | 聚合接收包速率 |
| `txp` | total_tx_pkts_per_sec | 聚合发送包速率 |
| `tcpest` | tcp_stats.curr_estab | TCP 已建立连接数 |
| `retrans` | tcp_stats.retrans_rate | TCP 重传率（>10 红色，>1 黄色） |
| `top` | 按吞吐量最高的接口 | 最忙接口名称 |

### DSK 面板 — 1 行

| 字段 | 来源 | 说明 |
|------|------|------|
| `devs` | 块设备数（排除分区） | 设备数 |
| `r_iops` | total_r_iops | 聚合读 IOPS |
| `w_iops` | total_w_iops | 聚合写 IOPS |
| `read` | total_r_bytes_per_sec | 聚合读吞吐 |
| `write` | total_w_bytes_per_sec | 聚合写吞吐 |
| `top` | 按 util_pct 最高的设备 | 最忙设备名+使用率 |

### PMC 面板 — 1 行

| 字段 | 来源 | 说明 |
|------|------|------|
| `src` | MsrCollector.source | 数据源（perf_event / /dev/msr / unavailable） |
| `ipc` | avg_ipc | 平均 IPC（≥1.5 绿色，≥0.5 黄色，<0.5 红色） |
| `llcmiss` | avg_llc_miss_rate | LLC 缓存缺失率 |
| `br_miss` | avg_branch_miss_rate | 分支预测失败率 |
| `stallfe` | avg_stalled_frontend_pct | 前端 stall 百分比 |
| `stallbe` | avg_stalled_backend_pct | 后端 stall 百分比 |

当 PMC 不可用时，显示 "unavailable (press p)"。

### VMM 面板 — 1 行

| 字段 | 来源 | 说明 |
|------|------|------|
| `vms` | VmmCollector.vm_stats.len() | 运行中 VM 数 |
| `vcpus` | 所有 VM 的 vcpu_count 之和 | 总 vCPU 数 |
| `rss` | 所有 VM 的 rss_kb 之和 | 总驻留内存 |
| `hp_vm` | 使用大页的 VM 数/总 VM 数 | 大页使用比 |
| top exits | 按 exit_rate 降序取前 2 | 最高 exit 速率的 VM（名称+速率） |

当无 VM 运行时，显示 "no VMs detected"。

## 进程列表面板（下半区）

进程列表填充终端下半区剩余空间，类似 `htop` / `atop` 的进程区域。

### 进程列表列定义

| 列名 | 宽度 | 数据源 | 说明 |
|------|------|--------|------|
| `PID`/`TID` | 7 | `/proc/{pid}/stat` | 进程 PID（线程视图时显示 TID） |
| `USER` | 10 | `/proc/{pid}/status` Uid → 用户名缓存 | 进程属主 |
| `CPU%` | 7 | (utime+stime) delta / per_cpu_delta × 100 | 总 CPU 使用率（单核基准 100%） |
| `SYSCPU` | 7 | stime delta / per_cpu_delta × 100 | 内核态 CPU |
| `USRCPU` | 7 | utime delta / per_cpu_delta × 100 | 用户态 CPU（含 guest，同 `top`） |
| `GUEST` | 7 | guest_time delta / per_cpu_delta × 100 | Guest CPU 时间（`USRCPU` 的子集） |
| `MEM%` | 7 | rss / MemTotal × 100 | 内存使用率 |
| `RSS` | 9 | `/proc/{pid}/stat` rss_pages × 4096 | 驻留内存 |
| `VIRT` | 9 | `/proc/{pid}/stat` vsize | 虚拟内存 |
| `S` | 1 | `/proc/{pid}/stat` state | 进程状态（R/S/D/Z/T） |
| `NI` | 4 | `/proc/{pid}/stat` nice | nice 值 |
| `THR` | 5 | `/proc/{pid}/stat` threads | 线程数（>100 时黄色） |
| `CPUNR` | 6 | `/proc/{pid}/stat` processor | 最后运行的 CPU 编号 |
| `IO_R` | 8 | `/proc/{pid}/io` read_bytes delta | 磁盘读字节/间隔 |
| `IO_W` | 8 | `/proc/{pid}/io` write_bytes delta | 磁盘写字节/间隔 |
| `COMMAND` | 动态 | `/proc/{pid}/cmdline`（缓存） | 完整命令行 |

**状态颜色**：R 绿色，D 红色，Z 浅红，T 黄色，其他白色。

### CPU 利用率计算

采用与 atop 一致的 `/proc/stat` 总 ticks 方式计算：

```
availcpu = /proc/stat cpu 行的 user + nice + system + idle + iowait + irq + softirq + steal
per_cpu_delta = availcpu_delta / nrcpu  (一个 CPU 核心在间隔内的 tick 数)
cpu_pct = (utime + stime) delta / per_cpu_delta × 100
```

- 与 atop 的 `totalcap()` 完全一致（`showlinux.c`），使用 `/proc/stat` aggregate cpu 行的总 ticks 除以 CPU 核心数
- guest/guest_nice 不参与 `availcpu` 求和，因为内核已将它们包含在 user/nice 中
- Guest 时间已包含在 utime 中（与内核行为一致），用户态 CPU 保留 guest 时间（同 `top`），`GUEST` 列是它的子集

### 进程列表排序模式

| 快捷键 | 作用 |
|--------|------|
| `s` | 切到下一列的排序，按表头顺序循环（PID → USER → CPU% → … → COMMAND → PID） |
| `S` | 反转当前列的升降序 |

数值列默认降序（大的在前），PID / USER / S / NI / CPUNR / COMMAND 默认升序；`S` 反转后表头与标题行的箭头随之翻转（↓ 降序 / ↑ 升序）。

排序使用 `select_nth_unstable` 做 partial sort，只保留 top 200 条，然后对这 200 条做完整排序。

### 进程/线程视图切换

按 `y` 键可在进程视图和线程视图之间切换：

- **进程视图**（默认）：聚合同一 tgid 的所有线程，CPU%/IO 等指标求和，RSS/VIRT 取最大值
- **线程视图**：展示每个线程独立的指标，同进程的线程使用 tgid 哈希颜色标识分组，子线程命令名前缀 `├─`

**线程视图排序**：按进程组聚合值排序，同一进程的线程保持连续。

### 进程过滤

按 `I`（大写）进入过滤模式：

- 底部帮助栏替换为过滤输入框：`Filter (command/pid): █  (Enter: apply, Esc: cancel)`
- 过滤模式下所有键盘输入被过滤框捕获
- 支持 **PID 前缀匹配**（输入数字匹配 PID 前缀）和 **command 子串匹配**（大小写不敏感）
- **Enter**：确认过滤，重置滚动到顶部
- **Esc**：取消当前输入（保留之前的过滤条件）
- 过滤条件生效时，在进程列表标题栏显示 `filter: xxx`
- 进程计数和运行数也基于过滤后的列表重新统计
- 清空过滤文本后按 Enter 可清除过滤

### 进程详情界面（Enter 进入）

在进程列表中选中（高亮）一个进程或线程后，按 `Enter` 键进入该进程的详情界面。
详情界面为**全屏覆盖**模式（覆盖 homepage 的上下两区），按 `Esc` 返回进程列表。

#### 布局设计

详情界面分为**上中下三区**：

```
┌─ Process Detail — PID: 3821 — qemu-system-x86_64 ─────────────────────────────┐
│ ┌─ Process Info ──────────────────────────────────────────────────────────────┐  │
│ │  PID: 3821    TGID: 3821    USER: qemu     STATE: S (sleeping)            │  │
│ │  CPU%: 89.2   SYS: 4.3%    USR: 84.9%     GUEST: 0.0%    CPUNR: 73      │  │
│ │  RSS: 32.5G   VIRT: 64.0G  MEM%: 6.3%     NICE: 0        THREADS: 16    │  │
│ │  IO_R: 1.2M/s IO_W: 256K/s                                               │  │
│ │  CMD: /usr/bin/qemu-system-x86_64 -name guest=web-01 -machine ...         │  │
│ ├─ Open Files (fd count: 128) ──────────────────────────────────────────────┤  │
│ │  FD    TYPE    PATH                                                       │  │
│ │   0    chr     /dev/null                                                  │  │
│ │   1    fifo    pipe:[12345]                                               │  │
│ │   3    sock    socket:[67890] (TCP 10.0.0.1:3306)                     │  │
│ │   5    reg     /var/lib/qemu/disk.qcow2                                   │  │
│ │  ...                                                                      │  │
│ └───────────────────────────────────────────────────────────────────────────┘  │
│ ┌─ Hotspot Functions (perf top, cycles:ppp) ────────── samples: 12345 ──────┐  │
│ │  Overhead  Symbol                              Module                     │  │
│ │   23.45%   kvm_vcpu_run                        [kernel]                   │  │
│ │   12.30%   copy_user_enhanced_fast_string       [kernel]                   │  │
│ │    8.76%   native_queued_spin_lock_slowpath     [kernel]                   │  │
│ │    5.43%   entry_SYSCALL_64                     [kernel]                   │  │
│ │    3.21%   __x86_indirect_thunk_rax             [kernel]                   │  │
│ │    2.10%   memcpy@plt                           qemu-system-x86_64        │  │
│ │   ...                                                                     │  │
│ └───────────────────────────────────────────────────────────────────────────┘  │
├───────────────────────────────────────────────────────────────────────────────┤
│ h:Help  q:Quit                                                                │
└───────────────────────────────────────────────────────────────────────────────┘
```

- **上部（进程信息区）**：固定高度（~7-10 行），展示选中进程/线程的详细属性
- **中部（打开文件列表）**：可折叠区域，展示 `/proc/{pid}/fd` 的文件描述符信息
- **下部（热点函数区）**：动态填充剩余空间，展示该进程的 CPU 热点函数
- **底部帮助栏**：固定 1 行，与其它模块同一套内容（`h:Help` + 全局键），由
  `keymap::hint_line()` 生成 —— homepage 独占整屏，没有 AppRunner 的全局底栏，
  所以这一行由进程详情自己渲染

#### 快捷键与字段说明（按 `h`）

键位不再铺在底栏里，底栏只指向 `h`，按 `h` 弹出浮层，内容分两块 —— 快捷键表
（由 `framework/keymap.rs` 的注册表生成，不会与实际绑定漂移）和字段释义表
（STATE / CPUNR / MEM% / IO_R 等到底是什么）。

| 按键 | 层级 | 功能 |
|------|------|------|
| `h` | L3 | 开关本浮层 |
| `Esc` / `Backspace` | L3 | 浮层打开时先关浮层，否则返回进程列表 |
| `↑↓` / `j` `k` | L3 | 在热点树（或展开的 fd 列表）中移动 |
| `PgUp` / `PgDn` | L3 | 翻页（20 行） |
| `g` / `G` | L3 | 跳到首 / 末行 |
| `Enter` / `→` | L4 | 展开选中的 callchain 节点 |
| `←` | L4 | 折叠当前节点（或其父节点） |
| `f` | L4 | 展开/折叠打开文件列表 |
| `r` | L4 | 重新读取 fd 列表与 maps |
| `s` | L4 | 清空采样数据重新累计 |
| `q` | L0 | 退出程序 |

> **`h` / `l` 不再当 vim 方向键**：`h` 属于 L3 的 Help，优先级高于模块私有键，
> 因此 callchain 只用 `Enter` / `←` / `→` 走。`g` / `G` 是本次补齐的 L3 键。
>
> 浮层内容约 26 行，需要约 32 行高的终端才能完整显示（有单测守着不让它继续长高）。

#### 上部：进程信息区

| 行 | 字段 | 数据源 | 说明 |
|----|------|--------|------|
| 1 | PID, TGID, USER, STATE | `ProcessInfo` + `/proc/{pid}/status` | 基本身份信息 |
| 2 | CPU%, SYS%, USR%, GUEST%, CPUNR | `ProcessInfo` delta 计算 | CPU 利用率明细 |
| 3 | RSS, VIRT, MEM%, NICE, THREADS | `ProcessInfo` | 内存与调度信息 |
| 4 | IO_R, IO_W | `ProcessInfo` IO delta | 磁盘 IO 速率 |
| 5 | CMD | `/proc/{pid}/cmdline`（完整展示，可水平滚动） | 完整命令行 |
| 6 | CGROUP | `/proc/{pid}/cgroup`（仅首次读取） | cgroup 路径 |
| 7 | WCHAN, SCHED_POLICY | `/proc/{pid}/wchan` + `/proc/{pid}/sched` | 等待通道和调度策略 |

**STATE 颜色**：R 绿色加粗，D 红色加粗（带闪烁提示 "uninterruptible"），Z 浅红，T 黄色。

**线程视图下进入详情**：如果从线程视图选中的是子线程（tgid ≠ pid），标题栏显示
`Thread Detail — TID: {tid} (of PID: {tgid})` 并且信息区展示该线程独立的 CPU/IO 指标。

#### 中部：打开文件列表（可折叠）

展示 `/proc/{pid}/fd` 下的文件描述符信息，默认折叠（按 `f` 展开/折叠）。

| 列 | 宽度 | 数据源 | 说明 |
|----|------|--------|------|
| FD | 5 | readlink `/proc/{pid}/fd/{n}` | 文件描述符编号 |
| TYPE | 6 | 链接目标分类 | `reg`/`chr`/`sock`/`fifo`/`dir`/`anon` |
| PATH | 动态 | readlink 结果 | 文件路径/socket 信息 |

**socket 增强**：对 `socket:[inode]` 类型，通过 `/proc/{pid}/net/tcp` + `/proc/{pid}/net/tcp6`
解析出 `(TCP src:port → dst:port)` 连接信息。

**采集策略**：
- FD 列表仅在**进入详情时**和**按 `r` 刷新时**重新读取，不随 tick 自动更新（避免高频读取 `/proc/{pid}/fd`）
- 最多展示前 256 个 fd，超出显示 `... and N more`
- 折叠时仅显示一行摘要：`Open Files (128 fds) [press f to expand]`

#### 下部：热点函数区（perf top 风格）

通过 `perf_event_open` 对选中进程进行**实时采样**，统计 CPU 热点函数，类似 `perf top -p {pid}` 的效果。

| 列 | 宽度 | 说明 |
|----|------|------|
| Overhead | 8 | 该函数占总采样数的百分比 |
| Symbol | 动态 | 函数名（C++ 自动 demangle） |
| Module | 20 | 来源模块（`[kernel]`、共享库名、可执行文件名） |

**实现方案**：

```rust
/// Per-process perf profiler for hotspot analysis
pub struct ProcessProfiler {
    /// Target PID (or TID for thread-level profiling)
    target_pid: u32,
    /// perf_event fd (PERF_TYPE_HARDWARE, cycles, inherit=1 for process-level)
    perf_fd: Option<RawFd>,
    /// mmap ring buffer for zero-copy sample reading
    ring_buffer: Option<MmapRingBuffer>,
    /// Accumulated symbol → sample count mapping
    symbol_counts: HashMap<u64, (u64, String, String)>,  // addr → (count, symbol, module)
    /// Total samples collected
    total_samples: u64,
    /// Address → symbol resolver
    symbolizer: ProcessSymbolizer,
}
```

**perf_event_open 参数**：

| 参数 | 值 | 说明 |
|------|-----|------|
| `type` | `PERF_TYPE_HARDWARE` | 硬件事件 |
| `config` | `PERF_COUNT_HW_CPU_CYCLES` | CPU cycles 采样 |
| `sample_type` | `PERF_SAMPLE_IP \| PERF_SAMPLE_TID` | 仅需 IP + TID |
| `pid` | `target_pid` | **绑定到目标进程** |
| `cpu` | `-1` | 跟随进程在任意 CPU 上采样 |
| `freq` | `1` | 使用频率模式 |
| `sample_freq` | `999` | 采样频率 999 Hz |
| `inherit` | `1` | 进程级：采样所有子线程；线程级：仅采样该 TID |
| `mmap_pages` | `8` | 8 pages = 32KB ring buffer（单进程够用） |

**符号解析**（`ProcessSymbolizer`）：

1. 进入详情时，解析 `/proc/{pid}/maps` 获取内存映射表（text segment + library offsets）
2. 每次 tick drain ring buffer 获取采样 IP 地址
3. IP → VMA 查找：二分搜索 maps 表，确定所属模块和偏移
4. 偏移 → 符号名：
   - 内核地址（IP > 0xFFFF...）：读取 `/proc/kallsyms`（启动时缓存），二分查找最近符号
   - 用户态地址：解析 ELF `.symtab` / `.dynsym`（仅 `.so` 和可执行文件，懒加载+缓存）
5. C++ 符号自动 demangle（`rustc_demangle` 或 `cpp_demangle` crate）

**性能考虑**：
- ring buffer 仅 32KB（单进程采样量远小于全系统），drain 开销 < 1us
- `/proc/{pid}/maps` 仅进入时读取一次，不随 tick 更新
- `/proc/kallsyms` 启动时加载一次，全局共享（`Arc<KallsymsCache>`）
- ELF 符号表按需加载，LRU 缓存最近 32 个库
- 采样数据使用**衰减累加**（exponential decay）：每次 tick 将历史 count × 0.9，避免历史数据淹没当前热点

**权限处理**：
- 需要 `perf_event_paranoid ≤ 1` 或 root 权限
- 如果无权限，热点区域显示：`perf profiling unavailable (perf_event_paranoid > 1, try: sudo sysctl -w kernel.perf_event_paranoid=1)`
- 无权限时仍然可以查看进程信息区和文件列表

#### 详情模式下的交互

| 按键 | 功能 | 说明 |
|------|------|------|
| `Esc` | 返回进程列表 | 退出详情视图，清理 perf_event fd |
| `↑`/`k` | 上滚热点列表 | |
| `↓`/`j` | 下滚热点列表 | |
| `PageUp` | 上翻页 | |
| `PageDown` | 下翻页 | |
| `f`/`F` | 折叠/展开文件列表 | 默认折叠 |
| `r`/`R` | 刷新 | 重新读取 fd 列表和 maps |
| `s`/`S` | 重置采样 | 清零 symbol_counts，重新开始累计 |
| `q`/`Q` | 退出程序 | |

#### 生命周期管理

```
进程列表 ──Enter──→ 进程详情
    │                  │
    │    1. 读取 /proc/{pid}/maps
    │    2. 读取 /proc/{pid}/fd (如果展开)
    │    3. perf_event_open(pid=target)
    │    4. mmap ring buffer
    │                  │
    │    每 tick:       │
    │    - drain ring buffer → 更新 symbol_counts
    │    - 重新读取 ProcessInfo (CPU%/MEM%/IO)
    │    - 渲染详情视图
    │                  │
    │    ←──Esc───── 返回进程列表
    │    1. close(perf_fd)
    │    2. munmap ring buffer
    │    3. 清空 symbol_counts / symbolizer
```

**进程退出处理**：如果目标进程在查看期间退出（`/proc/{pid}` 不存在），
详情区域显示 `Process {pid} has exited` 并自动关闭 perf_event fd，
但保留最后一次采集的热点数据供查看（灰色文字标注 "stale data"）。

### 进程采集策略

Homepage 固定使用 **procfs 后端**（`ProcessCollector::new()` 默认 procfs），不支持 taskstat/ebpf 模式切换，确保最佳兼容性。

进程采集设为每 **2 个 tick** 采集一次（`proc_collect_interval: 2`），以降低开销。采集后自动将进程 IO 数据喂给 `IoCollector`，避免重复遍历 `/proc/{pid}/io`。

**采集优化**：
- `getdents64` 快速遍历 `/proc/` 目录
- `/proc/{pid}/stat` 使用 `pread` + 栈缓冲区
- `/proc/{pid}/cmdline` 使用 HashMap 缓存，仅新进程首次读取
- uid → username 映射缓存到 HashMap
- partial sort 只取 top N

## 交互设计

> **键位规范**：完整键位以 [keybindings.md](keybindings.md) 为准。下表为 homepage 私有键（L4）。
> 进程排序已改用 `s` / `S`，数字键 `1` / `2` / `3` 不再绑定任何本地行为（原来与 L2 的
> `1-9` 切 tab 重叠）。`Home` / `End`（滚动首尾）与 L3 的 `g` / `G` 不一致，沿用 homepage 现状。

| 按键 | 功能 | 说明 |
|------|------|------|
| `c`/`C` | 进入 CPU 详情 | 启动 cpu 子模块 |
| `m`/`M` | 进入 Memory 详情 | 启动 mem 子模块 |
| `v`/`V` | 进入 VMM 详情 | 启动 vmm 子模块 |
| `i` | 进入 IRQ 详情 | 启动 irq 子模块（仅小写） |
| `I` | 进程过滤 | 打开过滤输入框（仅大写） |
| `n`/`N` | 进入 Net 详情 | 启动 net 子模块 |
| `d`/`D` | 进入 Disk 详情 | 启动 io 子模块 |
| `p`/`P` | 进入 Perf 详情 | 启动 msr 子模块 |
| `u`/`U` | 进入 NUMA 详情 | 启动 numa 子模块 |
| `g`/`G` | 进入 cgroup/容器详情 | 启动 cg 子模块（仅在检测到容器 cgroup 时面板可见，详见 [cgroup.md](cgroup.md)） |
| `s` | 进程按下一列排序 | 16 列循环，默认 CPU% 降序 |
| `S` | 反转排序方向 | 降序 ⇄ 升序 |
| `y`/`Y` | 切换进程/线程视图 | 切换后立即重新采集并排序 |
| `r`/`R` | 立即刷新 | 触发 Redraw |
| `q`/`Q` | 退出 | 退出程序 |
| `Enter` | 进入进程详情 | 查看选中进程/线程的详细信息和 CPU 热点 |
| `↑`/`k` | 上滚进程列表 | 每次 1 行 |
| `↓`/`j` | 下滚进程列表 | 每次 1 行 |
| `PageUp` | 上翻页 | 每次 20 行 |
| `PageDown` | 下翻页 | 每次 20 行 |
| `Home` | 滚动到顶部 | |
| `End` | 滚动到底部 | |

**过滤模式下的按键**：

| 按键 | 功能 |
|------|------|
| 任意字符 | 追加到过滤输入 |
| `Backspace` | 删除最后一个字符 |
| `Enter` | 确认过滤（应用当前输入文本） |
| `Esc` | 取消过滤输入（不更改现有过滤） |

## 启动方式

```bash
# 默认启动 homepage（无子命令时进入）
systop

# 显式指定
systop home

# 指定刷新间隔
systop --interval 2000
systop home --interval 2000
```

当用户直接运行 `systop` 不带任何子命令时，默认进入 homepage。在 homepage 中按对应快捷键进入子模块后，按 `Esc` 或 `Backspace` 返回 homepage。

## 实现架构

### 模块结构

```
src/home/
├── mod.rs              # HomeModule 实现 MonitorModule trait，键盘事件处理
├── collector.rs        # HomeCollector 聚合各子 collector，数据结构定义
├── process.rs          # ProcessCollector 进程采集（三层 fallback 后端）
├── process_detail.rs   # ProcessDetailView 进程详情视图（信息+文件+热点）  [TODO]
├── process_profiler.rs # ProcessProfiler 进程级 perf 热点采集              [TODO]
└── view.rs             # 渲染逻辑（上半区面板 + 下半区进程列表 + 帮助栏）
```

### HomeModule 结构

```rust
pub struct HomeModule {
    collector: HomeCollector,
    proc_scroll: usize,        // 进程列表滚动偏移
    filter_mode: bool,          // 过滤输入框是否激活
    filter_input: String,       // 输入中的过滤文本
    filter_text: String,        // 已生效的过滤文本
    detail_view: Option<ProcessDetailView>,  // 进程详情视图（None = 进程列表模式）
}
```

### HomeCollector 结构

HomeCollector 内部组合多个子 collector，每次 collect 调用按顺序采集各子系统数据并聚合为摘要结构。

```rust
pub struct HomeCollector {
    // 子 collectors
    cpu_collector: CpuCollector,
    mem_collector: MemCollector,
    vmm_collector: Option<VmmCollector>,
    irq_collector: IrqCollector,
    softirq_collector: SoftIrqCollector,
    numa_collector: NumaCollector,
    net_collector: NetCollector,
    io_collector: IoCollector,
    msr_collector: MsrCollector,
    pub proc_collector: ProcessCollector,
    pub proc_sort: ProcessSortField,

    // 静态信息
    pub sys_info: SystemInfo,
    pub kdump_status: KdumpStatus,
    pub cpu_topologies: Vec<CpuTopology>,

    // 聚合摘要
    pub cpu_summary: CpuSummary,
    pub prc_summary: PrcSummary,
    pub cpl_summary: CplSummary,
    pub mem_summary: MemSummary,
    pub vmm_summary: VmmSummary,
    pub irq_summary: IrqSummary,
    pub numa_summary: NumaHomeSummary,
    pub net_summary: NetHomeSummary,
    pub disk_summary: DiskHomeSummary,
    pub msr_summary: MsrHomeSummary,
    pub load_avg: LoadAverage,

    // 历史数据（60 点环形缓冲区）
    pub cpu_history: VecDeque<f64>,
    pub mem_history: VecDeque<f64>,
    pub irq_history: VecDeque<f64>,

}
```

### 数据采集策略

| 数据源 | 采集频率 | 说明 |
|--------|----------|------|
| CPU（/proc/stat） | 每 tick | 复用 CpuCollector |
| PRC/CPL（/proc/stat） | 每 tick | delta 计算进程/负载摘要 |
| MEM（/proc/meminfo + NUMA） | 每 tick | 复用 MemCollector |
| IRQ/SoftIRQ | 每 tick | 复用 IrqCollector + SoftIrqCollector |
| NUMA | 每 tick | 复用 NumaCollector |
| NET | 每 tick | 复用 NetCollector |
| IO/Disk | 每 tick | 复用 IoCollector |
| MSR/PMC | 每 tick | 复用 MsrCollector |
| VMM | 每 tick | VmmCollector（含 qemu 进程扫描） |
| 进程列表 | 每 tick | ProcessCollector（procfs 后端） |
| SystemInfo | 启动时一次 | hostname、kernel、arch 等静态信息 |
| KdumpStatus | 启动时一次 | sysfs + systemctl 探测 |
| LoadAverage | 每 tick | /proc/loadavg |

### 模块跳转机制

Homepage 的 `handle_key()` 返回 `ModuleAction::LaunchModule(String)`，AppRunner 收到后切换到对应子模块。子模块中 `Esc` / `Backspace` 返回 `ModuleAction::BackToHome`。

```rust
pub enum ModuleAction {
    None,
    Quit,
    Redraw,
    SwitchTab(usize),
    LaunchModule(String),   // 导航到子模块
    BackToHome,             // 返回 homepage
}
```

## 性能考虑

- 上半区各 collector 总采集时间 **< 5ms**
- 各 collector 复用 `pread` / 零拷贝优化，`HeapBufferReader` 重用缓冲区
- 所有模块（含 VMM、进程列表）统一每 tick 采集一次，确保数据更新频率一致
- ProcessCollector 使用 wall-clock elapsed 计算 CPU%，与 top/htop 一致
- 进程列表仅 partial sort top 200 条 + 渲染可见行
- 过滤在渲染时执行（不修改 collector 数据），开销极小
- `/proc/stat` 使用 32KB `HeapBufferReader`，适配大型多核系统

## 进程采集三层 Fallback 架构

> **说明**：Homepage 固定使用 procfs 后端（Layer 3），但 ProcessCollector 设计支持三层 fallback，
> 其他模块（如 IO）可通过 `ProcessCollector::with_preference()` 选择更优后端。

### ProcessBackend trait

```rust
pub struct RawProcessData {
    pub pid: u32,
    pub tgid: Option<u32>,
    pub uid: Option<u32>,
    pub cpu_utime_ticks: Option<u64>,
    pub cpu_stime_ticks: Option<u64>,
    pub guest_time_ticks: Option<u64>,
    pub io_read_bytes: Option<u64>,
    pub io_write_bytes: Option<u64>,
    pub nice: Option<i32>,
    pub comm: Option<String>,
    pub starttime: Option<u64>,
    pub rss_pages: Option<u64>,
    pub vsize_bytes: Option<u64>,
    pub state: Option<char>,
    pub threads: Option<u32>,
    pub processor: Option<u32>,
}

pub trait ProcessBackend: Send {
    fn name(&self) -> &str;
    fn available(&self) -> bool;
    fn collect_raw(&mut self) -> anyhow::Result<Vec<RawProcessData>>;
    fn collect_raw_threads(&mut self) -> anyhow::Result<Vec<RawProcessData>>;
    fn cleanup(&mut self) {}
}
```

### Fallback 选择流程

```
ProcessBackendSelector::select(preference)
  ├── BackendPreference::Ebpf → EbpfBackend（未来扩展）
  ├── BackendPreference::Taskstats → TaskstatsBackend（需 root/CAP_NET_ADMIN）
  ├── BackendPreference::Procfs → ProcfsBackend（始终可用）
  └── BackendPreference::Auto → 按优先级自动探测
```

Homepage 固定使用 `BackendPreference::Procfs`，确保无需特殊权限即可运行。

### 公共补充层（ProcSupplement）

所有后端共享的 /proc 补充读取：
- `/proc/{pid}/stat`：RSS、VIRT、state、threads、processor（`pread` + 栈缓冲区）
- `/proc/{pid}/cmdline`：完整命令行（HashMap 缓存，仅新进程首次读取）
- uid → username：HashMap 缓存

## 实现 TODO 清单

### 进程详情功能 TODO

- [ ] **T1. `HomeViewMode` 枚举**：在 `HomeModule` 中引入视图模式切换（参考 `VmmViewMode`）
  ```rust
  enum HomeViewMode {
      ProcessList,                    // 当前默认模式
      ProcessDetail { pid: u32 },     // 进程详情模式
  }
  ```
- [ ] **T2. `ProcessDetailView` 结构体**（`src/home/process_detail.rs`）
  - 持有选中进程的 PID/TID
  - 管理 fd 列表的折叠状态和滚动偏移
  - 缓存 `/proc/{pid}/cgroup`、`/proc/{pid}/wchan` 等静态数据
  - 持有 `ProcessProfiler` 实例
- [ ] **T3. `ProcessProfiler` 实现**（`src/home/process_profiler.rs`）
  - `perf_event_open` 绑定目标 PID，频率模式 999Hz
  - mmap ring buffer 零拷贝读取采样
  - IP → 符号解析（`/proc/{pid}/maps` + `/proc/kallsyms` + ELF symtab）
  - 衰减累加（decay factor = 0.9 per tick）
  - 权限不足时优雅降级
- [ ] **T4. `ProcessSymbolizer` 实现**
  - `/proc/kallsyms` 全局缓存（启动时加载，`Arc` 共享）
  - `/proc/{pid}/maps` 解析 + VMA 二分查找
  - ELF `.symtab` / `.dynsym` 懒加载 + LRU 缓存
  - C++ / Rust 符号 demangle
- [ ] **T5. `handle_key` 扩展**：Enter 键触发进入详情，Esc 返回列表
  - 非 filter 模式下，Enter 获取当前高亮进程 PID
  - 创建 `ProcessDetailView` + `ProcessProfiler`
  - Esc 时关闭 perf_event fd、清理资源、回到列表
- [ ] **T6. `render` 分流**：根据 `HomeViewMode` 分发到不同渲染函数
  - `ProcessList` → 现有 `render_home()`
  - `ProcessDetail` → 新的 `render_process_detail()`
- [ ] **T7. `collect` 扩展**：详情模式下每 tick drain ring buffer + 更新 ProcessInfo
- [ ] **T8. FD 列表读取**：`/proc/{pid}/fd` + readlink + socket inode 解析
- [ ] **T9. 进程退出处理**：检测 `/proc/{pid}` 是否存在，显示 stale data 提示
- [ ] **T10. 视图渲染**：进程信息区 + 文件列表（可折叠）+ 热点表格 + 帮助栏
