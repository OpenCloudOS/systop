# eBPF 触发式告警（Trigger）

> **目标**：在 daemon 模式下通过 eBPF 程序在内核态实时检测异常事件（如调度延迟过大、
> timer 中断卡住、OOM kill 等），当触发条件满足时通过 ring buffer 上报到用户态，
> 写入告警日志文件。与被动的周期性采集不同，trigger 是**事件驱动**的触发式机制，
> 仅在异常发生时产生开销。

## (a) 功能概述

| 特性 | 说明 |
|------|------|
| 告警模型 | 事件驱动：eBPF 程序在内核态判定异常，ring buffer 上报用户态 |
| 告警规则 | 像 modules 一样可配置，每个规则对应一个独立的 eBPF 程序 |
| 开关控制 | 全局开关（`Trigger.enabled`）+ 每规则独立开关（`Trigger.rules[].enabled`） |
| 日志输出 | 写入特定文件（默认 `<output_dir>/trigger.log`），支持文件大小滚动 |
| 阈值配置 | 各规则的触发阈值可独立配置 |
| 限流保护 | Token Bucket 限流（默认 100/min），防止异常风暴打爆日志 |
| 开销特征 | 常态零开销（eBPF 在内核态过滤），仅异常触发时产生 ring buffer I/O |
| 脚本执行 | 事件触发后可执行用户自定义脚本，通过环境变量传递事件上下文（详见 §g） |
| 内核要求 | Linux 5.8+（BPF_MAP_TYPE_RINGBUF），5.4 降级为 BPF_MAP_TYPE_PERF_EVENT_ARRAY |

> **当前实现状态**：已落地的有四个规则 —— **`sched_delay`**、**`long_vmexit`**、
> **`long_dstate`**、**`long_syscall`**（`src/daemon/trigger/` 下同名 `.rs`）。上文目标里提到的
> timer 中断卡住（规则 5）与 OOM kill（规则 6）**尚未实现**，详见 §(c)。

## (b) 架构设计

```
┌─────────────────────────────────────────────────────────────────────┐
│ 内核态 (eBPF 程序)                                                  │
│                                                                      │
│  ┌──────────────────┐  ┌──────────────────┐  ┌──────────────────┐  │
│  │ sched_delay.bpf  │  │ long_vmexit.bpf  │  │ hardclock.bpf*   │  │
│  │                  │  │                  │  │                  │  │
│  │ sched_wakeup     │  │ kvm_exit         │  │ timer:hrtimer    │  │
│  │ sched_switch     │  │ kvm_entry        │  │ _expire_entry    │  │
│  │                  │  │                  │  │                  │  │
│  │ if lat>threshold │  │ if dur>threshold │  │ if gap>threshold │  │
│  │   → ringbuf.send │  │ + kernel stack   │  │   → ringbuf.send │  │
│  │                  │  │   → ringbuf.send │  │                  │  │
│  └────────┬─────────┘  └────────┬─────────┘  └────────┬─────────┘  │
│           │                     │                      │            │
│           └──────────┬──────────┘──────────────────────┘            │
│                      │                                               │
│              BPF Ring Buffer (per-rule)                              │
└──────────────────────┼──────────────────────────────────────────────┘
                       │ epoll / ring buffer mmap
┌──────────────────────┼──────────────────────────────────────────────┐
│ 用户态 (systop daemon)                                               │
│                      ▼                                               │
│  ┌─────────────────────────────────┐                                │
│  │     TriggerManager                  │                                │
│  │                                  │                                │
│  │  rules: Vec<Box<dyn TriggerRule>>   │  ← 可配置的告警规则集合       │
│  │  writer: TriggerLogWriter           │  ← 告警日志输出               │
│  │  poller: RingBufPoller           │  ← 统一 epoll 监听            │
│  │                                  │                                │
│  │  drain_events():                 │                                │
│  │    for each ready ring buffer:   │                                │
│  │      parse TriggerEvent             │                                │
│  │      format_and_write()          │                                │
│  └─────────────────────────────────┘                                │
│                      │                                               │
│                      ▼                                               │
│  ┌─────────────────────────────────┐                                │
│  │ /var/log/systop/trigger.log        │                                │
│  │ (rotate by size, max N files)   │                                │
│  └─────────────────────────────────┘                                │
└──────────────────────────────────────────────────────────────────────┘
```

> 图中 `hardclock.bpf` 带 `*` 表示**尚未实现**——当前只有 `sched_delay` 与 `long_vmexit`
> 两个规则真正落地（`bpf/sched_delay.bpf.c`、`bpf/trigger_long_vmexit.bpf.c`）。

## (c) 内置告警规则

#### 规则 1：`sched_delay` — 调度延迟告警

> 检测进程 runqueue 延迟超过阈值的事件，记录被延迟的进程信息和占用 CPU 的进程信息。

| 属性 | 说明 |
|------|------|
| 挂载点 | `tracepoint/sched/sched_wakeup` + `tracepoint/sched/sched_switch` |
| 触发条件 | `runqueue_latency > threshold_us`（默认 10000us，即 10ms） |
| 上报数据 | `pid`、`comm`、`delay`（毫秒格式，如 `15.3ms`）、`cpu`、`prev`（形如 `"swapper"(pid=0)`，即当时占用 CPU 的进程） |
| 典型场景 | vCPU 调度延迟、CPU 超卖、cgroup throttle |

**BPF 程序伪代码**：

```c
// bpf/sched_delay.bpf.c

struct trigger_sched_event {
    __u64 timestamp_ns;     // Event timestamp (ktime)
    __u32 pid;              // Delayed process PID
    __u32 tid;              // Delayed process TID
    __u64 delay_ns;         // Actual runqueue delay (ns)
    __u32 cpu;              // CPU where the process was scheduled
    __u32 prev_pid;         // Process that was occupying the CPU
    char  comm[16];         // Delayed process name
    char  prev_comm[16];    // CPU occupier name
};

// pid → wakeup timestamp
struct {
    __uint(type, BPF_MAP_TYPE_HASH);
    __uint(max_entries, 65536);
    __type(key, __u32);
    __type(value, __u64);
} wakeup_ts SEC(".maps");

// Ring buffer for events exceeding threshold
struct {
    __uint(type, BPF_MAP_TYPE_RINGBUF);
    __uint(max_entries, 256 * 1024);  // 256KB
} events SEC(".maps");

// Threshold in nanoseconds (set from user-space via BPF global variable)
volatile const __u64 threshold_ns = 10000000;  // default 10ms

SEC("tracepoint/sched/sched_wakeup")
int handle_wakeup(void *ctx) {
    __u32 pid;
    bpf_probe_read(&pid, sizeof(pid), ctx + 24);
    __u64 ts = bpf_ktime_get_ns();
    bpf_map_update_elem(&wakeup_ts, &pid, &ts, BPF_ANY);
    return 0;
}

SEC("tracepoint/sched/sched_switch")
int handle_switch(void *ctx) {
    __u32 next_pid;
    bpf_probe_read(&next_pid, sizeof(next_pid), ctx + 56);

    __u64 *tsp = bpf_map_lookup_elem(&wakeup_ts, &next_pid);
    if (!tsp)
        return 0;

    __u64 now = bpf_ktime_get_ns();
    __u64 delay = now - *tsp;
    bpf_map_delete_elem(&wakeup_ts, &next_pid);

    // Only report if delay exceeds threshold
    if (delay < threshold_ns)
        return 0;

    struct trigger_sched_event *e = bpf_ringbuf_reserve(&events, sizeof(*e), 0);
    if (!e)
        return 0;

    e->timestamp_ns = now;
    e->pid = next_pid;
    e->delay_ns = delay;
    bpf_probe_read(&e->cpu, sizeof(e->cpu), ctx + 56 + 4);  // infer from ctx
    bpf_probe_read(&e->comm, sizeof(e->comm), ctx + 40);
    // prev_comm and prev_pid
    bpf_probe_read(&e->prev_pid, sizeof(e->prev_pid), ctx + 24);
    bpf_probe_read(&e->prev_comm, sizeof(e->prev_comm), ctx + 8);

    bpf_ringbuf_submit(e, 0);
    return 0;
}
```

