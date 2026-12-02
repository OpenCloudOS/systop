# tests/convert — `systop pmu convert` 正确性验证（vs perf record）

与早期版本不同，**这份脚本通过与 `perf record` 的直接对比来验证 convert 的正确性**，而不是单独检查 systop 的产物是否"看起来正常"。

## 核心思路

1. 解析 daemon 的 `config.toml [pmu]`，把 `mode/period/freq/event/exclude_guest` 镜像到 `perf record` 命令行（`-a -g -k CLOCK_REALTIME -e <event>[:G] {-c period | -F freq}`）
2. 并行同时跑 `systop daemon` 和 `perf record`（系统级、同事件、同 period、墙上时钟）
3. 跑 30s stress-ng 混合负载
4. 停两个采集器，`systop pmu convert` 出 `.perf.data`，与 `perf record` 直接产出的 `.perf.data` 用 `perf script` 对比

## 脚本组成

| 文件 | 作用 |
|---|---|
| `daemon_convert.sh` | 主脚本：mirror 配置 → 并行启动 → workload → 双端 convert → `perf script` 对比 |
| `common.sh` | SSH 抽象 + 状态解析 + `perf script` awk 解析器 + 配置镜像 + top-N 对比 helper |

## 断言（严格模式，任一 FAIL 退出码 1）

| 断言 | FAIL 阈值 |
|---|---|
| systop 侧 `perf report --stdio` | 非 0 退出 |
| perf 侧 `perf report --stdio` | 非 0 退出 |
| samples 总数比值 `systop_samples / perf_samples` | 不在 `[0.8, 1.25]` 内 |
| top-5 comm 集合完全一致 | 差一个即 FAIL |
| stress-ng 在双方 top-3 | 任一方缺失即 FAIL |
| callchain 覆盖率 `\|Δ\|` | > 5 pp |
| systop 侧 `unknown_comm` / `numeric_comm` | > 0 |
| systop 与 perf 的 `unknown_dso` 占比差 | > 10pp |
| systop `dropped` | != 0 |
| systop `samples total` | ≤ 0 |

>`unknown_dso` 主要由主机的内核符号可见性决定（`kptr_restrict`、无 debuginfo），在 `perf record` 原生输出里同样会出现。因此这里比对两侧占比差（≤ 10pp），而不是要求 systop 侧绝对为 0。`unknown_comm` / `numeric_*` 仍是 systop 侧的严格断言。

## 对比文件说明

## 使用

```bash
# 默认本地运行；远程测试用 -H 指定主机（见下方示例）
bash tests/convert/daemon_convert.sh

# 自定义
bash tests/convert/daemon_convert.sh \
    -H user@your-test-host \
    -s /tmp/systop \
    -c config.toml \
    -d 30 \
    -o test-reports/convert-$(date +%Y%m%d-%H%M%S)
```

### 命令行参数

| 选项 | 说明 | 默认 |
|---|---|---|
| `-H HOST` | SSH 目标 | 空（本地运行）；远程需指定 `user@host` |
| `-s SYSTOP_BIN` | 远端 `systop` 路径 | `/tmp/systop` |
| `-c CONFIG` | 远端 `config.toml` | `config.toml`（相对远端 home） |
| `-d WORKLOAD` | stress-ng 时长 (s) | 30 |
| `-p PERF_BIN` | 远端 `perf` 路径 | `perf` |
| `-o REPORT_DIR` | 本地输出目录 | `test-reports/convert-<ts>` |
| `-W REMOTE_WORK` | 远端工作目录 | `/tmp/systop-convert-$$` |

## 输出目录结构

```
test-reports/convert-.../
├── summary.md                    # 主报告（PASS/FAIL 汇总 + top-N 并排对比）
├── config-mirror.txt             # 镜像出的 perf record 参数
├── pmu-config.txt                # config.toml 里的 [pmu] 段
├── status-final.txt              # daemon 停机前 status
├── systop.perf.data              # systop pmu convert 全量产物
├── systop.window.perf.data       # workload 时间窗 slice（用于对比）
├── perf.perf.data                # perf record 产物
├── systop.script.txt             # perf script 输出（systop 侧）
├── perf.script.txt               # perf script 输出（perf 侧）
├── systop.report.txt             # perf report --stdio（systop 侧）
├── perf.report.txt               # perf report --stdio（perf 侧）
├── systop.comms.txt              # systop 侧 comm -> count 列表
├── perf.comms.txt                # perf 侧 comm -> count 列表
├── topn.txt                      # top-5 并排
└── topn.diff                     # top-5 差集（仅 FAIL 时产生）
```

## 退出码

- `0` — 所有断言通过（允许 WARN）
- `1` — 至少一个 FAIL

## 设计约束 / 已知限制

1. **时钟对齐**：daemon 用 `CLOCK_MONOTONIC` 采样，落盘时记录 `realtime_offset_ns`（`CLOCK_REALTIME - CLOCK_MONOTONIC`）。`pmu convert` 把 perf attr 的 `clockid` 设成 `CLOCK_REALTIME` 并折算时间戳，所以 `perf script` 输出的时间是墙上时间。脚本强制 `perf record -k CLOCK_REALTIME` 让两侧对齐。
2. **exclude_idle 不可镜像**：perf CLI 没有暴露 `attr.exclude_idle` 的开关（只有 `:I` 反向标志语义不一致），脚本目前忽略这项。daemon 会主动过滤 idle，perf 会包含 idle sample，所以 perf 侧 samples 计数可能略高于 systop 侧。这是 `[0.8, 1.25]` 而不是 `[0.9, 1.1]` 阈值的原因。
3. **短 workload 会漂移**：30s workload 下 stress-ng 一定稳定在 top-3，再短（如 5s）fork/MMAP2 抖动会导致 top-N 集合漂移，触发误判。
4. **前置条件**：远端必须预装 `perf`、`stress-ng`、可用的 DWARF/frame-pointer 解析（默认 `-g` 用 fp 栈）。若 systop 的 `live_dwarf_unwind = true` 而 perf 只有 fp，callchain 深度会有系统性差异——应保持两侧解栈方式一致。
5. **基于文本 diff 的 top-N 对比**：两个 perf.data 里可能出现同 comm 不同大小写、或 `stress-ng-matrix` 这种子命令后缀名差异。脚本用 comm 原始字符串做集合比较，若出现误判可以放宽到 prefix 匹配。
