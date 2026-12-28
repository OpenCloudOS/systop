# eBPF 子系统

[English](../en/ebpf.md)

systop 使用 **C 编写 BPF 程序、clang 预编译、Aya 在用户态加载**的方式。当前 `Cargo.toml` 使用 Aya 0.14 与 aya-obj 0.3；用户态不依赖 libbpf C 库，但重新构建 BPF 对象仍需要支持 BPF target 的 clang。

## 当前程序

| 程序 | 用途 | 文档 |
|---|---|---|
| `task_iter.bpf.c` | 内核任务枚举，procfs 之外的进程后端 | [Process](daemon/process.md) |
| `sched_delay.bpf.c` | 调度等待超过阈值 | [Trigger](daemon/trigger.md) |
| `trigger_long_vmexit.bpf.c` | 长 VM exit 与内核栈 | [Trigger](daemon/trigger.md) |
| `trigger_long_dstate.bpf.c` | 长 D 状态等待 | [Trigger](daemon/trigger.md) |
| `trigger_long_syscall.bpf.c` | 受筛选系统调用的长耗时 | [Trigger](daemon/trigger.md) |
| `bio_latency.bpf.c` / `runq_latency.bpf.c` | I/O 和 runq 延迟直方图 | [Latency](latency.md) |
| `kvm_exit_stat.bpf.c` | 按架构统计 VM exit 原因 | [模块指标](modules.md) |
| `oncpu_runtime.bpf.c` | `sched_switch` 累计每 CPU、每 TID 的运行时间 | [模块指标](modules.md) |
| `taskstate.bpf.c` | 目标线程长等待与入口栈 | [Timeline](daemon/timeline.md) |

仓库中**不存在**旧文档所述的 `bpf/process_monitor.bpf.c` 或 `src/collector/ebpf_backend.rs`。当前进程后端 selector 实际只有 `task_iter` 和 procfs；不要根据残留注释推断还有一个独立 eBPF 进程后端。

## 构建与嵌入

```bash
make bpf                 # 全部对象
make bpf-taskstate       # 只重建 taskstate
make bpf-trigger         # 只重建 trigger 对象
make bpf-latency         # bio / runq
make bpf-kvm-exit        # x86_64 与 aarch64 两份 KVM 对象
```

对象文件随仓库提交，并由 `include_bytes!` 在 Rust 编译期嵌入。普通用户构建 systop 不需要在目标机调用 clang；只有修改 BPF C 源码后才需要重建对象。

`include_bytes!` 只保证字节对齐，Aya 的 ELF 解析需要更高对齐，因此源码使用显式对齐 wrapper / `aligned_bpf!`。不要在新增加载路径中直接假设字节数组天然满足 ELF 对齐。

`ebpf` feature 默认开启。可构建不含 eBPF 的实时版本：

```bash
cargo build --no-default-features --features top
```

`trigger`、`timeline` 等 feature 还会拉入 `ebpf`；定制 feature 组合时以 `Cargo.toml` 和实际编译结果为准。

## 加载与可用性

典型流程是读取嵌入 ELF、创建 map、加载程序、通过 verifier、挂载 tracepoint/iterator，并执行必要的自检。任一必要步骤失败时保留底层错误并禁用该能力；不能把所有失败都写成同一种权限不足。

- **task_iter：** 文档基线为 Linux 5.8+，实际还取决于内核配置、发行版回移和任务迭代完整性。
- **Trigger：** 当前使用 Aya `RingBuf`，没有 Linux 5.4 的 PERF_EVENT_ARRAY 自动降级；失败时跳过对应规则并记录告警。
- **Timeline：** 使用普通 tracepoint 和 tracefs 配置，不读取内核 BTF 做 CO-RE；支持情况由实际事件、helper、map 和 verifier 决定。
- **Latency：** 固定 block/sched tracepoint，未实现 fentry 替代路径。

## 权限与资源

通常使用 root，或按内核和发行版策略配置 `CAP_BPF`、`CAP_PERFMON`、必要的 `CAP_SYS_ADMIN`。lockdown、`RLIMIT_MEMLOCK`、tracefs 和内核配置也会影响加载。不要只检查 `perf_event_paranoid`。

eBPF 内核 map 内存不计入 daemon 用户态 RSS；daemon CPU 时间也不等于系统为 BPF 热路径支付的全部成本。权限错误、verifier 错误和事件丢失应分别报告。

## 验证

```bash
cargo test --lib
cargo test --test native_symbols
```

这些测试包含大量合成 fixture，不能替代真实 root 采集。真实验证应使用对应测试脚本，在明确授权的测试机运行，并保留日志、丢损计数和内核信息。历史文档中的固定微秒数、旧 Aya 版本对象大小或单次测试结果不构成当前版本性能承诺。
