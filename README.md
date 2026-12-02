# systop

简体中文 | [English](README.en.md)

面向虚拟化运维场景的 Linux 系统监控工具。一个二进制，三件事：

- **实时看** —— 终端里实时观察 CPU、内存、中断、网络、磁盘 IO、虚拟机等指标
- **后台录** —— 以守护进程持续采集落盘，留作事后取证
- **随时回放** —— 把历史数据像录像一样重放，可暂停、变速、跳到任意时刻

单个静态二进制、无外部运行时依赖（内核能力要求见「环境要求」），宿主机和虚拟机内都能跑。

---

## 安装

### 下载预编译二进制（最快）

静态链接的单文件二进制，下载即可运行，不需要 Rust 工具链：

```bash
# x86_64
curl -fsSL https://blingxue-1252113659.cos.ap-guangzhou.myqcloud.com/systop/x86_64/systop -o systop

# aarch64
curl -fsSL https://blingxue-1252113659.cos.ap-guangzhou.myqcloud.com/systop/aarch64/systop -o systop
```

```bash
chmod +x systop
./systop                                          # 进入总览页

sudo install -m 755 systop /usr/local/bin/systop  # 或装到系统路径
```

guest 性能问题分析建议使用 [config-perf](config-perf.toml)
虚拟化物理机建议使用 [config-virt](config-virt.toml)

### 从源码编译

```bash
make release          # 编译（静态链接，产物在 target/<triple>/release/systop）
sudo make install     # 安装到 /usr/local/bin/systop
```

其他架构：`make release TARGET_TRIPLE=aarch64-unknown-linux-musl`

**环境要求**

| 项目 | 要求 |
|---|---|
| 内核 | 实时查看 / 快照 / 模块采集 / daemon：Linux 4.4+；PSI 指标：4.20+；eBPF 触发器、`lat`、`timeline`、task_iter：5.8+ 且开启 `CONFIG_DEBUG_INFO_BTF` |
| 架构 | x86_64 / aarch64 |
| 权限 | 只读命令（`top`、`snapshot` 等）普通用户即可；`daemon` 全系列强制 root。`msr` 等 PMU 读取在非 root 下还需 `perf_event_paranoid <= 1` 或 `CAP_PERFMON` |
| 构建 | Rust 1.88+（edition 2024 与依赖的 MSRV）；`mimalloc` v3 需 C11 编译器（gcc ≥ 4.9 或 clang），CentOS 7 自带 gcc 4.8.5 无法直接编译 |

**老内核上的功能边界**（在 CentOS 7.9 / `3.10.0-1160` 上实测）：

| 能力 | 3.10 上的表现 | 原因 |
|---|---|---|
| CLI、快照、模块采集、daemon | 可用 | 只依赖 procfs |
| PSI（`snapshot` 的 `psi_*`） | 为 `null`，不报错 | `/proc/pressure` 是 4.20+ 才有 |
| PMU 采样 | 可用 | 云 VM 常见无 vPMU：此时硬件 `cycles` 返回 `ENOENT`，daemon 自动回退软件 `cpu-clock`；`msr` 模块无软件回退，未采集到的列显示 `N/A` |
| 用户态调用栈与符号 | 可用（条件见「性能热点分析（PMU）」） | 内核 FP 回溯 + `PERF_RECORD_MMAP` |
| eBPF 触发器 / `lat` / `timeline` / task_iter | 不可用，只告警不崩溃 | 缺 `/sys/kernel/btf/vmlinux`，aya 创建 BPF map 返回 `EINVAL` |
| cgroup | v1 兼容 | — |

> `io_uring_setup` 在 3.10 上是 `ENOSYS`，但当前写入路径只用 `write(2)` / `pwrite(2)` 与 mmap，不受影响。

### 传不进文件时：base64 转码搬运

有些环境只留了一条文本通道（跳板机的终端、工单/IM 粘贴、受限的运维平台），`scp` /
`curl` 都不可用。这种情况下把文件 base64 成纯文本搬过去，再还原成二进制。两个方向都用得上：
把 systop 装进目标机，以及把录制数据取回来分析。

**编码（发起端）**

```bash
gzip -9 -c systop | base64 -w0 > systop.b64   # 先压缩再编码，体积约省一半
sha256sum systop                              # 记下来，落地后要比对
```

`base64 -w0` 是 GNU 的「不换行」写法；busybox / BSD 没有 `-w`，改用 `base64 | tr -d '\n'`。

**还原（目标机）**

