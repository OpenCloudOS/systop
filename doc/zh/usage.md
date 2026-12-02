# systop 使用指南

[项目首页](../../README.zh-CN.md) · [English](../en/usage.md)

## 安装和环境要求

从[首页](../../README.zh-CN.md#快速开始)下载与你的 Linux 架构匹配的静态二进制。可直接运行 `./systop`，也可用 `sudo install -m 755 systop /usr/local/bin/systop` 安装到 `PATH`。下文假定使用后者，并从仓库根目录运行配置示例。

从源码构建需要 Rust 1.88+、C11 编译器和目标架构的 musl 工具链；CentOS 7 自带的 GCC 4.8.5 不能直接构建 `mimalloc`。`make release` 默认目标为 x86_64；构建其他目标时显式指定，例如 `make release TARGET_TRIPLE=aarch64-unknown-linux-musl`。静态产物位于 `target/<triple>/release/systop`。

| 能力 | 条件 |
|---|---|
| 实时总览、普通快照和模块回放 | 基础内核要求为 Linux 4.4+。普通用户可读本机指标和有读取权限的录制文件 |
| 后台录制 | `daemon start/stop/status` 需要 root。普通用户能运行 `dryrun`，但报告会将缺少 root 列为阻断项 |
| PSI | Linux 4.20+ 且启用 `CONFIG_PSI` |
| eBPF 功能 | `lat`、trigger 和 task_iter 的文档基线为 Linux 5.8+；timeline 使用普通 tracepoint 并显式关闭 BTF，由实际事件、helper、verifier 和权限检查决定可用性 |
| 硬件性能计数器 | 取决于 CPU、vPMU 和内核 perf 权限。非 root 访问受 `perf_event_paranoid` 或 `CAP_PERFMON` 限制 |

**旧内核实测不是完整支持承诺。** 在 CentOS 7.9（`3.10.0-1160`）上，基本采集、快照、daemon 和 cgroup v1 可用；PSI 为 `null`。无 vPMU 时 daemon 可从硬件 `cycles` 回退到软件 `cpu-clock`，但 `msr` 缺失的计数器显示 `N/A`。用户态调用栈可配合帧指针和 MMAP 记录解析；缺少 BTF 时不要依赖 eBPF 功能。

### 仅有文本通道时传输文件

优先使用下载或 `scp`。若目标环境只允许粘贴文本，在发送端生成校验和并分片，在接收端的**空目录**按原名保存全部片段后再还原。以下使用 GNU 工具：

```bash
sha256sum systop > systop.sha256
gzip -c systop | base64 -w0 | split -b 50000 - part.
```

```bash
export LC_ALL=C
cat part.* | base64 -d | gzip -dc > systop
sha256sum -c systop.sha256 && chmod +x systop
```

将校验和也传给接收端；不一致就重传。没有 `base64 -w0` 时，用 `base64 | tr -d '\n'`。取回录制时可用同样流程，将 `systop` 换成 `.dat` 或 `.pmu` 文件，不需要 `chmod`。Base64 会增加约三分之一体积；大文件不宜用此方法。

## 录制和回放

仅看本机无需启动服务：`systop` 打开总览；`systop cpu` 看每核负载，`systop vmm` 看 KVM 宿主机，`q` 退出。所有指标和快捷键见[模块说明](modules.md)和[键位表](keybindings.md)。

1. 选择并保存一份配置：[性能分析](../../config-perf.toml)已开启模块与 PMU 采样；[虚拟化宿主机](../../config-virt.toml)的 `[module].enabled` 默认为空，要回放 CPU 和虚拟机指标，先将其设为 `["cpu", "vmm"]`。检查 `[common].output_dir`、`.dat` 保留上限和 PMU 预分配空间；两个示例的输出目录都是 `/data/systop`。
2. 用同一份配置预检，通过后启动。以下假设使用性能分析配置：

   ```bash
   sudo systop daemon dryrun --config config-perf.toml &&
     sudo systop daemon start --config config-perf.toml
   sudo systop daemon status
   ```

3. 录到目标时段后，在测试环境可用 `sudo systop daemon stop` 停止并刷盘。用实际生成的文件和其中的时间回放，例如：

   ```bash
   systop replay --from '2026-01-01 12:00:03' /data/systop/systop-20260101-120000.dat
   ```

按 `t` / `T` 逐帧前进或后退，空格播放或暂停，`b` 跳到指定时间。若有触发日志或快照标记，`]` / `[` 可跳到相邻事件。配置修改、轮转和保留策略见[配置参考](daemon/config.md)，键位和标记文件见[回放指南](daemon/replay.md)。不要为了停止录制使用 `--force`；强停会跳过刷盘。

需要单次快照而非持续录制时，用 `systop snapshot --format json -o -` 输出到标准输出；`--stacks` 另外采集 D 状态进程内核栈，需要 root。详见[快照](snapshot.md)、[触发规则](daemon/trigger.md)和[线程调度时间线](daemon/timeline.md)。

## PMU 导出与扩展火焰图

录制时需已开启 `[pmu].enabled` 并采到调用栈；仅有 `.dat` 不能补出函数热点。在装有 Linux `perf` 的分析机上，选与回放相同的时间窗，将下面的路径和时间换成实际值：

```bash
systop pmu convert -i /data/systop/pmu-20260101-120000.pmu \
  --from '2026-01-01 12:00:03' --to '2026-01-01 12:00:10' -o peak.data
perf script -F comm,pid,tid,cpu,time,event,ip,sym,dso -i peak.data > peak.script
systop pmu flame -i peak.script --ext -o peak.svg
```

用浏览器直接打开 `peak.svg`。拖动时间轴选择区间，双击复位；单击 CPU 切换，双击仅看该核。SVG 可离线交互；`--ext-buckets N` 调节时间粒度（默认 200 桶）。时间轴标出生成时的时区；缺少墙钟时间的输入只显示相对偏移。需要普通火焰图时去掉 `--ext`；只想看函数排名则运行 `perf report -i peak.data`。

- **缩小范围：** `pmu convert` 支持毫秒级起止时间、`--cpus 0-3` 或 `--numa`；`replay` 的起止时间只精确到秒。无需导出就能用 `systop pmu ps --input <文件> --from '<起始时间>'` 浏览进程树。
- **有样本却显示 `[unknown]`：** 确认采集时 `mmap_events = true`，并保留原路径上的 ELF 和共享库。`.pmu` 存的是指令地址和映射，导出的 `perf.data` 没有 `PERF_RECORD_BUILD_ID`；仅补 build-id 缓存不能找回已移走的二进制。
- **只有叶子函数：** 检查目标程序是否省略帧指针；必要时为下次录制开启 `live_dwarf_unwind`。先用 `dryrun` 检查旧文件能否复用；`--clean` 会删除已有录制，不是无损重启。
- **看起来没有样本：** `pmu ps --dump` 默认不统计 `SAMPLES`，需加 `--samples`；CPU 过滤过窄也可能只导出少量样本或映射。先用 `perf script -i peak.data` 检查导出内容。

采样参数、虚拟机过滤及 ring buffer 见 [PMU 指南](daemon/pmu.md)；事件和用户态符号解析见 [perf 说明](daemon/perf.md)。

## 部署、开发与开销测量

- **部署：** [部署手册](skills/systop-deploy/SKILL.md)覆盖预检、磁盘预算、systemd 托管和回滚。若用 CodeBuddy，可从仓库根目录将 `doc/zh/skills/systop-deploy` 复制到 `.codebuddy/skills/`（项目级）或 `~/.codebuddy/skills/`（用户级）。手动部署不依赖 AI。
- **开发：** `make build`、`make test`、`make clippy` 分别执行构建、测试和静态检查；修改 eBPF 程序后用 `make bpf`（需要支持 BPF 的 clang）。`release` 保留调试信息，`release-nosym` 用于精简分发。见[架构](architecture.md)、[录制格式](data_format.md)和[测试说明](../../tests/README.md)。
- **测量：** 用优化构建运行 `systop bench --modules-only --iterations 100 --warmup 5`，可用 `--filter homepage` 或 `--filter io` 缩小范围。比较线程 CPU 时间、均值和 P95/P99；`CPU% @1Hz` 是单核估算，不是整机或 daemon 的总开销。

模块基准只计采集、排序及快照构造与释放，**不含渲染、序列化、落盘或 eBPF 探针成本**。连续预热样本不同于长期每秒一次的采集。`homepage` 聚合多个采集器，不要与子项相加；IRQ 包含 SoftIRQ，`io` 和 `io-device` 也不等价。无 VM 时的 VMM 数字不能代表有负载的宿主机。运行时预算见 [CPU 开销控制](daemon/cpu_budget.md)。

发行包的 `THIRD-PARTY-NOTICES` 由[打包脚本](../../packaging/scripts/gen-notices.sh)生成；源码包内的第三方 crate 保留各自许可证。另见 [Debian 版权清单](../../packaging/debian/copyright)及仅用于测试对拍的 [FlameGraph 参考脚本许可证](../../tests/flame/reference/docs/cddl1.txt)。
