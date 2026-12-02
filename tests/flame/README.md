# flame/ — `systop pmu flame` 与 FlameGraph Perl 管线的差分回归测试

验证 `systop pmu flame` 的输出与上游 Perl 管线等价：

```
perf script | stackcollapse-perf.pl | flamegraph.pl > out.svg
```

上游两个脚本 vendored 在 `reference/` 下（CDDL-1.0，版权头保留），所以本测试**自包含**——目标机器上不需要 FlameGraph checkout，只需要 `perl`。许可证全文见 `reference/docs/cddl1.txt`。

---

## 运行

```bash
# 编译（若不是最新）
cargo build --release --target x86_64-unknown-linux-musl

bash tests/flame/flame_diff_test.sh

# 可选：指定 binary
bash tests/flame/flame_diff_test.sh /path/to/systop

# 可选：对拍另一个上游版本
COLLAPSE_PL=~/FlameGraph/stackcollapse-perf.pl \
FLAME_PL=~/FlameGraph/flamegraph.pl \
  bash tests/flame/flame_diff_test.sh
```

退出码：`0` 全部匹配 / `1` 出现回归 / `2` 前置条件缺失（没编译、没装 perl）。

---

## 目录结构

```
tests/flame/
├── flame_diff_test.sh          # 主脚本（86 个用例，5 个 stage）
├── ext_viewer_check.js         # --ext viewer 逻辑校验（node）
├── ext_geom_check.py           # --ext 面板几何校验（不越界、不重叠）
├── ext_drag_check.js           # --ext 刷选手势校验（node）
├── frames_block.py             # 提取 <g id="frames"> 供字节比对
├── reference/                  # 上游对拍基准（vendored, CDDL-1.0）
│   ├── stackcollapse-perf.pl
│   └── flamegraph.pl
└── README.md                   # 本文档
```

`reference/flamegraph.pl` 同时是 `tools/gen_flame_template.py` 的输入——那个脚本从它的**实际输出**里切出 `<defs>/<style>/<script>` 块生成 `src/daemon/pmu/flame/template.rs`，避免手抄 419 行内嵌 JS。重新生成并确认与已提交版本一致：

```bash
python3 tools/gen_flame_template.py
git diff --exit-code src/daemon/pmu/flame/template.rs   # 应无差异
```

---

## 五个 stage

| Stage | 对比对象 | 比较方式 | 用例数 |
|:---|:---|:---|:---|
| 1 | folded stacks（`--collapse-only` vs `stackcollapse-perf.pl`） | **逐字节** | 16 |
| 2 | SVG（`--folded` vs `flamegraph.pl`） | 排序后逐字节 | 40 |
| 3 | 一步到位管线（`perf script` → SVG） | 排序后逐字节 | 5 |
| 4 | 真实 `perf record` 数据 | 逐字节 + 排序后逐字节 | 2 |
| 5 | `--ext` 内部不变量（无上游对照） | 见下节 | 23 |

Stage 1 覆盖 `--kernel` / `--jit` / `--all` / `--pid` / `--tid` / `--addrs` / `--event-filter`；
Stage 2 覆盖全部 15 个调色板、`--inverted` / `--reverse` / `--flamechart` / `--hash`、`--minwidth`（像素与百分比两种）、`--width` / `--height` / `--fontsize` / `--fontwidth` / `--fonttype`、`--title` / `--subtitle` / `--countname` / `--nametype` / `--notes`、`--total` / `--factor`、`--bgcolors`（含 `#rrggbb`）。

Stage 4 需要 `perf record` 可用（受 `perf_event_paranoid` 限制），不可用时 SKIP 而非 FAIL。

---

## 为什么 SVG 不做逐字节比较

`flamegraph.pl` 用 `while (my (...) = each %Node)` 输出帧元素，而 **Perl 5.18+ 的哈希遍历顺序每进程随机化**。所以上游自己跑两次结果就不一致：

```bash
cd tests/flame/reference
perl stackcollapse-perf.pl /path/to/perf.script > /tmp/a.folded
perl flamegraph.pl /tmp/a.folded | md5sum    # 跑两次，md5 不同
diff <(perl flamegraph.pl /tmp/a.folded) <(perl flamegraph.pl /tmp/a.folded) | wc -l   # 非 0
```

也就是说"字节顺序完全一致"对任何实现（包括 Perl 自己）都不成立。`systop pmu flame` 采用**确定性顺序**，逐行排序后与 Perl 逐字节一致——这证明每一帧的几何、填充色、`<title>`、标签文字都相同，是能达到的最强不变量。

脚本 stage 2 开头会实测并打印一行 note 说明当前 perl 是否稳定，便于排查。

---

## Stage 5：`--ext` 的不变量

