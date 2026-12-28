# 键位规范

[English](../en/keybindings.md)

本文说明实时监控、`systop replay` 和共享模块的键位。`systop pmu ps` 与 `systop pmu view` 有独立键位，不在本文范围内。实现入口是 `src/framework/keymap.rs` 和各模块的 `background.rs`；模块不存在对应能力时，不应当为了“统一”而虚构按键。

## 通用键

| 按键 | 功能 |
|---|---|
| `q` / `Q` | 退出，具体分发顺序见下文 |
| `Ctrl-C` | 立即退出 |
| `h` / `H` | 打开当前模块帮助（如果该模块实现帮助） |
| `↑` / `↓`、`k` / `j` | 移动选择或滚动（如果支持） |
| `PgUp` / `PgDn` | 翻页（如果支持） |
| `Enter` | 进入详情或展开当前项（如果支持） |
| `Esc` / `Backspace` | 关闭浮层或返回上一级（如果支持） |
| `r` / `R` | 重绘，不代表强制重新采集 |
| `1`–`9` / `F1`–`F9` | 多模块实时模式切换顶层模块 |

`?` **不是通用帮助别名**。目前只有个别 VMM 详情视图单独处理它。实时模式中，未被模块消费的 `q` / `Q` 才由 runner 转成退出，因此 IRQ 等文本输入模式可以正常输入字母 q。

## 顶层 Tab 与模块私有 Tab

实时多模块模式通常用数字键或 F 键切换模块。`Tab` / `Shift-Tab` 是否切换顶层模块，取决于当前模块是否拥有自己的可见视图切换：CPU 和 IRQ 始终保留该键，其他模块在独立运行或单模块场景下使用它。

| 模块 | 主要私有键 |
|---|---|
| CPU | `Tab` / `Shift-Tab` 切换指标，`m` 切换视图，`s` / `S` 改变排序；方向键移动选核光标，`PgUp` / `PgDn` 翻页，`Enter` 查看该核的绑核进程 |
| CPU 每核进程 | `Enter` 打开进程详情，`Esc` / `Backspace` 返回 CPU 总览；方向键或 `j` / `k` 选进程，`PgUp` / `PgDn` 翻页 |
| IRQ | `Tab` / `Shift-Tab` 切换硬中断/软中断，`c` 输入 CPU 过滤，`r` 软中断别名 |
| IO | `Tab` / `Shift-Tab` 切换设备/进程，`p` 分区，`o` 进程视图 |
| Network | `Tab` / `Shift-Tab` 循环切换接口/协议/softnet，`v` 虚拟接口，`p` 协议统计，`n` softnet，`s` softnet 排序 |
| MSR | `Tab` / `Shift-Tab` 总览/每核，`d` 每核详情 |
| VMM | `Tab` / `Shift-Tab` 进入/离开 VM 详情；详情中 `e` / `E` 切换 exit 数据源，`v` 切换滚动面板 |
| Process | `c` / `m` / `i` 按 CPU/内存/IO 排序 |
| Process detail | `Enter` / `→` 展开调用栈，`←` 折叠，`f` 打开文件，`s` / `S` 重置采样 |
| NUMA | `Tab`、`1` / `2` / `3` 切换视图 |
| cgroup | `Tab` / `Enter` 在列表和详情间切换，`s` / `S` 循环排序 |
| Topo | `t` / `T` 切换实时利用率 |
| Latency | 只有通用重绘、返回和退出键，没有私有 Tab 视图 |

各模块最新键集合以源码和该模块 `h` 帮助为准。

## Replay 专用键

| 按键 | 功能 |
|---|---|
| `Space` | 播放 / 暂停 |
| `+` / `-` | 加速 / 减速 |
| `t` / `T` | 前进 / 后退到当前活动模块有数据的相邻采集点，同时应用途中的其他模块记录 |
| `Home` / `End` | 跳到文件首 / 尾 |
| `b` | 输入跳转时间 |
| `]` / `[` | 跳到下一个 / 上一个事件标记 |
| `x` | 开关标记叠加 |

只有加载到标记时，提示栏才显示 `]`、`[`、`x`。标记定位到**第一条时间不早于标记的记录**，不是距离最近的记录。

Replay 与实时模式有两项重要差异：

- `Tab` / `Shift-Tab` 始终交给当前模块，只有数字键用于顶层模块切换。
- `q` / `Q` 在分发给模块之前直接退出；最外层未处理的 `Esc` 也可退出，但 `Backspace` 没有同样的全局退出语义。只有 `b` 时间输入在全局匹配前独占输入。

## 提示栏与帮助实现

底部提示栏由 runner 或 replay 循环统一绘制，只显示当前上下文真正可用的全局键。模块私有键放在 `h` 帮助中，不在底栏重复。帮助是非模态浮层，不应遮住全部数据。

任意一帧只能有一个 footer 绘制者。外层 shell 已为主模块预留并绘制底栏时，向模块传 `RenderCtx::HOST_OWNS_FOOTER`；shell 不画底栏时（例如 homepage 的 `BackgroundRunner`），传 `RenderCtx::VIEW_OWNS_FOOTER`，由当前顶层视图画一次。模块内嵌详情页、二级列表等子页面必须原样透传这个 context，只在 `paint_footer` 为真时绘制 footer，不能按“自己总是全屏”处理，否则就会出现两条 `h:Help q:Quit`。首页自定义的排序状态栏和输入框也遵守同一约定。

| 实现 | 位置 |
|---|---|
| 键注册和提示生成 | `src/framework/keymap.rs` |
| 实时分发 | `src/framework/app_runner.rs`、`framework/background.rs` |
| 回放分发 | `src/daemon/module/replay.rs` |
| 模块私有键 | `src/top/*/background.rs`、`src/daemon/module/process_collector.rs` |