```bash
cat > /tmp/systop.b64        # 粘贴文本，结束后 Ctrl-D
tr -d '\n' < /tmp/systop.b64 | base64 -d | gunzip > systop
chmod +x systop
sha256sum systop             # 必须与发起端一致
```

**文件较大时分片**

终端一次粘贴通常只能承载几万字符，整段贴会被截断：

```bash
# 发起端：每片 5 万字符
gzip -9 -c systop | base64 -w0 | split -b 50000 - systop.b64.
ls systop.b64.*              # aa / ab / ac ... 按序复制

# 目标机：按序拼接后一次还原
cat systop.b64.aa systop.b64.ab systop.b64.ac | tr -d '\n' | base64 -d | gunzip > systop
```

**把录制数据取回来（反向）**

```bash
# 目标机
cd /var/log/systop
tar czf - systop-20260901-100000.dat* | base64 -w0 | split -b 50000 - /tmp/rec.b64.
cat /tmp/rec.b64.aa          # 一片片复制回本地

# 本地
cat rec.b64.aa rec.b64.ab | tr -d '\n' | base64 -d | tar xzf -
systop replay systop-20260901-100000.dat
```

**注意**

| 事项 | 说明 |
|---|---|
| 体积 | base64 会膨胀 1/3，务必先 `gzip -9`。实测 `release-nosym` 二进制 7.4 MB → 编码后 4.1 MB → 按 5 万字符分片是 **87 片** |
| 传二进制是下策 | 能下载就下载、能 `make release` 就编译；base64 更适合配置文件、快照和较小的录制文件 |
| 必须校验 | 落地后 `sha256sum` 不一致，说明粘贴被截断或被转义了，重传而不是硬用 |
| 粘贴通道 | 部分 IM / 工单会自动折行、转义特殊字符；还原失败先确认分片内容没被改写 |

---

## 实时查看

```bash
systop                # 进入总览页（Homepage）
systop cpu            # 也可以直接打开某个模块
systop -i 2000        # 刷新间隔改为 2 秒（默认 1 秒）
```

不带子命令时进入总览页，按数字键 `1`~`9` 在各面板间切换。

| 命令 | 看什么 |
|---|---|
| `home` | 系统总览（默认） |
| `cpu` | 每个 CPU 核的使用率 |
| `mem` | 内存与 NUMA 分布 |
| `irq` | 硬件中断与软中断 |
| `vmm` | KVM/QEMU 虚拟机：vmexit、大页、vCPU |
| `net` | 网卡与协议栈统计 |
| `io` | 块设备 IO |
| `numa` | NUMA 拓扑与跨节点访问 |
| `msr` | CPU 性能计数器（IPC、各平台 cache/分支/stall 指标；架构相关标签） |
| `topo` | CPU 硬件拓扑树（Socket / 核 / 超线程 / 缓存） |
| `cgroup` | cgroup 与容器（CPU、throttle、内存、OOM） |
| `lat` | 延迟分布（块 IO、运行队列，需 eBPF） |

几个常用组合：

```bash
systop irq -c 0-15     # 只看 0~15 号 CPU 上的中断
systop irq -s          # 看软中断而不是硬中断
systop vmm             # 虚拟机：vmexit 次数、大页用量、每个 vCPU 的占用
systop msr             # IPC、Cache miss、分支预测失败等处理器级指标
systop lat             # 块 IO / 运行队列的延迟分布（需 eBPF）
```

---

## 后台采集与回放

排查"刚才那几分钟发生了什么"的典型流程：

**1. 先做一次环境检查**（可选，但建议上线前跑一次）

```bash
systop daemon dryrun --config /etc/systop/config.toml
```

它会校验环境是否满足、各模块能否采集，并预估磁盘占用，不会真正启动。

**2. 开始录制**

```bash
systop daemon start --config /etc/systop/config.toml
```

- `systop daemon status` —— 查看运行状态与采集统计
- `systop daemon stop` —— 停止（等 daemon 落盘后退出）
- `systop daemon stop --force` —— 立刻 SIGKILL，不等落盘

数据按时间自动轮转、压缩存储，超过保留期自动清理。

**3. 回放**

```bash
systop replay /var/log/systop/systop-20260901-100000.dat

# 从指定时刻开始
systop replay --from "2026-09-01 10:15:00" /var/log/systop/systop-20260901-100000.dat
```

回放界面与实时界面一致，额外支持暂停、变速、前后跳转，以及跳到告警标记处。

---

## 抓一份现场快照

出问题时先存证：