**告警日志输出示例**：

```
[2026-03-13 11:45:23.456] Trigger sched_delay: pid=12345 comm="CPU 3/KVM" delay=15.2ms cpu=42 prev="stress-ng"(pid=67890)
[2026-03-13 11:45:24.012] Trigger sched_delay: pid=12346 comm="CPU 7/KVM" delay=22.8ms cpu=18 prev="ksoftirqd/18"(pid=130)
```

#### 规则 2：`long_vmexit` — 虚拟机长 VM Exit 检测

> 检测虚拟机 vmexit 处理耗时超过阈值的事件，同时捕获 **内核堆栈** 辅助定位性能瓶颈。
> 这是虚拟化场景下诊断 vCPU 性能抖动的利器。

| 属性 | 说明 |
|------|------|
| 挂载点 | `tracepoint/kvm/kvm_exit` + `tracepoint/kvm/kvm_entry` |
| 触发条件 | `vmexit_duration > threshold_us`（默认 10000us，即 10ms） |
| 上报数据 | timestamp, pid, vcpu_id, exit_reason, duration, guest_rip, info1/info2, comm, **kernel stack trace** |
| 堆栈捕获 | 使用 `bpf_get_stack()` 在 kvm_entry 时捕获最多 16 层内核栈帧 |
| 符号解析 | 通过 `/proc/kallsyms` 在用户态将堆栈地址解析为 `函数名+偏移` 格式 |
| 前置条件 | KVM 模块必须已加载（`modprobe kvm kvm_intel` 或 `kvm_amd`） |
| 典型场景 | vCPU 调度抖动、EPT violation 风暴、MMIO 慢模拟、KVM 内部锁竞争 |

**检测原理**：

```
           ┌─── kvm_exit tracepoint ───────── kvm_entry tracepoint ──┐
           │                                                          │
Guest ─────┤  ┌──────────────────────────────────────┐               ├── Guest
   (VM)    │  │        Host vmexit handling           │               │   (VM)
           │  │  (EPT fault, I/O emulation, etc.)    │               │
           │  └──────────────────────────────────────┘               │
           │  │<─────── duration_ns ────────────────>│               │
           │                                          │               │
           │  if duration > threshold:               │               │
           │    bpf_get_stack() ← capture kernel stack               │
           │    → ringbuf event                      │               │
           └──────────────────────────────────────────────────────────┘
```

**BPF 程序核心逻辑**：

```c
// bpf/trigger_long_vmexit.bpf.c

struct trigger_long_vmexit_event {
    __u64 timestamp_ns;         // ktime at kvm_entry
    __u32 pid;                  // Host PID (QEMU vcpu thread)
    __u32 vcpu_id;              // vCPU ID
    __u32 exit_reason;          // VMX/SVM exit reason code
    __u32 cpu;                  // Physical CPU
    __u64 duration_ns;          // Vmexit handling duration (ns)
    __u64 guest_rip;            // Guest RIP at vmexit
    __u64 info1;                // Exit qualification
    __u64 info2;                // Exit info2
    char  comm[16];             // Host process name
    __u64 kstack[16];           // Kernel stack trace (IP addresses)
    __u32 kstack_depth;         // Number of valid stack frames
    __u32 _pad;
};

// Hash map: (tid << 32 | vcpu_id) → exit context
// Ring buffer: 512KB (events contain stack traces, larger than sched_delay)

SEC("tracepoint/kvm/kvm_exit")
int handle_kvm_exit(struct kvm_exit_args *ctx) {
    // Record exit timestamp + exit_reason + guest_rip + info1/info2
    // into hash map, keyed by (tid | vcpu_id << 32)
}

SEC("tracepoint/kvm/kvm_entry")
int handle_kvm_entry(struct kvm_entry_args *ctx) {
    // Look up exit context, compute duration
    // If duration > threshold:
    //   Reserve ringbuf space
    //   Fill event fields
    //   bpf_get_stack(ctx, e->kstack, sizeof(e->kstack), 0)  ← kernel stack!
    //   Submit to ringbuf
}
```

**用户态 kallsyms 符号解析**：

```rust
// src/daemon/trigger/long_vmexit.rs

/// Kernel symbol resolver - loads /proc/kallsyms once at init,
/// provides O(log n) address-to-symbol resolution.
struct KallsymsResolver {
    symbols: Vec<(u64, String)>,  // sorted by address
}

impl KallsymsResolver {
    fn resolve(&self, addr: u64) -> String {
        // Binary search for largest symbol addr <= target
        // Returns "function_name+0xoffset" format
    }
}
```

**告警日志输出示例**：

```
[2026-03-13 11:45:23.456] WARN long_vmexit: pid=12345 comm="CPU 3/KVM" vcpu=3 exit_reason=EPT_VIOLATION(48) duration=15.23ms cpu=42 guest_rip=0xffffffff81234567 info1=0x183 kstack=vmx_handle_exit+0x1a3 <- kvm_arch_vcpu_ioctl_run+0x3d2 <- kvm_vcpu_ioctl+0x2e8 <- do_vfs_ioctl+0xa8 <- ksys_ioctl+0x70

[2026-03-13 11:45:24.012] CRIT long_vmexit: pid=12346 comm="CPU 7/KVM" vcpu=7 exit_reason=IO_INSTRUCTION(30) duration=102.50ms cpu=18 guest_rip=0xffff8234 info1=0x60011 kstack=handle_io+0x8c <- kvm_emulate_instruction+0x142 <- vmx_handle_exit+0x1a3 <- kvm_arch_vcpu_ioctl_run+0x3d2 <- kvm_vcpu_ioctl+0x2e8
```

> **堆栈信息的价值**：
> - `vmx_handle_exit → handle_ept_violation → kvm_mmu_page_fault` 表示 EPT 页表异常
> - `vmx_handle_exit → handle_io → kernel_pio` 表示 IO 端口模拟慢
> - `vmx_handle_exit → kvm_emulate_instruction` 表示指令模拟慢
> - 包含 `mutex_lock` 或 `schedule` 的栈表示锁竞争或调度问题

#### 规则 3：`long_dstate` — 长时间 D 状态（不可中断睡眠）检测

> 检测任务在 `TASK_UNINTERRUPTIBLE`（D 状态）停留超过阈值的事件，并携带**进入睡眠那一刻**
> 的内核堆栈，用于定位卡在哪个内核路径上（存储栈、驱动、文件系统日志等）。

| 属性 | 说明 |
|------|------|
| 挂载点 | `tracepoint/sched/sched_switch` + `tracepoint/sched/sched_wakeup` |
| 触发条件 | D 状态持续时长 `> threshold_us`（默认 10000us，即 10ms） |
| 上报数据 | `pid`、`tid`、`comm`、`duration`、`cpu`、`kstack` |
| 堆栈捕获 | `bpf_get_stack()` 在 **sched_switch 发现 `prev_state & TASK_UNINTERRUPTIBLE` 时**捕获，最多 16 层 |
| 符号解析 | `/proc/kallsyms`，格式 `函数名+偏移`，用 `<-` 连接 |
| 典型场景 | NFS/iSCSI 卡住、存储抖动、驱动 hang、D 状态进程堆积 |

