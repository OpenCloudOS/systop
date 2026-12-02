# 功能模块详细设计

## USE 分区展示（`cpu` / `mem` / `io` / `net`）

四个资源模块的顶部统一按 USE 方法分三行展示，顺序固定为
**Utilization → Saturation → Errors**，
让"用了多少 / 有多少工作在排队 / 有没有出错"在一屏内同时可见：

```
Utilization  cpus 128 │ busy 62.3% │ usr/sys 48/12% │ irq/si 2.1/1.4% │ iowait 0.3% │ freq 2.6/3.0G
Saturation   load/cpu 1.82 │ psi-cpu 12.4% │ steal 0.0%
Errors       freq-drop 0
```

- **Utilization（利用率）**：资源被用于工作的时间/容量占比。
- **Saturation（饱和度）**：有多少工作**排队**等不到资源——瓶颈判定主要看这一行，配色权重最高。
- **Errors（错误）**：出错或降级计数，非零即醒目。
- 判读顺序是 **Errors → Saturation → Utilization**：先看有没有错误，再看有没有排队，最后才看忙不忙。
- 工具**不输出自动结论**，判断交给人。

阈值配色由 `src/framework/widgets.rs` 的 `use_level()` 与 `PSI_*` 常量统一提供
（与 homepage 的 PSI 面板同一套口径）：

| 指标 | 绿 → 黄 | 黄 → 红 |
|---|---|---|
| CPU `busy` / IO `util` / MEM `used` | 80% | 95% / 95% / 90% |
| `load/cpu` | 1.0 | 2.0 |
| PSI `cpu-some` / `mem-some` / `mem-full` / `io-some` / `io-full` | 10 / 5 / >0 / 10 / 5 | 30 / 15 / 10 / 30 / 20 |
| IO `aqu-sz` / `await` | 1 / 10ms | 8 / 50ms |
| 网络 `link` | 50% | 80% |

各模块的字段分配：

| 模块 | U | S | E |
|---|---|---|---|
| `cpu` | cpus、busy、usr/sys、irq/si、iowait、freq | load/cpu、psi-cpu、steal | freq-drop（忙碌核低于 90% 最高频的个数） |
| `mem` | used、slab、hugetlb | psi-mem、psi-mfull、direct（直接回收）、swap、c-fail | oom、thp-fb、thp-fail、hp-surp |
| `io` | devs、r/w-iops、r/w-bw、util | aqu-sz、await、inflight、psi-io、psi-ifull | **暂不支持** |
| `net` | ifaces、rx、tx、link（占链路带宽比） | retrans、listen-drop、timeout、orphan、tw | err、drop、tcp-inerr、udp-inerr |

**磁盘没有 E 行**：`/proc/diskstats`（及 `sysfs` 块设备统计）不暴露错误/超时计数，
因此该行固定显示 `暂不支持`，而不是显示一个会误导人的 `0`。

### 回放与不可观测值

- `load/cpu`（`/proc/loadavg`）与 PSI 属于**模块外部信号**，不写入 daemon 录制文件，
  回放时一律显示 `— (replay)`。回放路径只调 `restore()`、不调 `collect()`，
  若渲染成 `0.0%` 会与录制时刻的真实状态相悖。
- 内核不支持的信号（如 `CONFIG_PSI=n`）显示 `—`；网络速率为 0 的错误项同样显示 `—`，
  避免"看起来很忙"。
- 四个模块的序列化元组未改动，旧 `.dat` 录制文件仍可回放。

---

## CPU 监控模块 (`cpu`)

### 采集字段

| 字段 | 数据源 | 说明 |
|------|--------|------|
| `user` | `/proc/stat` | 用户态 CPU 时间百分比（与 `top` 的 `us` 一致：**包含** guest 时间） |
| `nice` | `/proc/stat` | nice 用户态 CPU 时间（含 guest_nice） |
| `system` | `/proc/stat` | 内核态 CPU 时间百分比 |
| `idle` | `/proc/stat` | 空闲时间百分比 |
| `iowait` | `/proc/stat` | IO 等待时间百分比 |
| `irq` | `/proc/stat` | 硬中断时间百分比 |
| `softirq` | `/proc/stat` | 软中断时间百分比 |
| `steal` | `/proc/stat` | 被虚拟化 steal 的时间（Guest 关键指标） |
| `guest` | `/proc/stat` | Guest 运行时间（`user` 的子集，内核已把 guest 计入 user） |
| `guest_nice` | `/proc/stat` | Guest nice 运行时间（`nice` 的子集） |
| `frequency` | `/sys/devices/system/cpu/cpuN/cpufreq/scaling_cur_freq` | 当前频率 (MHz) |
| `max_frequency` | `/sys/devices/system/cpu/cpuN/cpufreq/scaling_max_freq` | 最大频率 |
| `topology.socket` | `/sys/devices/system/cpu/cpuN/topology/physical_package_id` | Socket ID |
| `topology.core` | `/sys/devices/system/cpu/cpuN/topology/core_id` | Core ID |
| `topology.numa_node` | `/sys/devices/system/node/nodeN/cpulist` | NUMA 节点 |
| `online` | `/sys/devices/system/cpu/cpuN/online` | 是否在线 |
| `cstate_residency` | `/sys/devices/system/cpu/cpuN/cpuidle/stateN/time` | C-state 驻留时间 |

### 口径（与 `top` 一致）

- 分母 = `user + nice + system + idle + iowait + irq + softirq + steal`（guest/guest_nice 由内核计入 user/nice，不重复相加），与 `top` 的 `%Cpu(s)` 相同
- `us` / `ni` **包含** guest 时间（`top` 同样不扣除），`guest` / `guest_nice` 是它们的子集，不额外叠加
- `busy`（`Total%`）= `100% − idle`，即 `top` 的 `100 − %id`，**包含** iowait；iowait 仍单独成列

### 展示方案

- **热力图模式**：使用 Unicode 方块字符 + 颜色渐变，一屏展示全部 CPU（如 1024 个 CPU 用 32x32 网格）
- **表格模式**：传统逐 CPU 详细表格，支持分页浏览
- **拓扑模式**：按 Socket → Core → Thread 树状结构展示
- `Tab` / `Shift-Tab` 切换指标（Total% / User% / System% / …），`m` 切换视图模式，`s` / `S` 切换 per-CPU 排序

### 性能优化