`--ext`（时间轴 + CPU 面板）在上游没有对照物，所以验的是内部不变量。

**1. `<g id="frames">` 整块逐字节相同**

`--ext` 只做追加：面板高度同时计入画布高度与底部内边距，于是

```
非 ext: y1 = H0 - ypad2 - (d+1)*fh + pad
ext:    y1 = (H0+E) - (ypad2+E) - (d+1)*fh + pad   <- 完全相等
```

因此每个矩形的 x/y/width/height/fill/title/label 都不变。脚本用 `frames_block.py`
按括号配对切出该块做 `cmp`，覆盖 default / `--minwidth 2%` / `--inverted` /
`--ext-buckets 37` / `--width 900` 五种组合。这条不变量把"帧渲染未被 ext 改动"
钉死，任何回归都会立刻失败。

**2. viewer 逻辑校验（`ext_viewer_check.js`，需要 node）**

跑的是 SVG 自带的解码 + 上卷 + 布局算法（不是另写一份实现），17 条断言。
其中 6 条针对墙上时间：

- `wall` 标志必须存在。它为 false 时（裸 `perf record` 的 CLOCK_MONOTONIC 输入）
  标签行**不得出现任何日期**——把开机秒数当 epoch 渲染会声称这份 profile 采于 1970 年
- 轴两端必须是合法日期（否则 SVG 里会显示 "Invalid Date"）、年份合理、区间不倒流
- **Rust 渲染的静态标签必须与 JS 算出的起始时间一致**：两者是独立代码，
  一旦漂移，同一张图上会出现两个不同的开始时间
- 最后一个桶的结束时刻必须正好落在采集结束时刻

以及原有的：

- 全选时 root 计数 == 声明的样本总数
- 全选时客户端算出的 x / width 与静态渲染一致（误差 < 0.15px；静态只保留 0.1px 精度）
- 任意过滤下「子节点计数之和 <= 父节点」
- 时间前后两半的计数之和 == 总数
- 各 CPU 的计数之和 == 总数
- 时间 + CPU 组合过滤的上卷结果 == 直接扫原始格子（**精确性验证**）
- 全不选 CPU 时 root 归零、无负宽度
- 拖拽单次更新耗时 < 16.7ms（60fps 预算）

**3. 面板几何（`ext_geom_check.py`）**

30 条断言，针对已实际出现过的三类缺陷：

- `data-bary` / `data-tbh` 必须等于**实际画出的**框坐标 —— 这几个坐标曾在
  `panels_height`、`render_panels`、`graph.rs` 里各推导一遍且互相漂移 8px，
  导致柱状图画到框外。现已统一到 `ext_ui::panel_geom` 单一来源
- 柱状图基线 = `box_y + hist_h`，最高柱不越框顶、基线不越框底，左右不出轨道
- `hist_h < tb_h`，底部为刻度文字留出 gutter（否则柱子压住 `+0.000s`）
- `ext-status` 不得与上游 `details` 标签同行（后者悬停时会变得任意长）
- 手柄宽度 ≥ 3px、与轨道对齐；hit 区必须精确等于 `data-xpad`/`data-innerw`
  （拖拽的像素→桶换算依赖这一点）
- CPU 格子不越出画布；带标签的格子必须容得下最宽的 id（3 位数塞进 18px 格子
  会渲染成 `104105106` 连成一片）

**4. 刷选手势（`ext_drag_check.js`，需要 node）**

20 条断言，回放指针序列。重点是这条曾经的 bug：**抓住选区边缘会新开一个选区，
导致对侧边缘跳到点击位置**。现在的语义：

| 位置 | 手势 |
|:---|:---|
| 边缘 ±7px | 只移动该边缘，对侧固定（`mousedown` 时不改选区） |
| 选区内部 | 平移整个窗口，宽度不变，到边界钳制而非收缩 |
| 空白轨道 | 新建选区 |
| 单击不拖动 | 复位为全选（否则留下单桶窗口，看起来像图空了） |
| 反向拖动 / 拖过对侧 | 自动归一，选区永不反转 |

用例按 `nb` 比例取点，因此任意 `--ext-buckets` 下都成立（`nb < 20` 时跳过）。

**5. 互斥组合必须报错**：`--ext` 与 `--folded` / `--collapse-only` / `--flamechart`
组合时必须明确拒绝，不能静默忽略。

### 实测数据（供参考）

| 场景 | 帧数 | 格子数 | CPU 数 | 载荷 | SVG | 拖拽 |
|:---|---:|---:|---:|---:|---:|---:|
| 33.6 万样本 / 32 CPU / 200 桶 | 1305 | 33907 | 32 | 131 KiB | 410 KB | 0.45 ms |
| 2 万样本 / **1000 CPU** / 200 桶 | 1410 | 20000 | 1000 | 123 KiB | 535 KB | 0.32 ms |

