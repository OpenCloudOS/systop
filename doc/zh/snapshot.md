# 快照与回放标记

[English](../en/snapshot.md)

`systop snapshot` 保存当前诊断现场；`systop replay` 可把 trigger 告警和已有快照作为时间标记。两者配套使用，但快照不是完整的逐指标历史录制。

## 快照实际包含的内容

| 部分 | 内容 |
|---|---|
| 头部 | 主机名、内核、架构、本地时间、uptime、load |
| PSI | CPU、内存、IO 的 `avg10` some/full（取决于资源类型和内核支持） |
| 内存 | 三项内存汇总 |
| cgroup | 当前 `throttle_pct > 0` 或累计 `oom_kill > 0` 的组 |
| 进程 | 按 CPU 排序的 top-N 进程 |
| 内核栈 | 可选，上述已截断进程列表中处于 D 状态的进程 |

当前快照**不包含** per-CPU 排行、独立的 MEM/IO 进程榜、网络/磁盘/VMM 全量指标、最近 trigger 日志或 PSI avg60/avg300。JSON 是 pretty JSON，不是 JSON Lines；顶层字段包括 `timestamp`、`psi_cpu`、`psi_mem`、`psi_io` 等，不要沿用旧设计中的 `ts` / `pressure` 示例。

D 状态栈的范围有一个重要限制：先按 CPU 排序并截断到 `--top-n`，再读取其中 D 状态进程的 `/proc/<pid>/stack`。默认 `--top-n 20` 时，CPU 前 20 之外的 D 状态进程不会出现。

## 命令与输出

```bash
# 默认同时写 text 和 JSON 到 /data/systop/snapshots/
systop snapshot

# 直接把 JSON 写到标准输出，不要求默认目录可写
systop snapshot --format json -o -

# 调整进程/cgroup 截断数量
systop snapshot --format json --top-n 50

# 尝试读取 D 状态内核栈，需要 root 或相应权限
systop snapshot --stacks

# 连续输出多份
systop snapshot --repeat 5 --interval 3
```

`--format` 默认为 `both`，可选 `text`、`json`、`both`。`--dir` 覆盖默认目录；`--output` 指定输出基路径，`-` 表示标准输出。默认目录固定为 `/data/systop/snapshots`，**不会自动继承 daemon 的 `[common].output_dir`**。

`--repeat 0` 也至少执行一次，最小采样间隔按 0.1 秒处理。每次采集内部为差值计算先等待一次 `--interval`，相邻 repeat 之间还会再等待一次，因此它不是严格的“每 S 秒生成一次”。没有 `[snapshot]` 配置段、TUI 内 `S` 存证键或 `max_files` 自动清理。

## 回放标记来源

| 来源 | 默认位置 | 覆盖参数 |
|---|---|---|
| trigger 告警 | `.dat` 同目录的 `trigger.log` | `--trigger-log <文件>` |
| 快照 | `.dat` 同目录的 `snapshots/` | `--markers <目录>` |

`--markers` 接受的是**快照目录**，不是外部事件文本文件。当前只有 Trigger 和 Snapshot 两类标记，没有 External 类型，也没有 `--seek-first` 参数。

```bash
systop replay /data/systop/systop-20260101-120000.dat
systop replay recording.dat --trigger-log /path/trigger.log
systop replay recording.dat --markers /path/to/snapshots
```

使用自定义快照 `--dir` 时，如需在回放中看到标记，必须显式传 `--markers`。标记会定位到第一条 `timestamp >= marker` 的记录，不是时间距离最近的记录。

| 按键 | 功能 |
|---|---|
| `]` / `[` | 跳到下一个 / 上一个标记 |
| `x` | 开关标记叠加 |

未找到标记时，界面与无标记回放一致。键位细节见[键位规范](keybindings.md)和[回放指南](daemon/replay.md)。
