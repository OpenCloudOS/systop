# tests/perf — systop daemon 压测脚本

衡量 systop daemon 在两类极端负载下是否：

1. **资源占用过高**（CPU、内存）
2. **违反 SLA**（单次线程运行时间 ≤ 10 µs）

## 文件

| 文件 | 负载类型 | 驱动工具 | 压测目标 |
|---|---|---|---|
| `sample_stress.sh` | 纯 sample 压力 | `stress -c <nproc>` | Reader → Dict Writer 路径 |
| `task_event_stress.sh` | task event 压力 | UnixBench fork-heavy 子集 | Task Writer + Dict Writer 路径 |
| `common.sh` | — | — | 共享 helper（daemon status 解析 / SLA 判定） |

## 依赖

| 工具 | 用途 | 安装 |
|---|---|---|
| `systop` | 被测二进制 | `cargo build --release --target x86_64-unknown-linux-musl` |
| `stress` | sample 压测 CPU 烧满 | `yum install -y stress` 或 `apt-get install stress` |
| UnixBench | task event 压测 | `git clone https://github.com/kdlucas/byte-unixbench && make -C UnixBench/UnixBench` |
| root 权限 | `perf_event_open` 需要 | `sudo` |

## 使用

### 前置

```bash
# 编译 release 二进制
cargo build --release --target x86_64-unknown-linux-musl

# 放到 PATH 或用 -s 指定
cp target/x86_64-unknown-linux-musl/release/systop /usr/local/bin/

# 准备 config.toml（位于脚本启动目录）
ls config.toml
```

### 跑 sample 压测

```bash
# 默认：60s，workers=nproc
sudo bash tests/perf/sample_stress.sh

# 自定义：持续 120s，32 worker，CPU 预算 30%，RSS 预算 1024 MB
sudo bash tests/perf/sample_stress.sh -d 120 -w 32 -C 30 -M 1024

# 指定 systop 路径
sudo bash tests/perf/sample_stress.sh -s ./target/.../systop -c ./config.toml
```

### 跑 task event 压测

```bash
# 默认：iter=2，fork-heavy 子集
sudo bash tests/perf/task_event_stress.sh

# 指定 UnixBench 目录 + 自定义测试集
sudo bash tests/perf/task_event_stress.sh -u /opt/UnixBench -t "shell8 spawn execl"
```

## 参数

### 共同参数

| 选项 | 说明 | 默认 |
|---|---|---|
| `-s SYSTOP_BIN` | systop 二进制路径 | `systop`（依赖 PATH） |
| `-c CONFIG` | config.toml 路径 | `config.toml`（当前目录） |
| `-C CPU_BUDGET` | 聚合 %CPU 上限（相对单核，一个 8 线程进程满负载 = 800%） | 50 |
| `-M RSS_BUDGET` | RSS MB 上限 | 2048 |
| `-o REPORT_DIR` | 输出目录 | `/tmp/systop-{sample,task}-stress-$$` |
| `-h` | 帮助 | — |

### `sample_stress.sh` 独有

| 选项 | 说明 | 默认 |
|---|---|---|
| `-d DURATION` | stress 持续秒数 | 60 |
| `-w WORKERS` | stress `-c` worker 数，0 表示 nproc | 0 |

### `task_event_stress.sh` 独有

| 选项 | 说明 | 默认 |
|---|---|---|
| `-u UB_DIR` | UnixBench 目录 | `/root/UnixBench` |
| `-i ITER` | UnixBench `-i N` 每项迭代数 | 2 |
| `-t TESTS` | 运行的测试项列表（空格分隔） | `fstime fsbuffer fsdisk shell1 shell8 spawn execl` |

## 判定标准

### 资源预算（硬失败）

| 指标 | 预算（可改） | 失败表现 |
|---|---|---|
| daemon aggregate %CPU | ≤ `-C` 值，默认 50 | daemon 自己吃掉过多 CPU |
| daemon RSS (MB) | ≤ `-M` 值，默认 2048 | 内存泄漏 / 缓存失控 |
| sample dropped | = 0 | Reader 跟不上 → 采样丢失 |
| task_events_lost | = 0（仅 task 压测） | Task Writer 跟不上 → kernel ring 溢出 |
| samples total | > 0 | daemon 压根没采样（例如 PMU 未启用） |