1000 CPU 时格子自动收缩到 8px x 8 行，右边界 1188px 恰好落在画布内。

### 关键实现约束（改动时注意）

**被 `--minwidth` 剪掉的帧在静态布局里占位**。这曾导致一个真实 bug：客户端把存活
兄弟紧密重排，x 整体左移最多 982px。修法是把父帧的"自有叶质量"按排序位置拆进
**间隙槽**：

- 格子的 key 是**槽位**而非帧号：`0..N` 是"帧 i 之前的间隙"，`N..2N` 是"帧 i 排在其所有子节点之后的自有质量"
- 帧计数由 `cnt[i] = tail[i] + sum(before[c] + cnt[c])` 重建
- 布局时先加 `before[c]` 再放子节点，空洞就回到了静态渲染的位置，且空洞同样参与过滤

改 `ext.rs` 的 `gap_slot` / `deepest_frame` 或 `ext_ui.rs` 的 `recompute` /
`relayout` 时，stage 5 的 x 比对是唯一能抓住这类错位的断言。

---

## 防"假绿"守卫

这个测试**曾经全绿但毫无意义**：语料的 event 记录行带了前导空格（照抄 `stackcollapse-perf.pl` 注释示例时把注释缩进也抄了进去），而 `stackcollapse` 的 `/^(\S.+?)/` 会拒绝并**静默丢弃**整个样本，于是两边都输出空结果，60 个用例"全部通过"。

现在脚本内置三道守卫：

1. Stage 1：参考实现 folded 出 0 个 stack → 判 FAIL 并提示 corpus bug
2. Stage 2：语料折叠为空 → FAIL；默认参数下参考实现画出 < 2 帧 → FAIL
   （注意：非默认参数下 0 帧可能是**正确答案**，例如 `--total 100000000` 会让所有帧低于 `--minwidth` 被合法剪掉，所以帧数下限只对默认参数生效）
3. Stage 4：真实数据 < 100 行 → SKIP 而非假装通过

改动语料时请保持：**event 记录行从第 0 列开始，栈帧行用 Tab 缩进**（真实 `perf script` 就是这样）。

---

## 已知的上游行为（不是 bug，勿"修复"）

这些 quirk 被 Rust 实现刻意保留，单测里有对应用例（`src/daemon/pmu/flame/collapse.rs`）：

| 输入 | 输出 | 原因 |
|:---|:---|:---|
| `a 1 1.0: 1 cycles:` | `a_1_1.0:;foo` | comm 组是 `\S.+?`，至少两字符，单字母命令名会让匹配一直扩张到时间戳 |
| `7f0 (comm-like-line)` | 多出一个名为 `0` 的帧 | `(\w+)` 会回溯：地址退成 `7f`，`0` 成了函数名 |
| `7f0 foo (bar) (/bin/a)` | 帧名 `"foo "`（带尾空格） | 贪婪 `(.+)` 取最右 " ("，`tidy_generic` 再从第一个 `(` 截断 |
| `(anonymous namespace)::bar(int)` | 整帧被丢弃 | rawfunc 以 `(` 开头 → 被当作进程名 `next` 掉 |
| 文件末尾没有空行 | 最后一个样本丢失 | 上游只在空行处结算；`perf script` 总会输出结尾空行 |

---

## 回归失败时怎么定位

脚本会打印前 8 行 diff。要人工复现某个用例：

```bash
cd /path/to/systop
R=tests/flame/reference
BIN=target/x86_64-unknown-linux-musl/release/systop

# stage 1
perl $R/stackcollapse-perf.pl --kernel my.script > /tmp/p.folded
$BIN pmu flame -i my.script --collapse-only --kernel -o - > /tmp/r.folded
diff /tmp/p.folded /tmp/r.folded

# stage 2（注意排序）
perl $R/flamegraph.pl --colors=java /tmp/p.folded > /tmp/p.svg
$BIN pmu flame -i /tmp/p.folded --folded --colors java -o - > /tmp/r.svg
diff <(sort /tmp/p.svg) <(sort /tmp/r.svg)
```

颜色不一致优先怀疑 `src/daemon/pmu/flame/perl.rs`：帧色来自 Perl 自带的 `Perl_drand48`（`srand(sum_namehash(name)); rand(1)`），且 `color()` 里 v1/v2/v3 三次调用都重新 seed 同一个种子，因此三者相等。坐标不一致优先怀疑 `perl::num`（`%.15g` 语义）与 `filled_rectangle`（宽度由**已四舍五入**的 x 值相减得出）。
