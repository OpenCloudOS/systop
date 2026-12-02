# Daemon 模式 (`daemon`)

> 本文档按功能拆分为多个子文档，以下为总览和核心架构定义。

## 子文档索引

| 文档 | 内容 |
|------|------|
| [config.md](config.md) | 配置文件（TOML）+ 各模块独立采集频率 |
| [cpu_budget.md](cpu_budget.md) | CPU 开销控制（虚拟化全售卖场景） |
| [pmu.md](pmu.md) | PMU 热点采集（Per-NUMA 多线程管道） |
| [process.md](process.md) | Process 数据采集（Daemon 模式） |
| [replay.md](replay.md) | 历史回放（TUI Replay） |
| [trigger.md](trigger.md) | eBPF 触发式告警（sched_delay / long_vmexit） |
| [perf.md](perf.md) | Perf 性能对比与验证 |

---

## 架构总览

Daemon 由三个独立子系统组成，各自拥有独立的线程模型和 I/O 路径：

```
┌─────────────────────────────────────────────────────────────────────────────┐
│                          systop daemon                                      │
│                                                                             │
│  ┌─────────────────────────────────────────────────────────────────────┐   │
│  │  Module 子系统 (Pub-Sub TaskScheduler)                              │   │
│  │                                                                     │   │
│  │  Main Thread:                                                       │   │
│  │    TaskScheduler.run_cycle()                                        │   │
│  │      → [cpu] → [mem] → [irq] → [net] → [io] → [vmm] → [msr]      │   │
│  │      → [process]                                                    │   │
│  │    DataRecorder.record() → RotatingStorage → .dat files             │   │
│  │                                                                     │   │
│  │  Budget: max_collect_time_us (10~1000us)                            │   │
│  │  Yield: inter-stage yield + cooperative collect                     │   │
│  └─────────────────────────────────────────────────────────────────────┘   │
│                                                                             │
│  ┌─────────────────────────────────────────────────────────────────────┐   │
│  │  PMU 子系统 (独立线程池, Per-NUMA, Ring Reader 直写 ring buffer)        │   │
│  │                                                                     │   │
│  │  Per-NUMA: N × Ring Reader → SharedNumaRingWriter (Arc) 直写 ring buffer  │   │
│  │              + 持有 per-CPU task ring fd, 本地更新 TaskEventIndex   │   │
│  │  Global:    1 × CountingBloomFilter (Arc, 单 cache-line probe)      │   │
│  │             1 × Dict Writer (DictWriteRequest MPSC → CircularDictAllocator) │   │
│  │             1 × Systop Writer (PreparedTaskEvent → TaskEventIndex + MetadataDict) │   │
│  │  I/O:       mmap ring buffer + 内嵌 callchain/metadata dict region (零 syscall) │   │
│  │  Output:    单一 .pmu 文件 (内嵌两类 dict region) → perf.data 转换  │   │
│  └─────────────────────────────────────────────────────────────────────┘   │
│                                                                             │
│  ┌─────────────────────────────────────────────────────────────────────┐   │
│  │  Trigger 子系统 (eBPF 触发式告警)                                    │   │
│  │                                                                     │   │
│  │  Main Thread: TriggerManager.poll_and_write()                       │   │
│  │  Kernel:      eBPF tracepoint → BPF ring buffer                    │   │
│  │  Rules:       sched_delay, long_vmexit (可扩展)                     │   │
│  │  Output:      trigger.log (size-based rotation)                     │   │
│  │  Script:      可配置触发脚本 (per-rule / global)                    │   │
│  └─────────────────────────────────────────────────────────────────────┘   │
│                                                                             │
│  ┌─────────────────────────────────────────────────────────────────────┐   │
│  │  进程生命周期管理                                                    │   │
│  │  Daemonize: double-fork + setsid + pipe (PID 回传)                  │   │
│  │  Signal:    SIGTERM/SIGINT → AtomicBool RUNNING → graceful shutdown │   │
│  │  PID file:  /var/run/systop.pid                                     │   │
│  │  Status:    /dev/shm/systop.status (JSON, tmpfs)                    │   │
│  └─────────────────────────────────────────────────────────────────────┘   │
└─────────────────────────────────────────────────────────────────────────────┘
```

### 三大子系统对比

