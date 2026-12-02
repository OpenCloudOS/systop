# 总体架构

```
┌────────────────────────────────────────────────────────────────┐
│                         CLI Layer (clap)                       │
│   systop cpu | mem | vmm | irq | net | io | msr | numa | daemon│
└──────────────────────────┬─────────────────────────────────────┘
                           │
┌──────────────────────────▼─────────────────────────────────────┐
│                     App Framework Layer                         │
│  ┌─────────────┐  ┌──────────────┐  ┌───────────────────────┐ │
│  │  EventLoop   │  │  AppRunner   │  │  TabManager           │ │
│  │  (epoll +    │  │  (统一的模块  │  │  (Tab 切换 + 全局    │ │
│  │   timerfd)   │  │   生命周期)  │  │   键绑定管理)         │ │
│  └─────────────┘  └──────────────┘  └───────────────────────┘ │
└──────────────────────────┬─────────────────────────────────────┘
                           │
┌──────────────────────────▼─────────────────────────────────────┐
│                    Module Trait Interface                       │
│                                                                │
│  trait MonitorModule {                                          │
│      fn name() -> &str;                                        │
│      fn collect(&mut self) -> Result<()>;   // data collection │
│      fn render(&self, frame: &mut Frame, area: Rect);          │
│      fn handle_key(&mut self, key: KeyCode) -> Action;         │
│      fn serialize(&self) -> Vec<u8>;        // for daemon mode │
│  }                                                             │
└──────────────────────────┬─────────────────────────────────────┘
                           │
┌──────────────────────────▼─────────────────────────────────────┐
│                   Data Collection Layer                         │
│  ┌──────────────┐  ┌───────────────┐  ┌─────────────────────┐ │
│  │ ZeroCopyReader│  │  MmapReader   │  │  SyscallCollector   │ │
│  │ (栈缓冲区读取)│  │  (mmap 大文件)│  │  (MSR/perf_event)   │ │
│  └──────────────┘  └───────────────┘  └─────────────────────┘ │
│  ┌──────────────┐  ┌───────────────┐  ┌─────────────────────┐ │
│  │ ProcFsReader │  │  SysFsReader  │  │  DebugFsReader      │ │
│  │ (/proc 解析) │  │  (/sys 解析)  │  │  (/sys/kernel/debug)│ │
│  └──────────────┘  └───────────────┘  └─────────────────────┘ │
│  ┌─────────────────────────────────────────────────────────┐   │
│  │ ProcessBackend (三层 Fallback 进程采集)                 │   │
│  │  eBPF (事件驱动) > taskstats (netlink) > /proc 直读     │   │
│  │  + /proc/{pid}/stat 最小化补充 (RSS/VIRT/state)         │   │
│  └─────────────────────────────────────────────────────────┘   │
└──────────────────────────┬─────────────────────────────────────┘
                           │
┌──────────────────────────▼─────────────────────────────────────┐
│                   Daemon / Storage Layer                        │
│  ┌──────────────┐  ┌───────────────┐  ┌─────────────────────┐ │
│  │ DataRecorder │  │  DataPlayer   │  │  RotatingStorage    │ │
│  │ (数据序列化  │  │  (历史回放    │  │  (文件滚动 +        │ │
│  │  + 压缩写入) │  │   + 时间跳转) │  │   空间管理)         │ │
│  └──────────────┘  └───────────────┘  └─────────────────────┘ │
└────────────────────────────────────────────────────────────────┘
```

## 统一模块接口设计

```rust
/// All monitoring modules implement this trait
pub trait MonitorModule {
    /// Module display name
    fn name(&self) -> &str;

    /// Collect latest data from system
    fn collect(&mut self) -> anyhow::Result<()>;

    /// Render UI into given area
    fn render(&self, frame: &mut ratatui::Frame, area: ratatui::layout::Rect);

    /// Handle keyboard input, return action
    fn handle_key(&mut self, key: crossterm::event::KeyCode) -> ModuleAction;

    /// Serialize current snapshot for daemon recording
    fn snapshot(&self) -> Option<Vec<u8>> { None }

    /// Restore from snapshot for playback
    fn restore(&mut self, _data: &[u8]) -> anyhow::Result<()> { Ok(()) }
}

pub enum ModuleAction {
    None,
    Quit,
    Redraw,
    SwitchTab(usize),
}
```

## 统一 AppRunner 框架

```rust
/// Unified application runner
pub struct AppRunner {
    modules: Vec<Box<dyn MonitorModule>>,
    active_tab: usize,
    event_loop: EventLoop,
    recorder: Option<DataRecorder>,  // daemon mode
}
```

每个子命令（cpu/mem/vmm 等）启动时注册对应的 Module，AppRunner 统一管理事件循环、渲染调度、键盘分发。

---

## 代码结构

```
src/
├── main.rs            CLI 入口与子命令分发
├── framework/         通用框架：事件循环、AppRunner、键位表、通用 widget
├── collector/         采集层：/proc、/sys、MSR、零拷贝读取、进程后端
├── top/               交互式监控模块（每个子目录一个模块）
│   ├── home/          总览页
│   └── cpu/ mem/ vmm/ irq/ net/ io/ numa/ msr/ topo/ cg/ lat/
│                      每个模块由 collector（采集）+ view（渲染）组成
├── snapshot/          一次性快照导出（text / JSON）
└── daemon/            后台采集与回放
    ├── module/        模块采集子系统
    ├── pmu/           PMU 采样与 perf.data 导出
    └── trigger/       eBPF 事件驱动告警
bpf/                   eBPF 程序源码与编译产物
doc/                   设计文档
```

录制链路的关键文件（后台录制、压缩与回放都集中在这里）：

| 文件 | 职责 |
|---|---|
| `daemon/module/recorder.rs` | 记录器：文件头、记录封装、压缩开关分派 |
| `daemon/module/pipeline.rs` | 后台压缩落盘线程 + 有界队列（满时丢弃最旧并计数） |
| `daemon/module/block.rs` | 块格式与 lz4 编解码 |
| `daemon/module/storage.rs` | 文件轮转与过期清理 |
| `daemon/module/player.rs` | 回放：块索引构建与惰性解压 |

## 依赖

主要运行时依赖（完整列表见 `Cargo.toml`）：

| 依赖 | 用途 |
|---|---|
| `ratatui` / `crossterm` | 终端界面 |
| `clap` | 命令行解析 |
| `bincode` / `serde` / `toml` | 录制序列化与配置解析 |
| `lz4_flex` | 录制数据压缩（纯 Rust，无 C 依赖） |
| `memchr` | 快速字节扫描 |
| `libc` | 系统调用 |
| `aya` / `aya-obj` / `object`（可选） | eBPF 程序加载 |
| `perf-event-open-sys` | PMU 采样 |