```bash
systop snapshot                      # 文本 + JSON 各存一份
systop snapshot --format json        # 只要 JSON
systop snapshot --stacks             # 附带 D 状态进程的内核栈（需 root）
systop snapshot --repeat 10 --interval 5   # 连续抓 10 次，间隔 5 秒
```

---

## 性能热点分析（PMU）

想知道 CPU 时间究竟花在哪个函数上，就让 daemon 顺带采样调用栈，事后导出成
perf.data，用 `perf` 或火焰图工具分析。

**开启采样** —— 基于 `config-virt.toml`（宿主机）或 `config-perf.toml`（性能分析）修改即可

启动 daemon 后，采样数据落在输出目录的 `pmu-*.pmu` 文件里。

**先看个大概** —— 不用导出，直接在 TUI 里浏览：

```bash
systop pmu ps --from "2026-09-01 10:15:00" --to "2026-09-01 10:15:10"    # 查看进程树
```

**导出成 perf.data**：

```bash
systop pmu convert --from "2026-09-01 10:15:00" --to "2026-09-01 10:15:10"
```

输出为 `pmu-20260901-100000.pmu.perf.data`。
也可以指定 CPU 范围：

```bash
systop pmu convert -i pmu-20260901-100000.pmu \
  --from "2026-09-01 10:15:00" --to "2026-09-01 10:20:00" \
  --cpus "0-15" -o /tmp/hotspot.data
```

时间可以精确到毫秒（`YYYY-MM-DD HH:MM:SS[.mmm]`），切分秒以内的毛刺时很有用：

```bash
systop pmu convert -i pmu-20260901-100000.pmu \
  --from "2026-09-01 10:15:00.250" --to "2026-09-01 10:15:00.450"
```

> 注意：`replay --from/--to` 目前只支持到秒，不接受毫秒。

**用熟悉的工具分析**：

```bash
perf report -i /tmp/hotspot.data
```

**用户态符号从哪里来**（"没抓到用户态符号"通常不是采样问题）：

`.pmu` 里存的是采样 IP 和 `PERF_RECORD_MMAP` 记录的 DSO 路径；符号由 `perf` 读
`perf.data` 时按这个路径去 ELF 里解析，daemon 本身不保存符号表。因此：

- **二进制必须留在原路径**。3.10 实测：保留负载时 `perf script` 给出
  `leaf → level3 → level2 → level1 → main → __libc_start_main`，`perf report` 显示
  `34.41% userload_sym [.] leaf`；把该二进制删掉后，同一份 `perf.data` 的所有帧立即
  变成 `[unknown]`。脚本、JIT 代码、容器里的临时程序尤其容易踩到，采集后要保留 DSO，
  或把 `.pmu` 与二进制一起搬走。
- **导出的 `perf.data` 不含 `PERF_RECORD_BUILD_ID`**（`perf buildid-list` 为空），二进制
  不在原路径时，`perf buildid-cache --add` 也补不回符号。
- `mmap_events` 保持 `true`（两份示例配置默认如此），否则只有 IP、没有映射记录。
- 目标程序用默认 `-fomit-frame-pointer` 编译时，内核 FP 回溯只剩叶子帧；把
  `live_dwarf_unwind = true` 打开可恢复完整用户栈（改配置后需 `--clean` 重启，见
  [doc/daemon/pmu.md](doc/daemon/pmu.md)）。

固定的排查链路：

```bash
systop pmu convert -i pmu-20260901-100000.pmu \
  --from "2026-09-01 10:15:00" --to "2026-09-01 10:20:00" -o /tmp/hotspot.data
perf script -i /tmp/hotspot.data | head -20
perf report --stdio -i /tmp/hotspot.data
```

三种常见误判：`pmu ps --dump` 只显示 `comm` / `SAMPLES`，不显示符号，且不加 `--samples`
时 `SAMPLES` 恒为 0（自动化要 `printf 'y\n' | ... --samples` 确认）；
`pmu convert --cpus 0-1` 这类窄过滤可能只导出很少的 maps；分析机上没装 `perf` 时
自然看不到任何符号。

**火焰图** —— 内置，不需要 Perl 也不需要 FlameGraph 仓库：

```bash
perf script -i /tmp/hotspot.data > /tmp/hotspot.script
systop pmu flame -i /tmp/hotspot.script -o hotspot.svg
```

输出与 `stackcollapse-perf.pl | flamegraph.pl` 的帧几何、配色、悬停信息完全一致
（`<g>` 元素顺序不同：flamegraph.pl 用 Perl 哈希序，它自己两次运行都不一致）。

