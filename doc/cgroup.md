# cgroup / 容器监控模块 (`cg`)

> **设计动机**：在 K8s / 虚拟化混部环境中，最高频的一类现网问题是"某个容器把宿主机资源
> 吃满了（noisy neighbor）"或"我的容器 CPU 没满却很慢（被 cgroup throttle 了）"。
> systop 现有的进程列表能看到单个进程，却**看不到把进程归并到容器/cgroup 后的资源账本**，
> 也看不到 cgroup 的 throttle / OOM / PSI 等关键控制平面信号。
>
> `cg` 模块把 **cgroup（及其对应的容器）当作一等公民**，提供按容器聚合的 CPU/MEM/IO/网络
> 视图，并暴露 `cpu.stat` 的 throttle 计数、`memory.events` 的 OOM/high 计数、per-cgroup PSI
> 等定位混部问题的核心指标。对标 `ctop` / `cadvisor` 的能力，但集成在 systop 统一框架内。

## 1. 设计目标

| 目标 | 说明 |
|------|------|
| cgroup v2 优先 | 自动探测统一层级（`/sys/fs/cgroup` 为 `cgroup2` 挂载），v1 作为回退 |
| 容器识别 | 从 cgroup 路径解析 docker / containerd / CRI-O / podman / systemd / k8s pod & container id |
| throttle 定位 | 暴露 `cpu.stat` 的 `nr_throttled` / `throttled_usec`，直接回答"是否被限流" |
| 内存压力 | `memory.current` / `memory.max` / `memory.events`(oom/oom_kill/high/max) |
| per-cgroup PSI | `cpu.pressure` / `memory.pressure` / `io.pressure`（复用 [modules.md](modules.md) 的 PSI 解析） |
| 进程归并 | 复用 `ProcessCollector`，按 cgroup 聚合 CPU/MEM/IO，定位"谁在吃资源" |
| 低开销 | 层级缓存 + 仅遍历"有进程驻留"的 cgroup + top-N 限制 |

## 2. cgroup 版本探测与抽象

```rust
pub enum CgroupMode {
    V2,            // unified hierarchy: /sys/fs/cgroup is cgroup2
    V1,            // legacy: per-controller mounts under /sys/fs/cgroup/{cpu,memory,...}
    Hybrid,        // v2 unified + some v1 controllers (systemd hybrid)
    Unavailable,
}
```

- **探测方式**：读取 `/proc/mounts`（或 `statfs("/sys/fs/cgroup")` 的 `f_type` 是否为
  `CGROUP2_SUPER_MAGIC = 0x63677270`）。
- **统一字段抽象**：v1/v2 字段名不同，采集层用统一的 `CgroupStat` 结构，由 v2/v1 两个
  backend 各自填充，view 层不感知版本差异（与 ProcessBackend 的 fallback 思路一致）。

| 统一字段 | cgroup v2 来源 | cgroup v1 来源 |
|----------|----------------|----------------|
| `cpu_usage_usec` | `cpu.stat` usage_usec | `cpuacct.usage` (ns→us) |
| `nr_throttled` | `cpu.stat` nr_throttled | `cpu.stat` nr_throttled |
| `throttled_usec` | `cpu.stat` throttled_usec | `cpu.stat` throttled_time (ns→us) |
| `nr_periods` | `cpu.stat` nr_periods | `cpu.stat` nr_periods |
| `cpu_max` (quota/period) | `cpu.max` ("max 100000" 或 "50000 100000") | `cpu.cfs_quota_us` + `cpu.cfs_period_us` |
| `mem_current` | `memory.current` | `memory.usage_in_bytes` |
| `mem_max` | `memory.max` | `memory.limit_in_bytes` |
| `mem_oom_kill` | `memory.events` oom_kill | `memory.oom_control` oom_kill |
| `mem_events_high` | `memory.events` high | （v1 无 high 概念，置 0） |
| `io_rbytes / io_wbytes` | `io.stat` rbytes/wbytes (per-device) | `blkio.throttle.io_service_bytes` |
| `pids_current / pids_max` | `pids.current` / `pids.max` | `pids.current` / `pids.max` |
| `cpuset_cpus` | `cpuset.cpus.effective` | `cpuset.effective_cpus` |
| `psi_*` | `cpu/memory/io.pressure` | （v1 不支持 per-cgroup PSI，置 unavailable） |