| 特性 | Module | PMU | Trigger |
|------|--------|-----|---------|
| **线程模型** | 主线程单线程调度 | Per-NUMA 多线程池 | 主线程轮询 (内核态 eBPF) |
| **采集方式** | 周期性 poll (/proc, /sys, MSR) | perf_event_open 中断采样 | eBPF tracepoint 触发 |
| **数据格式** | 二进制 .dat (STRC 格式) | 二进制 .pmu (SYSTOPMU 格式, 内嵌 dict region) | 文本 trigger.log |
| **I/O 后端** | SyscallFileWriter (write(2)) | MmapRingWriter (mmap) | SyscallFileWriter (write(2)) |
| **轮转策略** | 时间轮转 (默认 30min) + 年龄淘汰 | 固定大小 ring buffer (覆盖写) | 大小轮转 (默认 10MB) |
| **CPU 开销** | 可控 (budget + yield) | 极低 (内核采样 + 用户态写入) | 近零 (仅异常时触发) |
| **配置节** | `[module]` | `[pmu]` | `[trigger]` |

---

## 功能需求

1. **后台采集**：以 daemon 进程运行（double-fork + setsid），周期性采集所有/指定模块的数据
2. **数据存储**：写入本地文件，支持时间轮转和年龄淘汰
3. **历史回放**：`systop replay <file>` 在 TUI 界面中回放历史数据，支持按 tick 前进/后退、时间跳转、速度控制
4. **数据格式**：二进制格式，紧凑高效，支持前向兼容
5. **CPU 开销控制**（虚拟化全售卖场景）：
   - Pub-Sub TaskScheduler 调度模型，按优先级执行采集任务
   - 单次采集最大执行时间可配置（us 粒度，范围 10~1000us，默认 500us）
   - 分阶段采集 + inter-stage yield + cooperative collect，避免连续占用 CPU
   - 所有写入操作后自动 yield（`write_with_yield`）
6. **PMU 热点采集**：
   - 通过 perf_event_open 采样系统热点函数，生成单一 `.pmu` 文件（内嵌 callchain + metadata dict region）
   - 支持 freq 模式（频率采样）和 period 模式（固定事件计数间隔）
   - Per-NUMA 多线程管道，NUMA 感知内存分配；Reader 拓扑可配 `PerCore` / `PerNuma`
   - 调用栈 fingerprint 去重（`CountingBloomFilter` + `CircularDictAllocator` 环形覆盖），DWARF 用户态栈回溯
   - 跨重启自动复用 `.pmu`，扫描 dict region 重建 fp_index 与 bloom
   - 输出可转换为 perf.data 格式供 `perf report` / `perf script` 分析
7. **eBPF 触发式告警（Trigger）**：
   - 通过 eBPF 程序在内核态实时检测异常事件，触发式告警
   - 支持 `sched_delay`（调度延迟）和 `long_vmexit`（长 VM Exit + 内核栈回溯）
   - 告警规则独立配置，支持 per-rule 阈值、comm 过滤、排除过滤
   - Token Bucket 限流（global + per-rule），防止告警风暴
   - 可配置触发脚本（环境变量传递事件上下文）
   - 告警日志 size-based rotation
8. **实时状态监控**：
   - `daemon status` 读取 /dev/shm 状态文件 + mmap'd PMU header stats
   - 零开销实时显示：采样率、丢弃数、SLA 违规、进程事件计数
   - 显示数据文件摘要、磁盘占用、.pmu 文件详细 section 信息

---

## 进程生命周期

### Daemonize（双 Fork）

```
Original Parent ──fork──► Child 1 ──fork──► Child 2 (daemon)
      │                       │                    │
      │  reads PID from pipe  │  exits immediately │  writes PID to pipe
      ▼                       ▼                    ▼
  prints PID & exits       exits(0)          continues as daemon
```

- **pipe 机制**：grandchild 通过 pipe 将自己的 PID 回传给 original parent，确保打印正确的 daemon PID
- **setsid**：创建新会话，脱离终端
- **stdin/stdout/stderr → /dev/null**：避免终端 I/O
- **umask(0o022)**：设置合理的文件权限掩码

### 信号处理

| 信号 | 处理 |
|------|------|
| `SIGTERM` | 设置 `RUNNING = false`，主循环退出，graceful shutdown |
| `SIGINT` | 同 SIGTERM（支持 foreground 模式 Ctrl+C） |

### 状态文件

| 文件 | 路径 | 用途 |
|------|------|------|
| PID file | `/var/run/systop.pid` | 防止重复启动，stop/status 查找进程 |
| Status file | `/dev/shm/systop.status` | JSON 格式运行时状态（tmpfs，零磁盘 I/O） |

