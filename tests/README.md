# Tests — 测试目录说明

本目录包含 systop 的集成测试与压测脚本，覆盖 PMU 采样正确性、进程事件捕获、convert 准确性、DWARF unwind、`pmu ps` CLI、`pmu flame` 与 FlameGraph 上游对拍、以及 daemon SLA / 资源压测。

---

## 目录结构

```
tests/
├── convert/                  # pmu convert 正确性验证（vs perf record 对比）
│   ├── daemon_convert.sh     # 主脚本
│   ├── common.sh             # SSH 抽象 + perf script 解析 + 配置镜像 + 断言
│   └── README.md
├── dwarf/                    # DWARF unwind 功能验证（A/B 对比实验）
│   ├── dwarf_unwind_test.sh  # 主脚本（12 断言）
│   ├── common.sh             # 断言 + perf script 解析
│   ├── dwarf_test.c          # fixture：5 级调用链 -fomit-frame-pointer
│   ├── dwarf_test_config.toml# daemon 配置（live_dwarf_unwind=true）
│   ├── test_dwarf_unwind.sh  # 旧版单测脚本（已被 dwarf_unwind_test.sh 取代）
│   └── README.md
├── perf/                     # daemon SLA / 资源压测
│   ├── sample_stress.sh      # 纯 sample 压力（stress -c nproc）
│   ├── task_event_stress.sh  # task event 压力（UnixBench fork-heavy）
│   ├── common.sh             # daemon status 解析 + SLA 判定 helper
│   └── README.md
├── ps/                       # pmu ps CLI & dump 自动化测试
│   ├── ps_option_test.sh     # 主脚本（34 断言，覆盖全部 option）
│   ├── common.sh             # 断言 + 手写 JSON 解析（无 jq 依赖）
│   └── README.md
├── flame/                    # pmu flame vs FlameGraph Perl 管线差分回归
│   ├── flame_diff_test.sh    # 主脚本（86 用例，5 stage）
│   ├── ext_viewer_check.js   # --ext viewer 逻辑校验（node）
│   ├── ext_geom_check.py     # --ext 面板几何校验
│   ├── ext_drag_check.js     # --ext 刷选手势校验（node）
│   ├── frames_block.py       # 提取 frames 块供字节比对
│   ├── reference/            # vendored 对拍基准（CDDL-1.0）
│   │   ├── stackcollapse-perf.pl
│   │   └── flamegraph.pl
│   └── README.md
├── msr/                      # MSR 跨平台（AMD / Intel）验证
│   ├── amd_probe.rs          # vendor 通用探针，打印 IPC / FE% / BE%
│   ├── msr_verify.rs         # 多轮 CSV 采集 + MEAN（对 perf stat 比对）
│   ├── bench.c               # 负载生成器（compute / mem / branch）
│   └── README.md
├── check_numa.sh             # NUMA 拓扑检测工具脚本
├── perf_compare.sh           # 早期 PMU 采样对比脚本（已被 convert/ 取代）
├── verify_process_monitor.sh # eBPF 进程事件捕获完整性验证
├── verify_wake_time.sh       # daemon 线程唤醒时间验证
└── README.md                 # 本文档
```

---

## 测试套件速览

| 目录 / 脚本 | 验证目标 | 权限要求 | 耗时 |
|:---|:---|:---|:---|
| `convert/` | `pmu convert` 输出与 `perf record` 一致 | root（推荐）| ~2 min |
| `dwarf/` | DWARF unwind 能否穿透 `-fomit-frame-pointer` 代码恢复完整栈 | root（推荐）| ~30s |
| `perf/` | daemon SLA（≤10µs/slice）+ 资源上限 | root | ~15 min |
| `ps/` | `pmu ps --dump` 全部 CLI option 正确性 | root（推荐）| ~30s |
| `flame/` | `pmu flame` 输出与 `stackcollapse-perf.pl \| flamegraph.pl` 等价 | 普通用户 | ~20s |
| `msr/` | `systop msr` 在 AMD / Intel 的 FE%/BE%/IPC 与 `perf stat` 一致 | root | ~1 min |
| `verify_process_monitor.sh` | fork/exec/exit 事件零丢失 | **必须 root** | ~1 min |
| `perf_compare.sh` | PMU 采样数与 perf record 比值合理（早期版本） | 普通用户 | ~30s |