**检测原理**：

```
        sched_switch (prev_state & TASK_UNINTERRUPTIBLE)
             │  记录起始时间 + bpf_get_stack() ← 阻塞点的栈
             ▼
      ┌────────────── D state ──────────────┐
      │  (等待 IO / 锁 / 驱动返回)           │
      └─────────────────────────────────────┘
             │  sched_wakeup
             ▼  duration = now - start，超阈值则上报（携带起始时的栈）
```

> ⚠️ **何时上报**：持续时长只有睡眠结束才知道，因此**进程一直卡在 D 状态不恢复时不会产生事件**。
> 若需要"卡死即报"，见 §(m)。

**告警日志输出示例**：

```
[2026-09-24 11:45:23.456] WARN long_dstate: pid=8812 tid=8812 comm="jbd2/sda1-8" duration=15.30ms cpu=42 kstack=io_schedule+0x1f <- bit_wait_io+0x36 <- __wait_on_bit+0x5a <- jbd2_journal_commit_transaction+0x1a42
[2026-09-24 11:45:24.012] CRIT long_dstate: pid=9021 tid=9021 comm="mysqld" duration=204.10ms cpu=17 kstack=rpc_wait_bit_killable+0x2c <- nfs_commit_release+0x51
```

#### 规则 4：`long_syscall` — 长系统调用检测

> 检测耗时超过阈值的系统调用，并在 `sys_exit` 时捕获内核堆栈，定位时间花在内核哪条路径上。
> 只跟踪过滤表里打开的系统调用（`syscall_ids`），避免 `raw_syscalls` 热路径的开销失控。

| 属性 | 说明 |
|------|------|
| 挂载点 | `tracepoint/raw_syscalls/sys_enter` + `tracepoint/raw_syscalls/sys_exit` |
| 触发条件 | 被跟踪调用的耗时 `> threshold_us`（默认 10000us，即 10ms） |
| 上报数据 | `pid`、`tid`、`comm`、`syscall`（`名称(号)`）、`ret`、`duration`、`cpu`、`kstack` |
| 过滤机制 | `BPF_MAP_TYPE_ARRAY`（512 项，syscall id → 0/1），用户态在 attach 后写入 |
| 默认跟踪 | read/write/pread64/pwrite64/readv/writev/fsync/fdatasync/sync/msync/futex/poll/ppoll/select/pselect6/epoll_wait/epoll_pwait/io_submit/io_getevents/nanosleep/clock_nanosleep/openat/unlinkat/renameat/sendmsg/recvmsg/flock |
| 堆栈捕获 | `bpf_get_stack()` 在 `sys_exit` 时捕获（调用尚未返回，能看到内核内部路径） |
| 典型场景 | 慢 IO、fsync 抖动、futex 长等待、存储/文件系统延迟 |

**配置**：

```toml
[[trigger.rules]]
name = "long_syscall"
enabled = true               # 默认 false：raw_syscalls 是热路径，见 §(l)
threshold_us = 10000
syscall_ids = [              # 可选：名称或数字；留空 = 上表的默认集合
  "read", "write", "fsync", "futex", "io_submit",
]
```

- `syscall_ids` 既接受名称也接受数字（`333`）；名称来自 `long_syscall.rs` 的 x86_64 表，
  表外的调用显示成 `sys_<id>`，可以直接写数字跟踪。
- 名称解析失败会打 warn 并跳过；整条配置都不可用时回退到默认集合（不会静默关闭规则）。

**架构支持**：syscall 编号随架构而变，名称表按编译目标（`target_arch`）选择：

| 架构 | 编号来源 | 说明 |
|------|----------|------|
| `x86_64` | `__NR_*`（asm/unistd_64.h） | 含 `open` / `poll` / `select` / `fork` 等旧入口 |
| `aarch64` | asm-generic 编号（`__NR3264_*`） | 没有旧入口，只有 `openat` / `ppoll` / `pselect6` 等；`read = 63`、`openat = 56` |
| 其它 | 无名称表 | 必须用**数字**配置 `syscall_ids`；否则规则初始化会直接失败而不是静默不跟踪 |

默认集合也是按架构给的：aarch64 上不会出现该架构根本没有的 `poll` / `select` / `epoll_wait`。
表里的每个默认名称都在编译期校验过（`const` 断言），写错名字会编译失败。

BPF 侧与架构无关：发出的 BPF 字节码在 x86_64 与 aarch64 内核上都能加载，tracepoint 结构体
的字段偏移在 LP64 下一致，因此 **`.o` 不需要按架构重新编译**。`Makefile` 的 `BPF_ARCH`
（默认 `x86`）只影响 clang 的目标宏，仅在将来引入 arch 相关头文件时才需要覆盖。

**告警日志输出示例**：

```
[2026-09-24 11:45:23.456] WARN long_syscall: pid=9021 tid=9021 comm="mysqld" syscall=fsync(74) ret=0 duration=23.40ms cpu=17 kstack=ext4_sync_file+0x1a2 <- jbd2_complete_transaction+0x8c <- vfs_fsync_range+0x48
```

#### 规则 5：`hardclock_stuck` — Timer 中断卡住检测

> ⚠️ **当前未实现**：`src/daemon/trigger/` 下有 `sched_delay`、`long_vmexit`、`long_dstate`、
> `long_syscall` 四个规则，`bpf/` 下没有 `trigger_hardclock.bpf.c`。在 `[trigger].rules[]` 里
> 配置该名字会被 `mod.rs` 判定为 unknown rule 并跳过（仅打一条 warn 日志）。以下是设计方案，尚未落地。

> 检测 CPU 上的 timer tick 长时间未触发（可能因为长时间关中断、spinlock 死锁等）。

| 属性 | 说明 |
|------|------|
| 挂载点 | `tracepoint/timer/hrtimer_expire_entry` 或 `tracepoint/irq/irq_handler_entry` |
| 触发条件 | 两次 timer tick 间隔 > `threshold_us`（默认 2000000us，即 2000ms） |
| 上报数据 | timestamp, cpu, gap_ns, running_comm, running_pid |
| 典型场景 | 长时间关中断、spinlock contention、NMI watchdog 场景辅助 |

**BPF 程序伪代码**：

```c
// bpf/trigger_hardclock.bpf.c —— 尚未实现，文件不存在

struct trigger_hardclock_event {
    __u64 timestamp_ns;
    __u32 cpu;
    __u32 running_pid;
    __u64 gap_ns;           // Time gap since last timer tick on this CPU
    char  running_comm[16]; // Process running when stuck detected
};

// Per-CPU: last timer tick timestamp
struct {
    __uint(type, BPF_MAP_TYPE_PERCPU_ARRAY);
    __uint(max_entries, 1);
    __type(key, __u32);
    __type(value, __u64);
} last_tick SEC(".maps");

struct {
    __uint(type, BPF_MAP_TYPE_RINGBUF);
    __uint(max_entries, 64 * 1024);
} events SEC(".maps");

volatile const __u64 threshold_ns = 2000000000;  // 2s

SEC("tracepoint/timer/hrtimer_expire_entry")
int handle_hrtimer(void *ctx) {
    __u32 zero = 0;
    __u32 cpu = bpf_get_smp_processor_id();
    __u64 now = bpf_ktime_get_ns();

    __u64 *last = bpf_map_lookup_elem(&last_tick, &zero);
    if (last && *last != 0) {
        __u64 gap = now - *last;
        if (gap > threshold_ns) {
            struct trigger_hardclock_event *e = bpf_ringbuf_reserve(&events, sizeof(*e), 0);
            if (e) {
                e->timestamp_ns = now;
                e->cpu = cpu;
                e->gap_ns = gap;
                e->running_pid = bpf_get_current_pid_tgid() >> 32;
                bpf_get_current_comm(&e->running_comm, sizeof(e->running_comm));
                bpf_ringbuf_submit(e, 0);
            }
        }
    }

    // Update last tick timestamp
    __u64 ts = now;
    bpf_map_update_elem(&last_tick, &zero, &ts, BPF_ANY);
    return 0;
}
```