- 使用 `pread()` + 栈缓冲区读取 `/proc/stat`，避免 seek+read 两次系统调用
- 预分配 `Vec<CpuStat>` 避免每次采集重新分配
- 批量解析，零拷贝字符串处理

---

## 内存监控模块 (`mem`)

### 采集字段

**全局内存** (`/proc/meminfo`):

| 字段 | 说明 |
|------|------|
| `MemTotal / MemFree / MemAvailable` | 总/空闲/可用内存 |
| `Buffers / Cached / SwapCached` | 缓冲/缓存/交换缓存 |
| `Active / Inactive` | 活跃/非活跃页 |
| `Active(anon) / Inactive(anon)` | 匿名页活跃/非活跃 |
| `Active(file) / Inactive(file)` | 文件页活跃/非活跃 |
| `SwapTotal / SwapFree` | 交换空间总/空闲 |
| `Dirty / Writeback` | 脏页/回写页 |
| `AnonPages / Mapped / Shmem` | 匿名/映射/共享内存 |
| `KReclaimable / Slab / SReclaimable / SUnreclaim` | 内核可回收/Slab |
| `KernelStack / PageTables / VmallocUsed` | 内核栈/页表/vmalloc |
| `HugePages_Total / Free / Rsvd / Surp` | 大页统计 |
| `Hugepagesize / Hugetlb` | 大页大小/总占用 |
| `DirectMap4k / 2M / 1G` | 直接映射页分布 |
| `CmaTotal / CmaFree` | CMA 内存 |

**NUMA 节点** (`/sys/devices/system/node/nodeN/meminfo`): 每节点的 MemTotal/Free/Active/Inactive 等

**大页详情** (`/sys/devices/system/node/nodeN/hugepages/hugepages-{size}kB/`):

| 字段 | 说明 |
|------|------|
| `nr_hugepages` | 配置的大页数 |
| `free_hugepages` | 空闲大页数 |
| `surplus_hugepages` | 超额分配大页 |

**进程内存** (现有 process.rs):

| 字段 | 数据源 | 说明 |
|------|--------|------|
| `rss` | `/proc/{pid}/statm` | 驻留内存 |
| `vms` | `/proc/{pid}/statm` | 虚拟内存 |
| ~~`pss`~~ | 已移除（原 `/proc/{pid}/smaps_rollup`） | 已移除：读取 PSS 需内核遍历全部 VMA+页表，开销极大（~150ms），使用 RSS 替代 |
| `swap` | `/proc/{pid}/status` | 交换空间使用 |
| `shared` | `/proc/{pid}/statm` | 共享内存 |

### 展示方案

- **总览视图**：全局内存条形图 + NUMA 节点对比柱状图
- **大页专区**：每种大页 size 的使用情况表格 + 按 NUMA 节点分布
- **进程视图**：按 RSS 排序的进程列表，Enter 查看详情
- **虚拟化大页视图**：展示各 VM 的大页分配和使用情况

---

## 虚拟机监控模块 (`vmm`)

### 采集字段

**VM 基础信息**:

| 字段 | 数据源 | 说明 |
|------|--------|------|
| `pid` | 进程扫描 | QEMU 进程 PID |
| `uuid` | QEMU 命令行 `-uuid` | 虚拟机 UUID |
| `name` | QEMU 命令行 `-name` | 虚拟机名称 |
| `vcpu_count` | QEMU 命令行 `-smp` | vCPU 数量 |
| `memory_mb` | QEMU 命令行 `-m` | 分配内存 |
| `user_cpu / kernel_cpu` | `/proc/{pid}/stat` | QEMU 进程 CPU 使用率（进程级聚合，含所有线程） |
| `vcpu_usage` | `/proc/{pid}/task/` + 线程名匹配 | vCPU 线程 CPU 使用率（utime + stime） |
| `vcpu_guest_usage` | `/proc/{pid}/task/{tid}/stat` field 43 | vCPU 线程在 guest 内运行的时间（gtime，已含在 utime 中） |
| `hypervisor_usage` | 派生：`vcpu_usage − vcpu_guest_usage` = Σ(utime − gtime + stime) | vCPU 线程花在宿主机侧的时间，与 vmtop `%HYP` 同义（多 vCPU 累加，可 >100） |
| `other_threads_usage` | 派生：`total_cpu − vcpu_usage` | QEMU 进程内非 vCPU 线程（主循环、iothread、RCU、SPICE/VNC worker、migration）的 CPU |
| `other_threads` | `/proc/{pid}/task/` 中非 vCPU 线程 | 主线程、iothread 等线程的 TID/名称/亲和性/CPU% |
| `exit_reasons` | BPF：`tracepoint/kvm/kvm_exit` | 按退出原因（IRQ / SYS64 / WFx / DABT_LOW / ...）分解的 delta 与速率 |
| `rss / hugepage_usage` | `/proc/{pid}/smaps` | 实际内存 / 大页使用 |

**VM 大页使用详情** (新增重点):

| 字段 | 数据源 | 说明 |
|------|--------|------|
| `hugepage_total` | `/proc/{pid}/smaps` AnonHugePages 汇总 | 进程使用的透明大页总量 |
| `hugepage_2m_count` | `/proc/{pid}/smaps` 解析 | 2MB 大页页数 |
| `hugepage_1g_count` | `/proc/{pid}/smaps` 解析 | 1GB 大页页数 |
| `hugetlb_usage` | `/proc/{pid}/status` HugetlbPages | hugetlb 分配量 |
| `thp_enabled` | `/sys/kernel/mm/transparent_hugepage/enabled` | THP 状态 |

**KVM Exit 统计** (`/sys/kernel/debug/kvm/{pid}-{fd}/`):

| 字段 (x86_64) | 说明 |
|------|------|
| `exits` | 总 VM Exit 次数 |
| `halt_exits` | HLT 指令退出 |
| `irq_exits` | 中断退出 |
| `io_exits` | I/O 端口退出 |
| `mmio_exits` | MMIO 退出 |
| `signal_exits` | 信号退出 |
| `irq_window_exits` | 中断窗口退出 |
| `nmi_window_exits` | NMI 窗口退出 |
| `host_state_reload` | Host 状态重载 |
| `insn_emulation` | 指令模拟 |
| `insn_emulation_fail` | 指令模拟失败 |
| `pf_fixed` | 页错误修复 |
| `mmu_shadow_zapped` | MMU 影子页回收 |
| `mmu_pte_write` | MMU PTE 写入 |
| `mmu_pte_updated` | MMU PTE 更新 |
| `kvm_msr_read / write` | MSR 读/写 |

