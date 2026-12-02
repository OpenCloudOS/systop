# tests/ps — `systop pmu ps` CLI & dump 测试

验证 `systop pmu ps` 子命令的全部 CLI option（`--input / --config / --dump / --format / --filter / --sort / --limit`），以及 `--dump` 模式下文本 / JSON 输出的数据正确性。

> 交互式 TUI 本身（按键、光标、搜索框等）不在此脚本覆盖范围；为此脚本新增了
> **非交互 `--dump` 模式**，专供自动化测试使用。TUI 路径与 dump 路径共用
> 同一数据加载函数 `load_process_data`，所以数据正确性在此脚本被同时验证。

---

## 目录结构

| 文件 | 说明 |
|:---|:---|
| `ps_option_test.sh` | 主测试脚本（34 断言，10 个用例类别） |
| `common.sh` | 公共断言 + 手写 JSON 解析器（无 `jq` 依赖） |
| `README.md` | 本文档 |

---

## 测试原理

```
                    ┌────────────────────────┐
                    │  systop daemon (short)  │
                    │  mode=period event=cycles│
                    └────────────┬───────────┘
                                 │ 6s foreground
                                 ▼
                    ┌────────────────────────┐
                    │  /tmp/.../pmu-*.pmu     │
                    │  (dict embedded in .pmu)│
                    └────────────┬───────────┘
                                 │
                     `systop pmu ps --dump ...`
                                 │
                    ┌────────────┴───────────┐
                    ▼                         ▼
           ┌────────────────┐       ┌──────────────────┐
           │  text stdout    │       │  JSON stdout      │
           │  (# summary +    │       │  {summary,         │
           │   tabular rows)  │       │   processes[...]}  │
           └────────┬────────┘       └────────┬─────────┘
                    └──────────┬──────────────┘
                               ▼
                    bash + awk 断言（列顺序 /
                    过滤语义 / 错误路径 …）
```

脚本不依赖预先存在的 `.pmu` 文件：每次运行会启动 daemon 采集 `$DURATION`（默认 6s）秒，之后对刚生成的数据文件执行断言，最后清理工作目录（**仅在全部 PASS 时**；FAIL 时保留用于调试）。

---

## 使用方法

```bash
# 先编译 systop（默认 musl release target）
cargo build --release --target x86_64-unknown-linux-musl

# 执行测试（无需参数）
bash tests/ps/ps_option_test.sh

# 或指定二进制 / 采样时长
bash tests/ps/ps_option_test.sh /path/to/systop 10
```

### 参数

| 位置参数 | 说明 | 默认值 |
|:---|:---|:---|
| `$1` | systop 二进制路径 | `target/x86_64-unknown-linux-musl/release/systop` |
| `$2` | daemon 采样时长（秒） | `6` |

### 权限要求

- daemon 需要 `perf_event_open` 权限。脚本检测到 passwordless `sudo` 时会自动提权，否则以当前用户运行（需 `perf_event_paranoid <= 1` 或 CAP_PERFMON）。
- 无需 root 时脚本仍可运行，只要当前用户能采到至少 1 个 sample。

---

## Option 覆盖矩阵