---

## I/O 后端

Daemon 提供三种 I/O 后端，按场景自动选择：

### 1. SyscallFileWriter（write(2) 系统调用）

```
write(data) → buf.extend_from_slice(data)   [pure memcpy, ~10ns]
flush()     → pwrite(fd, buf, offset)        [syscall, ~2-5us]
```

- 256KB 用户态缓冲区，批量 pwrite
- 最简单、最可移植的后端
- 用于：Module .dat 文件、Trigger log

### 2. IoUringFileWriter（io_uring 异步双缓冲）

```
write(data) → bufs[active].extend_from_slice(data)  [pure memcpy, ~10ns]
flush()     → wait_inflight()                        [reap previous CQE]
            → submit_write_sqe(bufs[active])         [~1us, non-blocking]
            → swap active buffer                     [CPU continues immediately]
```

- 双缓冲 overlap：CPU 填充 buffer B 的同时，内核异步写入 buffer A
- 需要 Linux 5.1+ 内核
- 自动检测：不可用时回退到 SyscallFileWriter
- 用于：Module .dat 文件（当 io_uring 可用时）

### 3. MmapRingWriter（mmap 零 syscall）

```
write_at(offset, data) → memcpy to mmap[offset]  [~10ns, no syscall]
read_at(offset, buf)   → memcpy from mmap[offset] [~10ns, no syscall]
```

- MAP_SHARED mmap，写入直接进入 page cache
- 内核异步 writeback，零系统调用
- 用于：PMU .pmu ring buffer

### 后端选择策略

| 场景 | 后端 | 原因 |
|------|------|------|
| Module .dat 文件 | FileWriter (io_uring → write(2)) | 顺序追加写，io_uring 双缓冲最优 |
| PMU ring buffer | MmapRingWriter | 固定大小随机写，mmap 零 syscall |
| PMU task events | MmapRingWriter (mmap memcpy) | TaskEventIndex 64B compound records + 全局 Mmap2Slot FIFO ring |
| PMU dict regions | MmapRingWriter (mmap memcpy) | 内嵌 callchain dict (CircularDictAllocator) + metadata dict (ExactDictFreeList + MmapHashTable) |
| Trigger log | SyscallFileWriter | 低频写入，简单可靠 |

---

## Module 数据格式（.dat）

```
┌──────────────────────────────────────────────┐
│ File Header (32 bytes)                       │
│  magic: [u8; 4] = b"STRC"                   │
│  version: u16 = 1                            │
│  flags: u16                                  │
│  start_timestamp: u64 (unix millis)          │
│  tick: u32 (collection interval ms)          │
│  module_mask: u32 (bit flag: cpu|mem|vmm..)  │
│  reserved: [u8; 8]                           │
├──────────────────────────────────────────────┤
│ Record 0                                     │
│  timestamp: u64 (unix millis)                │
│  module_id: u8                               │
│  data_len: u32                               │
│  data: [u8; data_len] (模块序列化数据)       │
├──────────────────────────────────────────────┤
│ Record 1 ...                                 │
└──────────────────────────────────────────────┘
```

### Module ID 映射

| ID | 名称 | 采集源 | 默认间隔 |
|----|------|--------|----------|
| 0 | cpu | /proc/stat | 1s |
| 1 | vmm | QEMU 进程遍历 | 60s |
| 2 | process | 全 PID 遍历 | 60s |
| 3 | irq | /proc/interrupts | 10s |
| 4 | msr | MSR 寄存器 | 10s |
| 5 | net | /proc/net/dev | 10s |
| 6 | io | /proc/diskstats | 10s |
| 7 | memory | /proc/meminfo | 60s |
| 8 | cgroup | /sys/fs/cgroup 遍历 | 10s |
| 9 | latency | eBPF 直方图 map 读取 | 10s |

---

## Trigger 日志格式

```
[2024-03-15 17:00:00.123] WARN sched_delay: pid=1234 comm="nginx" delay=15.3ms cpu=7 prev="ksoftirqd/7"(pid=42)
[2024-03-15 17:00:01.456] CRIT long_vmexit: pid=5678 comm="qemu-kvm" vcpu=3 exit_reason=EPT_VIOLATION(48) duration=25.30ms cpu=12 guest_rip=0xffffffff81234567 kstack=vmx_handle_exit+0x1a0 <- kvm_arch_vcpu_ioctl_run+0x2b0 <- kvm_vcpu_ioctl+0x350
```

