# CPU 开销控制（虚拟化全售卖场景）

> **场景背景**：daemon 模式需在虚拟化全售卖场景下运行，宿主机 CPU 几乎全部分配给 vCPU。
> daemon 进程若长时间连续占用 CPU，会导致 vCPU 被 steal，直接影响虚拟机性能。
> 因此需要多种互补机制确保 daemon 对 vCPU 的影响最小化。
>
> **核心抽象**：采用 Publish-Subscribe 模型将采集任务抽象为可调度的 task，
> TaskScheduler 作为 Publisher 统一调度，BudgetGuard 作为 Subscriber 监控开销，
> 实现采集流程的可观测性和精确预算管理。
> 调度策略（SCHED_IDLE/SCHED_BATCH/cgroup/taskset 等）由外部脚本管理，
> 以适应复杂多样的部署环境。

## (a) Publish-Subscribe 采集任务模型

将每个采集子任务（模块）抽象为可调度的 `CollectTask`，通过 `TaskScheduler` 统一调度和监控。

```rust
use std::time::{Duration, Instant};

/// Trait for a collection sub-task (each module implements this)
pub trait CollectTask {
    /// Unique task name (e.g. "cpu", "mem", "irq")
    fn name(&self) -> &str;
    
    /// Priority: lower value = higher priority (collected first)
    fn priority(&self) -> i32;
    
    /// Execute the collection; returns Ok(()) or Err on failure
    fn collect(&mut self) -> anyhow::Result<()>;
}

/// Per-task execution statistics
pub struct TaskStats {
    pub name: String,
    pub last_duration_us: u64,
    pub avg_duration_us: u64,
    pub max_duration_us: u64,
    pub skip_count: u64,
    pub total_runs: u64,
}

/// Handle passed to cooperative collection, allowing tasks to check budget
/// and yield CPU during long-running loops.
pub struct BudgetHandle {
    pub over_budget: bool,
    yield_count: u32,
}

impl BudgetHandle {
    /// Check if the task should yield CPU. Call this periodically inside
    /// long-running loops (e.g. every N PIDs) to be a good citizen.
    pub fn maybe_yield(&mut self) -> bool { ... }
}

/// Event published after each task completes or is skipped
pub enum TaskEvent {
    Completed {
        task_name: String,
        duration: Duration,
    },
    /// Task ran after budget was exhausted (yield-then-collect)
    CompletedOverBudget {
        task_name: String,
        duration: Duration,
        yield_count: u32,
    },
    Skipped {
        task_name: String,
        reason: SkipReason,
    },
}

pub enum SkipReason {
    CollectError(String),
}

/// Subscriber trait: receives task events for monitoring/budget control
pub trait TaskSubscriber {
    fn on_task_event(&mut self, event: &TaskEvent);
}

/// The central scheduler (Publisher) that orchestrates collection tasks
pub struct TaskScheduler {
    tasks: Vec<Box<dyn CollectTask>>,
    subscribers: Vec<Box<dyn TaskSubscriber>>,
    stats: Vec<TaskStats>,
    budget: CollectBudget,
}

impl TaskScheduler {
    /// Run one full collection cycle:
    ///   1. Tasks are pre-sorted by priority
    ///   2. For each task: check budget → if over-budget, yield-then-collect
    ///      cooperatively; otherwise collect normally → publish event → yield CPU
    ///   3. Return cycle summary
    pub fn run_cycle(&mut self) -> CycleSummary {
        self.budget.start();
        let mut completed = 0u32;
        let mut skipped = 0u32;
        
        for i in 0..self.tasks.len() {
            let over_budget = self.budget_enabled
                && self.budget.is_exhausted()
                && !self.tasks[i].exempt_from_budget();

            let start = Instant::now();
            let result = if over_budget {
                // Over budget: use cooperative collection (yield-then-collect)
                let mut handle = BudgetHandle::new(true);
                let r = self.tasks[i].collect_cooperative(&mut handle);
                (r, Some(handle.yield_count()))
            } else {
                (self.tasks[i].collect(), None)
            };
            let duration = start.elapsed();
            
            let event = match result {
                (Ok(()), Some(yield_count)) => {
                    completed += 1;
                    TaskEvent::CompletedOverBudget {
                        task_name: self.tasks[i].name().to_string(),
                        duration,
                        yield_count,
                    }
                }
                (Ok(()), None) => {
                    completed += 1;
                    TaskEvent::Completed {
                        task_name: self.tasks[i].name().to_string(),
                        duration,
                    }
                }
                (Err(e), _) => {
                    skipped += 1;
                    TaskEvent::Skipped {
                        task_name: self.tasks[i].name().to_string(),
                        reason: SkipReason::CollectError(e.to_string()),
                    }
                }
            };
            
            self.update_stats(i, &event);
            self.publish_event(&event);
            inter_stage_yield();
        }
        
        CycleSummary {
            total_tasks: self.tasks.len() as u32,
            completed,
            skipped,
            total_duration_us: self.budget.elapsed_us(),
            is_partial: skipped > 0,
        }
    }
    
    fn publish_event(&mut self, event: &TaskEvent) {
        for sub in &mut self.subscribers {
            sub.on_task_event(event);
        }
    }
    
    fn update_stats(&mut self, task_idx: usize, event: &TaskEvent) {
        if let TaskEvent::Completed { duration, .. } = event {
            let us = duration.as_micros() as u64;
            let stat = &mut self.stats[task_idx];
            stat.last_duration_us = us;
            stat.total_runs += 1;
            stat.max_duration_us = stat.max_duration_us.max(us);
            // Exponential moving average
            stat.avg_duration_us = (stat.avg_duration_us * 7 + us) / 8;
        }
    }
    
    /// Get per-task statistics for budget analysis
    pub fn task_stats(&self) -> &[TaskStats] {
        &self.stats
    }
}

pub struct CycleSummary {
    pub total_tasks: u32,
    pub completed: u32,
    pub skipped: u32,
    pub total_duration_us: u64,
    pub is_partial: bool,
}
```