| 字段 (aarch64) | 说明 |
|------|------|
| `exits` | 总 VM Exit 次数 |
| `hvc_exit_stat` | HVC 调用退出 |
| `wfe_exit_stat` | WFE 指令退出 |
| `wfi_exit_stat` | WFI 指令退出 |
| `mmio_exit_user` | MMIO 用户态退出 |
| `mmio_exit_kernel` | MMIO 内核态退出 |

### 展示方案

- **VM 列表视图**：所有 VM 的概览表格（PID、名称、vCPU 数、CPU、GUE、Hyp、OTHER、内存、Exit 速率）；`CPU% = GUE% + Hyp% + OTHER%`
- **VM 详情视图**（Enter 进入）：选中 VM 的完整 KVM debug 文件列表 + 实时 delta
- **KVM 退出原因视图**（详情内按 `e` 切换）：BPF 采集的退出原因分解（IRQ / SYS64 / WFx / DABT_LOW / HVC64 / ...），带 delta、速率与占比。BPF 不可用时自动显示 debugfs 文件表
- **QEMU 线程视图**（详情内）：进程内**所有**线程（vCPU 在前，其后主线程/iothread/worker），含 Kind、TID、Affinity、CPU%，vCPU 行额外给 GUE%/HYP%
- **大页视图**（新增）：每个 VM 的大页分配情况对比

---

## 中断监控模块 (`irq`)

### 采集字段

**硬中断** (`/proc/interrupts`):

| 字段 | 说明 |
|------|------|
| `irq_number` | 中断号 |
| `counts[cpu_id]` | 每个 CPU 上的中断计数 |
| `name` | 设备/中断名称 |
| `total_delta` | 采样间隔内的总中断增量 |
| `affinity` | `/proc/irq/{N}/smp_affinity_list` |
| `effective_affinity` | `/proc/irq/{N}/effective_affinity_list` |

**软中断** (`/proc/softirqs`):

| 字段 | 说明 |
|------|------|
| `type` | 软中断类型 (HI/TIMER/NET_TX/NET_RX/BLOCK/IRQ_POLL/TASKLET/SCHED/HRTIMER/RCU) |
| `counts[cpu_id]` | 每个 CPU 上的计数 |
| `total_delta` | 采样间隔内的总增量 |

### 展示方案（改进现有）

- **汇总排序视图**：默认按 delta 实时排序的中断列表（可按 `s` 切换排序字段）；并列项用 IRQ 号做确定性 tie-break，IRQ 号按数值排序，非数字名称排在其后
- **列表滚动与光标**：表格视口跟随光标，滚动条反映真实偏移；光标绑定 IRQ 身份而非行号，因此每 tick 重排后仍停留在同一个中断上
- **CPU 分布视图**（新增）：选中中断后展示其在各 CPU 上的分布热力图
- **亲和性可视化**（新增）：展示中断的 affinity 配置与实际分布对比

---

## 网络监控模块 (`net`) — 新增

### 采集字段

**网卡统计** (`/proc/net/dev` + `/sys/class/net/{dev}/statistics/`):

| 字段 | 说明 |
|------|------|
| `rx_bytes / tx_bytes` | 收/发字节数 |
| `rx_packets / tx_packets` | 收/发包数 |
| `rx_errors / tx_errors` | 收/发错误 |
| `rx_dropped / tx_dropped` | 收/发丢包 |
| `rx_fifo_errors / tx_fifo_errors` | FIFO 错误 |
| `collisions` | 冲突次数 |
| `rx_compressed / tx_compressed` | 压缩包数 |

**网卡队列** (`/sys/class/net/{dev}/queues/`):

| 字段 | 说明 |
|------|------|
| `tx_queue_len` | 发送队列长度 |
| `tx_timeout` | 发送超时次数 |

**TCP/UDP 统计** (`/proc/net/snmp` + `/proc/net/netstat`):

| 字段 | 说明 |
|------|------|
| `tcp_active_opens` | TCP 主动连接 |
| `tcp_passive_opens` | TCP 被动连接 |
| `tcp_retrans_segs` | TCP 重传段数 |
| `tcp_in_errs` | TCP 入错误 |
| `tcp_out_rsts` | TCP 发送 RST |
| `udp_in_datagrams` | UDP 收包 |
| `udp_out_datagrams` | UDP 发包 |
| `udp_in_errors` | UDP 错误 |

**Socket 统计** (`/proc/net/sockstat`):

| 字段 | 说明 |
|------|------|
| `sockets_used` | 使用中的 socket 数 |
| `tcp_inuse / orphan / tw / alloc` | TCP socket 状态统计 |
| `udp_inuse / mem` | UDP socket 统计 |

**虚拟化网络** (面向虚拟化场景):

| 字段 | 数据源 | 说明 |
|------|--------|------|
| `vhost_net_*` | `/proc/{qemu_pid}/fd/` 关联 | vhost-net 统计 |
| `bridge_fdb_entries` | `/sys/class/net/{br}/brforward` | 网桥 FDB 条目数 |
| `tap_statistics` | `/sys/class/net/tap*/statistics/` | TAP 设备统计 |

### 展示方案

- **网卡总览**：所有网卡的实时带宽 + 包率 sparkline 图
- **网卡详情**：选中网卡的完整统计信息
- **协议统计**：TCP/UDP 的连接数、重传率等
- **虚拟设备**：tap/veth/bridge 等虚拟网络设备状态

---

## IO 监控模块 (`io`) — 新增

### 采集字段

**块设备统计** (`/proc/diskstats` 或 `/sys/block/{dev}/stat`):

| 字段 | 说明 |
|------|------|
| `read_ios` | 读 I/O 操作次数 |
| `read_merges` | 读合并次数 |
| `read_sectors` | 读扇区数 |
| `read_ticks` | 读耗时 (ms) |
| `write_ios` | 写 I/O 操作次数 |
| `write_merges` | 写合并次数 |
| `write_sectors` | 写扇区数 |
| `write_ticks` | 写耗时 (ms) |
| `in_flight` | 正在进行的 I/O 数 |
| `io_ticks` | I/O 总耗时 (ms) |
| `time_in_queue` | 加权 I/O 耗时 |
| `discard_ios / merges / sectors / ticks` | Discard 操作统计 |
| `flush_ios / ticks` | Flush 操作统计 |

**计算派生指标**:

| 指标 | 计算公式 | 说明 |
|------|----------|------|
| `r/s, w/s` | delta(ios) / interval | 每秒读/写次数 |
| `rMB/s, wMB/s` | delta(sectors) * 512 / interval / 1MB | 每秒读/写吞吐 |
| `rrqm/s, wrqm/s` | delta(merges) / interval | 每秒合并请求数 |
| `r_await, w_await` | delta(ticks) / delta(ios) | 平均读/写延迟 (ms) |
| `aqu-sz` | delta(time_in_queue) / interval / 1000 | 平均队列深度 |
| `%util` | delta(io_ticks) / interval / 1000 * 100 | 设备利用率 |
| `svctm` | io_ticks / (read_ios + write_ios) | 平均服务时间 |

**进程 IO** (`/proc/{pid}/io`):

| 字段 | 说明 |
|------|------|
| `rchar / wchar` | 读/写字符数（含缓存） |
| `syscr / syscw` | 读/写系统调用次数 |
| `read_bytes / write_bytes` | 实际磁盘读/写字节数 |
| `cancelled_write_bytes` | 取消的写字节数 |

### 展示方案

- **设备总览**：所有块设备的 IOPS / 吞吐 / 延迟 / 利用率
- **设备详情**：选中设备的完整统计 + 历史趋势 sparkline
- **进程 IO TOP**：按磁盘 IO 排序的进程列表
- **虚拟化 IO**：virtio-blk 设备的 IO 统计

---

## CPU 性能计数器模块 (`msr`) — 平台分层实现

> 模块名沿用历史称呼，**并不读取 MSR 寄存器**。所有数据来自
> `perf_event_open`。平台差异集中在 `src/top/msr/platform/`：公共层只负责
> 打开事件组、差分、速率换算、可用性与快照。

### 目录结构

| 文件 | 职责 |
|------|------|
| `src/collector/msr.rs` | 平台无关的 `perf_event_open` / `PerfEventGroup` 组读与 multiplex 缩放、cpuinfo 解析 |
| `src/top/msr/collector.rs` | 平台无关采集循环：按 slot 差分、真实墙钟 `/s`、`N/A`、summary、快照 |
| `src/top/msr/platform/mod.rs` | `PlatformSpec` / `PmcPlatform` 类型、slot 编号、stall 模型、运行时探测工厂 |
| `src/top/msr/platform/generic.rs` | 架构中立默认（通用 perf 事件，标签不声称 LLC） |
| `src/top/msr/platform/x86.rs` | Intel / AMD TopDown L1 raw 事件与 slots 口径 |
| `src/top/msr/platform/arm64.rs` | PMUv3 原生事件、运行时 PMU type 探测 |

平台在**运行时**探测（同一个 aarch64 二进制要同时支持 Kunpeng-920
`CPU part 0xd01` / PMU type 8 和 384 核 HiSilicon `0xd06` / PMU type 10），
因此 PMU `type` 从
`/sys/bus/event_source/devices/armv8_pmuv3_0/type` 读取，绝不硬编码。

### 采集字段

平台给出若干组共调度的 `EventSpec`（slot + `type` + `config`）。公共层按
`PERF_FORMAT_GROUP` 读取、按 `time_enabled/time_running` 缩放，取相邻两次
采样的差值；每秒速率用**真实墙钟间隔**换算，因此 daemon 以 10 秒间隔录制的
快照在回放时数值仍正确。

| slot | 平台事件 | 说明 |
|------|---------|------|
| cycles / instructions | 通用或 `cpu_cycles` / `inst_retired` | IPC = 指令差 / 周期差 |
| LL ref / LL miss | x86：通用 LLC 事件；arm64：`ll_cache` / `ll_cache_miss` | 见下方语义说明 |
| branch / branch miss | 通用分支事件 | 分支预测失败率 |
| stall FE / BE | 通用 stalled-cycles 或 TopDown raw | 由平台 `StallModel` 决定分母 |
| L1D / DTLB / ITLB / L1I | `PERF_TYPE_HW_CACHE` read-miss 或 PMUv3 `*_refill` | 与 LL miss **不同的计数器** |

Intel 用 `PERF_TYPE_RAW 0x19c/0x10e`（slots = 2×cycles），AMD 用
`0x012e/0x022e`（slots = 8×cycles）；这些常量只存在于 `x86.rs`。

### 为什么 arm64 不再显示 "LLC Miss Rate"

内核把通用 `PERF_COUNT_HW_CACHE_REFERENCES` / `_MISSES` 映射到
`L1D_CACHE` / `L1D_CACHE_REFILL`，而 `PERF_TYPE_HW_CACHE` 的 L1D/READ/MISS
也映射到同一个 `L1D_CACHE_REFILL`。原实现因此把 **L1D refill rate 标成了
LLC Miss Rate**，并把同一个计数器在两列里重复展示。同组读取在 16 核开发机
与 384 核物理机上都验证了这一点（两次计数逐位相等）。

新实现在 arm64 上改用 PMUv3 原生 `ll_cache` / `ll_cache_miss`，并把
L1D/DTLB/ITLB/L1I 换成对应 `*_refill` 事件，消除重复计量。

**语义限制（实测）**：物理机上 `l3d_cache*` 与 `ll_cache*` 计数完全一致；
同组、无 multiplex 的读取显示空闲核上 `ll_cache_miss` 甚至多于
`ll_cache`（例如 61 vs 47），说明两者口径不同。因此 `miss/ref` 不是有效的
cache miss rate（界面曾出现 404%）。平台通过 `ll_ratio_valid = false` 声明
这一点：该比值列显示 `N/A`、趋势曲线不绘制，但**绝对事件速率
（`LL Refills/s`、`L1D Refill/s/cpu` 等）仍正常显示**。x86 的通用 LLC
事件是规范的 ref/miss 对，保留 `LLC Miss Rate`。旧录制回放时用架构中立
标签并同样不显示比值，避免把历史数值误当成可靠的 miss rate。

**Stall 合计**：Intel/AMD TopDown 的 FE+BE 是互补分解（合计有界），而
通用 `stalled-cycles` 在 arm64 上是两个独立计数器，实测 per-CPU 合计可达
120%。平台用 `stall_total_valid` 声明，无效时 `Stalled%` 列显示 `N/A`，
FE/BE 两列仍各自展示。

### 规模与可用性