加 `--ext` 可以得到一张能按**时间范围**和**CPU** 交互筛选的火焰图：

```bash
# 需要 CPU 字段, 所以 perf script 要带 -F +cpu
perf script -F comm,pid,tid,cpu,time,event,ip,sym,dso -i /tmp/hotspot.data > /tmp/h.script
systop pmu flame -i /tmp/h.script --ext -o hotspot.svg
```

SVG 底部会多出一条时间轴（拖拽选区间、拖边缘调整、双击复位）和一个 CPU 热力面板
（点击切换、拖动扫选、双击独占、右侧有 all/none/invert）。筛选在浏览器内完成，数字是
精确值而非估算；单文件离线可用，可以直接拷回本地或邮件传阅。代价是体积：33 万样本约
410KB。时间精度用 `--ext-buckets N` 调（默认 200 桶）。

**时间轴会显示墙上时间**，前提是输入带 CLOCK_REALTIME 时间戳：

```
2026-08-25 23:15:07 → 23:16:06 UTC+08:00 · drag to select · …   ← 覆盖的时间范围
window 23:15:21.997..23:15:43.293 (21.30s)                       ← 拖选后的区间
```

`systop pmu convert` 导出的就是墙上时间（`.pmu` 里存 CLOCK_MONOTONIC 加一个
`realtime_offset_ns`，convert 会换算）。裸 `perf record` 默认写 CLOCK_MONOTONIC，
即开机后的秒数，**无法还原成日期**——这种输入时间轴退回 `+0.000s` 这种相对偏移，
不会编一个日期出来；想要墙上时间就加 `perf record -k CLOCK_REALTIME`。

时区在生成时就固定进 SVG 并标注（如 `UTC+08:00`），所以图发给别的时区的同事，
看到的仍是被分析那台机器的本地时间。

完整采样参数见 [doc/daemon/pmu.md](doc/daemon/pmu.md)，导出格式细节见
[doc/daemon/perf.md](doc/daemon/perf.md)。

---

## 自动告警与回放标记

开启 eBPF 触发器后，满足条件时自动记录事件，不必一直盯着屏幕：

```toml
[trigger]
enabled = true
output = "/var/log/systop/trigger.log"

[[trigger.rules]]
name = "sched_delay"     # 运行队列延迟过长
enabled = true
threshold_us = 10000     # 超过 10ms 记一次

[[trigger.rules]]
name = "long_vmexit"     # 虚拟机退出处理过慢
enabled = true
threshold_us = 10000
```

事件写进 trigger.log，回放时按 `]` / `[` 直接跳到事发时刻，不用手动拖时间轴。
`systop snapshot` 存的现场也会在时间轴上留标记，和告警事件一起显示。

规则还能按进程名过滤（`filter_comm` / `exclude_comm`）、限制上报频率，或在触发
时执行自定义脚本，详见 [doc/daemon/trigger.md](doc/daemon/trigger.md)。

---

## 配置文件

Daemon 模式通过 TOML 配置，按用途分三段。

### 基础

```toml
[common]
output_dir = "/var/log/systop"
log_level = "info"

[module]
enabled = ["cpu", "mem", "irq", "vmm"]   # 要采集哪些模块
tick = 1000                              # 采集周期（毫秒）
data_rotate_min = 30                     # 每 30 分钟切一个新文件
max_age_hours = 24                       # 保留最近 24 小时
max_total_mb = 4096                      # 且总大小不超过 4 GiB（超出删最旧；0 = 不限）
intervals = { irq = 10 }                 # 可选：单独放慢某个模块（秒）
```

### PMU 性能采样

默认关闭。开启后 daemon 会持续采样调用栈，用来事后回答「CPU 时间花在哪个函数上」：

```toml
[pmu]
enabled = true
mode = "period"       # "period"（推荐）或 "freq"
period = 10000000     # 每 1000 万次事件采一次（mode="period" 时生效）
event = "cycles"      # cycles / instructions / cache-misses / branch-misses
exclude_idle = true   # 不计入空闲 CPU
```

**采样模式** —— 长期开着时这个选择很关键：

| 模式 | 机制 | 影响 |
|---|---|---|
| `period`（推荐） | 按固定事件计数触发 | 无 hrtimer 开销，CPU 可正常进入 tickless 状态 |
| `freq` | 内核用 hrtimer 维持目标频率 | 会阻止 CPU 进入 nohz，在 CONFIG_HZ=1000 的内核上每核每秒多出约 1000 次时钟中断 |

