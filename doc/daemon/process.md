# Process 数据采集（Daemon 模式）

> **目标**：在 daemon 模式下周期性采集进程级数据（CPU%、MEM%、IO、状态等），
> 通过 eBPF 或 pacct 维护活跃 PID 集合，减少 `/proc` 遍历频率，降低采集开销。

## (a) 功能概述

| 特性 | 说明 |
|------|------|
| 模块名称 | `process`（`ModuleId::Process = 9`） |
| 采集数据 | per-PID CPU time、RSS/VIRT、IO bytes、state、command |
| 活跃 PID 集合 | 优先 eBPF（sched tracepoint 事件驱动），fallback 到 procfs readdir |
| 数据格式 | `Vec<DaemonProcessInfo>` → bincode 序列化 |
| 优先级 | 6（在 VMM 之后，MSR 之前） |
| 典型耗时 | eBPF 模式 ~500µs，procfs 模式 ~7-12ms |
| snapshot/restore | ✅ 支持 daemon 录制/回放 |

## (b) 核心设计：活跃 PID 集合

**问题**：传统方式（如 atop）每个采集周期都遍历 `/proc` 获取全部 PID 列表，
在进程数较多时开销显著（1000 进程 × 3-5 次 syscall/进程 = 3000-5000 次 syscall）。

**优化方案**：利用 eBPF 的 `sched_process_fork` / `sched_process_exit` tracepoint
**事件驱动地维护活跃 PID 集合**，daemon 采集时直接从 BPF map 读取 PID 列表，
无需 readdir `/proc`。

```
┌─────────────────────────────────────────────────────────────┐
│ 活跃 PID 集合获取策略                                       │
│                                                              │
│  优先级 1: eBPF proc_map (事件驱动)                         │
│    → BPF sched_process_fork / exit 自动维护                  │
│    → 用户态从 BPF hash map 直接读取 PID 列表                │
│    → 零 readdir，零额外 syscall                              │
│    → 同时获得 CPU time (sched_switch 聚合)                  │
│                                                              │
│  Fallback: /proc readdir (始终可用)                          │
│    → 传统 readdir + 解析数字目录                             │
│    → 需要 root 权限读取其他用户的 /proc/{pid}/io            │
│                                                              │
│  两种模式都需要:                                             │
│    → /proc/{pid}/stat 补充 RSS/VIRT/state/threads            │
│    → /proc/{pid}/io 获取 IO bytes (需 CAP_SYS_PTRACE)       │
└─────────────────────────────────────────────────────────────┘
```

## (c) DaemonProcessCollector 设计

```rust
/// Process data for daemon recording (serializable)
#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct DaemonProcessInfo {
    pub pid: u32,
    pub uid: u32,
    pub cpu_utime_ticks: u64,
    pub cpu_stime_ticks: u64,
    pub guest_time_ticks: u64,
    pub rss_pages: u64,
    pub vsize_bytes: u64,
    pub io_read_bytes: u64,
    pub io_write_bytes: u64,
    pub state: char,
    pub nice: i32,
    pub threads: u32,
    pub processor: u32,
    pub starttime: u64,
    pub comm: String,
}

/// Snapshot container for daemon recording
#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct DaemonProcessSnapshot {
    pub processes: Vec<DaemonProcessInfo>,
    pub total_count: u32,
    pub running_count: u32,
}

/// Daemon-mode process collector.
///
/// Wraps ProcessCollector and implements MonitorModule for daemon integration.
/// Uses eBPF backend when available to reduce /proc scanning overhead.
pub struct DaemonProcessCollector {
    collector: ProcessCollector,
    last_snapshot: Option<DaemonProcessSnapshot>,
}
```

## (d) 数据序列化

进程数据使用 bincode 序列化，与其他 daemon 模块一致：

```rust
impl MonitorModule for DaemonProcessCollector {
    fn name(&self) -> &str { "process" }

    fn collect(&mut self) -> Result<()> {
        self.collector.collect();
        // Build snapshot from current process list
        self.last_snapshot = Some(self.build_snapshot());
        Ok(())
    }

    fn snapshot(&self) -> Option<Vec<u8>> {
        self.last_snapshot.as_ref()
            .and_then(|s| bincode::serialize(s).ok())
    }

    fn restore(&mut self, data: &[u8]) -> Result<()> {
        self.last_snapshot = Some(bincode::deserialize(data)?);
        Ok(())
    }
}
```

## (e) 与 eBPF 后端的协作

当 `ProcessCollector` 使用 eBPF 后端时，采集流程自动享受以下优化：

| 步骤 | eBPF 模式 | procfs 模式 |
|------|-----------|-------------|
| PID 列表获取 | BPF map 遍历（零 readdir） | readdir `/proc` |
| CPU time | BPF sched_switch 聚合 | `/proc/{pid}/stat` |
| IO bytes | `/proc/{pid}/io`（仍需读取） | `/proc/{pid}/io` |
| RSS/VIRT/state | `/proc/{pid}/stat` 补充 | `/proc/{pid}/stat` |
| 估计 syscall 数 | ~1000 (BPF map + pread) | ~5000 (readdir + open/read/close) |

## (f) CLI 参数

```bash
# 在 daemon 模式中启用 process 模块
# 在 config.toml 中启用 process 模块
# [module]
# enabled = ["cpu", "mem", "process"]
systop daemon start --config /etc/systop/config.toml

# process 模块自动选择最优后端:
#   eBPF (root + kernel 5.4+) → procfs (始终可用)
```

## (g) 模块优先级

在 daemon 的 TaskScheduler 中，process 模块的优先级取决于 `[module].enabled` 列表中的顺序：

> 例如 `enabled = ["cpu", "mem", "process", "vmm"]` 则优先级为 cpu=1, mem=2, process=3, vmm=4。
> PMU profiler 固定为 -1（最高），普通模块从 1 开始按顺序递增。

| 优先级 | 模块 | 典型耗时 | 说明 |
|--------|------|----------|------|
| -1 (最高) | PMU Profile | 2-10us | ring buffer drain |
| 1~N (按 enabled 顺序) | cpu, mem, process, ... | 30us~12ms | 按用户指定顺序 |

## (h) Benchmark

新增 benchmark 覆盖 daemon process 采集：

| Benchmark | 测量内容 |
|-----------|----------|
| `daemon_process_collect` | DaemonProcessCollector 完整采集周期 |
| `daemon_process_snapshot` | 进程数据 bincode 序列化 |
| `daemon_process_restore` | 进程数据 bincode 反序列化 |

