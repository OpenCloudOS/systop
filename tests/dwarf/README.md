# tests/dwarf — DWARF unwind 功能验证

通过 **A/B 对比实验** 验证 systop 的 `live_dwarf_unwind` 功能是否正常工作：同一个禁用帧指针（`-fomit-frame-pointer`）的 fixture 程序，在 `live_dwarf_unwind = false` 和 `live_dwarf_unwind = true` 两种配置下分别采样，比较它们产出的 callchain 深度与符号覆盖率。

---

## 目录结构

| 文件 | 说明 |
|:---|:---|
| `dwarf_unwind_test.sh` | 主测试脚本（A/B 对比 + 12 断言） |
| `common.sh` | 断言 + perf script 解析（过滤 fixture + 统计 callchain） |
| `README.md` | 本文档 |

fixture 程序复用已有的 `tests/dwarf/dwarf_test.c`，调用链：

```
main → deep_call_a → deep_call_b → deep_call_c → hot_loop   (5 级用户帧)
main → libc_call_chain → malloc → ... → hot_loop            (经 libc 的路径)
```

编译时使用 `-O2 -fomit-frame-pointer -g`，使 **FP unwind 必然失败**，只有 DWARF (`.eh_frame`) 能恢复完整栈。

---

## 测试原理

```
    ┌──────────────────────────────────────┐
    │  dwarf_test  (-fomit-frame-pointer)   │
    │  持续跑   main → a → b → c → hot_loop  │
    └──────────────┬────────────────────────┘
                   │ 同一进程，同一负载
         ┌─────────┴───────────┐
         ▼                     ▼
  ┌────────────┐       ┌───────────────┐
  │ daemon A    │       │ daemon B       │
  │ dwarf=false │       │ dwarf=true     │
  │ FP unwind   │       │ DWARF unwind   │
  └─────┬──────┘       └───────┬───────┘
        │ 10s                  │ 10s
        ▼                      ▼
  ┌────────────┐       ┌───────────────┐
  │ a.pmu       │       │ b.pmu          │
  └─────┬──────┘       └───────┬───────┘
        │ pmu convert          │ pmu convert
        ▼                      ▼
  ┌────────────┐       ┌───────────────┐
  │a.perf.data │       │ b.perf.data    │
  └─────┬──────┘       └───────┬───────┘
        │ perf script          │ perf script
        └──────────┬───────────┘
                   ▼
        awk 对每个 sample 计算:
          - frame count
          - deep_call_a/b/c 是否出现
          - hot_loop / main 是否出现
                   │
                   ▼
        逐项对比 + 阈值断言
```

---

## 运行方式

```bash
# 1) 先编译 systop
cargo build --release --target x86_64-unknown-linux-musl

# 2) 运行测试
bash tests/dwarf/dwarf_unwind_test.sh

# 3) 可选：自定义二进制路径 / 每次采样时长
bash tests/dwarf/dwarf_unwind_test.sh /path/to/systop 15
```

### 参数

| 位置参数 | 说明 | 默认值 |
|:---|:---|:---|
| `$1` | systop 二进制路径 | `target/x86_64-unknown-linux-musl/release/systop` |
| `$2` | 单实验采样时长（秒） | `10` |

### 权限要求

- daemon 需要 perf_event 权限。脚本检测到 passwordless `sudo` 时自动提权，否则以当前用户运行。
- 需要 `gcc`（编译 fixture）和 `perf`（分析 `.perf.data`）。

---

## 断言矩阵

| ID | 断言 | 阈值 | 说明 |
|:---|:---|:---|:---|
| 1 | fixture `.eh_frame` 段存在 | ≥ 1 | 保证 DWARF info 可用 |
| 2 | A: fixture samples | ≥ 20 | baseline 采到数据 |
| 3 | B: fixture samples | ≥ 20 | DWARF 实验采到数据 |
| 4 | B: 空 callchain 比例 | ≤ 50% | DWARF unwind 未完全炸掉 |
| 5 | B: 平均 callchain 深度 | ≥ 5 | DWARF 恢复出 ≥ 5 级栈（5 用户帧 + libc/entry） |
| 6 | B: `deep_call_a` 覆盖率 | ≥ 10% | 中间帧 a 能恢复 |
| 7 | B: `deep_call_b` 覆盖率 | ≥ 10% | 中间帧 b 能恢复 |
| 8 | B: `deep_call_c` 覆盖率 | ≥ 10% | 中间帧 c 能恢复 |
| 9 | B: `hot_loop` 覆盖率 | ≥ 30% | 叶子帧能恢复 |
| 10 | B: `main` 覆盖率 | ≥ 20% | 顶层帧能恢复 |
| 11 | A/B 对比：B 的平均深度 | > A | DWARF 必须严格优于 FP |
| 12 | A/B 对比：`deep_call_a` 计数 | B ≥ 5（A=0）或 B ≥ 2 × A | 关键证据 |

