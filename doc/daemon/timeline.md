# Timeline

按进程（TGID）/线程和时间窗口导出单文件交互式 SVG。采集由 `[timeline]` 段启用，后端是 taskstate：BPF 记录目标进程的长等待区间，写入独立的 `.taskstate` 文件，导出时与同次采集的 `.pmu` 配对。

## 配置

```toml
[timeline]
enabled = true                 # bool 开关，默认 false
target_pids = [1234]           # 必填，正数 TGID 列表
capacity_mb = 64
sleep_threshold_us = 10000
dstate_threshold_us = 10000
runnable_threshold_us = 10000
```

`enabled` 是唯一开关。`target_pids` 必填，目标进程内新线程即时纳入过滤，不同 TGID 的子进程不自动跟踪。启用时 PMU 采样必须开启并保留任务/MMAP 元数据（`[pmu].enabled = true`、`mmap_events = true`），符号解析依赖 `.pmu` 的历史身份与映射。

构建需要 `timeline` feature（默认开启；只开 `pmu` 时不编译 timeline 子命令与采集模块），BPF 对象由 `make bpf-taskstate` 生成并在编译期嵌入。旧的 `[pmu].timeline` / `[pmu].timeline_pids` 和 `[taskstate]` 段均已移除，配置中出现会直接报错。

## 导出

```sh
systop timeline --input /data/systop/pmu-example.pmu \
  --taskstate /data/systop/taskstate.taskstate --pid 1234 \
  --from "2026-10-14 16:00:00.000" --to "2026-10-14 16:00:02.000" \
  --output /data/systop/timeline.svg
```

`--input` 与 `--taskstate` 必须来自同一次采集（boot_id 与 PMU 布局配对校验）。采集文件固定写在 `[common].output_dir`：`pmu-<YYYYMMDD-HHMMSS>.pmu` 与 `timeline-<YYYYMMDD-HHMMSS>.taskstate`，不接受自定义输出路径。给了 `--config` 时可省略两个输入，分别取该目录下最新的 `pmu-*.pmu` 与 `timeline-*.taskstate`。`--tid` 限定单个线程；未指定 `--to` 时窗口为 60 秒。输出必须是新文件（`create_new`、0600），不能与任一输入同 inode；SVG 上限 64 MiB、250000 个事件/状态区间、4096 条泳道，超限需缩小窗口或用 `--tid`。

## 长期部署与磁盘上限

`.taskstate` 是**定长记录的固定环**：v2 每槽 712 字节（`RECORD_SIZE=608` + 前缀/身份/校验/提交字段），`slot_offset(seq) = slots_offset + ((seq-1) % capacity) * slot_size`，写满后回绕覆写最旧记录。`capacity_mb`（默认 64，上限 4096）就是**整个 timeline 的磁盘硬上限**。

为避免重启累积文件，启动采用单文件复用：

- 复用 `[common].output_dir` 下按 mtime 最新的 `timeline-*.taskstate`，保留 `write_seq` 继续回绕写入，磁盘恒定只有 1 个文件；没有文件时才用新的 `timeline-<YYYYMMDD-HHMMSS>.taskstate` 创建。`--clean` 先由 `clean_output_dir` 清空目录，因此必然新建。
- **自动删除旧数据**：启动时删除除复用目标外的所有 `timeline-*.taskstate`。删除范围严格限定为该目录下非递归、匹配前缀后缀的普通文件；符号链接、目录、硬链接以及 `.pmu` / `.dat` / `trigger.log` 等其它产物一律不动。删除失败只记日志、不阻断启动。
- **配对失效自愈**：机器重启（`boot_id` 变化）、PMU 被 `--clean` 重建（`Pairing` 变化）或 `capacity_mb` 调整导致文件头不兼容时，自动删除该环并用本次身份重建、继续采集，不阻断无人值守运行；被丢弃的已保留记录数写入日志。v1 只读文件、未发布写入覆盖、权限或头部损坏等错误不会被吞掉，仍按原语义报错。
- **部署前确认**：`daemon dryrun`（含 `--json`）在 `taskstate` 的估算里报告硬上限、复用/新建路径、现存分段数与待删除数量，**只报告不删除**；`daemon start` 的 stdout 打印 `[REUSED]` / `[NEW]` 与清理汇总，每个被删文件有 `reason=legacy` 日志，重建有 `reason=incompatible` 日志。没有「关闭清理」开关——那会让磁盘重新失去上限；需要更大容量只能调 `capacity_mb`。

