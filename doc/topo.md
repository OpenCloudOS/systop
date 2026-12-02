# CPU 拓扑模块 (`topo`)

`systop topo` 以树形展示 CPU 硬件拓扑层级，并可叠加实时每-逻辑-CPU 利用率。纯 sysfs 采集，无需 root，可移植。

## 层级结构

自上而下：

```
Socket → NUMA → Die → CCX(L3) → Core → Thread(逻辑 CPU)
```

**任一层级若在本机上不细分其父层级，则自动折叠隐藏**（例如单 socket、`die_id` 全为 0、无 SMT），以保证跨平台可读、不产生冗余层。

## 数据源

| 层级 | 数据源 | 说明 |
|------|--------|------|
| Socket | `/sys/devices/system/cpu/cpuN/topology/physical_package_id` | 物理封装 |
| NUMA | `/sys/devices/system/node/nodeN/cpulist` | NUMA 节点（复用现有采集） |
| Die | `/sys/devices/system/cpu/cpuN/topology/die_id` | 多 die 封装才有意义；缺失/全 0 时折叠 |
| CCX | `/sys/devices/system/cpu/cpuN/cache/indexN/shared_cpu_list`（`level==3`） | **由 L3 缓存共享域推导** |
| Core | `/sys/devices/system/cpu/cpuN/topology/core_id` | 物理核 |
| Thread | `/sys/devices/system/cpu/cpuN/topology/thread_siblings_list` | SMT 线程 |
| cluster 注记 | `/sys/devices/system/cpu/cpuN/topology/cluster_id`（内核 5.16+） | 存在时标注在 CCX 标签 |

**缓存属性**：扫描 `cpuN/cache/index*/` 读取每级缓存的 `level` / `type`(Data/Instruction/Unified) / `size` / `shared_cpu_list`。

## CCX / CCD 的推导与诚实标注

sysfs **不提供** "CCX"/"CCD" 的直接标签（这是 AMD 概念），因此本模块采用推导策略：

- **CCX = L3 缓存共享域**：共享同一 L3 的逻辑 CPU 归为一个 CCX。这是纯 sysfs 下最可靠的依据（AMD Zen 上 1 个 CCX 恰好共享 1 块 L3）。
- **CCD ≈ Die**：纯 sysfs 无权威 CCD 标签。以 `die_id` 作为该层级；当内核暴露 `die_id` 时它近似对应 CCD。多数平台 `die_id` 全为 0，此时 Die 层折叠，CCX(L3) 成为 socket 内最有意义的分组。

## 缓存归属规则

一块缓存被挂到"其共享域恰好等于该节点 CPU 集合"的层级节点上：

- L1d/L1i/L2 的共享域 = 一个核的线程集合 → 挂到 **Core** 节点；
- L3 的共享域 = 一个 CCX 的 CPU 集合 → 挂到 **CCX** 节点；
- 若 L3 横跨整个 socket（CCX 层折叠），则其共享域等于 socket 的 CPU 集合 → 自动挂到 **Socket** 节点。

## 实时利用率叠加

模块内部持有一个 `CpuCollector`，每 tick 产出 `Vec<CpuUsage>`（复用 `top cpu` 的 `/proc/stat` delta 计算）。渲染时：

- 叶子（逻辑 CPU）显示自身 `total%`；
- 父节点（Core/CCX/Die/Socket）显示其所辖 CPU 的**平均** `total%`；
- 颜色采用统一的 `usage_color` 热力着色。

按 `t` 键可在「静态拓扑」与「实时利用率叠加」之间切换；静态模式下不做每-tick 采样。

## 交互

> **键位规范**：本模块的 `t`、`Home` / `End` 与 [keybindings.md](keybindings.md) 中 L1 的
> 时间导航键重叠（L1 优先）。本模块不参与回放，交互模式下仍生效；若将来接入回放需改键。

| 按键 | 功能 |
|------|------|
| `t` | 切换 静态 / 实时利用率叠加 |
| `↑` `↓` / `j` `k` | 滚动 |
| `PgUp` `PgDn` / `Home` `End` | 翻页 / 跳首尾 |
| `h` | 帮助浮层 |
| `Esc` / `Backspace` | 返回首页 |
| `q` | 退出 |

首页按 `t` 可直接进入本视图。

## 采集与性能

- **静态拓扑仅在模块创建时读取一次**（sysfs 遍历 O(cpu × cache_index)），后续 tick 只跑已优化的 `CpuCollector`，不重复遍历 sysfs。
- 所有 sysfs 字段读取失败均降级（`unwrap_or`），不 panic，保证在字段缺失 / 旧内核 / 非 x86 上仍能渲染可得到的层级。

## 兼容性

- **架构**：纯 sysfs，跨架构可用；CCX(L3) 推导在有 L3 缓存拓扑的平台生效。
- **内核**：`cluster_id` 需 5.16+（缺失仅影响 CCX 标签注记，不影响分组）；`die_id` 视平台而定，缺失即折叠。
