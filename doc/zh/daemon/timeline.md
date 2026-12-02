# 调度时间线（`timeline`）

[English](../../en/daemon/timeline.md)

`timeline` 将目标进程的长时间睡眠、D 状态和可运行等待，与同次采集的 PMU 调用栈合并为单文件交互式 SVG。它展示观测到的状态区间，不推断锁持有者或阻塞根因。

## 配置

```toml
[timeline]
enabled = true
target_pids = [1234]
capacity_mb = 64
sleep_threshold_us = 10000
dstate_threshold_us = 10000
runnable_threshold_us = 10000
```

- `enabled` 默认 false，`target_pids` 必填且是非零 TGID，不能超过 `i32::MAX`；去重后最多 1024 个。
- 新线程会纳入目标 TGID，不同 TGID 的子进程不自动跟踪。
- `capacity_mb` 范围为 1–4096；三个阈值必须大于 0，转换为纳秒不能溢出。
- 必须同时启用 `[pmu].enabled = true` 和 `mmap_events = true`，用于历史任务身份、映射和符号。
- 构建需要 `timeline` feature（默认开启）。BPF 对象由 `make bpf-taskstate` 生成并嵌入。旧的 `[pmu].timeline`、`[pmu].timeline_pids` 和 `[taskstate]` 配置已移除。

采集使用普通 sched tracepoint、tracefs 字段配置、perf event array 和 stack-ID map，不依赖 CO-RE 或读取 `task_struct`。是否可用由实际事件、map/helper、verifier 和权限检查决定，不能只用内核版本号或 BTF 是否存在作保证。

## 导出

```bash
systop timeline --input /data/systop/pmu-example.pmu \
  --taskstate /data/systop/timeline-example.taskstate --pid 1234 \
  --from '2026-10-14 16:00:00.000' --to '2026-10-14 16:00:02.000' \
  --output timeline.svg
```

两个输入必须来自同一次采集，导出会校验 boot ID 和 PMU 布局配对。`.taskstate` 固定写在 `[common].output_dir`；PMU 路径可由 `[pmu].output` 显式指定。使用 `--config` 省略输入时，PMU 优先取 `[pmu].output`，否则取目录最新 `pmu-*.pmu`；taskstate 取最新 `timeline-*.taskstate`。

`--tid` 限定单个线程；未指定 `--to` 时使用 60 秒窗口。输出必须是不存在的新文件（`create_new`、0600），不能与输入同 inode。单图上限为 64 MiB、250000 个事件/状态区间、4096 条泳道；超限应缩小窗口或用 `--tid`。

## 环文件与清理

v2 每个槽固定 712 字节：

```text
32B common prefix + 40B observed identity + 608B record
+ 8B checksum + 8B commit + 16B zero padding = 712B
```

写满后按序号回绕覆盖最旧记录。`capacity_mb` 约束活动 writer 的单个环文件；正常清理成功且仅存在受管普通文件时，目录磁盘占用受该值约束。清理失败、符号链接、目录或硬链接都可能留下额外文件，因此不能把它描述为任何异常场景下的绝对目录硬上限。

启动会复用最新兼容环，保留写序号继续回绕；其他匹配的受管旧文件会被删除。删除失败只记录并继续，且没有关闭清理的开关。**首次启动可能删除历史等待记录，需要保留时先备份。** boot ID、PMU pairing 或布局不兼容时会重建当前环。`daemon dryrun` 只报告复用、新建和待清理计划，不执行删除。

## SVG 解读与符号边界

- 只输出达到阈值的 S、D、Runnable 长等待；空白不代表 Running。
- 单击等待区间查看入口栈；单击 Running 查看 CPU 样本火焰图。泳道内拖选只缩放该泳道，Reset 只复位该泳道。
- 环覆盖、事件丢失、未闭合等待和缺失身份会显示为未知或缺失，不补造历史。
- 内核栈使用本次启动的 kallsyms；用户栈根据历史 MMAP 查本地 ELF。ELF 被替换、映射冲突或已覆盖时会保守保留地址和原因。
- S/D 用户入口栈依赖 frame-pointer helper，可能缺失；Runnable 不采入口栈。不进行 DWARF 展开，也不提供 Java/Python/JIT 或 guest 符号。
- CPU 火焰图宽度是样本数，不是函数执行毫秒数；调度运行区间也不是函数精确执行区间。

## 验证入口

```bash
cargo test --test native_symbols
cargo test --lib daemon::pmu::symbol
cargo test --lib daemon::pmu::metadata
node tests/timeline/svg_check.js
python3 tests/timeline/symbol_check.py --perf
```

真实采集验证使用 `tests/timeline/taskstate_live.sh`，需要单独授权的 root 环境和显式绝对路径；不能用 Node 模拟交互或合成 fixture 代替真实浏览器、D 状态或生产负载验收。历史测试日志中的耗时和吞吐不构成当前版本性能承诺。