因此升级部署时应预期：目录里已有的多个历史分段会在**第一次启动**时被收敛为 1 个，历史等待记录随之丢失；如需保留请先自行备份。

在浏览器中直接打开 SVG。单击等待区间显示入口栈，单击 Running 显示 CPU 样本火焰图；在泳道内拖选只缩放该泳道，每条泳道下方有自己的时间轴刻度，右侧 Reset 只恢复该泳道。输出只显示观测事实，不推断锁持有者、阻塞原因或性能结论。

## 记录语义与边界

- 只输出达到阈值的真实长等待区间（S / D / Runnable），空白是未观测覆盖，不补成 Running；PMU 样本作为独立热点素材。
- `.taskstate` 是独立定长环，环覆盖、未闭合等待、丢失记录与缺失栈不能推断成完整历史；只覆盖已采集且未被覆盖的历史。
- 未采集的窗口起点、线程身份不足、事件丢失及采集重启都显示未知或缺失，不补造。
- 内核栈按本次启动的 kallsyms 解析，用户栈按历史 MMAP 查本地 ELF；必须使用采集时匹配且未被替换的 ELF，guest 地址不套用宿主符号。
- S/D 用户入口栈依赖 BPF frame-pointer helper，可能缺失；Runnable 当前不采入口栈；不进行 DWARF 展开。
- 调度运行区间不是函数的精确执行区间；CPU 火焰图宽度是样本数，不是函数毫秒数。

## 原生符号解析

导出分为读取素材、重建线程状态、批量解析调用链、关联与渲染四个阶段。`metadata.rs` 与 `pmu convert` 共用原始多代任务/FIFO 读取；convert 保留原有筛选策略，timeline 使用历史身份与半开区间。

`symbol.rs` 使用 `blazesym 0.2.6`，生产不调用 `perf` 或名称还原子进程、不联网。用户栈按历史 MMAP 计算文件偏移，内核使用本次启动的 kallsyms。同文件地址去重后批量查询，每批最多 4096 个地址；一个模块处理结束后释放其库缓存。火焰图按模块及函数起点聚合，入口栈显示偏移和原始 IP；D/S 入口不会计作 CPU 样本。

采集重启会写入零时间启动快照，并保留旧运行时 MMAP。符号加载在时间排序及窗口裁剪前检查原始 FIFO：同一任务身份的后写零时间快照若与旧映射在文件、重叠位置的文件偏移或可执行属性上矛盾，重叠范围内所有历史请求均返回原始地址，原因是 `zero-time snapshot conflicts with historical mapping`。两个矛盾的零时间快照也按此处理；相同来源的重复/分段映射不算冲突，正常启动快照后带时间的重映射保持解析。冲突索引按代际隔离，缓存不会绕过检查；窗口外记录仍可作为歧义证据，但不参与窗口内的普通时间推进。

现有格式没有每份快照的准确时间，最近会话边界和文件创建时间不能代替它；已覆盖或清理的旧映射也无法恢复。即使后来出现可信更新，本期仍对该代际已确认的冲突范围保守降级，不猜测冲突发生时刻。歧义预处理总扫描/重叠候选预算为 1000000，耗尽时相关代际返回 `snapshot conflict analysis budget exceeded`，不提交部分结果。区间加载时合并，逐帧查询采用二分；该预算不限制完整 MMAP FIFO 读取或整个解析器 RSS。

允许库自动发现、打开可信的本地 debuglink、build-id 调试文件及 `.dwp`，不对调试文件逐一审核。保留库 debuglink CRC 校验，调试解析失败时降级到 ELF 符号表；没有 debuglink 时补充匹配 build-id 的文件。主 ELF 路径/大小/导出中身份变化仍检查，但这不是恶意 ELF/debug 输入的隔离环境，也不提供整个解析器的硬内存上限。

