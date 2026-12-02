# NUMA 监控模块（`numa`）

[English](../en/numa.md)

`systop numa` 展示 NUMA 拓扑、节点内存、大页和内存分配计数；Processes 视图还显示进程页在节点间的分布。它用于发现节点内存压力和可能的跨节点分配，不直接测量内存带宽或 load/store 局部性。

## 数据源与频率

| 数据 | 来源 | 采集频率 |
|---|---|---|
| 拓扑 | `/sys/devices/system/node/nodeN/cpulist`、`distance` | 初始化时 |
| 节点内存 | `/sys/devices/system/node/nodeN/meminfo` | 每 tick |
| 分配计数 | `/sys/devices/system/node/nodeN/numastat` | 每 tick |
| 大页 | `/sys/devices/system/node/nodeN/hugepages/` | 每 tick |
| 进程页分布 | `/proc/<pid>/numa_maps` | 默认每 10 tick，仅 Processes 视图需要时 |
| 进程状态与 CPU 亲和性 | `/proc/<pid>/stat`、`status` | 随进程扫描 |

`numastat` 提供的是事件计数，不是字节数。界面中的 `hit/s`、`miss/s`、`Local/s`、`Other/s` 实际是相邻两次采集的计数差，**没有按采集间隔归一化**；只有 tick 为 1 秒时才等于每秒速率。

总体和节点的 `local%` 按分配计数计算：

```text
Δlocal_node / (Δlocal_node + Δother_node) × 100%
```

进程 `Local%` 则基于 `Cpus_allowed_list` 对应的节点集合，计算落在这些节点上的页数占比。两者都不能解释为实测内存访问命中率。

## 使用

```bash
systop numa
systop numa --numa-top-n 50
systop numa --numa-proc-interval 10
```

- `--numa-top-n` 默认 20，实际限制为 5–100。
- `--numa-proc-interval` 默认 10，实际限制为 1–3600 tick。
- 从总览页按 `u` 进入。进程 `numa_maps` 扫描需要遍历 VMA，开销明显高于节点计数；在不需要进程视图时不要开启扫描。

## 键位

| 按键 | 功能 |
|---|---|
| `Tab` / `1` / `2` / `3` | 切换 Overview、Hugepages、Processes |
| `↑` / `↓` / `k` / `j` | 选择进程 |
| `PgUp` / `PgDn` / `Home` / `End` | 翻页或跳首尾 |
| `h` / `H` | 帮助浮层 |
| `r` / `R` | 重绘，不触发额外采集 |
| `Esc` / `Backspace` | 返回总览 |
| `q` / `Q` | 独立运行时退出；从总览进入时返回总览 |

## 实现边界

- 未实现 uncore PMU；也不存在真正读取 `/proc/vmstat` 的带宽回退。
- `ModuleId::Numa = 9`，但当前 daemon 工厂没有 NUMA 采集分支，replay 也跳过 NUMA；不能把序列化辅助方法视为已支持后台录制。
- 节点级 Overview 和 Hugepages 不读取进程 `numa_maps`。性能取决于进程数和 VMA 数量，旧机器上的耗时数字不应外推为固定开销。