**告警日志输出示例**：

```
[2026-03-13 11:45:25.000] Trigger hardclock_stuck: cpu=42 gap=3.2s running="qemu-system-x86"(pid=5678)
```

#### 规则 6：`oom_kill` — OOM Kill 检测

> ⚠️ **当前未实现**：与规则 5 同理，`src/daemon/trigger/` 下没有 `oom_kill.rs`，`bpf/` 下也
> 没有 `trigger_oom_kill.bpf.c`。配置该名字会被判为 unknown rule 跳过。以下是设计方案。

> 检测 OOM killer 触发事件，记录被 kill 的进程信息。

| 属性 | 说明 |
|------|------|
| 挂载点 | `tracepoint/oom/mark_victim` |
| 触发条件 | 每次 OOM kill 事件触发 |
| 上报数据 | timestamp, victim_pid, victim_comm |
| 典型场景 | 内存泄漏、cgroup 内存超限 |

**BPF 程序伪代码**：

```c
// bpf/trigger_oom_kill.bpf.c —— 尚未实现，文件不存在

struct trigger_oom_event {
    __u64 timestamp_ns;
    __u32 victim_pid;
    __u32 _pad;
    char  victim_comm[16];
};

struct {
    __uint(type, BPF_MAP_TYPE_RINGBUF);
    __uint(max_entries, 64 * 1024);
} events SEC(".maps");

SEC("tracepoint/oom/mark_victim")
int handle_oom(void *ctx) {
    struct trigger_oom_event *e = bpf_ringbuf_reserve(&events, sizeof(*e), 0);
    if (!e)
        return 0;

    e->timestamp_ns = bpf_ktime_get_ns();
    // mark_victim tracepoint args: offset 8 = pid_t pid
    bpf_probe_read(&e->victim_pid, sizeof(e->victim_pid), ctx + 8);
    bpf_get_current_comm(&e->victim_comm, sizeof(e->victim_comm));

    bpf_ringbuf_submit(e, 0);
    return 0;
}
```

**告警日志输出示例**：

```
[2026-03-13 12:00:01.234] Trigger oom_kill: victim_pid=23456 victim_comm="java"
```

## (d) 用户态核心设计

#### TriggerRule trait

每个告警规则实现 `TriggerRule` trait，类似于 `CollectTask` / `MonitorModule` 的设计：

```rust
/// Trait for a Trigger rule backed by eBPF program
pub trait TriggerRule: Send {
    /// Rule name (e.g. "sched_delay", "hardclock_stuck")
    fn name(&self) -> &str;

    /// Initialize: load BPF program, create maps, attach to tracepoints
    fn init(&mut self) -> anyhow::Result<()>;

    /// Check if the rule is available (BPF loaded and attached successfully)
    fn available(&self) -> bool;

    /// Get the ring buffer file descriptor for epoll registration
    fn ring_buf_fd(&self) -> Option<std::os::unix::io::RawFd>;

    /// Drain pending events from ring buffer.
    /// Returns parsed events ready for logging.
    fn drain_events(&mut self) -> Vec<TriggerEvent>;

    /// Cleanup: detach BPF programs, close fds
    fn cleanup(&mut self);
}

/// A structured Trigger event ready for logging
pub struct TriggerEvent {
    pub timestamp_ns: u64,
    pub rule_name: String,
    pub severity: TriggerSeverity,
    pub message: String,
    /// Structured key-value fields for machine parsing
    pub fields: Vec<(String, String)>,
}

pub enum TriggerSeverity {
    Warning,
    Critical,
}
```

#### TriggerManager

统一管理所有告警规则的生命周期和事件轮询：

```rust
/// Central Trigger manager that orchestrates all Trigger rules
pub struct TriggerManager {
    /// Active Trigger rules
    rules: Vec<Box<dyn TriggerRule>>,
    /// Log writer with rotation
    writer: TriggerLogWriter,
    /// epoll fd for ring buffer monitoring
    epoll_fd: std::os::unix::io::RawFd,
    /// Statistics
    stats: TriggerStats,
}

pub struct TriggerStats {
    pub total_events: u64,
    pub events_per_rule: HashMap<String, u64>,
    pub dropped_events: u64,
}

impl TriggerManager {
    /// Create TriggerManager from config, loading only enabled rules
    pub fn new(config: &TriggerConfig) -> anyhow::Result<Self> {
        let mut rules: Vec<Box<dyn TriggerRule>> = Vec::new();

        for rule_config in &config.rules {
            if !rule_config.enabled {
                log::info!("Trigger rule '{}' disabled, skipping", rule_config.name);
                continue;
            }

            let mut rule: Box<dyn TriggerRule> = match rule_config.name.as_str() {
                "sched_delay" => Box::new(sched_delay::SchedDelayRule::new(rule_config)),
                "long_vmexit" => Box::new(long_vmexit::LongVmexitRule::new(rule_config)),
                // hardclock_stuck / oom_kill 尚未实现，会落到下面的 unknown 分支
                _ => {
                    log::warn!("unknown trigger rule: '{}', skipping", rule_config.name);
                    continue;
                }
            };

            match rule.init() {
                Ok(()) => {
                    log::info!("Trigger rule '{}' loaded successfully", rule.name());
                    rules.push(rule);
                }
                Err(e) => {
                    log::Trigger!("Trigger rule '{}' failed to init: {:#}", rule_config.name, e);
                }
            }
        }

        // Register ring buffer fds with epoll
        let epoll_fd = unsafe { libc::epoll_create1(0) };
        for rule in &rules {
            if let Some(fd) = rule.ring_buf_fd() {
                register_epoll(epoll_fd, fd)?;
            }
        }

        let writer = TriggerLogWriter::new(&config.output, config.max_size, config.max_files)?;

        Ok(Self {
            rules,
            writer,
            epoll_fd,
            stats: TriggerStats::default(),
        })
    }

    /// Poll for events (non-blocking) and write to log.
    /// Called periodically from daemon main loop.
    pub fn poll_and_write(&mut self) -> anyhow::Result<u64> {
        let mut total = 0u64;
        for rule in &mut self.rules {
            let events = rule.drain_events();
            for event in &events {
                self.writer.write_event(event)?;
                *self.stats.events_per_rule
                    .entry(event.rule_name.clone())
                    .or_insert(0) += 1;
                total += 1;
            }
        }
        self.stats.total_events += total;
        Ok(total)
    }

    /// Cleanup all rules
    pub fn cleanup(&mut self) {
        for rule in &mut self.rules {
            rule.cleanup();
        }
        if self.epoll_fd >= 0 {
            unsafe { libc::close(self.epoll_fd); }
        }
    }
}
```

## (e) Rate Limiting（限流保护）

> **目标**：防止异常风暴（如大量 EPT violation 或频繁调度延迟）导致告警日志被打爆，
> 占满磁盘空间或消耗过多 CPU 时间在日志写入上。