**BudgetGuard 作为 Subscriber 的实现**：

```rust
/// BudgetGuard subscribes to task events for logging and alerting
pub struct BudgetGuard {
    /// Accumulated cost per cycle
    cycle_cost_us: u64,
    /// Threshold for warning log
    warn_threshold_pct: f64,  // e.g. 0.8 = warn when 80% budget used
}

impl TaskSubscriber for BudgetGuard {
    fn on_task_event(&mut self, event: &TaskEvent) {
        match event {
            TaskEvent::Completed { task_name, duration } => {
                let us = duration.as_micros() as u64;
                self.cycle_cost_us += us;
                log::trace!("task '{}' completed in {}us", task_name, us);
            }
            TaskEvent::CompletedOverBudget { task_name, duration, yield_count } => {
                let us = duration.as_micros() as u64;
                self.cycle_cost_us += us;
                log::info!("task '{}' completed over-budget in {}us ({} yields)",
                    task_name, us, yield_count);
            }
            TaskEvent::Skipped { task_name, reason } => {
                match reason {
                    SkipReason::CollectError(e) => {
                        log::warn!("task '{}' skipped: {}", task_name, e);
                    }
                }
            }
        }
    }
}
```

**采集流程**（Pub-Sub 模型）：

```
                    TaskScheduler (Publisher)
                           │
          ┌─────────┬─────┼─────┬────────┐
          │         │     │     │        │
      [CpuTask] [MemTask] [IrqTask] [VmmTask] ...
          │         │     │     │        │
          └─────────┴─────┼─────┴────────┘
                        │
               TaskEvent stream
                        │
          ┌─────────┼─────────┐
          │             │             │
   [BudgetGuard]  [StatsLogger]  [Recorder]
   (Subscriber)   (Subscriber)   (Subscriber)
     • budget        • per-task      • serialize
       tracking       duration       & write
     • skip alert    • skip ratio     data file
```

## (b) 采集时间预算（Collection Time Budget）

每次采集周期设置硬性执行时间上限，超时则中断采集。

```rust
/// Collection time budget configuration
pub struct CollectBudget {
    /// Maximum allowed collection time per cycle (us granularity)
    /// Configurable range: 10us ~ 1000us, default 500us
    max_collect_time_us: u64,
    
    /// Time measurement: clock_gettime(CLOCK_MONOTONIC)
    /// Avoids wall-clock jumps from NTP / PTP adjustments
    start_time: libc::timespec,
}

impl CollectBudget {
    /// Check if time budget is exhausted at a checkpoint
    /// Called after each sub-module collection completes
    pub fn is_exhausted(&self) -> bool {
        let elapsed = self.elapsed_us();
        elapsed >= self.max_collect_time_us
    }
    
    /// Get elapsed time in microseconds since collection started
    pub fn elapsed_us(&self) -> u64 {
        let mut now = libc::timespec { tv_sec: 0, tv_nsec: 0 };
        unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut now) };
        let delta_s = (now.tv_sec - self.start_time.tv_sec) as u64;
        let delta_ns = now.tv_nsec as u64 - self.start_time.tv_nsec as u64;
        delta_s * 1_000_000 + delta_ns / 1_000
    }
}
```