## 3. 容器识别

cgroup 路径里编码了容器运行时信息，启动时编译一组正则在路径上提取：

| 运行时 | cgroup 路径样例 | 提取 |
|--------|-----------------|------|
| Docker | `/system.slice/docker-<64hex>.scope` 或 `/docker/<64hex>` | runtime=docker, container_id=前 12 位 |
| containerd / CRI | `/kubepods.slice/.../cri-containerd-<64hex>.scope` | runtime=containerd, container_id |
| CRI-O | `/kubepods.slice/.../crio-<64hex>.scope` | runtime=crio |
| K8s pod | `/kubepods.slice/kubepods-besteffort-pod<uuid>.slice/...` | pod_uid, qos_class(guaranteed/burstable/besteffort) |
| systemd 服务 | `/system.slice/<name>.service` | runtime=systemd, unit=name |
| podman | `/machine.slice/libpod-<id>.scope` | runtime=podman |

```rust
pub struct ContainerInfo {
    pub runtime: ContainerRuntime,   // Docker / Containerd / CriO / Podman / Systemd / Raw
    pub container_id: Option<String>,  // short id (12 hex)
    pub pod_uid: Option<String>,       // k8s pod uid
    pub qos_class: Option<QosClass>,   // Guaranteed / Burstable / BestEffort
    pub display_name: String,          // best-effort human label (容器名 / unit / 末段路径)
}
```

> **容器名解析（best-effort，可选增强）**：container id → 容器名需要查询 runtime
> （docker.sock / containerd CRI）。默认**不连接 runtime socket**（避免权限和依赖），
> 仅展示 short id；若配置 `resolve_names = true` 且 socket 可达，则懒加载容器名并缓存。

## 4. 进程 → cgroup 归并

复用现有 `ProcessCollector`（procfs 后端），每个进程读取 `/proc/{pid}/cgroup`（v2 只有一行
`0::<path>`），按 cgroup path 聚合：

```rust
pub struct CgroupNode {
    pub path: String,                  // 规范化 cgroup 路径
    pub container: Option<ContainerInfo>,
    pub stat: CgroupStat,              // 控制面计数（throttle/oom/psi/limit）
    // 进程归并聚合（数据面）
    pub agg_cpu_pct: f32,              // 组内所有进程 CPU% 求和
    pub agg_rss_kb: u64,
    pub agg_io_rbytes_per_sec: u64,
    pub agg_io_wbytes_per_sec: u64,
    pub proc_count: u32,
    pub top_pids: Vec<u32>,            // 组内 CPU top-N 进程（用于详情下钻）
    // 派生
    pub throttle_pct: f32,             // throttled_usec delta / (nr_periods delta * period)
    pub cpu_pressure10: f32,           // per-cgroup PSI some.avg10
}
```

- `/proc/{pid}/cgroup` 读取复用 process_detail 已有逻辑（该字段仅首次读取+缓存，进程的
  cgroup 归属在生命周期内基本不变）。
- 控制面计数（`cpu.stat` 等）只对**有进程驻留的 cgroup**读取，避免遍历整棵空树。

## 5. 视图设计

模块默认进入**容器/cgroup 列表视图**，`Tab` / `1`/`2`/`3` 切换三视图。

### 视图一：cgroup / 容器列表（默认）

```
┌─ Cgroups / Containers ── mode: v2 ── 38 active cgroups ── sort: CPU% ─────────────┐
│ NAME                       RUNTIME    PROC   CPU%   THrtl%   RSS     MEMmax  IOr/s  IOw/s  OOM │
│ web-frontend-7d9f          docker      73    412.3   0.0    32.5G    48.0G   1.2M   256K    0  │
│ db-primary                 docker      65    245.1  18.7 ◀   10.8G    12.0G   2.5M   1.0M    0  │  ← 红色 throttle
│ kube-proxy                 containerd  12      8.2   0.0     512M     1.0G    10K    20K     0  │
│ burstable/pod-a1b2         k8s(burst)  31     45.0   2.1     2.1G     4.0G    50K    10K     1 ◀│  ← OOM>0 高亮
│ system.slice/sshd.service  systemd      2      0.1   0.0      18M      max     0      0      0  │
│ ...                                                                                            │
│                                                                                                │
│ Σ active: cpu 712%  rss 46.2G  throttled cgroups: 1  oom(1h): 1                                │
└────────────────────────────────────────────────────────────────────────────────────────────┘
```