`period = 10000000` 在 3 GHz 机器上约等于每秒每核采样 30 次；`mode = "freq"` 时用
`freq = 99` 指定每秒采样次数（取值 99~9999）。常态 profiling 建议 `period`。

**采样事件**：

| event | 用来看什么 |
|---|---|
| `cycles` | CPU 时间花在哪（最常用） |
| `instructions` | 指令数与 IPC，衡量执行效率 |
| `cache-misses` | 缓存未命中热点 |
| `branch-misses` | 分支预测失败热点 |

**缩小采集范围**（降低开销）：

```toml
target_cpus = "0-15"     # 只采这些 CPU
target_pids = [1234]     # 只采这些进程
```

**虚拟化场景**：默认 `exclude_guest = true`，即只采宿主机、不采虚拟机内部；想只分析
某个 VM 就改用 `exclude_host = true`。两者同时为 `true` 会采不到任何样本。

其余字段（ring buffer 大小、reader 线程布局等）用于大规模机器调优，见
[doc/daemon/pmu.md](doc/daemon/pmu.md)。

### 存储与告警

```toml
[module]
compress = true        # 压缩存储，默认开启
block_size_kb = 1024   # 每积累 1MB 压缩成一个数据块
queue_capacity = 256   # 磁盘跟不上时丢弃最旧快照，而不是拖慢采集
```

eBPF 触发器配置见前面的「自动告警与回放标记」。完整参数见
[doc/daemon/config.md](doc/daemon/config.md)；仓库根目录的 `config-virt.toml`（虚拟化
宿主机）与 `config-perf.toml`（性能分析）是两份可直接参考的完整配置。

### 现网部署（AI 辅助）

不想逐项读参数，可以让 AI 按问答帮你生成配置并预检。仓库自带一个部署 skill：

```
doc/skills/systop-deploy/SKILL.md
```

CodeBuddy 只从 `.codebuddy/skills/` 发现 skill，而该目录通常在 gitignore 里，所以
**skill 以 `doc/skills/` 为准，用前拷一份过去**：

```bash
# 只在当前仓库生效
mkdir -p .codebuddy/skills && cp -r doc/skills/systop-deploy .codebuddy/skills/

# 或全局生效（所有仓库都能用）
mkdir -p ~/.codebuddy/skills && cp -r doc/skills/systop-deploy ~/.codebuddy/skills/
```

拷完在对话里说「部署 systop daemon」即可触发。用别的 AI 工具的话，直接把
`SKILL.md` 的内容作为 system prompt 或上下文贴进去，它是一份自包含的操作手册。

它会先探明机器规格（核数 / NUMA / 内存 / 磁盘），再分步问你几个问题（这台机器的用途、
采什么数据、数据留多久、给多少内存磁盘、采样密度、怎么托管），以 `config-virt.toml` 或
`config-perf.toml` 为基线生成配置，然后用 `systop daemon dryrun` 预检，通过后才启动，
并给出 systemd unit 与回滚步骤。

手动部署的话，关键只有一条：**先 `daemon dryrun` 再 `daemon start`**。

```bash
sudo systop daemon dryrun --config /etc/systop/daemon.toml
```

它会检查 root 权限、目录可写、磁盘是否够放下预分配的 `.pmu`、以及改了配置后旧 `.pmu`
还能不能复用，有问题以非零退出码拦住——避免起了一个看似在跑、实际没在写数据的进程。

---

## 常用按键

| 按键 | 作用 |
|---|---|
| `h` / `?` | 显示按键帮助 |
| `1`~`9` | 切换模块 / 面板 |
| `↑` / `↓` | 上下选择 |
| `Enter` | 查看详情 |
| `Esc` | 返回上一层 |
| `s` | 切换排序 |
| `q` | 退出 |

**回放模式**额外支持：`空格` 暂停、`+` / `-` 变速、`t` / `T` 前后跳一个周期、`Home` / `End` 跳到首尾、`b` 跳到指定时间、`]` / `[` 跳到下一个 / 上一个标记。

完整键位见 [doc/keybindings.md](doc/keybindings.md)。

---

## 使用提示

- **磁盘满不会"假启动"**：`daemon start` 会在启动前探测输出目录是否真的可写，写不进去就直接报错退出，不会留下一个看起来在跑、实际没写数据的进程。
- **采集开销可控**：默认每周期给采集留 500 微秒预算，压缩和落盘都在后台线程完成，不占用采集时间。需要调整时用 `max_collect_time_us`（范围 10~1000）。
- **大规模机器**：支持 1024+ CPU、100+ 虚拟机的场景，界面按规模自适应。
- **数据体积**：录制文件默认压缩存储，实测在 768 核机器上可比原始格式省两个数量级。

