# 历史回放（`replay`）

[English](../../en/daemon/replay.md)

`systop replay` 从 `.dat` 读取已录制快照，通过 `MonitorModule::restore()` 和 `render()` 复用模块视图。回放使用独立事件循环，不重新采集本机数据。

## 支持范围

当前可创建 CPU、Memory、IRQ、Network、IO、VMM、MSR 和 Process 回放模块。NUMA、cgroup、Topo、Latency 没有对应回放工厂分支；不能仅凭实时模块存在就假定可回放。

默认 `compress = true` 的 v2 文件由 DataPlayer 建立块索引并惰性解压；v1 裸记录仍可读取。只显示录制中实际存在且受支持的模块。

## 启动

```bash
systop replay /data/systop/systop-20260101-120000.dat
systop replay --from '2026-01-01 12:00:03' /data/systop/systop-20260101-120000.dat
```

`--from` / `--to` 只接受秒级 `YYYY-MM-DD HH:MM:SS`。`--from` 定位到第一条不早于目标时间的记录。`--to` 当前不是严格的播放器终止边界：它只在一组记录的首时间戳超过该值时阻止本组 restore，不保证停止读取或逐条过滤同组后续记录。需要严格分析窗口时，用 PMU 工具的时间过滤并核对实际内容。

## 导航

| 按键 | 功能 |
|---|---|
| `t` / `T` | 前进 / 后退到当前活动模块有数据的相邻采集点，并应用途中的其他模块记录 |
| `Space` | 播放 / 暂停；默认启动后为暂停 |
| `+` / `-` | 调整播放速度 |
| `Home` / `End` | 跳到文件首 / 尾 |
| `b` | 输入目标时间 |
| `1`–`9` | 切换回放模块 |
| `]` / `[` | 跳到下一个 / 上一个标记 |
| `x` | 开关标记叠加 |
| `q` / `Q` / `Ctrl-C` | 退出 |

自动播放使用普通下一组记录，与 `t` 的“按当前活动模块找下一条”语义不同。`Tab` / `Shift-Tab` 始终留给当前模块；数字键才用于顶层切换。`q` / `Q` 在分发给模块之前退出，最外层未处理的 `Esc` 也可退出，`Backspace` 没有同样的全局退出行为。`b` 输入模式优先独占键盘。

## 标记

默认读取 `.dat` 同目录的 `trigger.log` 和 `snapshots/`；可分别用 `--trigger-log <文件>` 和 `--markers <目录>` 覆盖。`--markers` 不是外部事件文本文件。

```bash
systop replay recording.dat --trigger-log /path/trigger.log
systop replay recording.dat --markers /path/to/snapshots
```

标记定位到第一条 `timestamp >= marker` 的记录，而非距离最近点。未加载标记时不显示 `]`、`[`、`x` 提示。快照和 trigger 的格式见[快照与标记](../snapshot.md)。

## 实现入口

| 职责 | 位置 |
|---|---|
| v1/v2 读取、索引、时间定位 | `src/daemon/module/player.rs` |
| 模块创建、restore 和回放事件循环 | `src/daemon/module/replay.rs` |
| trigger / snapshot 标记 | `src/daemon/module/markers.rs` |
| 共享键位约定 | [键位规范](../keybindings.md) |