| 列 | 来源 | 颜色规则 |
|----|------|----------|
| THrtl% | throttle_pct | >0 黄, >10% 红（限流是定位"CPU 不满却慢"的头号信号） |
| RSS / MEMmax | agg_rss_kb / mem_max | rss/max >80% 黄, >95% 红 |
| OOM | mem_oom_kill（最近 1h delta） | >0 红色高亮 |

排序键（`s` 切换）：CPU% / THrtl% / RSS / IO / OOM。partial sort top-N。

### 视图二：单 cgroup 详情（Enter 下钻）

```
┌─ Cgroup Detail ── db-primary (docker 3a7f...) ──────────────────────────────────┐
│ Path:   /system.slice/docker-3a7f9b....scope                                     │
│ CPU:    quota 50000/100000 (0.5 core)   usage 245.1%   nr_periods 5821          │
│ Throttle: nr_throttled 1087  throttled 3.42s/interval   ███████░░░ 18.7%        │  ← 趋势条
│ Memory: current 10.8G / max 12.0G (90%)   high-events 24   oom_kill 0           │
│ PSI:    cpu some10 19.2%   mem some10 3.1% full10 0.4%   io some10 41.0% ◀      │
│ Pids:   65 / max 200    Cpuset: 0-7                                              │
├─ Throttle history (throttled_usec/interval, 60 ticks) ──────────────────────────┤
│  ▁▁▂▃▅█████▇▅▃▂▁▁▁▁▂▄▆████▇▅▃▂▁▁  (周期性限流 → 典型 CFS quota 打满)            │
├─ Top processes in this cgroup ──────────────────────────────────────────────────┤
│  PID    COMM            CPU%   RSS     IO_R    IO_W                              │
│  4821   mysqld          198.4   9.8G   2.1M    980K                             │
│  4822   mysqld          46.7    1.0G   400K    20K                              │
│  ...                                                                            │
└─────────────────────────────────────────────────────────────────────────────────┘
```

- **Throttle history**：60 点环形缓冲区记录每 tick 的 `throttled_usec` delta，周期性的
  锯齿波形是 CFS quota 打满的典型特征——这是该模块定位价值最高的一张图。
- 进程列表直接复用 homepage 进程行渲染（按本 cgroup 过滤）。

### 视图三：进程归属总览

按 cgroup 树状缩进展示所有活跃 cgroup 及其进程数/资源占比，用于快速理解"系统里跑着哪些
容器、各自吃多少"。树深度可折叠。

## 6. 交互

> **键位规范**：`Tab` 是本模块私有键（L4，全局 tab 切换只用 `1-9`，见
> [keybindings.md](keybindings.md)）。`1` `2` `3` 与 L2 的 `1-9` 重叠，按裁决规则 L2 优先。

| 按键 | 功能 |
|------|------|
| `Tab` / `1` `2` `3` | 切换列表 / 详情 / 归属树视图 |
| `↑` `↓` | 选择 cgroup |
| `Enter` | 进入选中 cgroup 详情 |
| `s` | 切换排序键（CPU% / THrtl% / RSS / IO / OOM） |
| `n` | 切换排序方向 |
| `/` | 按名称 / 容器 id 过滤 |
| `r` | 强制刷新 |
| `Esc` / `Backspace` | 返回 Homepage |

## 7. Homepage 集成

新增可选 **[G] 面板 — 1 行**（仅在检测到 ≥1 个容器 cgroup 时显示）：

```
│ [G]RP | cgroups       38 | containers    24 | throttled      1 | top-thr  db-primary | oom(1h)      1 | top-cpu web-front |
```