### SLA（单次线程运行时长 ≤ 10 µs）

解析 `daemon status` 的 `(avg <N>ns/slice)` 字段。三级评判：

| 比值 `avg / 10 µs` | 判定 |
|---|---|
| ≤ 1.0 | PASS |
| (1.0, 2.0] | WARN（不影响 exit code） |
| > 2.0 | FAIL |

检查 3 个线程：`ring` / `task writer` / `dict writer`。

### 相关性预期

- **sample 压测**：Task Writer avg slice 应**接近空闲值**（目标场景 fork < 100/s）；Ring + Dict Writer 是热路径
- **task event 压测**：Task Writer + Dict Writer 是热路径；Ring 也会忙但次要

## 输出

每次运行在 `REPORT_DIR` 下生成：

```
status-baseline.txt      # 启动预热后 snapshot
status-0.txt
status-1.txt             # 负载期周期 snapshot
status-N.txt
status-final.txt         # 负载结束后最终 snapshot
stress.log / unixbench.log  # 负载工具原始输出
summary.md               # 汇总 + 判定
```

`summary.md` 示例：

```markdown
# Sample Stress Report

- Date: 2026-05-03T23:00:00+08:00
- Host: <hostname> (208 CPUs)
- Duration: 60s  Workers: 208
- Budget: CPU ≤ 50%  RSS ≤ 2048 MB  slice ≤ 10000 ns

## Final snapshot

| metric | value |
|---|---:|
| daemon %CPU          | 35.2 |
| daemon RSS (MB)      | 812.4 |
| ring avg slice (ns)  | 7823 |
| task writer avg (ns) | 4102 |
| dict writer avg (ns) | 9615 |
| samples total        | 24731200 |
| samples dropped      | 0 |

## Verdict

- FAIL count: 0
- WARN count: 0
```

## 退出码

- `0`：全部通过（允许 WARN 级 SLA 漂移）
- `1`：至少一项 FAIL

## 设计说明（why）

### 为什么不直接复用 `perf_compare.sh`？

`perf_compare.sh` 验证的是**采样数据正确性**（样本数、调用栈、符号），不是**性能开销**。本目录脚本不关心样本内容，只关心开销和 SLA。

### 为什么两个脚本而非一个？

单 daemon 在同一段时间无法同时跑"纯 sample"和"纯 task event"两种负载——它们互斥。拆开两个脚本可以分别复现、独立定位问题，也让 CI 里能选择性运行（例如只在 fork-重型变更后跑 task event 压测）。

### 为什么采用「每 10/15 秒取一次 status」而非秒级采？

`daemon status` 的 `avg slice` 是**累计均值**（自启动以来），不是滑动窗口。秒级采样没有额外分辨率收益，反倒引入 status 命令本身的开销（每次 `status` 会 mmap header、格式化输出）。10-15s 的间隔足以观察稳态。

### 为什么 SLA 分 PASS/WARN/FAIL 三级？

生产稳态下 10 µs 是硬目标，但**极端压力基准**下会受批处理数学下限制约（见 `test-reports/2026-05-03_unixbench-daemon-overhead.md`）。2× budget 作为 WARN 阈值给测量噪声留余地，避免一次 CI 瞬峰就 FAIL。

### 为什么 sample 压测用 `stress -c` 而不是 `sysbench cpu`？

- `stress -c` 源码极小，fork/exec 次数 = worker 数（一次性），后续纯 userspace 循环，**task event 噪声最低**
- `sysbench cpu` 内部有 pthread 和周期性 stat 输出，会污染 task-event 通道

### 为什么 task event 压测选 UnixBench 的 `fstime fsbuffer fsdisk shell1 shell8 spawn execl`？

| 测试项 | 每秒产生 | 命中的 daemon 路径 |
|---|---|---|
| `spawn` | 纯 fork+exit | Task Writer（FORK/EXIT） |
| `execl` | fork+exec | Task Writer（FORK+COMM+MMAP2）+ Dict Writer（FNAM/TMPL） |
| `shell1`/`shell8` | 完整 shell 脚本 | 全链路 |
| `fstime`/`fsbuffer`/`fsdisk` | IO-heavy 配合 shell fork | Reader + Task Writer |

去掉 `dhry2reg`/`whetstone` 等纯 CPU 项是因为那是 sample 压测该做的事。