**采集检查点流程**：

> 采集流程由 `TaskScheduler::run_cycle()` 驱动（参见上方 Pub-Sub 采集任务模型），
> 其中 `CollectBudget` 在每个 task 执行前检查剩余预算。超时后不再跳过 task，而是
> 通过 `collect_cooperative(BudgetHandle)` 进行协作式采集：先 yield CPU 让出时间片，
> 再执行采集。任务内部可通过 `BudgetHandle::maybe_yield()` 在循环中周期性让出 CPU。
> 采集完成后发布 `TaskEvent::CompletedOverBudget` 事件通知 Subscriber。

**模块采集优先级**（优先级决定采集顺序，由 `--modules` 参数的顺序决定）：

> PMU profiler 固定为 priority=-1（最高），普通模块按 `--modules` 中出现的顺序
> 从 1 开始递增分配优先级。例如 `--modules cpu,mem,irq` 则 cpu=1, mem=2, irq=3。

| 优先级 | 模块 | 典型耗时 | 说明 |
|--------|------|----------|------|
| -1 (最高) | PMU Profile | 2-10us | ring buffer drain + 写入 perf.data |
| 1~N (按 --modules 顺序) | cpu, mem, irq, ... | 30us~12ms | 按用户指定顺序执行 |

## (c) 调度策略（外部脚本管理）

> **设计决策**：调度优先级设置不内置于 systop 程序中，改由外部脚本/部署系统管理。
> 原因是运行环境复杂多样（物理机、容器、systemd、cgroup v1/v2 等），
> 内置的 `sched_setscheduler` 方式缺乏灵活性，且不同环境下可能需要完全不同的策略。

推荐的外部管理方式：

| 方式 | 示例 | 适用场景 |
|------|------|----------|
| systemd unit | `CPUSchedulingPolicy=idle` | systemd 管理的服务 |
| cgroup v2 | `cpu.weight=1` | 容器/cgroup 环境 |
| taskset + nice | `taskset -c 0 nice -n 19 systop daemon` | 手动部署 |
| chrt | `chrt --idle 0 systop daemon` | 临时调试 |

```bash
# 示例：通过 systemd 管理 daemon 的调度策略
[Service]
ExecStart=/usr/local/bin/systop daemon start --modules cpu,mem --output /var/log/systop/
CPUSchedulingPolicy=idle
Nice=19
CPUQuota=5%

# 示例：通过命令行包装
chrt --idle 0 nice -n 19 systop daemon start --modules cpu,mem
```

## (d) 分阶段采集 + 主动让出（两级协作式 yield）

避免单次采集连续独占 CPU，通过**两级协作式 yield** 实现精细的 CPU 占用控制：

**Level 1: 模块间 yield（inter-task）**

每个 task 之间由 `TaskScheduler` 自动插入 `std::thread::yield_now()`：

```rust
/// Staged collection flow (inter-task yields by scheduler):
///   collect(cpu) → yield → collect(mem) → yield → collect(irq) → yield → ...
fn inter_stage_yield() {
    std::thread::yield_now();
}
```

**Level 2: 模块内 yield（intra-task）**

当 budget 超时时，scheduler 通过 `collect_cooperative(BudgetHandle)` 调用模块，
模块内部在耗时循环中周期性调用 `yield_fn()` 让出 CPU。各模块的 yield 策略：