---

## 1. convert/ — pmu convert 正确性验证

验证 `systop pmu convert` 输出的 `.perf.data` 与同期 `perf record` 数据在 samples 数量、top-N comm 分布、callchain 覆盖率上的一致性。

```bash
# 需要 perf、stress-ng、gcc
bash tests/convert/daemon_convert.sh
```

核心断言（任一 FAIL → 退出码 1）：

| 断言 | FAIL 阈值 |
|:---|:---|
| samples 总数比值（systop / perf） | 不在 `[0.8, 1.25]` |
| top-5 comm 集合完全一致 | 差一个即 FAIL |
| callchain 覆盖率差 | > 5 pp |
| `unknown_comm` / `numeric_comm` | > 0 |
| `unknown_dso` 栈帧占比 | systop 与 perf 两侧之差 > 10pp（环境相关，不能用绝对 0 判定） |

---

## 2. dwarf/ — DWARF unwind 功能验证

对同一 `-fomit-frame-pointer` fixture 程序做 A/B 实验：FP-only（baseline）vs DWARF unwind（treatment），通过 callchain 深度和符号覆盖率对比验证 `live_dwarf_unwind` 功能。

```bash
# 需要 gcc、perf
bash tests/dwarf/dwarf_unwind_test.sh

# 可选：指定 binary 路径和单次采样时长（默认 10s）
bash tests/dwarf/dwarf_unwind_test.sh /path/to/systop 15
```

12 条断言，健康水位：
- `deep_call_a/b/c` 覆盖率通常 **60–100%**
- `main` 覆盖率通常 **60–100%**
- avg callchain depth **≥ 6**
- DWARF ON 平均深度 **> FP-only 平均深度**

---

## 3. perf/ — daemon SLA / 资源压测

衡量 systop daemon 在高负载下是否满足 SLA（单次线程运行 ≤ 10µs）、RSS 不超限、采样不丢失。

```bash
# 编译（若不是最新）
cargo build --release --target x86_64-unknown-linux-musl

# Sample 压测（60s，208 核全烧）
sudo bash tests/perf/sample_stress.sh -d 60 -c config.toml -o /tmp/sample-stress-$(date +%s)

# Task event 压测（UnixBench fork-heavy，约 15 min）
sudo bash tests/perf/task_event_stress.sh -c config.toml -u /root/UnixBench -i 2 -o /tmp/task-stress-$(date +%s)
```

| 检查项 | 通过条件 |
|:---|:---|
| daemon %CPU | ≤ 50% |
| daemon RSS | ≤ 2048 MB |
| ring / task / dict writer avg slice | ≤ 10µs（超过但 ≤ 20µs 为 WARN） |
| samples dropped | = 0 |
| task_events_lost | = 0 |

详见 `tests/perf/README.md`。

---

## 4. ps/ — pmu ps CLI & dump 自动化测试

验证 `systop pmu ps --dump` 的全部 CLI option：`--format`、`--filter`（6 种谓词 + AND 组合）、`--sort`（4 种键）、`--limit`，以及错误路径。

```bash
bash tests/ps/ps_option_test.sh

# 可选：指定 binary 路径 / daemon 采样时长（默认 6s）
bash tests/ps/ps_option_test.sh /path/to/systop 10
```

34 条断言，EC=0 表示全部通过。

---

## 5. flame/ — pmu flame 与 FlameGraph Perl 管线差分回归

验证 `systop pmu flame` 与上游 `perf script | stackcollapse-perf.pl | flamegraph.pl` 等价。上游两个 Perl 脚本 vendored 在 `tests/flame/reference/`，测试自包含，只需 `perl`。

```bash
bash tests/flame/flame_diff_test.sh

# 对拍另一个上游版本
COLLAPSE_PL=~/FlameGraph/stackcollapse-perf.pl \
FLAME_PL=~/FlameGraph/flamegraph.pl \
  bash tests/flame/flame_diff_test.sh
```