保留已经存储的 callchain 地址，与 convert 一致，不统一减一或补做展开。当前验证范围是函数级，源码行、inline、Java/Python 语言栈、JIT 和 guest 符号不在本期。kallsyms 后端目前不返回内核模块名；不同符号起点仍不合并，不宣称与所有 perf 版本策略完全一致。

复验入口：`cargo test --test native_symbols`、`cargo test --lib daemon::pmu::symbol`、`cargo test --lib daemon::pmu::metadata`、`node tests/timeline/svg_check.js`。显式批量测量：`cargo test --lib measure_native_symbol_batches -- --ignored --nocapture`。

重启快照修复回归：`cargo test --lib snapshot_`、`cargo test --lib stack_cache_`，使用实际 `.pmu` FIFO、嵌入文件名字典及本地 ELF，覆盖重启前后、偏移/属性差异、部分重叠、窗口外证据、PID 复用、缺身份和缓存。2026-10-14 本机 debug 测试中，4096 个完全重叠映射触及百万预算约 85 ms；同规模非重叠约 2.5 ms（不含 FIFO 读取、ELF 解析和输出）。复验命令：`cargo test --lib bounded_snapshot_analysis_never_returns_partial_conflicts -- --nocapture`。

验收边界：当前对照样例没有覆盖 PLT/IFUNC、全部别名/零长度符号规则或调用链返回地址边界，不能称为完成全量 perf 兼容。真实 Java/Python 语言栈与多线程生产采集未验收。默认及 PMU-only 构建通过；额外 daemon-only 检查在既有 `runtime.rs` 对无条件 PMU 引用处失败，本次未修改该无关文件。

函数对照入口：`python3 tests/timeline/symbol_check.py --perf`，生成受控 perf.data 而不做在线采样。当前 perf `5.4.241-1 (distro build)` 下，六类样例的原始函数名、IP、偏移和 DSO 全部一致；C PIE/非 PIE/DSO 与模拟 Rust legacy 名称还原一致。Rust v0 在此旧 perf 中仍显示 mangled 名称，blazesym 已还原；C++ blazesym 保留参数类型，而该 perf 省略参数。对照会以非零退出码报告这些真实差异，不删除签名来伪造通过。legacy 样例是显式导出的 legacy 编码符号，不是修改稳定编译器配置生成。

本机 100000 个一帧请求、2 个不同地址的 debug 测试（`target/native-batch-measure.log`）：三次整批耗时 **674,081 / 654,334 / 701,768 µs（0.674 / 0.654 / 0.702 s）**，被跟踪测试进程整体 `elapsed=2.76 s`、`peak_rss_kib=228,552`（≈223 MiB）。`target/native-batch-strace.log` 只有 1 次 `execve`（被跟踪进程自身），无符号解析子进程。数值为 debug 构建且包含输出帧分配，不含完整 FIFO 读取、ELF 解析或真实导出流程；不是 daemon 开销或吞吐保证。后两轮较快主要来自文件页缓存较热，不是跨导出的结果缓存命中。

2026-10-13 blazesym 接入阶段（本次快照修复前）musl、fat LTO、`release-nosym` 实测：接入前同树基线 8,003,072 字节，当时产物 8,883,712 字节，净增 **880,640 字节（0.84 MiB，11.0%）**；无 INTERP/NEEDED 动态依赖。该值是当时完整产品构建差异，不是依赖包大小。

该接入阶段共享模块按不含空行/行注释/测试的统计：`metadata.rs` 约 126 行生产代码，`symbol.rs` 约 503 行；符号模块高于初估，主要增加了结构化详情、分批、build-id 补充及失败降级。测试和生成物另计。

2026-10-14 含重启快照歧义修复后重新构建：8,912,384 字节，相对同树基线 8,003,072 字节净增 **909,312 字节（0.87 MiB，11.4%）**。