#### 限流机制

采用 **Token Bucket（令牌桶）** 算法，per-rule 独立限流：

```
                    ┌─────────────────────────────┐
                    │   Token Bucket (per-rule)    │
                    │                              │
   events from  ──→│  capacity = rate_limit        │──→ allowed events → log
   ring buffer      │  refill = rate_limit/60/sec  │
                    │                              │
                    │  tokens < 1 → SUPPRESS       │──→ suppressed (counted)
                    └─────────────────────────────┘
                              │
                              ▼ (periodically)
                    [WARN sched_delay: suppressed=42 duration=30.0s rate_limit=100/min]
```

| 属性 | 说明 |
|------|------|
| 算法 | Token Bucket：匀速填充令牌，每个事件消耗 1 个令牌 |
| 粒度 | Per-rule 独立限流（`sched_delay` 和 `long_vmexit` 各有各的桶） |
| 全局默认 | `rate_limit = 100`（每分钟 100 个事件，即 ~1.67 events/s） |
| Per-rule 覆盖 | 每个规则可通过 `rate_limit` 字段覆盖全局默认值 |
| 无限制 | `rate_limit = 0` 表示不限流（不推荐生产环境使用） |
| 抑制汇总 | 当有事件被抑制时，输出一条汇总日志记录被抑制的事件数和时间窗口 |
| 突发容忍 | 令牌桶容量 = `rate_limit`，允许短暂的突发流量 |

#### 配置方式

```toml
[trigger]
enabled = true
rate_limit = 100        # 全局默认：每个规则每分钟最多 100 个事件

[[trigger.rules]]
name = "sched_delay"
enabled = true
threshold_us = 10000
# rate_limit = 200      # 可选：per-rule 覆盖（此规则允许更高频率）

[[trigger.rules]]
name = "long_vmexit"
enabled = true
threshold_us = 10000
rate_limit = 50         # 可选：此规则使用更严格的限流
```

#### 实现核心

```rust
/// Per-rule rate limiter using token bucket algorithm.
struct RuleRateLimiter {
    max_per_min: u64,          // 每分钟最大事件数 (0 = unlimited)
    tokens: f64,               // 当前可用令牌数
    last_refill: Instant,      // 上次补充令牌的时间
    suppressed_count: u64,     // 自上次汇总以来被抑制的事件数
    suppressed_since: Option<Instant>,  // 第一个被抑制事件的时间
}

impl RuleRateLimiter {
    /// 检查是否允许通过。true = 允许写入, false = 被抑制
    fn allow(&mut self) -> bool {
        if self.max_per_min == 0 { return true; }
        self.refill();
        if self.tokens >= 1.0 {
            self.tokens -= 1.0;
            true
        } else {
            self.suppressed_count += 1;
            false
        }
    }

    /// 令牌补充：elapsed_secs * (max_per_min / 60.0)
    fn refill(&mut self) { /* ... */ }

    /// 取出抑制汇总 (count, duration_secs)，重置计数器
    fn take_suppression_summary(&mut self) -> Option<(u64, f64)> { /* ... */ }
}
```

在 `TriggerManager::poll_and_write()` 中，每个事件经过 rate limiter 过滤：

```rust
pub fn poll_and_write(&mut self) -> Result<u64> {
    for rule in &mut self.rules {
        let events = rule.drain_events();
        for event in &events {
            if limiter.allow() {
                writer.write_event(event)?;  // ← 正常写入
            } else {
                // suppressed — counted for summary
            }
        }
        // 输出抑制汇总日志
        if let Some((count, duration)) = limiter.take_suppression_summary() {
            writer.write_event(&summary_event)?;
        }
    }
}
```

#### 抑制汇总日志示例

当大量事件被限流时，日志中会出现汇总行：

```
[2026-03-13 11:45:23.456] WARN sched_delay: pid=12345 comm="qemu" delay=15.2ms cpu=42 prev="stress-ng"(pid=67890)
[2026-03-13 11:45:23.789] WARN sched_delay: pid=12345 comm="qemu" delay=18.1ms cpu=42 prev="stress-ng"(pid=67890)
... (更多正常事件) ...
[2026-03-13 11:45:54.000] WARN sched_delay: suppressed=42 duration=30.0s rate_limit=100/min
```

> **说明**：上面最后一行表示在过去 30 秒内，`sched_delay` 规则有 42 个事件因限流被抑制。
> 这意味着实际发生了更多异常事件，但为了避免日志膨胀，只记录了限流范围内的部分。

## (f) 告警日志格式

告警日志采用人类可读 + 机器可解析的格式，每行一个事件：

```
[<timestamp>] <severity> <rule_name>: <key1>=<value1> <key2>=<value2> ...
```

**字段说明**：

| 字段 | 格式 | 说明 |
|------|------|------|
| `timestamp` | `YYYY-MM-DD HH:MM:SS.mmm` | 事件发生时间（从 ktime 转换） |
| `severity` | `WARN` / `CRIT` | 告警级别（延迟或耗时 ≥100ms 判为 `CRIT`，否则 `WARN`） |
| `rule_name` | string | 规则名称 |
| `key=value` | string pairs | 规则特定的结构化字段 |

**TriggerLogWriter 实现**：

```rust
/// Trigger log file writer with size-based rotation
pub struct TriggerLogWriter {
    path: PathBuf,
    file: std::io::BufWriter<std::fs::File>,
    current_size: u64,
    max_size: u64,
    max_files: u32,
}

impl TriggerLogWriter {
    pub fn write_event(&mut self, event: &TriggerEvent) -> anyhow::Result<()> {
        let ts = format_ktime_to_wall(event.timestamp_ns);
        let severity = match event.severity {
            TriggerSeverity::Warning => "WARN",
            TriggerSeverity::Critical => "CRIT",
        };

        let fields_str: String = event.fields.iter()
            .map(|(k, v)| format!("{}={}", k, v))
            .collect::<Vec<_>>()
            .join(" ");

        let line = format!("[{}] {} {}: {}\n", ts, severity, event.rule_name, fields_str);

        use std::io::Write;
        self.file.write_all(line.as_bytes())?;
        self.current_size += line.len() as u64;

        // Rotate if needed
        if self.current_size >= self.max_size {
            self.rotate()?;
        }

        Ok(())
    }

    fn rotate(&mut self) -> anyhow::Result<()> {
        self.file.flush()?;
        // trigger.log → trigger.log.1 → trigger.log.2 → ... → trigger.log.N (delete)
        for i in (1..self.max_files).rev() {
            let from = self.path.with_extension(format!("log.{}", i));
            let to = self.path.with_extension(format!("log.{}", i + 1));
            if from.exists() {
                std::fs::rename(&from, &to)?;
            }
        }
        let rotated = self.path.with_extension("log.1");
        std::fs::rename(&self.path, &rotated)?;

        // Open new file
        let file = std::fs::OpenOptions::new()
            .create(true).append(true).open(&self.path)?;
        self.file = std::io::BufWriter::new(file);
        self.current_size = 0;
        Ok(())
    }
}
```

## (g) 脚本执行（Script Execution）

> **目标**：当 trigger 事件触发后，除了写入告警日志，还可以执行用户配置的脚本，
> 实现自定义告警处理（如发送通知、自动采集诊断信息、触发故障自愈流程等）。

### 功能概述