| ID | Option / 场景 | 断言 |
|:---|:---|:---|
| T01 | `--help` | 包含 `--dump / --format / --filter / --sort / --limit` |
| T02 | `--dump` 默认（text） | summary 行 + 列头 + ≥1 数据行 |
| T03 | `--dump --format json` | 顶层结构、`summary.process_count > 0`、`processes[]` 长度 == summary |
| T04 | `--format bogus` | **clap 拒绝，非零退出** |
| T05 | `--sort samples` | `SAMPLES` 列单调非递增 |
| T06 | `--sort pid` | `PID` 列单调非递减 |
| T07 | `--sort comm`（C locale） | `COMM` 列字典序 |
| T08 | `--sort fork_time` | `FORK_TIME` 列单调非递减 |
| T09 | `--limit 5` | 数据行数 = min(5, 总进程数) |
| T10 | `--limit 0`（默认） | 数据行数 = `summary.process_count` |
| T11 | `--filter pid=X` | JSON 数组长度 == 1 且 pid 匹配 |
| T12 | `--filter comm=<exact>` | 所有行 COMM 精确匹配 |
| T13 | `--filter comm~<sub>` | 所有行 COMM 包含子串 |
| T14 | `--filter status=alive` / `status=exited` | 所有行 STATUS 匹配 |
| T15 | `--filter min_samples=N` | 所有行 SAMPLES ≥ N |
| T16 | `--filter status=alive,min_samples=1` | AND 语义（两条件同时成立） |
| T17 | `--filter foo=1` | 未知 key **非零退出** |
| T18 | `--filter pid~123` | `~` 运算符仅限 comm，**非零退出** |
| T19 | `--input /nonexistent.pmu` | **非零退出** |

`ps_option_test.sh` 共 **34 条断言**。全部 PASS 时退出码 0，有任意 FAIL 时退出码 1。

---

## `--dump` 输出格式

### Text（默认）

```
# input=pmu-20260505-003628.pmu processes=1281 events=18266 samples=648 time_start=56693... time_end=56693...
    PID    PPID  SAMPLES  FORK_TIME  MMAPS STATUS   COMM
2688054 2688054      126          0     54 alive    node
 228097 2688054       46 56693603558957042     26 alive    zsh
   3561       1       43          0     45 alive    safe_TsysProxy.
```

- 第 1 行为以 `#` 开头的注释摘要（便于 `grep -v '^#'` 剔除）
- 第 2 行为固定列头
- 后续每行为一条进程记录（空格对齐，COMM 含空格时会是尾列唯一保留字段）

### JSON

```jsonc
{
  "summary": {
    "input_filename": "pmu-20260505-003628.pmu",
    "process_count": 1281,
    "event_count": 18266,
    "sample_count": 648,
    "time_start_ns": 56693586894678037,
    "time_end_ns":   56693610144367866,
    "realtime_offset_ns": 1721219002232817051
  },
  "processes": [
    {
      "pid": 2688054,
      "ppid": 2688054,
      "comm": "node",
      "status": "alive",
      "fork_time_ns": 0,
      "exit_time_ns": 0,
      "sample_count": 126,
      "mmap_count": 54,
      "tids": [2688055, 2688056, ...]
    }
  ]
}
```

- 整行单行 JSON（换行后即 EOF）
- 字段集与 text 一致，额外暴露 `tids[]` / `realtime_offset_ns`
- `status` 只可能为 `"alive"` 或 `"exited"`

---

## 过滤 DSL（`--filter`）

- 多条件逗号分隔，语义为 **AND**
- 支持谓词：

| 谓词 | 示例 |
|:---|:---|
| `pid=N` | `pid=1234` |
| `ppid=N` | `ppid=1` |
| `comm=STRING` | `comm=sshd` |
| `comm~SUBSTR` | `comm~python` |
| `status=alive\|exited` | `status=exited` |
| `min_samples=N` | `min_samples=5` |

---

## 故障排查

| 现象 | 可能原因 | 解决方法 |
|:---|:---|:---|
| `daemon did not produce a .pmu file` | perf 权限不足 / daemon crash | 检查 `/tmp/systop_ps_test_*/daemon.log` |
| T05-T08 sort 断言失败 | 输出顺序变化或列数变化 | 确认 `run_pmu_ps_dump` 未改动列宽 / 列顺序 |
| T12 / T13 无数据 | 采样时长太短，命中进程少 | 传入更长 duration：`bash tests/ps/ps_option_test.sh "" 15` |
| clap 未拒绝非法 `--format` | 未正确配置 `value_parser` | 查 `src/main.rs` 的 `#[arg(long, value_parser = ...)]` |