## 采集实现

采集使用预编译普通 sched tracepoint（sched_switch / wakeup / wakeup_new / process_fork / process_exit）、运行时 tracefs 字段配置、perf event array 和 stack-ID 双入口栈。不修改内核，不读取内核 BTF、头文件或 `task_struct`，不在目标机调用 clang；不按内核版本号放行，由事件、格式、map/helper、verifier、权限和真实双栈自检共同决定支持情况，失败保留底层错误。`dryrun` 只做静态检查与资源估算。

协议 v2 使用线程/进程观测代际、原始 start_ticks、确认时间和来源，不伪造精确内核出生时间。608 字节记录 + 40 字节身份前缀构成 712 字节固定槽；v1 只读，writer 拒绝续写 v1。身份不确定或文件完整性损失时，等待与 PMU 分泳道，用户栈保留地址和原因。

采集时先启动目标负载并等待 `READY pid=...`，再把该 PID 写入 `[timeline].target_pids`，daemon 初始化后通过负载 stdin 发一个字节开始；不要把旧 PID 硬编码到下一次采集。

以下为开发期间的历史实测与回归记录，部分数字来自早期 `[pmu].timeline` 全事件实现，不代表当前 `[timeline]` 后端的验收结果。

### 负载与复验

`tests/timeline/workload.c` 保留 `sleep`（1 ms）、`yield`、`pingpong`，新增 `longsleep`（50 ms `nanosleep`，`block_a → block_b → block_c` noinline 用户调用链）和 `runnable`（同进程主线程加一个忙循环线程，绑定当前允许集合中的同一个 CPU）。线程使用独立 volatile 计算结果，停止条件使用创建前初始化、之后不修改的单调时钟 deadline；没有多线程共享写入 sink 或停止标志。两线程产生真实 CPU 竞争，但不保证所有内核/机器都产生超过 10 ms 的 Runnable；必须以采集内容为准。两种新增模式都没有制造 D 状态；D/I/O 阻塞需要另行授权的真实场景验收。

不需要 root 的编译与语法检查：

```sh
mkdir -p target
cc -std=c11 -O2 -g -Wall -Wextra -Werror -pthread \
  -fno-omit-frame-pointer -fno-optimize-sibling-calls \
  tests/timeline/workload.c -o target/timeline-workload-taskstate
bash -n tests/timeline/taskstate_live.sh
target/timeline-workload-taskstate longsleep 0.2
target/timeline-workload-taskstate runnable 0.2
printf x | target/timeline-workload-taskstate longsleep 0.2 gated
```

真实 live 采集需单独批准并显式以 root 执行；脚本自身不调用 `sudo`，不安装工具，不修改 tracefs/sysctl。`bash tests/timeline/taskstate_live.sh` 接受原生测试二进制和 workload 的两个绝对路径，按 `longsleep`、`runnable`、`pingpong` 各运行未采集、PMU-only、PMU+taskstate 的 2 秒对照；不调用全局 daemon start/stop，不读写全局 daemon PID/status，保留本次独立目录、measurement.json 与日志，失败只回收本次创建的进程与组件，不清理旧数据。额外 `TASKSTATE_MODE=lifecycle` 在 gated 放行后新建长 S 线程与不同 TGID 子进程，全环断言只落盘目标线程。不能将旧 CLI daemon 参数直接用于该 wrapper。

daemon CPU/RSS 不包含 BPF kernel map 内存，CPU 时间也不是包含内核 BPF 执行成本的系统总开销；RSS 若周期抽样只能报告抽样峰值。CPU tick 分辨率为 10 ms，小于分辨率的差异不可解释为零开销。未采集基线应重复报告吞吐分散，不删除离群结果，不把单轮结果当性能保证。下方新增结果是 debug 构建的单轮功能/容量与对照观察，尚未完成稳态、多轮及 BPF 系统总开销验收。

