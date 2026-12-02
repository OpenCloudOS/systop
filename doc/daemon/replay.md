# 历史回放（TUI Replay）

> **设计目标**：`systop replay` 进入与实时监控完全一致的 TUI 界面，用户可以像使用 atop
> 回放历史数据一样，通过按键逐 tick 浏览历史快照。每个 tick 的数据通过各模块的
> `restore()` 接口反序列化后，复用 `MonitorModule::render()` 渲染到 TUI 中。

## (a) 核心设计：复用 AppRunner + MonitorModule

回放模式复用现有的 `AppRunner` 框架和各模块的 `render()` 实现，唯一区别是数据来源：
实时模式调用 `collect()` 从 `/proc` 等数据源采集，回放模式调用 `restore()` 从文件中加载快照。

```
┌──────────────────────────────────────────────────┐
│                  TUI Replay 模式                 │
│                                                  │
│  DataPlayer (读取 .dat 文件)                     │
│       │                                          │
│       │  next_tick_records() / prev_tick()        │
│       ▼                                          │
│  ┌──────────────────────────────────┐            │
│  │ 按 module_id 分发 record.data    │            │
│  │   → CpuModule.restore(data)      │            │
│  │   → MemModule.restore(data)      │            │
│  │   → IrqModule.restore(data)      │            │
│  │   → NetModule.restore(data)      │            │
│  │   → IoModule.restore(data)       │            │
│  │   → VmmModule.restore(data)      │            │
│  │   → MsrModule.restore(data)      │            │
│  └──────────────────────────────────┘            │
│       │                                          │
│       ▼                                          │
│  AppRunner.draw()  ← 复用 MonitorModule.render() │
│  (TUI 渲染，与实时模式完全一致)                  │
│                                                  │
│  ┌──────────────────────────────────┐            │
│  │ 底部状态栏 (回放专用)            │            │
│  │  [2024-01-15 10:05:23] tick 305  │            │
│  │  ◀ T | t ▶  ⏸ Space  1x +/-     │            │
│  │  ████████░░░░░░░ 35%             │            │
│  └──────────────────────────────────┘            │
└──────────────────────────────────────────────────┘
```

## (b) 回放事件循环

回放模式使用独立的事件循环，替代实时模式的定时 `Tick` 事件：

- **手动模式（默认）**：启动后停在第一个 tick，用户按 `t`/`T` 手动前进/后退
- **自动播放模式**：按空格切换，按照采集间隔 ÷ 播放速度自动前进