- 在线 CPU 取自 `/sys/devices/system/cpu/online` 的**真实列表**（不是
  `max+1`），稀疏/离线拓扑不会打开不存在的 CPU fd。
- 384 核 × 3 组 × 4 事件约 4600 fd；先把 `RLIMIT_NOFILE` 提到 hard limit，
  再按预算裁剪 CPU 列表并在信息栏报告跳过的核数。
- 事件被内核拒绝时跳过；组首事件失败会自动换用同组其它事件重建组。
- 视图按实际打开的 slot 位图渲染：未采集的列显示灰色 `N/A`，不把
  「没测到」呈现成 `0.00%`；首页 `[P]MC` 行同步。
- 全部事件打不开时 `source` 标为 `unavailable`；权限判定为 `root` 或
  `perf_event_paranoid <= 1`（不检查 `CAP_PERFMON` 位）。
- 快照以 `v3` 标签写入（新增平台描述符）；`v2` 与无标签四元组录制文件
  仍可回放，但旧录制没有可用性/语义信息，按「全部可用 + 架构中立标签」
  处理，**仍会呈现历史上的 `0.00%`**，建议重新录制。
- `doc/daemon/pmu.md` 的「硬件 PMU → 软件 `cpu-clock`」回退属于 daemon
  采样子系统，**不作用于本模块**：这里要么是真硬件计数，要么是 `N/A`。

### 展示方案

- **CPU 性能总览**：IPC、平台相关的 LL/cache 率、分支预测率等
- **per-CPU 详情**：每个 CPU 的完整 PMC 计数器值

> 原先的 CPU 分布热力图视图已移除，模块只保留总览与 per-CPU 详情两种模式。

---

## NUMA 监控模块 (`numa`) — 新增

### 设计目标