历史 iterator 方案失败记录（当前普通 tracepoint 方案不再使用该后端）：新增负载已通过 `cc -fsyntax-only` 的 `-Wall -Wextra -Werror` 检查；本机 `5.4.241-1 (distro kernel)` 的 root 隔离 gated 采集未通过目标身份标定：多次迭代仅访问约 214 个对象，未发现仍存活的目标。流式身份记录试验还观察到 `bpf_seq_write` 返回 `EOVERFLOW`；BTF/CO-RE 和运行内核的 helper ID 已核实，但迭代未发现目标的根因尚未定位。保持未验证身份拒绝启用，不将这个失败报告为真实采集通过。独立路径吞吐/开销、长等待捕获、真实入口栈和 D 状态仍未验收。真实 SVG 与模拟 fixture 必须分开检查；不因真实负载没有 D 而补造 D，不用 PMU 热点栈代替长等待入口栈。

2026-10-14 最终回归：默认 `--lib` 串行测试 **587 passed / 8 ignored**，默认二进制测试 **593 passed / 8 ignored**；taskstate 最小组合 `--lib` 串行测试 **456 passed / 8 ignored**。默认 `cargo check --all-targets`、taskstate 与 PMU+trigger 最小组合的 `--lib --bins` 均通过；没有宣称最小组合的 examples 全部通过。稀疏回归覆盖双文件配对、窗口外入口、历史符号降级、空结果、一万条重复栈去重及 JavaScript 模拟交互。手动 `host_btf_preflight` 通过，`release-nosym` 构建通过；`clang -O0 -Wno-unknown-attributes tests/timeline/taskstate_state.c -o target/taskstate-state-check && target/taskstate-state-check` 直接包含 BPF C 的用户态状态模拟通过。这些不代表真实采集、采栈或吞吐已验收。

后续审查补充：`query.rs` 原 PMU 样本泳道匹配仅使用 TID 和允许相邻 tick 的身份比较，已通过两条失败回归重现跨代际误归因及多候选首匹配问题。现匹配要求相同历史任务代际和生命周期，且只有唯一候选才合入等待泳道，否则保留独立样本泳道。timeline 定向回归 **25 passed / 2 ignored**，taskstate 定向回归 **25 passed / 3 ignored**，默认 `cargo check --all-targets` 通过。项目原有 `src/collector/task_iter_backend.rs` 已检测部分 5.4 回移内核的任务列表截断；这支持继续调查内核迭代完整性，但不是本次失败根因已被证实，也不能将其 procfs 降级直接用于精确纳秒任务身份。

浏览器实测尚未完成：经批准已下载 `@playwright/cli` 和 Firefox 到 `target`，但浏览器启动因缺少 GTK3 / cairo-gobject2 系统库失败。未擅自安装系统依赖或绕过依赖检测；需解决系统依赖后再进行真实 SVG 浏览器交互和截图验收。Node 模拟回归不能替代实际浏览器测试。

### 普通 tracepoint / v2 实测（2026-10-14）

未修改内核、清除原孤立 PID 对象或重启。本机仍为 `5.4.241-1 (distro kernel)`；实际加载普通事件、双栈自检和隔离采集通过。此前两次 self-test MIN 哨兵失败的对象未包含 probe 执行分支，已同步重建；另一次长 S 空文件由 perf RAW 的 4 字节尾部对齐误判引起，已补精确长度及环边界回归。Aya 的 CPU0 perf attachment 对普通静态 tracepoint 使用事件级共享 BPF 数组，不应为每 CPU 重复挂同一程序。

9 组独立 2 秒原始产物保留在 `target/taskstate-validation.qARztW`。每行三项依次是 baseline / PMU-only / PMU+taskstate：

| 负载 | 吞吐（次/s，近似） | 测试进程 CPU（s） | 抽样峰值 RSS（KiB） |
| --- | --- | --- | --- |
| longsleep | 20 / 20 / 20 | 0.00 / 0.02 / 0.02 | 10144 / 1124256 / 1125820 |
| runnable | 7923 / 7639 / 7565 | 0.00 / 0.01 / 0.03 | 10292 / 1123844 / 1125284 |
| pingpong | 46962 / 51324 / 64287 | 0.00 / 0.01 / 0.00 | 10576 / 1124252 / 1125008 |

