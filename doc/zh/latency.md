# 延迟分布监控（`lat`）

[English](../en/latency.md)

`systop lat` 用 eBPF 在内核态持续聚合块设备 I/O 和运行队列延迟，用户态定期读取直方图。与超阈值才记录事件的 trigger 不同，它展示完整分布，用于发现均值掩盖的长尾和双峰。

## 当前能力

| 直方图 | 挂载点 | 维度 |
|---|---|---|
| 块设备 I/O | `block_rq_issue` 记录起始，`block_rq_complete` 计算耗时 | 设备和读/写方向 |
| 运行队列 | `sched_wakeup`、`sched_wakeup_new`、`sched_switch` | 当前只有全局序列 |

bio 起始时间使用普通 HASH，直方图也是 HASH 并通过原子自增更新；runq 桶使用 PERCPU_ARRAY。不要假设两者都是无锁 per-CPU hash。当前没有 fentry 替代挂载点，也没有 per-CPU 或 per-cgroup runq 序列。

## 桶和统计值

延迟单位为微秒，桶采用 log2 划分：

```text
slot 0:   [0, 1) µs
slot i:   [2^(i-1), 2^i) µs, i > 0
```

例如 slot 10 为 512–1024 µs，slot 13 为 4096–8192 µs，slot 20 约为 0.524–1.049 秒。

- P50/P99 返回命中桶的**上界**，不做桶内插值。
- `max` 是最高非空桶的上界，不是真实样本最大值；最高槽位可能显示为无穷。
- 用户态对本区间桶计数做差，避免把进程启动以来的累计分布当作当前区间。

## 使用与界面

```bash
systop lat
```

该命令没有 `--offcpu`、`--pid` 或其他参数，并要求构建同时启用 `top` 和 `ebpf` feature。默认构建包含它们。总览页按 `l` / `L` 进入。

界面在同一页显示 bio 设备/方向直方图和全局 runq 直方图，用热力条、P50/P99 和最高非空桶辅助判断长尾。双峰通常意味着不同性质的请求混合，但不能仅凭图形确定根因。

| 按键 | 功能 |
|---|---|
| `r` / `R` | 重绘，不触发额外采样 |
| `Esc` / `Backspace` | 返回总览 |
| `q` / `Q` | 独立运行时退出；从总览进入时返回总览 |

没有 `Tab` / `1/2/3` 视图切换，也没有 `o`、`z`、`c` 键。

## 权限、内核和未实现功能

eBPF 加载通常需要 root，或满足内核对应的 `CAP_BPF` / `CAP_PERFMON` 与 lockdown 要求。依赖内核 BTF；当前文档将 Linux 5.8+ 且启用 `CONFIG_DEBUG_INFO_BTF` 作为基础条件。挂载或加载失败时该数据源显示不可用。

**off-CPU 栈聚合尚未实现。** 同样尚未实现：

- `[latency]` TOML 配置段；
- daemon 周期录制和 replay；
- IO 模块内嵌直方图；
- 总览页 `iolat-p99` / `runq-p99` 字段。

因此不要把 `lat` 视为可无 root、可后台长期开启的既有能力。热路径虽不写事件 ring，但 tracepoint 和 map 更新仍有成本；用实际负载测量，不沿用旧设计中的固定纳秒估算。