类似 Intel 开源工具 [numatop](https://github.com/intel/numatop) 的功能，但集成在 systop 统一框架中，无需单独安装。重点关注：
- **进程 NUMA 内存分布**：每个进程在各 NUMA 节点上的内存占用（RSS/HugePages）
- **NUMA 本地/远端内存访问带宽**：通过 PMU（uncore IMC）或 `/sys/devices/system/node/nodeN/numastat` 度量本地与远端内存访问的比例和带宽
- **NUMA 大页分布**：每个 NUMA 节点上各种大页（2MB/1GB）的分配与使用情况
- **NUMA 拓扑与距离**：节点间拓扑关系和 NUMA distance 矩阵
- **NUMA 内存迁移统计**：跨节点页面迁移（numa_hit/miss/foreign/interleave/local/other）

### 采集字段

**NUMA 拓扑信息**（启动时一次性采集）：

| 字段 | 数据源 | 说明 |
|------|--------|------|
| `node_count` | `/sys/devices/system/node/` | NUMA 节点总数 |
| `node_cpulist[N]` | `/sys/devices/system/node/nodeN/cpulist` | 每节点 CPU 列表 |
| `distance_matrix` | `/sys/devices/system/node/nodeN/distance` | 节点间 NUMA 距离矩阵 |
| `memory_topology` | `/sys/devices/system/node/nodeN/meminfo` | 每节点内存总量 |

**NUMA 节点内存统计**（周期采集）：

| 字段 | 数据源 | 说明 |
|------|--------|------|
| `MemTotal` | `/sys/devices/system/node/nodeN/meminfo` | 节点总内存 |
| `MemFree` | `/sys/devices/system/node/nodeN/meminfo` | 节点空闲内存 |
| `MemUsed` | 计算 Total - Free | 节点已用内存 |
| `Active / Inactive` | `/sys/devices/system/node/nodeN/meminfo` | 活跃/非活跃页 |
| `FilePages / AnonPages` | `/sys/devices/system/node/nodeN/meminfo` | 文件页/匿名页 |
| `Slab / SReclaimable` | `/sys/devices/system/node/nodeN/meminfo` | Slab 内存 |
| `Mapped / Shmem` | `/sys/devices/system/node/nodeN/meminfo` | 映射/共享内存 |

**NUMA 节点大页统计**（周期采集）：

| 字段 | 数据源 | 说明 |
|------|--------|------|
| `hugepages_total_2m` | `/sys/devices/system/node/nodeN/hugepages/hugepages-2048kB/nr_hugepages` | 2MB 大页配置总数 |
| `hugepages_free_2m` | `.../free_hugepages` | 2MB 大页空闲数 |
| `hugepages_surplus_2m` | `.../surplus_hugepages` | 2MB 大页超额分配 |
| `hugepages_total_1g` | `/sys/devices/system/node/nodeN/hugepages/hugepages-1048576kB/nr_hugepages` | 1GB 大页配置总数 |
| `hugepages_free_1g` | `.../free_hugepages` | 1GB 大页空闲数 |
| `hugepages_surplus_1g` | `.../surplus_hugepages` | 1GB 大页超额分配 |

**NUMA 访问统计**（周期采集，delta 计算）：

| 字段 | 数据源 | 说明 |
|------|--------|------|
| `numa_hit` | `/sys/devices/system/node/nodeN/numastat` | 本节点分配成功（进程目标就是此节点） |
| `numa_miss` | `/sys/devices/system/node/nodeN/numastat` | 本节点分配但进程目标是其他节点 |
| `numa_foreign` | `/sys/devices/system/node/nodeN/numastat` | 进程目标是此节点但被分配到其他节点 |
| `interleave_hit` | `/sys/devices/system/node/nodeN/numastat` | interleave 策略命中次数 |
| `local_node` | `/sys/devices/system/node/nodeN/numastat` | 本地 CPU 触发的本节点分配 |
| `other_node` | `/sys/devices/system/node/nodeN/numastat` | 远端 CPU 触发的本节点分配 |
| `local_ratio` | 计算 local_node / (local_node + other_node) | 本地访问占比 |
| `miss_ratio` | 计算 numa_miss / (numa_hit + numa_miss) | 远端访问占比 |

**NUMA 内存带宽**（通过 PMU uncore IMC 或 `/proc/vmstat`）：

| 字段 | 数据源 | 说明 |
|------|--------|------|
| `local_bw_read` | uncore PMU: `UNC_M_CAS_COUNT.RD` | 本地内存控制器读带宽 (MB/s) |
| `local_bw_write` | uncore PMU: `UNC_M_CAS_COUNT.WR` | 本地内存控制器写带宽 (MB/s) |
| `remote_bw_read` | uncore PMU: `UNC_M_TAGCHK.*` 或 QPI/UPI 计数器 | 远端读带宽 (MB/s) |
| `remote_bw_write` | uncore PMU: QPI/UPI 数据计数器 | 远端写带宽 (MB/s) |
| `total_bw` | 计算 local + remote | 总内存带宽 |
| `local_bw_ratio` | 计算 local / total | 本地带宽占比 |
| `numa_pages_migrated` | `/proc/vmstat` pgmigrate_success/fail | 页面迁移统计 |

> **注意**：uncore PMU 的事件编码因 CPU 型号（Skylake/CascadeLake/IceLake/SapphireRapids/AMD Zen）而异，
> 需复用 `src/collector/msr.rs` 的 CPU 型号检测和 perf_event_open 封装。
> 若 uncore PMU 不可用，降级到仅使用 numastat + /proc/vmstat 估算。

**进程 NUMA 内存分布**（周期采集，按需或 top-N）：

| 字段 | 数据源 | 说明 |
|------|--------|------|
| `pid` | 进程扫描 | 进程 PID |
| `comm` | `/proc/{pid}/comm` | 进程名（缓存） |
| `total_rss` | `/proc/{pid}/status` VmRSS | 进程总 RSS |
| `numa_rss[N]` | `/proc/{pid}/numa_maps` 解析 | 在 NUMA 节点 N 上的 RSS 页数 |
| `numa_huge[N]` | `/proc/{pid}/numa_maps` huge= 字段 | 在 NUMA 节点 N 上的大页页数 |
| `numa_anon[N]` | `/proc/{pid}/numa_maps` anon= 字段 | 在 NUMA 节点 N 上的匿名页数 |
| `numa_file[N]` | `/proc/{pid}/numa_maps` file= 字段 | 在 NUMA 节点 N 上的文件页数 |
| `numa_dirty[N]` | `/proc/{pid}/numa_maps` dirty= 字段 | 在 NUMA 节点 N 上的脏页数 |
| `preferred_node` | `/proc/{pid}/numa_maps` policy 字段 | 进程 NUMA 分配策略与首选节点 |
| `local_ratio` | 计算 | 进程内存本地化比率 |

> **开销控制**：`/proc/{pid}/numa_maps` 读取开销较大（需内核遍历进程 VMA），
> 默认仅对 top-N 进程（按 RSS 排序前 20 名）采集 numa_maps。
> 支持 `--numa-top-n` 参数配置 N 值（范围 5~100，默认 20）。
> 进程列表通过 ProcessBackend 三层 Fallback 获取基础信息，仅 numa_maps 需额外读取。

### 实现方案

```rust
/// NUMA topology information (collected once at startup)
pub struct NumaTopology {
    pub node_count: usize,
    pub node_cpus: Vec<Vec<u32>>,      // CPUs per node
    pub distance_matrix: Vec<Vec<u32>>, // node-to-node distance
    pub node_mem_total: Vec<u64>,       // total memory per node (bytes)
}

/// Per-node memory and access statistics
pub struct NodeStats {
    pub node_id: u32,
    // Memory usage
    pub mem_total: u64,
    pub mem_free: u64,
    pub mem_used: u64,
    pub active: u64,
    pub inactive: u64,
    pub file_pages: u64,
    pub anon_pages: u64,
    pub slab: u64,
    // Hugepages per node
    pub hugepages_2m_total: u64,
    pub hugepages_2m_free: u64,
    pub hugepages_1g_total: u64,
    pub hugepages_1g_free: u64,
    // NUMA access counters (delta per interval)
    pub numa_hit: u64,
    pub numa_miss: u64,
    pub numa_foreign: u64,
    pub local_node: u64,
    pub other_node: u64,
    pub interleave_hit: u64,
    // Memory bandwidth (via uncore PMU, optional)
    pub local_bw_read_mbps: f64,
    pub local_bw_write_mbps: f64,
    pub remote_bw_read_mbps: f64,
    pub remote_bw_write_mbps: f64,
}

/// Per-process NUMA memory distribution
pub struct ProcessNumaInfo {
    pub pid: u32,
    pub comm: String,
    pub total_rss_kb: u64,
    pub numa_rss_pages: Vec<u64>,   // pages per node
    pub numa_huge_pages: Vec<u64>,  // huge pages per node
    pub policy: String,             // NUMA allocation policy
    pub preferred_node: Option<u32>,
    pub local_ratio: f64,           // memory locality ratio
}

/// NUMA monitor collector
pub struct NumaCollector {
    topology: NumaTopology,
    node_stats: Vec<NodeStats>,
    prev_numastat: Vec<NumaStatRaw>,   // for delta calculation
    process_numa: Vec<ProcessNumaInfo>,
    top_n: usize,                      // number of top processes to collect numa_maps
    uncore_pmu: Option<UncorePmuReader>, // optional uncore PMU for memory bandwidth
}
```

**带宽采集分层实现**：

| 层级 | 方式 | 精度 | 要求 |
|------|------|------|------|
| L1: uncore PMU | `perf_event_open` 读 IMC 计数器 | 高（精确到 cacheline） | perf_event_paranoid ≤ 0 或 root |
| L2: numastat delta | numastat hit/miss/local/other 变化率 | 中（只有次数无字节数） | 无特殊权限 |
| L3: /proc/vmstat | pgmigrate / numa_pte_updates 等 | 低（仅迁移统计） | 无特殊权限 |

### 展示方案

#### 视图一：NUMA 总览（默认视图）

```
┌─ NUMA Topology ──────────────────────────────────────────────────────────────┐
│ Nodes: 4    CPUs: 128 (32/node)    Distance: [10 21 31 31;                  │
│                                               21 10 31 31;                  │
│                                               31 31 10 21;                  │
│                                               31 31 21 10]                  │
├─ Node Memory ────────────────────────────────────────────────────────────────┤
│ Node  MemTotal    MemUsed     MemFree     Active      Inactive    Slab      │
│  0     128 GB      96 GB       32 GB       72 GB       20 GB      3.2 GB    │
│  1     128 GB     112 GB       16 GB       88 GB       22 GB      2.8 GB    │
│  2     128 GB      64 GB       64 GB       48 GB       12 GB      3.0 GB    │
│  3     128 GB      88 GB       40 GB       64 GB       18 GB      2.6 GB    │
│  ▰▰▰▰▰▰▰▰▰▰▰▰▰▱▱▱   ▰▰▰▰▰▰▰▰▰▰▰▰▰▰▱▱   ▰▰▰▰▰▰▰▰▱▱▱▱▱▱▱▱   ▰▰▰▰▰▰▰▰▰▰▰▱▱▱▱▱│
│        75%                87%                50%                69%          │
├─ NUMA Access Stats (delta/s) ────────────────────────────────────────────────┤
│ Node  Hit/s       Miss/s      Foreign/s   Local/s     Other/s    Local%     │
│  0     1.2M        12K         8K          1.1M        120K       90.2%     │
│  1     980K        45K         15K         920K        105K       89.8%     │
│  2     650K         8K         3K          640K         18K       97.3%     │
│  3     800K        22K         12K         780K         42K       94.9%     │
├─ Memory Bandwidth (MB/s) ────────────────────────────────────────────────────┤
│ Node  Local-R     Local-W     Remote-R    Remote-W    Total      Local%     │
│  0     12800       6400        1200        600         21000      91.4%     │
│  1     11200       5600        2400        1200        20400      82.4%     │
│  2     8600        4300        800         400         14100      91.5%     │
│  3     9800        4900        1600        800         17100      85.9%     │
└──────────────────────────────────────────────────────────────────────────────┘
```

#### 视图二：NUMA 大页分布

```
┌─ Hugepages per NUMA Node ────────────────────────────────────────────────────┐
│         │── 2MB Hugepages ──│              │── 1GB Hugepages ──│             │
│ Node    Total   Free    Used  Surplus      Total   Free    Used  Surplus    │
│  0       2048    512    1536     0            16      4      12      0      │
│  1       2048    256    1792     0            16      2      14      0      │
│  2       2048   1024    1024     0            16      8       8      0      │
│  3       2048    768    1280     0            16      6      10      0      │
│ Total    8192   2560    5632     0            64     20      44      0      │
│                                                                             │
│  2MB:  ▰▰▰▰▰▰▰▱▱  ▰▰▰▰▰▰▰▰▱  ▰▰▰▰▰▱▱▱▱  ▰▰▰▰▰▰▱▱▱                      │
│  1GB:  ▰▰▰▰▰▰▱▱  ▰▰▰▰▰▰▰▱  ▰▰▰▰▱▱▱▱  ▰▰▰▰▰▱▱▱                          │
│         Node 0     Node 1     Node 2     Node 3                             │
└──────────────────────────────────────────────────────────────────────────────┘
```

#### 视图三：进程 NUMA 内存分布（Top-N）

```
┌─ Process NUMA Memory (Top 20 by RSS) ────────────────────────────────────────┐
│ PID      COMM              RSS     Policy     Node0   Node1   Node2   Node3  │
│ 12345    qemu-system-x86   64 GB   bind:0,1   48 GB   16 GB    -       -     │
│ 12400    qemu-system-x86   32 GB   bind:2,3    -       -      24 GB   8 GB   │
│ 23456    java              16 GB   default     4 GB    4 GB    4 GB    4 GB   │
│ 34567    mysql             8 GB    bind:0      8 GB    -       -       -      │
│ ...                                                                          │
│                                                                              │
│ Selected: PID 12345 qemu-system-x86                Local%: 98.2%             │
│  Node 0: ▰▰▰▰▰▰▰▰▰▰▰▰▰▰▰▰▰▰▰▰▰▰▰▰▰▰▰▰▰▰ 48 GB (75.0%)  [2MB×24576]     │
│  Node 1: ▰▰▰▰▰▰▰▰▰▰ 16 GB (25.0%)  [2MB×8192]                             │
│  Node 2: (none)                                                              │
│  Node 3: (none)                                                              │
└──────────────────────────────────────────────────────────────────────────────┘
```

### 交互操作

> **键位规范**：完整键位以 [keybindings.md](keybindings.md) 为准。`Tab` 是本模块私有键
> （L4，全局 tab 切换只用 `1-9`）；`1` `2` `3` 与 L2 的 `1-9` 重叠（L2 优先），单模块场景下仍生效。

| 按键 | 功能 |
|------|------|
| `Tab` / `1` / `2` / `3` | 切换视图（总览 / 大页 / 进程） |
| `↑` / `↓` | 在进程视图中选择进程 |
| `Enter` | 展开选中进程的详细 NUMA 内存分布 |
| `s` | 切换排序（按 RSS / 按 Local% / 按 Miss%） |
| `n` | 切换排序方向（升序/降序） |
| `r` | 强制刷新 |
| `Esc` / `Backspace` | 返回 Homepage |

### 性能优化

| 技术 | 说明 |
|------|------|
| numastat 批量读取 | 使用 fd 复用 + pread 读取各节点的 numastat，避免频繁 open/close |
| numa_maps 按需采集 | 仅对 top-N 进程（按 RSS 排序）读取 `/proc/{pid}/numa_maps`，默认 N=20 |
| numa_maps 降频采集 | numa_maps 读取开销大，每 2~3 个 tick 采集一次，其余 tick 仅更新 numastat |
| 拓扑信息缓存 | NUMA 拓扑（节点数、CPU 列表、距离矩阵）启动时采集一次，运行中不再读取 |
| uncore PMU 批量读取 | 使用 perf_event group 一次 read 读取所有 IMC 计数器 |
| delta 计算避免除零 | numastat / PMU 计数器 delta 为 0 时显示 "-" 而非 NaN |

---

## 系统压力指标 (PSI) — 新增

> **设计动机**：利用率（CPU%、内存使用率、磁盘 %util）回答的是"资源被用了多少"，
> 但定位现网"系统看起来不忙却很慢"的问题时，真正需要的是"任务因为等某种资源被卡了多久"。
> Linux 4.20+ 提供的 PSI（Pressure Stall Information）正是这一信号：它直接量化
> CPU / 内存 / IO 三类资源的**停顿时间占比**，往往一眼就能指出瓶颈在哪类资源。
>
> PSI 不是一个独立子命令，而是作为**横切指标**注入 homepage 总览栏以及 `cpu` / `mem` / `io`
> 三个模块的摘要区。采集成本极低（3 个小文件），无需 root、无需 eBPF。

### 数据源与字段

PSI 暴露在三个文件中（容器场景下还有 per-cgroup 版本，见 [cgroup.md](cgroup.md)）：

| 文件 | 资源 | 说明 |
|------|------|------|
| `/proc/pressure/cpu` | CPU | 仅有 `some` 行（CPU 没有 "full" 概念） |
| `/proc/pressure/memory` | 内存 | 有 `some` 和 `full` 两行 |
| `/proc/pressure/io` | IO | 有 `some` 和 `full` 两行 |

每个文件的内容格式（以 memory 为例）：

```
some avg10=0.00 avg60=0.12 avg300=0.45 total=12345678
full avg10=0.00 avg60=0.08 avg300=0.31 total=8765432
```

| 字段 | 含义 |
|------|------|
| `some` | **至少一个**任务因等待该资源而停顿的时间占比（部分停顿） |
| `full` | **所有**非空闲任务都因等待该资源而停顿的时间占比（完全停顿，资源严重瓶颈） |
| `avg10 / avg60 / avg300` | 过去 10s / 60s / 300s 的停顿时间百分比（0~100） |
| `total` | 累计停顿微秒数（单调递增，用于 delta 计算瞬时停顿率） |

> **`some` vs `full` 的判读**：
> - `some` 高 → 存在资源竞争，部分任务在等（如内存回收、IO 排队）。
> - `full` 高 → 资源已成为系统级瓶颈，连本可运行的任务都在干等，吞吐严重受损。
> - 内存 `full > 10%` 通常意味着系统在频繁直接回收 / swap，是 OOM 前兆。
> - IO `full` 高且 CPU idle 高 → 经典的"卡在磁盘"现象。

### 采集结构

```rust
/// One pressure line (some / full)
#[derive(Default, Clone, Copy)]
pub struct PsiLine {
    pub avg10: f32,
    pub avg60: f32,
    pub avg300: f32,
    pub total_us: u64,     // monotonic, for delta
}

/// PSI for one resource (cpu has only `some`)
#[derive(Default, Clone, Copy)]
pub struct PsiResource {
    pub some: PsiLine,
    pub full: PsiLine,         // cpu: always zero
    pub stall_rate: f32,       // derived: delta(some.total_us) / interval_us, 0~1
}

pub struct PsiCollector {
    pub cpu: PsiResource,
    pub memory: PsiResource,
    pub io: PsiResource,
    available: bool,           // false on kernel < 4.20 or CONFIG_PSI=n
    prev_total: [u64; 3],      // for stall_rate delta
    reader: HeapBufferReader,  // reused stack/heap buffer
}
```

- **可用性探测**：启动时尝试 `open("/proc/pressure/cpu")`，失败（`ENOENT`）则标记
  `available = false`，所有 PSI 面板显示 `unavailable (kernel < 4.20 or CONFIG_PSI=n)`。
- **stall_rate**：用 `total_us` 的 delta 除以采样间隔，得到比 avg10 更灵敏的瞬时停顿率，
  用于 homepage 趋势 sparkline。

### 展示集成

PSI 不单独占用一个 Tab，而是分散注入：

**(1) Homepage 新增 PSI 面板 — 1 行**（位于 CPL 面板之下）：

```
│ [P]SI | cpu-some    2.3% | mem-some    0.0% | mem-full    0.0% | io-some    18.5% | io-full     12.1% |
```

| 字段 | 来源 | 颜色规则 |
|------|------|----------|
| `cpu-some` | cpu.some.avg10 | <10% 绿, <30% 黄, ≥30% 红 |
| `mem-some` | memory.some.avg10 | <5% 绿, <15% 黄, ≥15% 红 |
| `mem-full` | memory.full.avg10 | >0 黄, ≥10% 红（红色闪烁，OOM 前兆） |
| `io-some` | io.some.avg10 | <10% 绿, <30% 黄, ≥30% 红 |
| `io-full` | io.full.avg10 | <5% 绿, <20% 黄, ≥20% 红 |

> homepage 历史环形缓冲区新增 `psi_cpu_history` / `psi_mem_history` / `psi_io_history`
> 三条 60 点曲线，供未来在面板内嵌 sparkline。

**(2) cpu / mem / io 模块摘要区**：各模块在标题区追加一行该资源的 PSI 三档均值
（avg10/avg60/avg300）+ `some/full` 对比，并以 stall_rate 驱动一条 sparkline，
帮助判断"利用率不高但停顿严重"的场景。

### 配置

```toml
[psi]
enabled = true        # 仅 daemon 模式生效：关闭后 daemon 不采集 PSI。
                      # 实时 TUI 始终采集（成本极低、不可用时自动降级）。
# avg10 着色阈值（百分比），留空使用上表内置默认
# mem_full_warn = 0.0
# io_full_warn  = 5.0
```

### 性能优化

| 技术 | 说明 |
|------|------|
| fd 复用 | 启动时一次性 open 三个 pressure 文件，运行中仅 `pread` + `lseek(0)` 重读，避免反复 open/close |
| 栈缓冲解析 | 每文件 < 256B，单次 pread 进栈缓冲区，`memchr` 定位 `avg10=`/`total=` 字段 |
| 降级零开销 | `available=false` 时整个采集路径短路，不产生任何 syscall |
| delta 防回绕 | `total_us` 单调递增，delta 计算用 `saturating_sub` 防止文件重置导致负值 |

### 内核兼容性

| 特性 | 最低内核 | 降级策略 |
|------|----------|----------|
| `/proc/pressure/*` | 4.20+ 且 `CONFIG_PSI=y` | 不可用时标记 `available=false`，面板显示提示，不影响其他模块 |
| per-cgroup PSI (`<cgroup>/{cpu,memory,io}.pressure`) | 4.20+ cgroup v2 | 见 [cgroup.md](cgroup.md)，独立降级 |

---

## CPU 拓扑模块 (`topo`) — 新增

`systop topo` 以树形展示 CPU 多层级硬件拓扑 `Socket → NUMA → Die → CCX(L3) → Core → Thread`，
在对应层级挂接各级缓存（L1/L2/L3）的大小与共享范围，并可叠加实时每-逻辑-CPU 利用率热力。

- **数据源**：纯 sysfs（`/sys/devices/system/cpu/cpuN/topology/*` 与 `cache/index*/`），无需 root。
- **CCX/CCD 推导**：sysfs 无 CCX/CCD 直接标签；CCX 由 L3 缓存共享域推导，CCD 近似取 `die_id`。
- **层级折叠**：不细分父层级的层（单 socket、`die_id` 全 0、无 SMT 等）自动隐藏。
- **实时叠加**：内部持有 `CpuCollector`，父节点显示其 CPU 平均利用率，`t` 键切换静态/实时。

详见 [topo.md](topo.md)。