**退出码**：任一 FAIL → `exit 1`，全部 PASS → `exit 0`。FAIL 时保留工作目录供调试。

---

## `--dump` 失败（DWARF 坏）时的解读

当某次运行出现如下模式，就能基本断定 **systop DWARF unwind 功能缺陷**（非脚本误报）：

| 症状 | 可能问题点 |
|:---|:---|
| B 的每 sample 都 0 frames（empty 100%） | DWARF unwind 彻底不工作：kernel 发出 REGS_USER+STACK_USER 但 systop 解析失败 / IP 被清零 |
| B 的 callchain 只有 `hot_loop + main`（2 帧，缺 deep_call_a/b/c） | slot 记录的 `callchain_len` 沿用了 FP 长度，读取时把 DWARF 深链截短（历史 bug，已在 ring.rs DWARF 分支 assign `sample.callchain_len = nr` 修复） |
| B 平均深度 < A 平均深度 | DWARF 路径反而比 FP 路径还差 — 严重退化 |
| B `hot_loop` 覆盖高 but `main`/`deep_call_*` 全 0 | unwinder 只能恢复叶子帧，递归不能推进 |

诊断路径：
```bash
# 1. 看 empty 比例
#    如果远 > 0，DWARF 采集阶段就丢 stack 数据
grep -cE '^dwarf_test' "$WORK_DIR/dwarf_on/script.fixture.txt"

# 2. 看原始 callchain
head -60 "$WORK_DIR/dwarf_on/script.fixture.txt"

# 3. 对比 daemon log 中 DWARF unwind 分支
cat "$WORK_DIR/dwarf_on/systop.log" | grep -iE 'dwarf|unwind'

# 4. 验证 systop convert 是否保留 DWARF callchain
systop pmu convert --input "$WORK_DIR/dwarf_on/pmu-*.pmu" \
    --output /tmp/check.perf.data
perf report -i /tmp/check.perf.data --stdio --no-demangle | head -40
```

涉及代码路径：
- `src/daemon/pmu/core/ring.rs::DwarfUnwinder` — live unwinder
- `src/daemon/pmu/core/profiler.rs` — `PERF_SAMPLE_REGS_USER | PERF_SAMPLE_STACK_USER` 配置
- `src/daemon/pmu/convert/core.rs` — convert 时如何落盘 user callchain

---

## 故障排查

| 现象 | 可能原因 | 解决 |
|:---|:---|:---|
| `gcc not installed` | 缺编译器 | 安装 `gcc` |
| `perf not installed` | 缺 linux-tools | `apt install linux-tools-generic` / `yum install perf` |
| `fixture failed to start` | fixture 依赖 `/bin` 动态库缺失 | 查 `$WORK_DIR/fixture.log` |
| `daemon did not produce .pmu file` | perf_event_paranoid 过高 / 无权限 | 确认 `sudo -n` 可用或降低 `/proc/sys/kernel/perf_event_paranoid` |
| 两个实验都 `empty 100%` | convert 侧问题（不是 DWARF 特有） | 检查 convert.log WARN/ERROR |
| 只有 B 高 empty | DWARF 采集路径 bug | 代码修复 `DwarfUnwinder` |
| A/B 深度都很低但非 0 | 采样时间不够 / fixture 没跑起来 | 延长 `$2` 参数至 20s |

---

## 关于测试脚本的"过严"问题

测试的阈值（B 覆盖率 ≥ 10%、avg depth ≥ 5）是**描述 DWARF 正常工作时的保守下限**，不是"生产环境 SLA"。

如果你刚把 DWARF 功能修好，想验证该不该 PASS，可以参考**健康水位**：
- `deep_call_a/b/c/hot_loop` 覆盖率通常 **60–100%**
- `main` 覆盖率通常 **60–100%**
- avg depth **≥ 6**（5 用户帧 + 1-2 libc + entry）
- empty 比例 **≤ 5%**（偶发 stack 超大被截断）

低于阈值则说明 unwinder 实现有遗漏或性能瓶颈导致 stack 被截断。