longsleep 实际写入 40 条长 S，包含真实内核/用户入口地址链；runnable 写入 151 条长等待。两种 2 秒 SVG 分别为 52802 / 157518 字节。pingpong 完成 128576 次往返，等待均未达 10 ms 输出阈值，写入 0 条等待；PMU 素材仍独立展示，2 秒 SVG 为 69696 字节，200 ms SVG 为 **32856 字节（小于 1 MiB）**。三组 taskstate 文件报告输出/LOST、栈、身份、转移、解码及写入损失均为 0；这不是丢弃素材后人为降低数据量。

最新 debug CLI 对真实 pingpong 双文件的毫秒精度 200 ms 导出（`200ms-measured.svg`）耗时 **0.47 s**，`/usr/bin/time` 峰值 RSS **27656 KiB**，输出 **32856 字节**；该测量包含 CLI、元数据读取、符号与 SVG 写入，不是 daemon RSS。真实 SVG 的 Node 稀疏交互回归通过，但没有浏览器截图。

候选 map 最多 4096 项，按秒维护，5 秒仍未确认的候选被丢弃并累计 transition_missed；不能据此恢复首次等待。观测缓存最多 32768 个代际，容量不足计损并淘汰，不使采集无限增长或将旧代际合并。

额外 `target/taskstate-portable-lifecycle-20261014-1` 验证 gated 后新增线程：TGID 4093800、线程 4093945，长 S 双栈实采成功，共 80 条等待；不同 TGID 子进程 4093944 在全环中无记录，所有损失计数为 0。

以上 RSS 大部分来自已有 PMU 元数据布局，本次 `.pmu` 为 1128288256 字节；它不是 taskstate 的额外 RSS。栈 map 固定 16384 × 32 地址，不复用槽，容量耗尽和真实 helper 错误保持可见；短 S/D 仍有入口采栈成本。单轮 pingpong 吞吐上升体现调度/环境离散，不能推断开启 BPF 会加速应用。未测稳态/P99、内核 BPF 总 CPU、栈容量压力、真实 D、CPU 热插拔和无 BTF/不同能力环境；不声明全内核覆盖。真实浏览器仍因上述缺库阻塞，未安装或绕过检测。

最终补充回归：默认 `--lib` 串行 **604 passed / 8 ignored**，taskstate 定向 **33 passed / 3 ignored**，timeline 定向 **32 passed / 2 ignored**；默认 `cargo check --offline --all-targets` 与 taskstate 最小组合 `--lib --bins` 通过。v1只读/v2复用、崩溃恢复、代际歧义、首次 Runnable、退出竞争、真实 C 状态机及模拟 JavaScript 回归均有覆盖。新增 v2 合成双文件通过实际 reader、导出和 Node 闭环；合成数据不计作实采。整文件损失使等待用户栈保守降级，独立 PMU 样本仍按自身生命周期解析。

停止边界为 worker 进入收尾、禁用 hook 前冻结的单调时钟时间，不是调用者发出停止通知的精确时刻。解绑后完成事件、未完成上下文和文件 `session_end_wallclock_ns` 共用该边界，裁剪后重新检查各状态阈值；新增固定结束时间、重复收尾和晚完成/未完成区间一致性回归。BPF Config 保持 144 字节，未为文件时间裁剪新增 ABI。此次未重跑 root live 启停竞态；上方实采数据来自此前产物，不视为此次截止时间修改的 live 验收。

`make bpf-taskstate` 只重建对应对象；最终对象无 BTF/CO-RE 段，仅普通 sched tracepoint 与 map 重定位，helper ID 为 1/2/3/4/5/8/14/16/25/27，最大栈偏移为 168 字节。实际 C 状态机 LLVM 模拟通过 `-Wall -Wextra -Werror`。再次用已下载的 Playwright/Firefox 启动仍因缺少 GTK3 / cairo-gobject2 失败；未安装系统依赖，未绕过检测，无浏览器截图。Node 通过不计作浏览器验收。
