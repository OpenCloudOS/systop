# CPU 拓扑模块（`topo`）

[English](../en/topo.md)

`systop topo` 用树形展示 CPU 硬件拓扑，并默认叠加实时逻辑 CPU 利用率。数据来自 sysfs 和 `/proc/stat`，查看不需要 root。

## 层级与折叠

```text
Socket → NUMA → Die → CCX (L3) → Core → Thread (logical CPU)
```

Socket 始终保留。更深的层级只有在对当前分组提供额外信息时才显示；例如 `die_id` 全为 0 或没有 SMT 时，相应层级折叠。

| 层级 | 数据源 | 说明 |
|---|---|---|
| Socket | `cpuN/topology/physical_package_id` | 物理封装 |
| NUMA | `/sys/devices/system/node/nodeN/cpulist` | NUMA 节点 |
| Die | `cpuN/topology/die_id` | 平台未提供有效区分时折叠 |
| CCX | `cpuN/cache/indexN/shared_cpu_list`，`level == 3` | 由 L3 共享域推导 |
| Core | `cpuN/topology/core_id` | 物理核 |
| Thread | `cpuN/topology/thread_siblings_list` | SMT 线程 |
| cluster 注记 | `cpuN/topology/cluster_id` | Linux 5.16+，缺失只影响标签 |

上述 `cpuN/topology` 路径均位于 `/sys/devices/system/cpu/` 下。

## CCX、CCD 与缓存归属

sysfs 不直接提供 AMD 的 CCX/CCD 名称，因此：

- **CCX = L3 缓存共享域**，不是内核提供的权威 CCX 标识。
- **CCD 近似用 Die 表示**，但 `die_id` 是否对应物理 CCD 取决于平台；不要据此做跨平台拓扑断言。
- L1d/L1i/L2 通常挂在共享域对应的 Core 上，L3 挂在 CCX 上；若 L3 覆盖整个 Socket，则挂到 Socket。

缓存信息从 `cpuN/cache/index*/` 读取 `level`、`type`、`size` 和 `shared_cpu_list`。

## 实时利用率与键位

模块复用 CPU collector 的 `/proc/stat` 差值计算。叶子显示逻辑 CPU 的 `total%`，父节点显示所辖 CPU 的平均值。实时叠加默认开启；静态模式不做每 tick 的 CPU 采样。

| 按键 | 功能 |
|---|---|
| `t` / `T` | 切换静态拓扑与实时利用率 |
| `↑` / `↓` / `k` / `j` | 滚动 |
| `PgUp` / `PgDn` / `Home` / `End` | 翻页或跳首尾 |
| `h` / `H` | 帮助浮层 |
| `r` / `R` | 重绘，不触发额外采集 |
| `Esc` / `Backspace` | 返回总览 |
| `q` / `Q` | 独立运行时退出；从总览进入时返回总览 |

总览页按 `t` / `T` 可直接进入本模块。

## 开销与边界

静态拓扑在初始化时读取；开启实时叠加后，后续 tick 只更新 CPU 利用率。可选 sysfs 字段缺失时尽量省略对应标签，但基础 CPU 拓扑读取失败可能中止构造，不能承诺所有错误都无损降级。本模块不参与 daemon 录制或 replay。