- 每行一个事件，结构化 key=value 格式
- 时间戳：ktime_ns → wall-clock 转换（CLOCK_MONOTONIC → CLOCK_REALTIME）
- 严重级别：WARN（< 100ms）/ CRIT（≥ 100ms）
- long_vmexit 包含内核栈回溯（通过 /proc/kallsyms 符号解析）

---

## CLI 接口

所有 daemon 配置通过 TOML 配置文件驱动，CLI 仅提供启动控制参数：

```bash
# 启动 daemon（所有配置来自 config.toml）
systop daemon start --config /etc/systop/config.toml

# 前台运行（调试用，覆盖配置文件中的 foreground 设置）
systop daemon start --config config.toml --foreground

# 启动前清除已有数据文件
systop daemon start --config config.toml --clean

# 停止 daemon（发送 SIGTERM，等待 10s，超时后自动 SIGKILL）
systop daemon stop

# 立刻停止：直接 SIGKILL，不给 daemon 落盘的机会
#   - module 录制会丢掉「正在攒、尚未写出」的那个块（实测 8 秒采集丢 3.3KB，
#     短采集甚至可能整个文件为空）；已写出的块不受影响，文件仍可正常 replay
#   - .pmu 样本不丢：文件是 mmap(MAP_SHARED)，页在 page cache 里，
#     进程怎么死内核都会回写（只有主机掉电才会丢）；但 header 里的 ring_head
#     可能落后一轮，最新一批样本读不到
# 两种模式都只在进程确认消失后才删 PID 文件——PID 文件是 `daemon start`
# 防止重复启动的依据，提前删掉会让第二个 daemon 与正在退出的那个抢同一份 .pmu。
systop daemon stop --force

# 查看实时状态（零开销，读取 mmap'd header + /dev/shm status）
systop daemon status

# 回放历史数据（进入 TUI 界面）
systop replay /var/log/systop/systop-20240115-100000.dat
systop replay /var/log/systop/systop-20240115-100000.dat \
  --from "2024-01-15 10:00:00" --to "2024-01-15 11:00:00"

# PMU 数据转换（--from 必填；--to 缺省为 --from + 1 分钟）
systop pmu convert --input /var/log/systop/pmu-20240115-100000.pmu \
  --output perf.data \
  --from "2024-01-15 10:00:00"

# PMU 时间切片（叠加 CPU / NUMA 过滤）
systop pmu convert --input /var/log/systop/pmu-20240115-100000.pmu \
  --output slice.perf.data \
  --from "2024-01-15 10:00:00" --to "2024-01-15 10:05:00" \
  --cpus "0-15"

# PMU 进程级 TUI 热点分析
systop pmu ps --input /var/log/systop/pmu-20240115-100000.pmu \
  --from "2024-01-15 10:00:00" --to "2024-01-15 10:05:00"

# 离线浏览 .pmu 文件结构（header / chunk index / ring / dict 各 section）
systop pmu view --input /var/log/systop/pmu-20240115-100000.pmu

# TUI 回放快捷键（完整规范见 doc/keybindings.md）：
#   t / T     下一个 / 上一个 tick
#   空格      暂停/继续自动播放
#   +/-       加速/减速（0.5x / 1x / 2x / 4x）
#   b         跳转到指定时间
#   Home/End  跳转到开头/结尾
#   ] / [     下一个 / 上一个事件标记帧
#   x         切换事件标记叠加显示
#   1-9       切换模块标签页（Tab 键归各模块自用）
#   q         退出回放
#   Esc       逐层退出（先关帮助 / 退详情，最外层才退出）
```

---

## 源码结构

