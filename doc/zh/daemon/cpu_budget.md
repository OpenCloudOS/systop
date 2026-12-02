# Daemon CPU 开销控制

[English](../../en/daemon/cpu_budget.md)

在 CPU 已大量分配给 vCPU 的宿主机上，daemon 应避免长时间连续占用处理器。当前实现组合使用模块间隔、采集预算、协作式 yield 和外部调度；它不是硬实时 CPU 限速器。

## 调度模型

`TaskScheduler` 按顺序运行本周期到期的 `CollectTask`，记录耗时、错误和完成状态，并通知 `BudgetGuard` 等订阅者。Recorder **不是普通订阅者**：快照在调度周期结束后单独收集并交给 recorder worker。

模块顺序由成功创建的模块在 `[module].enabled` 中的顺序决定，从 1 分配优先级。没有 `--modules` 参数，也没有固定 `PMU = -1`；PMU 是独立 component。

```toml
[module]
enabled = ["cpu", "mem", "irq", "process"]
tick = 1000
max_collect_time_us = 500

[module.intervals]
cpu = 1
mem = 60
irq = 10
process = 60
```

## 预算是软上限，不是中断

`max_collect_time_us` 默认 500 µs，限制为 10–1000 µs。调度器在**任务开始前**检查本轮预算：

- 未耗尽：调用普通 `collect()`。
- 已耗尽：仍调用完整的 `collect_cooperative()`，让任务在自然断点主动 yield。
- 已开始任务不会被中途取消，也不会因超时被跳过。

因此它降低连续占用和延迟长尾的概率，但不能保证每轮严格在 500 µs 内结束。测量时钟使用单调时钟，避免 NTP 调整影响间隔计算。

## 两级 yield

1. **模块间：** scheduler 在任务之间让出 CPU。
2. **模块内：** 实现 `collect_cooperative()` 的模块可在遍历大量进程等自然断点 yield；未覆盖该方法的模块只执行普通 `collect()`。

不要把它写成“所有写入后自动 yield”。当前只有部分模块录制路径使用 `write_with_yield`；Trigger 独立写日志，PMU 有自己的独立 yield budget，三个 budget 默认均为 0。

## 外部调度策略

systop 不内置 SCHED_IDLE、cgroup 或 taskset 策略，部署系统可按环境选择。例如 systemd：

```ini
[Service]
ExecStart=/usr/local/bin/systop daemon start --config /etc/systop/daemon.toml --foreground
CPUSchedulingPolicy=idle
Nice=19
CPUQuota=5%
```

手工测试可在授权环境中使用：

```bash
chrt --idle 0 nice -n 19 systop daemon start \
  --config /etc/systop/daemon.toml --foreground
```

这些设置会影响调度，不能修复高成本采集逻辑，也不能替代 `dryrun` 的权限和磁盘检查。生产变更应先在测试环境验证对宿主和业务的影响。

## 落盘和 PMU 的边界

- recorder worker 负责块压缩、写出、轮转与停止时尾块/fsync；不存在“每 10 个 cycle 统一 flush”的当前流程。
- PMU 使用独立 Reader/Writer 和有界冷路径队列，不经过模块 scheduler。
- Trigger 由 `trigger-monitor` 线程驱动；高事件率时还需配置限流和评估 eBPF 热路径成本。

## 如何验证

```bash
systop bench --modules-only --iterations 100 --warmup 5
systop bench --modules-only --filter homepage --iterations 100
systop bench --modules-only --filter process --iterations 100
```

该基准只覆盖采集、排序和快照构造/释放，不含 TUI 渲染、序列化、落盘或 eBPF 内核开销。连续预热样本不等于长期每秒一次的成本。

验证 daemon 时还需观察 `daemon status` 的实际采样/丢弃和磁盘占用，并在真实或授权测试负载下测量 daemon CPU、RSS、业务吞吐与 P99。无 VM 的 VMM 结果、没有事件时的 Trigger 结果都不能代表繁忙宿主机。