```rust
/// Replay-specific event loop
pub fn run_replay_tui(
    file_path: &Path,
    from: Option<&str>,
    to: Option<&str>,
) -> Result<()> {
    let mut player = DataPlayer::open(file_path)?;
    
    if let Some(from_str) = from {
        if let Ok(ts) = parse_timestamp(from_str) {
            player.seek_to_time(ts)?;
        }
    }
    
    // Create modules for all recorded module types
    let module_mask = player.header.module_mask;
    let mut modules: Vec<Box<dyn MonitorModule>> = create_modules_from_mask(module_mask);
    
    // Load the first tick
    if let Some(records) = player.next_tick_records()? {
        apply_records_to_modules(&records, &mut modules)?;
    }
    
    // Setup TUI (same as AppRunner)
    let mut terminal = setup_terminal()?;
    let mut auto_play = false;
    
    loop {
        // Draw current state (modules render via their render() method)
        draw_replay_frame(&mut terminal, &modules, &player, auto_play)?;
        
        // Wait for key event (with timeout if auto-playing)
        let timeout = if auto_play {
            let interval = player.header.tick as f64;
            Duration::from_millis((interval / player.speed.multiplier()) as u64)
        } else {
            Duration::from_secs(60) // Manual mode: wait indefinitely for keypress
        };
        
        if crossterm::event::poll(timeout)? {
            match crossterm::event::read()? {
                Event::Key(key) => match key.code {
                    // ===== Replay navigation (atop-style) =====
                    KeyCode::Char('t') => {
                        // Next tick (same as atop 't')
                        if let Some(records) = player.next_tick_records()? {
                            apply_records_to_modules(&records, &mut modules)?;
                        }
                    }
                    KeyCode::Char('T') => {
                        // Previous tick (same as atop 'T')
                        player.skip_backward(1);
                        if let Some(records) = player.next_tick_records()? {
                            apply_records_to_modules(&records, &mut modules)?;
                        }
                    }
                    KeyCode::Char(' ') => {
                        // Toggle auto-play / pause
                        auto_play = !auto_play;
                    }
                    KeyCode::Char('+') | KeyCode::Char('=') => {
                        player.speed_up();
                    }
                    KeyCode::Char('-') => {
                        player.slow_down();
                    }
                    KeyCode::Home => {
                        player.seek_to_time(player.start_time)?;
                        if let Some(records) = player.next_tick_records()? {
                            apply_records_to_modules(&records, &mut modules)?;
                        }
                    }
                    KeyCode::End => {
                        player.seek_to_time(player.end_time)?;
                        if let Some(records) = player.next_tick_records()? {
                            apply_records_to_modules(&records, &mut modules)?;
                        }
                    }
                    // ===== Module switching (same as live mode) =====
                    KeyCode::Char('q') | KeyCode::Esc => break,
                    // Tab/1-9 for module switching delegated to modules
                    _ => {
                        // Delegate to active module's handle_key()
                    }
                },
                Event::Resize(_, _) => { /* redraw */ }
                _ => {}
            }
        } else if auto_play {
            // Auto-play timeout: advance to next tick
            if let Some(records) = player.next_tick_records()? {
                apply_records_to_modules(&records, &mut modules)?;
            } else {
                auto_play = false; // Reached end
            }
        }
    }
    
    restore_terminal(&mut terminal)?;
    Ok(())
}

/// Apply a tick's records to the corresponding modules via restore()
fn apply_records_to_modules(
    records: &[PlaybackRecord],
    modules: &mut [Box<dyn MonitorModule>],
) -> Result<()> {
    for record in records {
        // Find the module matching record.module_id and call restore()
        if let Some(module) = find_module_by_id(modules, record.module_id) {
            module.restore(&record.data)?;
        }
    }
    Ok(())
}
```

## (c) 回放 TUI 布局

回放模式的 TUI 布局与实时模式几乎相同，区别在于底部增加回放状态栏：

```
┌─────────────────────────────────────────────────────────────┐
│ Tab Bar:  [ CPU | Mem | IRQ | Net | IO | VMM | MSR ]       │
├─────────────────────────────────────────────────────────────┤
│                                                             │
│                模块内容区域（与实时模式完全一致）           │
│                MonitorModule::render() 输出                 │
│                                                             │
│                                                             │
├─────────────────────────────────────────────────────────────┤
│ ▶ 2024-01-15 10:05:23  tick 305/1200  1x  ██████░░░░ 25%   │
│ Space:Play/Pause +/-:Speed t/T:Tick Home/End:Start/End ... │
└─────────────────────────────────────────────────────────────┘
```

**底部状态栏字段说明**：

| 字段 | 说明 |
|------|------|
| ▶ / ⏸ | 播放/暂停状态指示 |
| 时间戳 | 当前 tick 的采集时间 |
| tick N/M | 当前 tick 编号 / 总 tick 数 |
| 1x / 2x / 4x / 0.5x | 当前播放速度 |
| 进度条 + 百分比 | 回放进度可视化 |
| 快捷键提示 | 按层渲染（时间导航 → tab → 当前模块键），由 `framework::keymap` 统一生成；宽度不足时截断并以 `?:All` 提示 |

## (d) 快捷键一览

> **权威来源**：所有键位以 [keybindings.md](../keybindings.md) 为准。下表列出回放场景的键位；模块内部键见该规范 §2 的 L3 / L4。

**时间导航（L1，任何视图下都有效）**：