| 模块 | 协作式 yield 策略 | yield 插入点 |
|------|-------------------|--------------|
| **Process** | 每 100 个 PID yield 一次 + 采集与快照构建之间 yield | `ProcessCollector::collect_inner()` PID 循环 |
| **Memory** | NUMA 信息采集与进程列表采集之间 yield | `MemCollector::collect_cooperative()` |
| **IO** | diskstats 与 proc_io 之间 yield + proc_io PID 循环每 100 个 yield | `IoCollector::collect_cooperative()` + `collect_proc_io_cooperative()` |
| **Network** | 4 个 /proc/net/* 文件读取之间各 yield 一次 | `NetCollector::collect_cooperative()` |
| CPU / IRQ / VMM / MSR | 使用默认行为（超时时 yield 一次后执行） | `CollectTask::collect_cooperative()` 默认实现 |

```rust
/// MonitorModule trait 扩展：支持协作式 yield
pub trait MonitorModule {
    fn collect(&mut self) -> Result<()>;
    
    /// Cooperative collection with CPU yielding support.
    /// yield_fn is called at natural break points to let the scheduler yield CPU.
    /// Default: just calls collect() (no intermediate yields).
    fn collect_cooperative(&mut self, _yield_fn: &mut dyn FnMut()) -> Result<()> {
        self.collect()
    }
}

/// Example: Process module overrides for fine-grained yielding
impl MonitorModule for DaemonProcessCollector {
    fn collect_cooperative(&mut self, yield_fn: &mut dyn FnMut()) -> Result<()> {
        // Phase 1: collect with periodic yields (every 100 PIDs)
        self.collector.collect_cooperative(yield_fn);
        yield_fn();  // yield between collection and snapshot
        // Phase 2: build snapshot
        self.last_snapshot = Some(self.build_snapshot());
        Ok(())
    }
}

/// Example: Network module yields between each /proc/net/* read
impl MonitorModule for NetModule {
    fn collect_cooperative(&mut self, yield_fn: &mut dyn FnMut()) -> Result<()> {
        // net_dev → yield → snmp → yield → netstat → yield → sockstat
        self.collector.collect_cooperative(yield_fn)?;
        self.view.sort_interfaces(&mut self.collector);
        Ok(())
    }
}
```

**yield 流程示意**（以 process 模块为例）：

```
┌─────────────────────────────────────────────────────────────┐
│ Process 模块 collect_cooperative 流程                       │
│                                                             │
│  collect_raw() ─── backend 获取 PID 列表                    │
│       │                                                     │
│       ▼                                                     │
│  for (idx, raw) in raw_data {                               │
│       if idx % 100 == 0 → yield_fn() → sched_yield()       │
│       supplement_stat(&raw)  // read /proc/{pid}/stat       │
│       compute cpu%, mem%, io delta                          │
│  }                                                          │
│       │                                                     │
│       ▼                                                     │
│  yield_fn()  ← yield between collect and snapshot           │
│       │                                                     │
│       ▼                                                     │
│  build_snapshot() ─── map ProcessInfo → DaemonProcessInfo   │
└─────────────────────────────────────────────────────────────┘
```

## (e) 通用写入 yield（Write-with-Yield）

> **目标**：所有磁盘 I/O 写入操作完成后主动 yield CPU 一次，防止写入密集场景
> （如大量 trigger 事件、module data flush、PMU sample burst）长期独占 CPU。

### 设计

将"写入 + yield"封装为通用函数 `write_with_yield`，由 `scheduler.rs` 提供：

```rust
/// Core yield primitive using std::thread::yield_now().
///
/// Cross-platform compatible: works on x86_64, aarch64 (ARM),
/// riscv64, and all other targets Rust supports. Internally
/// delegates to the OS scheduler yield mechanism:
/// - Linux: sched_yield(2)
/// - macOS/iOS: sched_yield(2)
/// - Windows: SwitchToThread()
#[inline]
pub fn cpu_yield() {
    std::thread::yield_now();
}

/// Execute a write operation and yield CPU afterwards.
///
/// Ensures every disk write in daemon mode is followed by a voluntary
/// CPU yield to prevent I/O bursts from monopolizing the CPU.
pub fn write_with_yield<T, F>(write_fn: F) -> Result<T>
where
    F: FnOnce() -> Result<T>,
{
    let result = write_fn();
    cpu_yield();
    result
}
```

### 所有写入路径的 yield 覆盖

| 写入路径 | 调用方式 | yield 策略 |
|----------|---------|-----------|
| **模块数据写入** (`.dat`) | `write_with_yield(\|\| record_module_snapshots(...))` | 每批 snapshot 写入后 yield |
| **模块数据 flush** | `write_with_yield(\|\| recorder.flush())` | 每 10 个 cycle flush + yield |
| **数据文件 rotation** | `write_with_yield(\|\| recorder.maybe_rotate_by_time())` | rotation 后 yield |
| **Trigger 事件写入** (`.log`) | `write_with_yield(\|\| tm.poll_and_write())` | 每次 poll 写入后 yield |
| **PMU sample 写入** (`.pmu`) | batch-drain + `cpu_yield()` | 批量处理后 yield（见下文） |

### PMU 独立线程池模型

PMU profiler 采用**独立线程池模型**（Per-NUMA 多线程），不在 TaskScheduler 中调度。
Ring Reader/Writer 线程独立运行，通过 mmap ring buffer 零 syscall 写入 .pmu 文件：

```
  collect() 被 TaskScheduler 调用
       │
       ▼
  maybe_rotate_by_time()   ← 检查是否需要文件轮转
       │
       ▼
  drain_and_write()        ← 读取所有 CPU 的 ring buffer
       │                      + 直接写入 .pmu 文件
       │                      + 发现新 PID 时同步合成 COMM+MMAP2
       ▼
  inter_stage_yield()      ← TaskScheduler 在 task 间自动 yield
```

**文件 I/O 通过 FileWriter**（`writer.rs`）执行：
- **io_uring 后端**（`--features io_uring` + Linux >= 5.6）：写入提交到 io_uring SQE，
  真正的异步 I/O，用户态不阻塞
- **sync 后端**（默认 / io_uring 不可用时）：标准 write(2)，数据写入 page cache

相比旧的双线程 async writer 模型：
- 消除了 writer 线程的不确定调度干扰
- 无 channel send/recv 开销
- vCPU 获得完整无中断时间片

### Daemon 主循环写入流程

```
 ┌───────────────────────────────────────────────────────┐
 │               Daemon Main Loop (1 cycle)               │
 │           *** Module 单线程 + PMU 独立线程池 ***       │
 │                                                        │
 │  1. task_scheduler.run_cycle()                         │
 │     └─ [collect modules + PMU drain] → inter-stage yield│
 │     └─ PMU: drain ring buffers → write .pmu directly   │
 │                                                        │
 │  2. write_with_yield(record_module_snapshots)          │
 │     └─ [write .dat] → cpu_yield()                      │
 │                                                        │
 │  3. write_with_yield(trigger.poll_and_write)           │
 │     └─ [write .log] → cpu_yield()                      │
 │                                                        │
 │  4. write_with_yield(recorder.flush)  [every 10 cycles]│
 │     └─ [flush .dat] → cpu_yield()                      │
 │                                                        │
 │  5. write_with_yield(recorder.maybe_rotate_by_time)    │
 │     └─ [rotate .dat] → cpu_yield()                     │
 │                                                        │
 │  6. sleep_interruptible(remaining)                     │
 └───────────────────────────────────────────────────────┘
 
 ┌───────────────────────────────────────────────────────┐
 │           FileWriter (writer.rs)                │
 │     所有写入路径的统一 I/O 抽象层                       │
 │                                                        │
 │  ┌─ io_uring 后端 (--features io_uring + Linux >= 5.6) │
 │  │  写入提交到 io_uring SQE → 内核异步执行              │
 │  │  用户态零阻塞，即使 page cache 压力大也不卡          │
 │  │                                                     │
 │  └─ sync 后端 (默认 / io_uring 不可用)                  │
 │     标准 write(2) → page cache → 内核异步回写           │
 │     绝大多数情况 ~1-5μs                                │
 │                                                        │
 │  运行时自动探测：probe write → 成功用 io_uring，        │
 │  失败回退 sync（兼容 Linux 5.1-5.5 等旧内核）           │
 └───────────────────────────────────────────────────────┘
```

## (f) 方案组合策略

在全售卖场景下推荐同时使用多层机制形成纵深防御：

```
┌─────────────────────────────────────────────────────────────┐
│ Layer 1: 外部调度策略管理                                   │
│   → 通过 systemd/cgroup/chrt/taskset 等外部工具设置         │
│   → 如 SCHED_IDLE、CPUQuota=5%、nice 19 等                 │
│   → 是第一道防线，适应各种复杂部署环境                      │
├─────────────────────────────────────────────────────────────┤
│ Layer 2: Pub-Sub 采集任务模型 + 采集时间预算 (10~1000us)   │
│   → TaskScheduler 按优先级调度，BudgetGuard 监控耗时         │
│   → 每个 task 耗时精确记录，超预算不跳过而是 yield + 采集 │
│   → 防止异常情况（如 /proc 读取卡顿）导致长时间占用     │
├─────────────────────────────────────────────────────────────┤
│ Layer 3: 两级协作式采集 + 主动让出                          │
│   → Level 1: 每个 task 之间 yield_now()（模块间 yield）      │
│   → Level 2: 模块内部循环中周期性 yield（模块内 yield）     │
│   → Process/IO: 每 100 个 PID yield 一次                    │
│   → Memory: NUMA/进程采集之间 yield                         │
│   → Network: 每个 /proc/net 文件之间 yield                  │
├─────────────────────────────────────────────────────────────┤
│ Layer 4: 通用写入 yield + FileWriter (writer)     │
│   → 所有磁盘 I/O 写入后自动 yield CPU                       │
│   → 模块数据 (.dat)、触发器日志 (.log)、PMU (.pmu) 全覆盖   │
│   → FileWriter：io_uring 后端 / sync 后端自动切换      │
│   → PMU：独立线程池（Per-NUMA Ring Reader + Writer），mmap 零 syscall 写入                  │
│   → 通过 cpu_yield() / write_with_yield() 统一调用           │
└─────────────────────────────────────────────────────────────┘
```