| 特性 | 说明 |
|------|------|
| 触发时机 | 事件通过 rate limiter 且写入日志后，立即执行脚本 |
| 执行方式 | 非阻塞：`spawn` 子进程 + 独立 watchdog 线程，不阻塞 daemon 主循环 |
| 超时保护 | 脚本超时后被 `SIGKILL` 强杀（默认 10 秒） |
| 并发控制 | 限制最大并发脚本数（默认 4），超限时跳过并记录 |
| 配置粒度 | 支持全局脚本 + per-rule 脚本覆盖 |
| 上下文传递 | 通过环境变量传递事件信息，无需解析 stdin |
| 安全隔离 | stdin `/dev/null`，stdout/stderr 丢弃 |

### 架构

```
                 eBPF ring buffer events
                         │
                         ▼
              ┌─────────────────────────┐
              │    TriggerManager       │
              │    poll_and_write()     │
              │                         │
              │  ① Rate Limiter check   │
              │  ② Write to log file    │
              │  ③ ScriptExecutor       │──┐
              │     .execute(event)     │  │
              └─────────────────────────┘  │
                                           │
                    ┌──────────────────────┘
                    │
                    ▼
         ┌─────────────────────────┐
         │   ScriptExecutor        │
         │                         │
         │  resolve_script(rule)   │  ← per-rule 优先，否则 global
         │  check concurrency      │  ← running_count < max_concurrent?
         │  build env vars         │  ← SYSTOP_TRIGGER_* 环境变量
         │  Command::spawn()       │  ← 非阻塞启动子进程
         │                         │
         └──────────┬──────────────┘
                    │
                    ▼
         ┌─────────────────────────┐
         │  Watchdog Thread        │  ← 每个脚本进程对应一个
         │                         │
         │  loop:                  │
         │    try_wait() → exited? │  ← 正常退出
         │    elapsed > timeout?   │  ← 超时 → kill + reap
         │    sleep(100ms)         │
         └─────────────────────────┘
```

### 脚本规范（Script Contract）

脚本通过 **环境变量** 接收事件上下文，无需解析 stdin 或命令行参数。

#### 环境变量

| 环境变量 | 类型 | 说明 | 示例 |
|----------|------|------|------|
| `SYSTOP_TRIGGER_RULE` | string | 触发的规则名称 | `sched_delay` |
| `SYSTOP_TRIGGER_SEVERITY` | string | 严重级别：`WARN` 或 `CRIT` | `WARN` |
| `SYSTOP_TRIGGER_TIMESTAMP` | string | 事件发生的墙钟时间 | `2026-03-15 17:00:00.123` |
| `SYSTOP_TRIGGER_FIELDS` | string | 所有字段的 key=value 对（空格分隔） | `pid=1234 delay=15.3ms` |
| `SYSTOP_TRIGGER_<KEY>` | string | 每个字段单独设为环境变量（KEY 大写） | `SYSTOP_TRIGGER_PID=1234` |

> **注意**：`SYSTOP_TRIGGER_<KEY>` 中的 KEY 是字段名的大写形式。例如，字段 `delay` 对应
> 环境变量 `SYSTOP_TRIGGER_DELAY`，字段 `exit_reason` 对应 `SYSTOP_TRIGGER_EXIT_REASON`。

#### 不同规则的字段

**`sched_delay` 规则**：

| 字段环境变量 | 说明 |
|-------------|------|
| `SYSTOP_TRIGGER_PID` | 被延迟进程的 PID |
| `SYSTOP_TRIGGER_TID` | 被延迟进程的 TID |
| `SYSTOP_TRIGGER_COMM` | 被延迟进程名 |
| `SYSTOP_TRIGGER_DELAY` | 调度延迟（如 `15.23ms`） |
| `SYSTOP_TRIGGER_CPU` | 调度到的 CPU 编号 |
| `SYSTOP_TRIGGER_PREV_INFO` | 占用 CPU 的进程信息 |

**`long_vmexit` 规则**：

| 字段环境变量 | 说明 |
|-------------|------|
| `SYSTOP_TRIGGER_PID` | 宿主机进程 PID（QEMU vCPU 线程） |
| `SYSTOP_TRIGGER_COMM` | 进程名 |
| `SYSTOP_TRIGGER_VCPU` | vCPU ID |
| `SYSTOP_TRIGGER_EXIT_REASON` | VM exit 原因 |
| `SYSTOP_TRIGGER_DURATION` | vmexit 处理耗时 |
| `SYSTOP_TRIGGER_CPU` | 物理 CPU 编号 |
| `SYSTOP_TRIGGER_KSTACK` | 内核堆栈跟踪 |

#### 脚本要求

| 要求 | 说明 |
|------|------|
| 可执行 | 脚本文件必须设置执行权限（`chmod +x`） |
| 超时退出 | 必须在 `script_timeout_sec` 内退出（默认 10 秒），否则被 SIGKILL |
| 退出码 | exit 0 = 成功；非零退出码会被记录为 warning 日志 |
| stdin | `/dev/null`（不可读取 stdin） |
| stdout/stderr | 重定向到 `/dev/null`（被丢弃） |
| 幂等性 | 建议脚本具备幂等性，因为同一事件可能在短时间内多次触发 |
| 轻量级 | 脚本应尽量轻量，避免长时间阻塞（重操作请使用 `nohup` 或消息队列异步处理） |

### 配置方式

#### 全局脚本

在 `[trigger]` 段配置全局脚本，所有规则共用：

```toml
[trigger]
enabled = true
script = "/etc/systop/scripts/trigger_handler.sh"
script_timeout_sec = 10     # 脚本超时时间（秒），默认 10
script_max_concurrent = 4   # 最大并发脚本数，默认 4
```

#### Per-rule 脚本覆盖

每个规则可以配置独立的脚本，**优先于全局脚本**：

```toml
[trigger]
enabled = true
script = "/etc/systop/scripts/default_handler.sh"   # 全局默认

[[trigger.rules]]
name = "sched_delay"
enabled = true
threshold_us = 10000
script = "/etc/systop/scripts/sched_delay_handler.sh"  # 此规则使用独立脚本

[[trigger.rules]]
name = "long_vmexit"
enabled = true
threshold_us = 10000
# 未配置 per-rule script → 使用全局 default_handler.sh
```

#### 脚本优先级

```
per-rule script (如果配置了)
       │
       └──→ 使用 per-rule script
       
global script (如果 per-rule 未配置)
       │
       └──→ 使用 global script
       
两者都未配置
       │
       └──→ 不执行脚本（仅写入日志）
```

### 并发控制与保护

| 参数 | 默认值 | 说明 |
|------|--------|------|
| `script_timeout_sec` | 10 | 单个脚本的最大执行时间（秒） |
| `script_max_concurrent` | 4 | 同时运行的脚本最大数量 |

**并发控制流程**：

```
事件触发 → 检查 running_count
              │
              ├─ running_count < max_concurrent
              │     → spawn 子进程 + watchdog 线程
              │     → running_count += 1
              │
              └─ running_count >= max_concurrent
                    → 跳过此次脚本执行（记录 skip 统计）
                    → 事件仍然写入日志（不影响日志记录）
```

**超时强杀流程**：

```
Watchdog 线程:
  loop (每 100ms):
    try_wait()
      ├─ 进程已退出 → running_count -= 1; return
      └─ 进程仍在运行
           ├─ elapsed < timeout → continue
           └─ elapsed >= timeout → SIGKILL → wait (reap zombie) → running_count -= 1
```

> **注意**：脚本被跳过（并发超限）或被超时杀死都**不影响事件日志的写入**。
> 脚本执行是日志写入之后的附加动作。

### 示例脚本

#### 基础告警通知脚本

