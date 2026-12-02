# NUMA 监控模块设计文档

**状态**: ✅ 已实现并验证（2026-03-05）

## 概述

实现类似 Intel numatop 的 NUMA 感知监控能力，集成到 systop 统一框架中。
支持展示进程 NUMA 内存分布、节点间本地/远端访问统计、每节点大页使用情况。

## 架构

```
┌─────────────────────────────────────────────────────────────┐
│                    NumaModule                                 │
│              (MonitorModule trait)                            │
│                                                              │
│  ┌──────────────────────┐  ┌──────────────────────────────┐ │
│  │   NumaCollector       │  │   NumaView                   │ │
│  │                       │  │                              │ │
│  │ • topology (once)     │  │ • Overview (Tab 1)           │ │
│  │ • node_mem (per-tick) │  │   - topology info            │ │
│  │ • numastat (per-tick) │  │   - node memory table        │ │
│  │ • hugepages (per-tick)│  │   - NUMA access stats        │ │
│  │ • proc_numa (every    │  │ • Hugepages (Tab 2)          │ │
│  │   3 ticks)            │  │   - per-node per-size table  │ │
│  │ • rates (delta calc)  │  │ • Processes (Tab 3)          │ │
│  │ • summary             │  │   - top-N by RSS             │ │
│  └──────────────────────┘  │   - per-node page dist       │ │
│                             │   - local ratio              │ │
│                             └──────────────────────────────┘ │
└─────────────────────────────────────────────────────────────┘
```

## 数据源

| 数据 | 来源 | 采集频率 |
|------|------|----------|
| 拓扑 | `/sys/devices/system/node/nodeN/cpulist` + `distance` | 启动时一次 |
| 节点内存 | `/sys/devices/system/node/nodeN/meminfo` | 每 tick |
| NUMA 统计 | `/sys/devices/system/node/nodeN/numastat` | 每 tick |
| 大页 | `/sys/devices/system/node/nodeN/hugepages/` | 每 tick |
| 进程 NUMA 分布 | `/proc/{pid}/numa_maps` | 每 3 ticks |
| 进程 RSS | `/proc/{pid}/stat` | 每 3 ticks |
| CPU 亲和性 | `/proc/{pid}/status` (Cpus_allowed_list) | 每 3 ticks |

## 带宽估算

采用两层 fallback：
1. **Layer 1: numastat delta** — 通过 `hit/miss/local/other` 变化率估算访问模式
2. **Layer 2: /proc/vmstat** — `numa_hit/miss/local/other` 全局统计

> 注：未实现 uncore PMU (Layer 0)，因为事件编码因 CPU 型号差异大，且需要 root 权限。
> 当前 numastat delta 方案已能有效识别 NUMA 访问模式。

## CLI

```bash
# 独立运行 NUMA 监控
systop numa
systop numa --numa-top-n 50

# 从 Homepage 跳转
# 按 'u' 键进入 NUMA 模块
```

## 键盘交互

> **键位规范**：`Tab` 是本模块私有键（L4）——全局 tab 切换只绑定 `1-9`，Tab 键归各模块
> 自由使用，见 [keybindings.md](keybindings.md)。`1` `2` `3` 则与 L2 的 `1-9` 重叠，按裁决
> 规则 L2 优先：从 homepage 进入的单模块场景下仍生效。

| 按键 | 功能 |
|------|------|
| Tab | 切换视图 (Overview → Hugepages → Processes) |
| 1/2/3 | 直接切换到对应视图 |
| ↑/↓/k/j | 在进程视图中选择进程 |
| PgUp/PgDn | 翻页 |
| Home/End | 跳转到首/末 |
| Esc/Backspace | 返回 Homepage |
| r | 强制刷新 |
| q | 退出 |

## Homepage 集成

Homepage 中新增 `[U]MA` 面板（1 行），显示：
- 节点数
- 总体 local 访问比例
- hit/s 和 miss/s 速率
- 多节点时显示 per-node 内存使用率

## Daemon 模式

- `ModuleId::Numa = 8`
- 支持 snapshot/restore (bincode 序列化)
- 序列化内容：topology + node_mem + node_rates + node_hugepages + proc_numa + summary + bw_source

## 性能

| 场景 | 耗时 |
|------|------|
| 仅节点数据（meminfo + numastat + hugepages） | ~200µs |
| 含 proc numa_maps (top-20 进程) | ~39ms |
| Median（3 tick 周期，2/3 不读 numa_maps） | ~200µs |

proc numa_maps 开销较高（内核需遍历进程全部 VMA），因此降频到每 3 ticks 采集一次。
