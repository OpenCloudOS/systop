# MSR 跨平台（AMD / Intel）验证

本目录归档了用来交叉验证 `systop msr` 在 **AMD 与 Intel** 两平台上 FE%/BE%/IPC
指标正确性的程序与脚本。核心思路：用 systop 自身的 `MsrCollector`（与 TUI 同一条
代码路径）采集指标，再用 `perf stat` 跑同一组 raw event + 厂商 L1 公式做 ground truth
对比。负载由 `bench.c` 生成，以触发不同的 FE/BE 形态。

## 文件

| 文件 | 作用 |
|:---|:---|
| `amd_probe.rs` | 单窗口探针，按 `detect_cpu_model()` 自动分流 Intel/AMD，打印 IPC / FE% / BE% |
| `msr_verify.rs` | 多轮迭代采集（默认 60 轮，每轮 ~1s），输出 CSV 并给出 MEAN，便于对 `perf stat` 做均值比对 |
| `bench.c` | 负载生成器：`compute`（高 IPC、低 FE/BE）、`mem`（后端/访存 bound）、`branch`（前端/解码压力） |

## 构建

```bash
# Rust 验证程序（沿用 cargo example，路径见 Cargo.toml）
cargo build --example amd_probe
cargo build --example msr_verify

# C 负载生成器
gcc -O2 -o /tmp/bench tests/msr/bench.c
```

## 运行

```bash
# 1) 编译并后台跑负载，分三种形态分别验证 FE/BE
/tmp/bench compute 30 &
/tmp/bench mem    30 &
/tmp/bench branch 30 &

# 2) systop 侧采集（需 root 以读取 MSR / perf_event）
cargo run --release --example amd_probe -- 30
cargo run --release --example msr_verify -- 60

# 3) perf stat ground truth（同窗口、同事件）
sudo perf stat -a -e \
  cycles,instructions,\
  cpu/event=0x9c,umask=0x00/,... \   # 厂商相关 raw event，见 src/top/msr/collector.rs
  -- sleep 30
```

## 判定

- `amd_probe` 打印的 `FE%` / `BE%` 应与同窗口 `perf stat` 按厂商 L1 公式算出的取值
  在同一量级（偏差需可解释，如 skid / 边沿效应）。
- `msr_verify` 的 `MEAN` 行应与 `perf stat -a` 的 60s SUM/SUM 近似；逐行可观察波动。
- 在 Intel 与 AMD 各跑一遍，`source=` 应分别落在对应 vendor 分支且 `vendor_supported=true`。
