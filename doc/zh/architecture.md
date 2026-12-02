# 总体架构

[English](../en/architecture.md)

`systop` 由四部分组成：CLI 分发、终端模块框架、数据采集，以及可选的后台录制与分析。普通 Linux 主机可直接使用实时监控；KVM、PMU、eBPF 和 timeline 是按需启用的能力。

```text
CLI (clap)
  ├─ live TUI: home / cpu / mem / irq / net / io / vmm / msr / numa / topo / cgroup / lat
  ├─ one-shot snapshot
  ├─ replay of an existing .dat recording
  └─ daemon
       ├─ module scheduler → recorder worker → compressed .dat files
       ├─ PMU readers → per-NUMA .pmu state → perf.data / flame graph tools
       ├─ trigger-monitor thread → trigger.log
       └─ optional taskstate writer → timeline-*.taskstate
```

## 模块接口

实时监控模块实现 `MonitorModule: Send`。框架负责终端生命周期、事件循环、后台采集和绘制，模块负责数据来源、视图和私有键位。

```rust
pub trait MonitorModule: Send {
    fn name(&self) -> &str;
    fn collect(&mut self) -> anyhow::Result<()>;
    fn render(&self, frame: &mut ratatui::Frame, area: ratatui::layout::Rect);
    fn handle_key(&mut self, key: crossterm::event::KeyEvent) -> ModuleAction;
    fn snapshot(&self) -> Option<Vec<u8>> { None }
    fn restore(&mut self, _data: &[u8]) -> anyhow::Result<()> { Ok(()) }
    fn collect_cooperative(
        &mut self,
        yield_fn: &mut dyn FnMut(),
    ) -> anyhow::Result<()> {
        self.collect()
    }
}
```

`ModuleAction` 除 `None`、`Quit`、`Redraw`、`SwitchTab` 外，还包括 `LaunchModule` 和 `BackToHome`，用于总览页与子模块之间导航。实时 runner 在模块未处理 `q` / `Q` 时才退出，以免文本输入框中的字母被当成全局快捷键。

## 采集与录制边界

- **实时总览进程后端：** 自动选择 `task_iter`（Linux 5.8+）或 procfs。
- **daemon Process 后端：** 与实时总览共用实际后端选择：`task_iter > procfs`。
- **录制格式：** 默认 `compress = true`，写 v2 LZ4 块；`compress = false` 才使用 v1 裸记录。后台 recorder worker 负责压缩、块写出、轮转和停止时刷盘。
- **回放：** 从 `.dat` 反序列化并复用支持的模块视图。并非所有实时模块都可录制或回放，见[回放说明](daemon/replay.md)。
- **PMU：** 独立于模块 scheduler，按 NUMA 管理 ring、有界冷路径队列和内嵌字典；不把 `perf.data` 转换或符号解析放在采集热路径。
- **Trigger：** 独立 `trigger-monitor` 线程监听 eBPF ring、停止 eventfd 和定时器，不走模块采集循环。

## 代码结构

```text
src/
├── main.rs             CLI 入口与子命令分发
├── cli.rs              clap 参数定义
├── framework/          事件循环、runner、键位表和通用 widget
├── collector/          /proc、/sys、perf、进程后端与 PSI
├── top/                交互模块：home、cpu、mem、vmm、irq、net、io、numa、msr、topo、cg、lat
├── snapshot/           一次性 text / JSON 快照
└── daemon/
    ├── module/         模块调度、录制、轮转与回放
    ├── pmu/            PMU 采样、perf.data 转换和火焰图
    ├── trigger/        eBPF 事件驱动告警
    └── timeline/       taskstate 录制与调度时间线查询
bpf/                    eBPF 源码与随仓库提交的对象文件
doc/
├── zh/                 中文文档
├── en/                 英文文档
└── assets/             双语共用图片和录屏
```

## 录制关键文件

| 文件 | 职责 |
|---|---|
| `src/daemon/module/recorder.rs` | 文件头、记录封装和压缩格式分派 |
| `src/daemon/module/pipeline.rs` | 有界队列与后台 recorder worker |
| `src/daemon/module/block.rs` | v2 块格式与 LZ4 编解码 |
| `src/daemon/module/storage.rs` | 文件轮转与过期清理 |
| `src/daemon/module/player.rs` | 块索引、惰性解压和时间定位 |

## 主要依赖

| 依赖 | 用途 |
|---|---|
| `ratatui` / `crossterm` | 终端界面 |
| `clap` | CLI 解析 |
| `bincode` / `serde` / `toml` | 录制序列化与配置 |
| `lz4_flex` | 录制压缩 |
| `libc` / `perf-event-open-sys` | 系统调用与 perf_event |
| `aya` / `aya-obj` / `object`（可选） | eBPF 加载与对象解析 |
| `blazesym`（可选） | 用户态 DWARF 栈展开 |

具体 feature、MSRV 和版本以 `Cargo.toml` 为准。采集开销测量见[使用指南](usage.md#部署开发与开销测量)，格式细节见[录制格式](data_format.md)。