```bash
#!/bin/bash
# /etc/systop/scripts/trigger_handler.sh
# Basic trigger event handler — append to a custom alert log

LOG="/var/log/systop/alerts.log"

echo "[${SYSTOP_TRIGGER_TIMESTAMP}] ${SYSTOP_TRIGGER_SEVERITY} ${SYSTOP_TRIGGER_RULE}: ${SYSTOP_TRIGGER_FIELDS}" >> "$LOG"
```

#### 带 Webhook 通知的告警脚本

```bash
#!/bin/bash
# /etc/systop/scripts/webhook_handler.sh
# Send trigger events to a webhook endpoint

WEBHOOK_URL="https://alert.example.com/api/v1/trigger"

# Only send CRIT events via webhook
if [ "$SYSTOP_TRIGGER_SEVERITY" != "CRIT" ]; then
    exit 0
fi

curl -s -m 5 -X POST "$WEBHOOK_URL" \
    -H "Content-Type: application/x-www-form-urlencoded" \
    -d "rule=${SYSTOP_TRIGGER_RULE}&severity=${SYSTOP_TRIGGER_SEVERITY}&timestamp=${SYSTOP_TRIGGER_TIMESTAMP}&fields=${SYSTOP_TRIGGER_FIELDS}"
```

#### sched_delay 专用诊断脚本

```bash
#!/bin/bash
# /etc/systop/scripts/sched_delay_handler.sh
# Capture additional diagnostics when scheduling delays are detected

DIAG_DIR="/var/log/systop/diag"
mkdir -p "$DIAG_DIR"

DIAG_FILE="${DIAG_DIR}/sched_delay_$(date +%Y%m%d_%H%M%S)_pid${SYSTOP_TRIGGER_PID}.txt"

{
    echo "=== Scheduling Delay Event ==="
    echo "Time: ${SYSTOP_TRIGGER_TIMESTAMP}"
    echo "PID: ${SYSTOP_TRIGGER_PID}"
    echo "Comm: ${SYSTOP_TRIGGER_COMM}"
    echo "Delay: ${SYSTOP_TRIGGER_DELAY}"
    echo "CPU: ${SYSTOP_TRIGGER_CPU}"
    echo ""
    echo "=== /proc/${SYSTOP_TRIGGER_PID}/status ==="
    cat "/proc/${SYSTOP_TRIGGER_PID}/status" 2>/dev/null || echo "(process exited)"
    echo ""
    echo "=== /proc/${SYSTOP_TRIGGER_PID}/sched ==="
    cat "/proc/${SYSTOP_TRIGGER_PID}/sched" 2>/dev/null || echo "(process exited)"
    echo ""
    echo "=== CPU ${SYSTOP_TRIGGER_CPU} runqueue ==="
    cat "/proc/sched_debug" 2>/dev/null | grep -A 20 "cpu#${SYSTOP_TRIGGER_CPU}" || echo "(unavailable)"
} > "$DIAG_FILE"
```

#### long_vmexit 堆栈分析脚本

```bash
#!/bin/bash
# /etc/systop/scripts/vmexit_handler.sh
# Log long vmexit events with stack trace analysis

LOG="/var/log/systop/vmexit_events.log"

{
    echo "━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━"
    echo "Time:        ${SYSTOP_TRIGGER_TIMESTAMP}"
    echo "Severity:    ${SYSTOP_TRIGGER_SEVERITY}"
    echo "PID:         ${SYSTOP_TRIGGER_PID}"
    echo "Comm:        ${SYSTOP_TRIGGER_COMM}"
    echo "vCPU:        ${SYSTOP_TRIGGER_VCPU}"
    echo "Exit Reason: ${SYSTOP_TRIGGER_EXIT_REASON}"
    echo "Duration:    ${SYSTOP_TRIGGER_DURATION}"
    echo "CPU:         ${SYSTOP_TRIGGER_CPU}"
    echo "Stack:       ${SYSTOP_TRIGGER_KSTACK}"
    echo ""
} >> "$LOG"

# For critical events, also capture VM state
if [ "$SYSTOP_TRIGGER_SEVERITY" = "CRIT" ]; then
    virsh vcpuinfo "$(virsh list --name 2>/dev/null | head -1)" >> "$LOG" 2>/dev/null
fi
```

### Daemon 清理时行为

当 daemon 收到退出信号进行 cleanup 时：

1. 停止接收新事件
2. 调用 `ScriptExecutor::wait_for_pending()`，等待正在运行的脚本结束（最多 3 秒）
3. 3 秒后仍有脚本运行则输出 warning 日志（不强杀，让 OS 在 daemon 进程退出后自然清理）
4. 输出脚本执行统计摘要日志：`launched=N, skipped=M, failed=K`
5. flush + fsync 告警日志文件

### 统计与调试

daemon 退出时会输出脚本执行统计：

```
INFO trigger scripts summary: launched=156, skipped=3, failed=2
```

| 指标 | 说明 |
|------|------|
| `launched` | 成功启动的脚本总数 |
| `skipped` | 因并发超限而跳过的次数 |
| `failed` | 启动失败或非零退出的次数 |

如果 `skipped` 数量较多，可以考虑：
- 增大 `script_max_concurrent` 值
- 优化脚本执行速度（减少耗时操作）
- 将重操作改为异步（脚本中使用 `nohup` 或写消息队列）

## (h) 配置方式

> **Trigger 没有独立的 CLI 开关。** `systop daemon start` 只接受两个参数：`--config`
> （TOML 配置文件路径，必需）和 `--clean`。启用哪些规则、各规则阈值、限流、脚本等
> 一切 trigger 设置都必须写在 TOML 的 `[trigger]` 段里——没有 `--trigger`、
> `--trigger-output`、`--sched-delay-thresh`、`--long-vmexit-thresh` 这类参数。

```bash
# 通过配置文件启动（trigger 与其它模块一起在 TOML 中配置）
systop daemon start --config /etc/systop/daemon.toml

# 丢弃历史数据后重新启动
systop daemon start --config /etc/systop/daemon.toml --clean
```

`[trigger]` 段的可配置项：

| 配置 | 类型 | 默认值 | 说明 |
|------|------|--------|------|
| `enabled` | bool | — | 全局开关 |
| `rate_limit` | u64 | `100` | 全局限流（次/分钟），`0` = 不限 |
| `script` | path | `None` | 全局事件处理脚本 |
| `script_timeout_sec` | u64 | `10` | 脚本超时（秒） |
| `script_max_concurrent` | u64 | `4` | 最大并发脚本数 |
| `[[trigger.rules]]` | 数组 | — | 规则清单，每项含 `name`（`sched_delay` / `long_vmexit`）、`enabled`、`threshold_us`、`rate_limit`、`script` 等 |

> `rules[].name` 必须是已实现的规则名。未实现的名字（如 `hardclock_stuck`、`oom_kill`）
> 会在启动时被判为 unknown rule 并跳过，仅打一条 warn 日志。


## (j) BPF 程序编译

遵循现有的预编译模式（C 编写 + clang 编译 + git 提交 .o 文件）：

```bash
# 编译所有 Trigger BPF 程序（Makefile 目标名全小写）
make bpf-trigger

# 或单独编译 —— 当前四个规则已实现：
clang -O2 -g -target bpf -D__TARGET_ARCH_x86 -I bpf/ \
    -c bpf/sched_delay.bpf.c -o bpf/sched_delay.bpf.o

clang -O2 -g -target bpf -D__TARGET_ARCH_x86 -I bpf/ \
    -c bpf/trigger_long_vmexit.bpf.c -o bpf/trigger_long_vmexit.bpf.o

clang -O2 -g -target bpf -D__TARGET_ARCH_x86 -I bpf/ \
    -c bpf/trigger_long_dstate.bpf.c -o bpf/trigger_long_dstate.bpf.o

clang -O2 -g -target bpf -D__TARGET_ARCH_x86 -I bpf/ \
    -c bpf/trigger_long_syscall.bpf.c -o bpf/trigger_long_syscall.bpf.o
```