| 按键 | 功能 | 说明 |
|------|------|------|
| `t` | 下一个 tick | 与 atop 回放行为一致 |
| `T` | 上一个 tick | 与 atop 回放行为一致 |
| `Space` | 暂停/继续自动播放 | 默认为手动模式（暂停状态）|
| `+` / `=` | 加速播放 | 0.5x → 1x → 2x → 4x |
| `-` | 减速播放 | 4x → 2x → 1x → 0.5x |
| `b` | 跳转到指定时间 | 弹出输入框，输入 HH:MM:SS 或 YYYY-MM-DD HH:MM:SS |
| `Home` | 跳转到开头 | 回到第一个 tick |
| `End` | 跳转到结尾 | 跳到最后一个 tick |
| `]` | 跳到下一个事件标记帧 | 见 [snapshot.md](../snapshot.md) §B 回放事件标记 |
| `[` | 跳到上一个事件标记帧 | 见 [snapshot.md](../snapshot.md) §B 回放事件标记 |
| `x` | 切换标记叠加显示开/关 | trigger.log / snapshot / 外部标记 |

> 标记叠加开关原为 `m`，现让位给模块（`m` = CPU 显示模式 / process 按内存排序）。
>
> **这三个键只在文件里确实有标记时才出现在提示栏**。标记来自 `trigger.log`（eBPF 告警日志）
> 与 `snapshots/` 目录，而 `[trigger]` 默认关闭，所以多数文件没有标记——此时 `]`/`[` 无处可跳、
> `x` 切换的是空集合，提示栏会省略它们，避免给出无效按键。启用 trigger 后它们会自动出现。

**Tab 导航与退出**：

| 按键 | 功能 |
|------|------|
| `1-9` | 直接跳到第 N 个模块标签页 |
| `q` / `Ctrl-C` | 退出回放 |
| `Esc` | 逐层退出：先关帮助、再退详情，到最外层列表才退出回放 |

> 切 tab 只绑定数字键；`Tab` / `Shift-Tab` 不归全局，由各模块自行使用。

**模块内部键（L3，各模块统一）**：

| 按键 | 功能 |
|------|------|
| `↑`/`k` `↓`/`j` | 移动选中 / 滚动 |
| `PageUp` / `PageDown` | 翻页 |
| `g` / `G` | 滚到顶 / 底（`Home`/`End` 已归时间导航）|
| `Enter` | 进入详情 |
| `s` | 切换排序字段 |
| `h` / `?` | 显示 / 隐藏帮助 |

> 上表是**名义通用**的 L3：各模块只实现自己用得到的部分（CPU / Memory / process 没有
> 详情页，就没有 `Enter` 与 `Esc`；Memory / VMM 没有可排序字段，就没有 `s`；process 没有
> 帮助浮层，就没有 `h`）。每个模块的帮助浮层只列出它真实支持的键。

> 时间导航键在**任何视图**下都可用（含详情页与帮助层）；只有输入框（`b` 时间跳转、IRQ 的 `c` CPU 过滤）独占键盘。

## (e) 关键实现要点

1. **模块复用**：回放模式创建与录制时相同的 `MonitorModule` 实例集合，通过 `restore()` 填充数据后调用 `render()` 渲染。模块无需感知自己处于回放还是实时模式。

2. **tick 索引**：`DataPlayer` 在打开文件时构建完整的 tick 索引（`Vec<IndexEntry>`），支持 O(1) 前进和 O(log n) 时间跳转。向前跳转通过 `skip_backward()` 回退索引位置后重新读取实现。

3. **仅展示已录制模块**：Tab 栏只显示 `module_mask` 中启用的模块。如果 daemon 只录制了 cpu + mem，回放时只显示这两个标签页。

4. **默认手动模式**：与 atop 一致，启动后停在第一个 tick，等待用户按 `t` 前进。用户可以按空格切换为自动播放。

5. **时间范围过滤**：`--from` / `--to` 参数限制回放的时间窗口，`DataPlayer` 通过 `seek_to_time()` 定位起始位置。

6. **事件标记叠加**（详见 [snapshot.md](../snapshot.md) §B）：回放时可加载 trigger.log /
   snapshots 目录 / 外部标记文件，把告警时间点二分对齐到最近 tick，叠加到进度条上，
   并支持 `]`/`[` 在告警帧之间跳转。未提供标记来源时行为与现状完全一致（无标记点）。
