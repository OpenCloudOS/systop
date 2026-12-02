# Daemon Process 采集

[English](../../en/daemon/process.md)

`process` 模块把进程 CPU、内存、I/O 和状态写入 `.dat`，供 replay 复用同一进程视图。`ModuleId::Process = 2`。

## 后端选择

当前实际后端为 `task_iter > procfs`：

- `task_iter` 通过内核迭代器获取任务集合；
- procfs 遍历 `/proc` 作为通用回退。

代码注释中还残留早期独立 eBPF 进程后端的描述，但当前 `BackendPreference` 和 selector 只有上述两种后端。

后端只优化任务枚举和部分数据获取；RSS、VIRT、状态和 I/O 等仍可能读取 `/proc/<pid>/...`。读取其他用户的 I/O 等字段受权限影响，缺失字段不应被当成 0。

## 录制内容

`DaemonProcessSnapshot` 包含 `processes`、`total_count`、`running_count`。每条 `DaemonProcessInfo` 保存 PID、RSS/VIRT、I/O 计数、状态、nice、线程数、最近 CPU、命令名，以及预先计算的 CPU 用户/系统/guest/总百分比、内存百分比和用户标签。

为保持 bincode 布局兼容，`uid`、原始 `cpu_utime_ticks`、`cpu_stime_ticks`、`guest_time_ticks` 和 `starttime` 当前是保留字段，写为 0；不要把这些原始字段当作可用的历史计数。回放主要消费预计算的百分比和展示字段。

数据经 bincode 序列化，由 recorder worker 按通用 `.dat` 格式写入。`restore()` 反序列化后构造展示列表，因此进程模块支持 daemon 录制和 replay。

## 配置与调度

```toml
[module]
enabled = ["cpu", "mem", "process"]

[module.intervals]
process = 5
```

```bash
sudo systop daemon dryrun --config /etc/systop/daemon.toml
sudo systop daemon start --config /etc/systop/daemon.toml
```

模块没有固定“优先级 6”。调度优先级按成功创建的模块在 `[module].enabled` 中的顺序从 1 分配；PMU 是独立 component，不是 scheduler 中固定为 -1 的任务。

## 开销测量

```bash
systop bench --modules-only --filter process --iterations 100 --warmup 5
```

该基准测当前模块的采集、排序和快照构造，不含 daemon 落盘、eBPF 内核开销或长期运行成本。进程数、后端和 `/proc` 权限都会影响结果；不要沿用旧文档中的固定微秒数作为容量承诺。