| 字段 | 来源 | 颜色 |
|------|------|------|
| `throttled` | 当前 throttle_pct>0 的 cgroup 数 | >0 黄, 持续 红 |
| `top-thr` | throttle 最严重的 cgroup 名 | 红 |
| `oom(1h)` | 最近 1h oom_kill 总数 | >0 红 |
| `top-cpu` | CPU 占用最高的容器名 | — |

Homepage 跳转键 `g`/`G` → 进入 `cg` 模块（更新 [homepage.md](homepage.md) 交互表）。

## 8. Daemon 集成与回放

- **新增 module_id = 8 (cgroup)**，加入 [daemon/overview.md](daemon/overview.md) 的 Module ID 映射表。
- 默认采集间隔 `cgroup = 10`（秒），可在 `[module.intervals]` 覆盖。
- `snapshot()`：序列化活跃 cgroup 列表（path + ContainerInfo + CgroupStat + 聚合值）。
  容器路径字符串用 [daemon/pmu] 已有的 intern 思路去重（同一 cgroup 路径反复出现）。
- `restore()`：回放时重建 cgroup 列表，复用 view 渲染——回放历史故障时可直接看到
  "那一刻哪个容器在被 throttle"。

## 9. 性能与开销控制

| 技术 | 说明 |
|------|------|
| 层级缓存 | cgroup 目录树结构（path → controller files 的 fd）缓存，新增/消失的 cgroup 增量更新 |
| 仅活跃 cgroup | 通过进程 `/proc/{pid}/cgroup` 归并得到"有进程的 cgroup 集合"，只对这些读控制文件 |
| fd 复用 | 对活跃 cgroup 的 `cpu.stat` / `memory.current` 等保持 fd 打开，`pread` 重读 |
| 控制面降频 | `cpu.stat`/`memory.events` 每 tick 读；`io.stat`/PSI 每 2~3 tick 读 |
| top-N 限制 | 列表只保留 top-N（默认 100）活跃 cgroup，partial sort |
| delta 防回绕 | throttled_usec / oom_kill 单调递增，`saturating_sub`；cgroup 销毁重建时重置基线 |

## 10. 配置

```toml
[cgroup]
enabled = true          # 关闭后 homepage 不显示 [G] 面板，cg 子命令仍可手动启动
top_n = 100             # 列表最多展示的活跃 cgroup 数
resolve_names = false   # true 时尝试连接 runtime socket 解析容器名（需权限，懒加载+缓存）
# io_psi_interval = 3   # io.stat / PSI 的降频倍数（每 N tick 读一次）
# throttle_warn_pct = 10.0   # 列表 THrtl% 红色阈值
```

## 11. CLI

```bash
# 交互式 cgroup/容器监控
systop cgroup
systop --interval 2000 cgroup
systop cgroup --top-n 50

# 从 homepage 按 g 进入
```

新增子命令 `Commands::Cgroup { top_n }`，路由到 `top::cg::run()`（对齐 `Commands::Numa`）。
homepage 内部用工厂键 `"cg"` 注册并由 `g`/`G` 键跳转。

## 12. 内核兼容性

| 特性 | 最低内核 | 降级策略 |
|------|----------|----------|
| cgroup v2 unified | 4.5+（生产可用 5.x+） | 回退 v1 backend |
| cgroup v1 | 2.6.24+ | 始终可用 |
| `cpu.stat` throttle 字段 | CFS bandwidth (3.2+) | 无 quota 时 throttle 列显示 "-" |
| per-cgroup PSI | 4.20+ cgroup v2 + CONFIG_PSI | 标记 unavailable，详情页 PSI 行显示提示 |
| `memory.events` | cgroup v2 | v1 用 `memory.oom_control` 近似 |

## 13. 源码结构（规划）

```
src/top/cg/
├── mod.rs          # CgModule 实现 MonitorModule + 键盘事件 + 视图状态机
├── detect.rs       # CgroupMode 探测 + 容器路径正则识别
├── collector.rs    # CgroupStat 统一抽象 + v2/v1 backend + 进程归并聚合
├── view.rs         # 三视图渲染 + throttle history sparkline widget
```
