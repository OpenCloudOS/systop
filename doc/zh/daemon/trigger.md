# eBPF 触发式告警（Trigger）

[English](../../en/daemon/trigger.md)

Trigger 在 daemon 中通过 eBPF 检测超过阈值的调度、虚拟化和系统调用事件，写入日志并可调用受信任的处理脚本。它不是“无异常就零开销”：tracepoint、map 查询和栈采集仍发生在内核热路径。

## 当前规则

| 规则 | 挂载点 | 触发与输出 |
|---|---|---|
| `sched_delay` | `sched_wakeup`、`sched_switch` | runqueue 等待超过阈值；记录 PID、comm、delay、CPU 和当时占用 CPU 的 `prev` |
| `long_vmexit` | `kvm_exit`、`kvm_entry` | VM exit 处理超过阈值；记录 vCPU、exit reason、时长、guest RIP、info 和内核栈 |
| `long_dstate` | `sched_switch`、`sched_wakeup` | D 状态在**唤醒结束等待时**超过阈值；记录 PID/TID、comm、时长、CPU 和进入等待时的内核栈 |
| `long_syscall` | `raw_syscalls/sys_enter`、`sys_exit` | 选中的系统调用超过阈值；记录调用名/编号、返回值、时长、CPU 和内核栈 |

`hardclock_stuck`、`oom_kill` 和文档中出现的其他未来规则**没有实现**；配置未知名称会告警并跳过。

`long_dstate` 不会在任务一直不恢复时主动报警；当前没有“卡死即报”轮询。`long_vmexit` 需要 KVM tracepoint 和权限，内核栈通过 kallsyms 解析。地址受限或内核栈采集失败时保留可见的降级原因。

`long_syscall` 的 `syscall_ids` 支持名称或编号，名称表按 x86_64/aarch64 区分。raw syscall tracepoint 频率很高，即使最终未达阈值也有过滤成本，应缩小调用/进程范围并实测。

## 配置

```toml
[trigger]
enabled = true
output = "/var/log/systop/trigger.log"
max_size = "10M"
max_files = 5
rate_limit = 100
script_timeout_sec = 10
script_max_concurrent = 4

[[trigger.rules]]
name = "sched_delay"
enabled = true
threshold_us = 10000
filter_comm = ""
exclude_comm = "ksoftirqd,migration"
rate_limit = 100

[[trigger.rules]]
name = "long_syscall"
enabled = false
threshold_us = 10000
syscall_ids = ["read", "write", "fsync", "futex"]
```

- `[trigger].enabled` 默认 false；启用后还需至少一条有效规则。
- 规则省略 `enabled` 时默认 **true**，包括 `long_syscall`。不需要时必须显式 false，不能依赖“热路径规则默认关闭”。
- 阈值默认 10000 µs；`filter_comm` 只保留匹配 comm，`exclude_comm` 是逗号分隔排除列表。
- 规则可覆盖 `rate_limit` 和 `script`；`rate_limit = 0` 表示不限流。
- `max_files >= 1` 表示当前文件加最多 `max_files - 1` 个轮转文件，总数不超过 `max_files`。

Trigger 没有独立 CLI 开关。`daemon start` 的控制参数是 `--config`、`--foreground`、`--clean`，规则都在 TOML 中。

## 线程与日志

独立 `trigger-monitor` 线程通过 epoll 监听规则 ring fd、shutdown eventfd 和 1 秒 timerfd，调用 `drain_and_write()`。不是主线程周期调用旧 `poll_and_write()`。定时器用于收尾/刷新等当前实现路径，不代表已有 D-state 卡死轮询。

日志每行格式：

```text
[YYYY-MM-DD HH:MM:SS.mmm] WARN|CRIT <rule>: key=value ...
```

sched_delay 使用 `WARN` 或 `CRIT`，不会出现 `Trigger sched_delay:` 这样的级别。时间由 ktime 转为墙钟；具体字段以规则实现为准。Replay 默认可读取 `.dat` 同目录的 `trigger.log` 并生成标记，见[回放文档](replay.md)。

## 限流

每个规则使用独立 token bucket，默认每分钟 100 个，规则可覆盖。超限事件被计数而不是全部写盘。

当某次 drain 处理了该规则的**非空事件批次**后，会尝试立即输出抑制汇总；没有独立的“每 30 秒汇总任务”。日志中的 duration 是从首次抑制到本次 drain 的实际时长。

## 处理脚本与安全

脚本只应由管理员审查后配置，daemon 通常以 root 运行，因此脚本拥有同等权限。不要把未审查的自动修复、任意外部命令或含敏感信息的 webhook 直接接入生产。

事件通过限流并写日志后才启动脚本。per-rule `script` 优先于全局脚本；未配置则不执行。stdin 为 `/dev/null`，stdout/stderr 丢弃。脚本必须可执行，并在 `script_timeout_sec` 内退出；超时由 watchdog SIGKILL。达到 `script_max_concurrent` 时跳过新脚本，事件日志仍写入。

通用环境变量：

| 变量 | 内容 |
|---|---|
| `SYSTOP_TRIGGER_RULE` | 规则名 |
| `SYSTOP_TRIGGER_SEVERITY` | `WARN` / `CRIT` |
| `SYSTOP_TRIGGER_TIMESTAMP` | 墙钟时间 |
| `SYSTOP_TRIGGER_FIELDS` | 空格分隔的 key=value 汇总 |
| `SYSTOP_TRIGGER_<KEY>` | 字段名大写后的独立变量 |

字段按规则提供。例如 sched_delay 有 `PID`、`COMM`、`DELAY`、`CPU`、`PREV`；**没有 `TID`，变量是 `PREV` 而不是 `PREV_INFO`**。long_vmexit 常见字段为 `PID`、`COMM`、`VCPU`、`EXIT_REASON`、`DURATION`、`CPU`、`KSTACK`。需要某字段时先在测试事件和规则源码中确认，不要猜。

最小记录脚本：

```bash
#!/bin/bash
printf '%s %s %s: %s\n' "$SYSTOP_TRIGGER_TIMESTAMP" \
  "$SYSTOP_TRIGGER_SEVERITY" "$SYSTOP_TRIGGER_RULE" \
  "$SYSTOP_TRIGGER_FIELDS" >> /var/log/systop/custom-alerts.log
```

非零退出会记录 warning。`total_failed` 只统计 spawn 或 watchdog 线程创建失败，**不把脚本非零退出或超时 kill 计入 failed**。daemon 停止时最多等待正在运行的脚本约 3 秒，之后告警退出，不把等待写成无限阻塞。

## 构建、兼容与验证

```bash
make bpf-trigger
```

四个预编译对象通过 `aligned_bpf!` 嵌入。修改 BPF C 后必须重建并提交对应 `.o`，否则 `include_bytes!` 在编译时找不到文件。

当前只使用 Aya `RingBuf`，没有 Linux 5.4 的 PERF_EVENT_ARRAY 自动降级。加载、verifier、挂载或权限失败时跳过对应规则并告警；需要保留具体错误以区分内核能力和权限问题。

不要把旧文档中的固定纳秒数当成性能结论。验证至少覆盖正常负载、目标异常、限流、脚本超时/并发、日志轮转、replay 标记和优雅停止；`long_syscall` 必须额外测量高系统调用率下的业务开销。内核 map 内存和 BPF 热路径成本不完全体现在 daemon RSS/CPU 中。