```
src/daemon/
├── mod.rs                  # 模块入口 + re-exports
├── config.rs               # DaemonConfig, PmuConfig, TOML 解析
├── runtime.rs              # start_daemon(), run_daemon_loop(), 模块创建, 存储估算
├── scheduler.rs            # TaskScheduler (Pub-Sub), CollectTask, BudgetHandle, yield
├── status.rs               # daemon_status(), stop_daemon(), PMU runtime stats 展示
├── process.rs              # daemonize(), signal handlers, PID/status file 管理
├── writer.rs               # I/O 后端: SyscallFileWriter, IoUringFileWriter, MmapRingWriter, FileWriter
├── util.rs                 # CPU affinity, 日志初始化, 磁盘空间, 启动 banner
│
├── module/                 # Module 子系统
│   ├── mod.rs              # 子模块入口
│   ├── recorder.rs         # DataRecorder: 二进制记录 (FileHeader + RecordHeader + data)
│   ├── storage.rs          # RotatingStorage: 时间轮转 + 年龄淘汰
│   ├── player.rs           # DataPlayer: 回放读取
│   ├── replay.rs           # TUI 回放界面
│   └── process_collector.rs # Daemon 模式进程采集器
│
├── pmu/                     # PMU 子系统 (详见 pmu.md)
│   ├── mod.rs               # Pmu DaemonComponent + StatusReporter
│   ├── allocator.rs         # ExactDictFreeList / CircularDictAllocator / TaskEventRegion
│   ├── config.rs            # PmuConfig / PmuTomlConfig / RingReaderMode
│   ├── eventfd.rs           # EventFd + EpollWaker + WriterWaker
│   ├── intern.rs            # SharedFilenameDict / SharedTemplateDict / TemplateKey (MMAP2 两级 intern)
│   ├── magnitude_buckets.rs # 数量级桶（daemon status 直方图）
│   ├── mmap_hash_table.rs   # MmapHashTable<H>: mmap 持久化的开放寻址哈希表
│   ├── perf.rs              # perf_event ABI 定义
│   ├── reuse.rs             # find_latest_pmu_pair / check_reuse_compat / scan_callchain_dict_for_reuse
│   ├── startup.rs           # decide_startup_mode / start_profiler / PmuStartupMode
│   ├── status.rs            # daemon status 渲染 (按 NUMA / 线程读取 mmap header stats)
│   ├── task_event_index.rs  # TaskEventIndex / TaskRecord (64B) / Mmap2Slot FIFO ring
│   ├── thread.rs            # spawn_on_cpus / NumaStack（mmap + mbind）
│   ├── unwinder.rs          # DWARF 栈回溯
│   ├── util.rs              # read_proc_maps, 时间解析
│   ├── ps/                  # pmu ps TUI (进程级热点分析)
│   │   ├── mod.rs           # 数据加载
│   │   ├── app.rs           # TUI 应用状态机
│   │   ├── process.rs       # 进程级热点聚合
│   │   └── ui.rs            # ratatui 渲染
│   ├── view/                # pmu view 离线浏览器
│   │   ├── mod.rs
│   │   ├── parser.rs        # 按页解析内嵌 dict 条目
│   │   ├── state.rs         # DictEntry / 视图状态
│   │   └── viewer.rs        # ratatui 渲染
│   ├── convert/             # .pmu → perf.data 转换
│   │   ├── mod.rs           # 公开 API re-exports
│   │   ├── core.rs          # 顶层编排 + compact 展开 + 拓扑排序
│   │   ├── comm_synth.rs    # COMM 合成 + 内核 text range 发现
│   │   └── tests.rs         # 转换集成测试
│   └── core/                # 核心数据面
│       ├── mod.rs
│       ├── profiler.rs      # PmuProfiler 入口 + MmapRingBuffer + TaskRing/TaskRingCpu
│       ├── pipeline.rs      # NumaPipeline + DictWriteRequest + CachePadded
│       ├── ring.rs          # Ring Reader 主循环：drain + 直写 ring + task ring 处理
│       ├── callchain.rs     # Dict Writer 线程 + CallchainFingerprint
│       ├── counting_bloom.rs# CountingBloomFilter (u8 counter, 支持 decrement)
│       ├── mmap2.rs         # MetadataDict + MetadataRefTracker
│       ├── task.rs          # Systop Writer 线程 (pmu-task)
│       └── pmu_file.rs      # .pmu 文件格式: PmuFileHeader (1024B) / RingSampleSlot (32B) / SharedNumaRingWriter / ChunkBitmap / EmbeddedDictReader
│
└── trigger/                # Trigger 子系统 (详见 trigger.md)
    ├── mod.rs              # TriggerManager, TriggerLogWriter, RateLimiter, ScriptExecutor
    ├── bpf_loader.rs       # aya BPF 加载器
    ├── common.rs           # 共享类型定义
    ├── kallsyms.rs         # /proc/kallsyms 符号解析器
    ├── sched_delay.rs      # 调度延迟检测规则
    └── long_vmexit.rs      # 长 VM Exit 检测规则 (含内核栈回溯)
```