86 个用例分 5 个 stage：folded stacks **逐字节**一致（16 种 collapse 配置）；SVG 排序后逐字节一致（40 种渲染配置，含全部 15 个调色板）；一步到位管线（5 个语料）；真实 `perf record` 数据（perf 不可用时 SKIP）；`--ext` 内部不变量（23 条：字节不变量 + 面板几何 + viewer 逻辑 + 刷选手势）。

SVG 不做字节顺序比较是因为 `flamegraph.pl` 用 `each %Node` 输出帧，Perl 5.18+ 哈希顺序每进程随机化——上游自己跑两次都不一致。详见 `tests/flame/README.md`。

---

## 6. verify_process_monitor.sh — 进程事件捕获完整性验证

用 `perf stat` 或 `bpftrace` 作为 ground truth，交叉对比 systop ProcessMonitor（eBPF）捕获的 fork/exec/exit 计数偏差。

```bash
# 需要 root + eBPF feature 编译
cargo build --release --target x86_64-unknown-linux-musl --features ebpf

sudo bash tests/verify_process_monitor.sh -d 30 -n 5000 -m perf
sudo bash tests/verify_process_monitor.sh -d 30 -n 5000 -m bpftrace
```

| 检查项 | PASS | WARN | FAIL |
|:---|:---|:---|:---|
| fork/exec/exit 偏差 | < 1% | 1%–5% | > 5% |
| task_events_lost | = 0 | — | > 0 |

---

## 7. perf_compare.sh — PMU 采样对比（早期版本）

早期的 PMU 采样正确性脚本，已被 `convert/daemon_convert.sh` 取代（后者有更严格的断言和更精确的配置镜像）。仍可作为快速 smoke test 使用：

```bash
bash tests/perf_compare.sh [SYSTOP_BIN]
```

---

## 常见问题

**Q: `pmu convert` 需要指定时间窗口吗？**

是的，`convert` 要求 `--from` 必填，`--to` 省略时默认为 `--from + 60s`（避免误导出完整大文件）：

```bash
systop pmu convert --from "2026-05-05 12:00:00" --to "2026-05-05 12:01:00"

# 毫秒精度（3 位，省略按 .000 处理）
systop pmu convert --from "2026-05-05 12:00:00.250" --to "2026-05-05 12:00:00.450"
```

时间格式**只接受绝对时间** `YYYY-MM-DD HH:MM:SS[.mmm]`（本地时区）。`+30s` / `-2m` 这类相对偏移**不支持**——早期版本有，后来移除了：解析相对偏移需要先扫 ring buffer 找到文件首/末个样本的时间戳，这个探测在多 GB 的 ring 上会主导 `convert` 的启动耗时，而省下的只是手敲一个绝对时间戳。传相对格式会直接报错：

```
Error: invalid datetime format: '+30s' (expected 'YYYY-MM-DD HH:MM:SS' or 'YYYY-MM-DD HH:MM:SS.mmm')
```

需要"最近 N 秒"这类窗口时，在调用侧算出绝对时间即可，例如：

```bash
FROM="$(date -d '2 minutes ago' '+%Y-%m-%d %H:%M:%S')"
systop pmu convert --from "$FROM"
```

**Q: 各测试需要什么内核版本？**

- `convert/`、`perf/`、`ps/`、`dwarf/`：内核 3.x+（基础 perf 支持）
- `verify_process_monitor.sh`：内核 4.15+（eBPF tracepoint），推荐 5.4+

**Q: 如何快速验证一次改动是否引入了回归？**

```bash
# 编译
cargo build --release --target x86_64-unknown-linux-musl

# 最快的功能检查（~30s each）
bash tests/dwarf/dwarf_unwind_test.sh
bash tests/ps/ps_option_test.sh
bash tests/flame/flame_diff_test.sh

# convert 正确性（~2 min，需 perf + stress-ng）
bash tests/convert/daemon_convert.sh

# SLA 全套（~15 min，需 UnixBench）
sudo bash tests/perf/sample_stress.sh -d 60 -c config.toml -o /tmp/s
sudo bash tests/perf/task_event_stress.sh -c config.toml -u /root/UnixBench -i 2 -o /tmp/t
```