---

## 更多文档

| 想了解 | 看这里 |
|---|---|
| 总览页与各模块指标含义 | [doc/modules.md](doc/modules.md) |
| 完整键位表 | [doc/keybindings.md](doc/keybindings.md) |
| Daemon 配置全参数 | [doc/daemon/config.md](doc/daemon/config.md) |
| 现网部署（AI 辅助问答生成配置） | [doc/skills/systop-deploy/SKILL.md](doc/skills/systop-deploy/SKILL.md) |
| 数据回放操作 | [doc/daemon/replay.md](doc/daemon/replay.md) |
| 快照与告警标记 | [doc/snapshot.md](doc/snapshot.md) |
| 虚拟机监控 | [doc/modules.md](doc/modules.md) |
| 录制文件的二进制格式 | [doc/data_format.md](doc/data_format.md) |
| 整体架构（开发者） | [doc/architecture.md](doc/architecture.md) |

---

## 开发

```bash
make build     # 开发构建
make test      # 运行测试
make clippy    # 静态检查
make bpf       # 重新编译 eBPF 程序（需 clang）
```

### 量化本机采集开销

使用优化构建测量真实模块采集路径，无需打开 TUI：

```bash
systop bench --modules-only --iterations 100 --warmup 5
systop bench --modules-only --filter homepage --iterations 100
systop bench --modules-only --filter io --iterations 100
```

输出每次采集的墙钟均值、P50/P95/P99、最小/最大耗时、线程 CPU 时间，以及每秒采集一次时
占用单核的估算百分比。`--filter` 是大小写不敏感的子串匹配；`io` 会同时测量包含进程 IO
扫描的独立模块与仅测设备的 `io-device`。原有 `systop bench` 全量基准行为保留。

- 测量包含采集、排序、快照构造与释放，不含初始化、渲染、序列化或落盘。
- 样本连续执行、缓存已预热，不等价于实际每秒采集的长期运行成本；建议至少 100 次，结合
  均值与长尾分位数判读。NUMA 等模块的周期性重采集会体现在 P95/P99 中。
- `CPU% @1Hz` 以**一个 CPU** 为基准。每秒采集频率为 \(f\) 时，可近似乘以 \(f\)，
  但缓存、按时间触发的刷新等可能改变单次成本。
- `homepage` 已聚合多个子采集器，不能与其他行相加；IRQ 包含 SoftIRQ。
- 不可用的数据源明确显示 `unavailable`。没有 VM 时，VMM 结果仅代表无 VM 的路径；
  `lat` 只测用户态读取/聚合直方图，不包含 eBPF 探针在系统其他任务上的开销。

**两个发布 profile**：

| profile | 产物体积 | 用途 |
|---|---|---|
| `release` | ~92 MB | 保留完整 DWARF 调试信息，供 gdb / coredump 分析崩溃 |
| `release-nosym` | ~7.4 MB | 剥离符号，用于分发；对外发布的二进制就是用这个构建的 |

```bash
cargo build --profile release-nosym   # -> target/<triple>/release-nosym/systop
```

代码结构、模块划分与依赖说明见 [doc/architecture.md](doc/architecture.md)。

---

## 许可证

本项目采用 **GNU General Public License v3 或更高版本**
（SPDX `GPL-3.0-or-later`），全文见仓库根目录的 [LICENSE](LICENSE)。

```
Copyright (C) 2026 systop maintainers

This program is free software: you can redistribute it and/or modify
it under the terms of the GNU General Public License as published by
the Free Software Foundation, either version 3 of the License, or
(at your option) any later version.
```

发行版打包说明见 [`packaging/`](packaging/)。源码 tarball 中的 `vendor/`
包含第三方 Rust crate，各自许可证位于对应 `vendor/<crate>/LICENSE*`；
`THIRD-PARTY-NOTICES`（由 `packaging/scripts/gen-notices.sh` 生成，随源码包、
二进制 tarball 和 RPM 一同分发）汇总了全部依赖的 SPDX、许可证全文与 NOTICE；
Debian 的 `packaging/debian/copyright` 列出了汇总信息。`tests/flame/reference/` 下的两个 FlameGraph 参考脚本采用 CDDL-1.0（仅用于测试对拍），许可证全文见 `tests/flame/reference/docs/cddl1.txt`。