> `hardclock_stuck` / `oom_kill` 未实现：`bpf/` 下没有 `trigger_hardclock.bpf.c` 与
> `trigger_oom_kill.bpf.c`，`Makefile` 的 `bpf-trigger` 目标也不编译它们。

**BPF ELF 嵌入方式**：

通过 `trigger/common.rs` 里的 `aligned_bpf!` 宏嵌入（`include_bytes!` 只保证 1 字节对齐，
该宏把字节包进 `#[repr(C, align(8))]` 结构以满足 aya 的对齐要求）。注意路径是相对于
**调用该宏的源文件**（`trigger/*.rs`），所以是 `../../../bpf/`：

```rust
const BPF_OBJ: &[u8] = aligned_bpf!("../../../bpf/sched_delay.bpf.o");
// long_vmexit 同理：
const BPF_OBJ: &[u8] = aligned_bpf!("../../../bpf/trigger_long_vmexit.bpf.o");
```

## (k) 内核兼容性与降级

| 特性 | 最低内核 | 降级策略 |
|------|----------|----------|
| `BPF_MAP_TYPE_RINGBUF` | 5.8+ | 5.4~5.7: 降级为 `PERF_EVENT_ARRAY` + per-CPU buffer |
| `tracepoint/kvm/kvm_exit` / `kvm_entry` | 长期稳定 | ✅ 用于已实现的 `long_vmexit` |
| `tracepoint/sched/sched_wakeup` / `sched_switch` | 长期稳定 | ✅ 用于已实现的 `sched_delay`、`long_dstate` |
| `tracepoint/raw_syscalls/sys_enter` / `sys_exit` | 长期稳定 | ✅ 用于已实现的 `long_syscall`（默认关闭） |
| `tracepoint/oom/mark_victim` | 4.11+ | 仅规划中（`oom_kill` 规则未实现） |
| `tracepoint/timer/hrtimer_expire_entry` | 4.7+ | 仅规划中（`hardclock_stuck` 规则未实现） |
| BPF global variables | 5.2+ | ✅ 5.4 支持（用于设置 threshold） |

**5.4 内核降级方案**（ring buffer → perf event array）：

```c
// Ring buffer 不可用时，降级为 perf_event_output
#ifdef USE_PERF_EVENT
struct {
    __uint(type, BPF_MAP_TYPE_PERF_EVENT_ARRAY);
    __uint(key_size, sizeof(__u32));
    __uint(value_size, sizeof(__u32));
} events SEC(".maps");

// 用 bpf_perf_event_output 替代 bpf_ringbuf_reserve + submit
bpf_perf_event_output(ctx, &events, BPF_F_CURRENT_CPU, &event, sizeof(event));
#endif
```

## (l) 开销分析

| 场景 | 开销 | 说明 |
|------|------|------|
| 无告警事件（常态） | ~0 | eBPF 在 tracepoint 中判断后直接 return，无 ring buffer 写入 |
| sched_switch 热路径 | ~50ns/次 | hash map lookup + 比较阈值（大部分时间不触发） |
| 告警触发时 | ~200ns/次 | ring buffer reserve + 填充 + submit |
| 用户态 drain | ~1µs/event | mmap 读取 + 格式化 + 写入 BufWriter |
| wakeup_ts map 内存 | ~4MB | 65536 entries × (4B key + 8B value + overhead) |
| `long_dstate` 常态 | 同上 sched_switch | 仅在 `prev_state` 带 D 标志时才写 hash map |
| `long_dstate` map 内存 | ~2.3MB | 16384 entries × (4B key + 144B value) |
| **`long_syscall` 常态** | **显著高于其它规则** | `raw_syscalls` 覆盖**每一次**系统调用，见下方警告 |

**结论**：在正常运行状态下（无异常），trigger 功能对系统性能的影响可忽略不计。
仅在异常发生时（调度延迟 > 10ms 等罕见事件）产生少量 ring buffer I/O，
这正是事件驱动模型的优势所在。

> ⚠️ **`long_syscall` 是唯一需要按量评估的规则**。
> 每一次系统调用都要经过 `sys_enter` / `sys_exit` 两个 tracepoint（繁忙主机上可达
> 每秒百万级），即使被过滤的调用也要付一次 ARRAY map 查找。它与 `sched_switch`
> （每秒几千到几万次）不是一个量级。因此：
>
> - 配置里默认 `enabled = false`；
> - 用 `syscall_ids` 只打开真正关心的调用（默认集合已剔除纯 CPU 型调用）；
> - 调高 `threshold_us` 或配合 `filter_comm` 限定进程；
> - 上线前在目标负载上实测，必要时只作为短时排查手段开启。

## (m) 扩展新规则

添加新的告警规则只需 3 步：

1. **编写 BPF C 程序**：在 `bpf/trigger_<name>.bpf.c` 中实现检测逻辑和 ring buffer 上报
2. **把它加进 `Makefile` 的 `bpf-trigger` 目标并 `make bpf-trigger`**：仓库是预编译模式（无
   build.rs），`.o` 必须生成并提交，否则 `aligned_bpf!` 会因找不到文件编译失败
3. **实现 TriggerRule trait**：在 `src/daemon/trigger/<name>.rs` 中实现加载、attach、drain
4. **注册到 TriggerManager**：在 `TriggerManager::new()` 的 match 分支中添加新规则名
5. **需要新旋钮时**：`TriggerRuleConfig` / `TriggerRuleTomlConfig` 各加一个字段，并在
   `src/daemon/config.rs` 的 `resolve_trigger_config()` 里透传（`syscall_ids` 就是这么加的）

```rust
// 示例：添加 "softlockup" 规则
// Step 1: bpf/trigger_softlockup.bpf.c (挂载 watchdog tracepoint)
// Step 2: src/daemon/trigger/softlockup.rs
// Step 3: 在 TriggerManager::new() 中添加：
"softlockup" => Box::new(SoftlockupRule::new(rule_config)),
```

**可考虑的未来规则**：

| 规则名 | 挂载点 | 检测场景 |
|--------|--------|----------|
| `softlockup` | `watchdog/softlockup` | CPU soft lockup 检测 |
| `rcu_stall` | `rcu/rcu_stall_triggering` | RCU stall 检测 |
| `drop_watch` | `skb/kfree_skb` | 网络包丢弃检测 |
| `disk_latency` | `block/block_rq_complete` | 磁盘 IO 延迟超阈值 |
| `cgroup_throttle` | `cgroup/cgroup_throttle` | cgroup CPU throttle 检测 |

> `long_vmexit`、`long_dstate`、`long_syscall` 原先都在本表或规划中，现已实现，见 §(c) 规则 2~4。

**`long_dstate` 的"卡死即报"变体**（未实现）：

当前实现只在 D 状态**结束**时上报，因此一直卡住不恢复的进程不产生事件。要覆盖这种情况，
需要在用户态侧补一条轮询路径：`monitor.rs` 的 1s timer 目前只 `flush()`，需要改为同时
`drain_and_write()`，规则再遍历 `dstate_start` map（aya 的 `HashMap` 可迭代）找出超过阈值
仍未唤醒的条目并上报一次。为此 `TriggerRule` 要能声明"我不用 ring fd"，monitor 目前对
没有 fd 的规则会告警。
