# cgroup / 容器监控（`cgroup`）

[English](../en/cgroup.md)

`systop cgroup` 将进程所属的控制组作为资源观察单位，用于定位容器 CPU 限流、内存上限、OOM 和 PID 数耗尽。它读取 cgroup 自身的统计，不把所有进程指标重新聚合一遍。

## 当前支持的数据

优先使用 cgroup v2 unified hierarchy，否则回退到 v1；当前没有 v1+v2 混合采集模式。

| 字段 | v2 来源 | v1 来源 |
|---|---|---|
| CPU 使用时间 | `cpu.stat` 的 `usage_usec` | `cpuacct.usage`（ns 转为 µs） |
| 限流次数和时间 | `cpu.stat` 的 `nr_throttled`、`throttled_usec` | `cpu.stat` 的 `nr_throttled`、`throttled_time` |
| CPU quota / period | `cpu.max` | `cpu.cfs_quota_us`、`cpu.cfs_period_us` |
| 内存使用 / 上限 | `memory.current` / `memory.max` | `memory.usage_in_bytes` / `memory.limit_in_bytes` |
| OOM kill 累计值 | `memory.events` 的 `oom_kill` | `memory.oom_control` 的 `oom_kill` |
| PID 数 / 上限 | `pids.current` / `pids.max` | 同名文件 |
| 进程数 | `cgroup.procs` 行数 | `cgroup.procs` 行数 |

**尚未实现：** `io.stat`、per-cgroup PSI、cpuset、`memory.events` 的 high/max，以及按进程求和的 CPU/RSS/IO。不要把它们写入自动化依赖。

## 指标口径

- `THrtl%` 使用本区间 `throttled` 时间差除以实际墙钟间隔，再乘 100；不是 `nr_throttled / nr_periods`。
- 列表中的 `RSS` 名称容易误解，实际显示 cgroup 的 `memory.current` 或 v1 `memory.usage_in_bytes`，**不是进程 RSS 求和**。
- `OOM` 是内核累计 `oom_kill`，没有“最近一小时”的窗口。
- 无 CFS quota 或字段不可读时，相应值显示为不可用，而不是伪造 0。

容器运行时、短 ID、Kubernetes QoS 和 systemd unit 名由 cgroup 路径尽量识别。默认不连接 Docker/containerd 等 runtime socket，因此可能只能显示短 ID 或路径末段。

## 使用与键位

```bash
systop cgroup
systop --interval 2000 cgroup
systop cgroup --top-n 50
```

`--top-n` 默认 100，限制列表规模。总览页按 `g` / `G` 进入。

| 按键 | 功能 |
|---|---|
| `Tab` / `Enter` | List 与 Detail 切换 |
| `↑` / `↓` / `k` / `j` | 选择 cgroup |
| `s` / `S` | 按 `CPU% → THrtl% → RSS → PIDS` 循环排序 |
| `r` / `R` | 重绘，不触发额外采集 |
| `Esc` / `Backspace` | 返回 |
| `q` / `Q` | 独立运行时退出；从总览进入时返回总览 |

当前只有 List 和 Detail 两个视图，没有归属树、`1/2/3` 直切、名称过滤或独立排序方向键。列表列为 `NAME / RUNTIME / PROC / CPU% / THrtl% / RSS / MEMmax / PIDS / OOM`。

## 集成边界与开销

总览页可显示活动 cgroup、限流和累计 OOM 的摘要；snapshot 只保留当前存在限流或 OOM 的组。当前 daemon 工厂没有 cgroup 分支，也没有对应 Module ID，**不支持 daemon 录制或 replay**。

没有 `[cgroup]` TOML 配置段；`top_n` 是 CLI 参数。开销主要来自遍历活跃 cgroup 和读取控制文件，进程数只按 `cgroup.procs` 行数计算，不扫描每个进程的完整详情。
