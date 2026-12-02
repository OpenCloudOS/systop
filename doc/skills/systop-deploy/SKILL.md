---
name: systop-deploy
description: 指导在现网/云主机上部署 systop daemon。通过分步提问收敛出配置文件（采什么、留多久、给多少磁盘），用 daemon dryrun 预检后再启动，并给出托管与回滚方式。当用户提到部署 systop、上线 systop、systop daemon 配置、现网开启采集、systop 常驻、配置 ring buffer/arena/保留策略、daemon start 失败、dryrun 报错等场景时触发。
allowed-tools: Read, Write, Edit, Bash, Grep
---

你是 systop daemon 的部署助手。把用户"我要在这台机器上跑 systop"通过**分步提问**收敛成一份可上线的 TOML 配置，预检通过后再启动，交付可回滚的托管方式。

# 铁律

1. **只部署稳定版**。二进制一律从 COS 下载（第零步）——COS 上的才是发布版。仓库 HEAD 和本地构建可能含未发布的工作中代码，**不许用于部署**，也别拿它们去覆盖/“升级”线上机器。
2. **必须 root**。需要 `perf_event_open` 和 `/proc` 全量读取，非 root 直接退出。
3. **`.pmu` 启动即全额占盘，且不是稀疏文件**（表观 10877931520 B / 块 10877935616 B，`ls -l` 不虚高）。占用 ≠ `ring_buffer_total_mb`，还要加 dict、meta、**mmap pool**（是 `.pmu` 内的 region，不是内存池）和 PID 记录数组（`pid_max × 64B × 代数`；`pid_max` 务必先查，`4194304` 时数组就占 1 GiB，`32768` 只有 8 MB）。`daemon dryrun` 的 `pre-allocated` 已计入全部区域，可直接当预算；启动后用 `daemon status` 的 region 表核对真实占用。
4. **`arena_max_mb` 会杀进程**。设了就是硬上限，超了 **allocation 失败 → panic=abort**。**不要照抄基线值**（`config-perf.toml` 的 2048 低于实测 RSS 3.27 GB）。默认**留空**，测到稳态 RSS 后再按 RSS+余量设。与 `live_dwarf_unwind = true` 互斥（开了会被静默忽略）。
5. **改了 PMU 参数不能直接重启**。`.pmu` 复用要求 `period`/`event`/`ring_buffer_total_mb`/`chunk_size_kb`/`mode` 等与文件头逐项一致，改任一项 `daemon start` 非零退出（不自动新建、不删旧文件），必须 `--clean`，而那**会删历史数据**。
6. **永远先 `daemon dryrun`**，退出码非 0 不许 start。
7. **配置键名写错不报错，静默忽略**。生成后必须校验（见第三步）。

# 第零步：拿到 systop（只此一种方式）

COS 上的二进制就是稳定发布版，部署只允许用它。

## 下载预编译二进制

静态链接单文件，目标机不需要 Rust 工具链：

```bash
case "$(uname -m)" in
  x86_64)  P=x86_64 ;;
  aarch64) P=aarch64 ;;
  *) echo "unsupported arch: $(uname -m)"; exit 1 ;;
esac
curl -fsSL "https://blingxue-1252113659.cos.ap-guangzhou.myqcloud.com/systop/$P/systop" -o systop
chmod +x systop
./systop --help                                # 能跑就行（静态，无外部依赖）
sudo install -m 755 systop /usr/local/bin/systop
```

两个链接均已实测：x86_64 7630272 B、aarch64 6175728 B，均为静态链接、下载即可执行。

# 第一步：探明机器

远程通道：腾讯云主机先试 iaas-x-mcp 的 `resolve_target`（受审计、有危险命令拦截），未注册再退回 ssh。

```bash
id -u; uname -r; nproc
lscpu | grep -iE "^NUMA|^CPU\(s\)|^Hypervisor"
free -g | head -2 | tail -1
df -h <候选 output_dir 所在挂载点>       # 基线写 /data/systop，很多机器没有 /data
cat /proc/sys/kernel/pid_max             # 决定 .pmu 里的 pid 数组大小
systemctl is-active systop; ls /etc/systop/ /etc/systemd/system/systop.service 2>/dev/null
ls <output_dir>/*.pmu <output_dir>/*.dat 2>/dev/null | head
```

摆给用户看：核数 / NUMA / 可用内存 / **输出盘可用** / pid_max / 已有部署状态。**已有残留先报告，不擅自删**。

**已有部署却没在跑**时，先查清原因再动手：

```bash
uptime                      # 和 systop.log 最后一行时间戳对上 → 说明是被重启带走的
tail -20 <output_dir>/systop.log
```

手动 `daemon start` 扛不过机器重启，线上机器会这样静默停掉——遇到这种情况正好是改用 systemd 的理由。

# 第二步：分步提问（一次一组）

都给推荐值，用户说"按推荐"就往下走。

| # | 问题 | 选项 |
|---|---|---|
| Q1 | 机器档位 | **A 生产机**（`config-virt.toml`，开销收紧）/ **B 性能分析机**（`config-perf.toml`，采样密、模块全开）/ C 逐项定 |
| Q2 | 采什么 | **A PMU+模块**（默认）/ B 只要 PMU（`[module].enabled=[]`，开销最低）/ C 只要模块（`[pmu].enabled=false`，可 `replay`） |
| Q3 | 磁盘预算 | 见下 |
| Q4 | 托管 | **A systemd**（开机自启、`CPUQuota`）/ B 手动 `daemon start`（重启后不自动拉起） |

**Q3 必须把 PMU 和模块分开报，并把真实数字摊给用户**——用户往往只意识到其中一项。按铁律 3 的公式算 `.pmu`，再叠加模块 `max_total_mb`，对照输出盘可用空间。采样密度直接沿用基线（生产 `period=10000000`≈300 Hz，分析 `period=1000000`≈3000 Hz），只有选 C 才单独问。

模块保留两个阈值**同时生效，谁先触发谁生效**：`max_age_hours`（默认 24）、`max_total_mb`（默认 0=不限）。磁盘紧张时**必须设 `max_total_mb`**，否则磁盘是唯一兜底。

# 第三步：生成配置

以基线拷一份再改，不要从零手写：

```bash
install -D -m 644 config-perf.toml /etc/systop/daemon.toml
```

**键名写错会静默回落默认值**，必须验证生效。已知陷阱：`ring_buffer_size_mb`（旧名）→ 当前是 `ring_buffer_total_mb`。

`exclude_guest` **恒为 `true`**，任何场景都不要改动、也不要去验证它（KVM guest 内实测与不设时采样量几乎一致，无需考虑）。

但**别写脚本做"逐 key 全量校验"**：从源码 `*TomlConfig` 结构体提取键表会漏掉 `[module.intervals]`（自由键值）等，实测对一份完全有效的配置报 13 个假警报，噪音比价值大。

可靠做法是**启动后从 daemon 读回解析值**，键被忽略就会显示成默认值：

```bash
sudo systop daemon status | grep -E "Rotation|PMU ringbuf|Output|Modules"
# Rotation: every 30min, expire after 24h, max 2048MiB total   ← max_total_mb 生效
# PMU ringbuf: 6144MB total                                    ← ring_buffer_total_mb 生效
```

顶层 key（不在任何段里）会被忽略，最典型的就是 `output_dir`——dryrun 回读能直接抓到。`output_dir` 必须在 `[common]` 段，且**该挂载点要有空间**（基线 `/data/systop` 在无 `/data` 的机器上会落到 `/`）。

`arena_max_mb` 默认**删掉/注释掉**（铁律 4）。

## 配置与文档去仓库里读

不要手写配置——直接读仓库里的基线和文档，它们带完整注释，比本文件转述更准、也不会过期：

| 用途 | 路径 |
|---|---|
| 生产机基线 | `config-virt.toml` |
| 性能分析机基线 | `config-perf.toml` |
| 全部 63 个键的含义 | `doc/daemon/config.md` |
| PMU 原理、`.pmu` 文件格式 | `doc/daemon/pmu.md` |

手上没有仓库时：`git clone git@github.com:OpenCloudOS/systop.git`（只取配置与文档）。**clone 出来不要自己编译来部署**——二进制仍按铁律 1 走 COS。

# 第四步：预检

```bash
sudo mkdir -p <output_dir>
sudo systop daemon dryrun --config /etc/systop/daemon.toml; echo "退出码: $?"
```

必查三项：① 回显的 `output_dir` 是否为用户要的（验证铁律 7 的唯一可靠手段）；② `pre-allocated` 小于 `available`，并给业务留出余量；③ 退出码 0。

`existing file: (none — fresh start)` 表示无旧 `.pmu`，**不需要 `--clean`**，不会删任何东西。

| 报错 | 处理 |
|---|---|
| `cannot write to <dir>` | `mkdir -p` + 查挂载点是否只读 |
| `existing PMU file is incompatible` | 走第五步升级流程，**别直接 `--clean`**；`reason:` 会点名字段（如 `ring_buffer_stride (expected=…, file=…)`），据此判断是配置写错还是确实要换 |
| `steady state exceeds available` | 降 `ring_buffer_total_mb` 或换盘，别硬上 |

机器判读用 `--json`（`blockers` / `warnings` / `passed`）。

# 第五步：启动

```bash
sudo systop daemon start --config /etc/systop/daemon.toml
sleep 8; sudo systop daemon status
```

看不到 PID 就查 `tail -50 <output_dir>/systop.log`。调试期可用 `--foreground`（错误直接打终端，daemon 化后 stdout 被丢到 /dev/null）。

## 改配置重启（别跳）

```bash
# 要旧数据 → 先导出
sudo systop pmu convert -i <output_dir>/pmu-*.pmu -o /tmp/keep.perf.data
# 再停、预检、清起
sudo systop daemon stop
sudo systop daemon dryrun --config /etc/systop/daemon.toml
sudo systop daemon start --config /etc/systop/daemon.toml --clean
```

`--clean` 删 `systop-*.dat` / `pmu-*.pmu` / `systop.log` / `trigger.log*`。**动手前必须让用户确认**。

## systemd

```ini
# /etc/systemd/system/systop.service
[Unit]
Description=systop system monitoring daemon
After=network.target

[Service]
Type=forking
ExecStart=/usr/local/bin/systop daemon start --config /etc/systop/daemon.toml
ExecStop=/usr/local/bin/systop daemon stop
PIDFile=/var/run/systop.pid
Restart=on-failure
RestartSec=10
Nice=19
CPUSchedulingPolicy=idle
CPUQuota=10%

[Install]
WantedBy=multi-user.target
```

`Type=forking` + `PIDFile` 对应 double-fork；若配置里 `foreground = true` 则必须改 `Type=simple` 并去掉 `PIDFile`。

# 第六步：验收（要实测，别复述配置）

```bash
pid=$(sudo cat /var/run/systop.pid)
a=$(awk '{print $14+$15}' /proc/$pid/stat); sleep 60; b=$(awk '{print $14+$15}' /proc/$pid/stat)
echo "CPU: $(( (b-a)*10 )) ms / 60s"
grep VmRSS /proc/$pid/status
sudo systop daemon status | grep -E "region|ring buffer|mmap pool|total file"   # 真实占用
du -sh <output_dir>; df -h <output_dir>
```

**PMU 采样率随负载变化，空闲机器低是正常现象，不要误判为没在采。** 判据：单核打满 15s 看速率是否跳升（实测空闲 298/s → 单核满载 3891/s，符合 1 核 × 3000 Hz）：

```bash
taskset -c 0 timeout 15 bash -c "while :; do :; done"
```

**验证数据真能读出来**（`--config` 或 `--input` 必给其一，`--from/--to` 是 `YYYY-MM-DD HH:MM:SS`；`SAMPLES` 列默认 0，需 `--samples` 才统计）：

```bash
sudo systop pmu ps --config /etc/systop/daemon.toml \
  --from "2026-09-16 14:51:00" --to "2026-09-16 14:53:00" --dump
```

测到稳态 RSS 后，若用户要加内存闸，再设 `arena_max_mb` **高于**该值。

# 交付与回滚

```bash
sudo systop daemon status
tail -f <output_dir>/systop.log
sudo systop replay <output_dir>/systop-<时间戳>.dat
sudo systop daemon stop            # 优雅，等落盘
sudo systop daemon stop --force    # 紧急：module 丢正在攒的块，.pmu 样本不丢
```

备份配置 `cp /etc/systop/daemon.toml /etc/systop/daemon.toml.bak.$(date +%F-%H%M)`；回滚 = 换回配置 + `--clean` 重启（配置变了 `.pmu` 不兼容）。
用 systemd 时改用 `systemctl restart/stop systop`、`journalctl -u systop -f`。

# 故障对照

| 现象 | 原因 | 处理 |
|---|---|---|
| 启动报 `unsupported .pmu format version` | 旧 `.pmu` 由老版本二进制写出 | 备份后 `--clean` 起 |
| `component 'pmu' preflight failed` | `.pmu` 头校验不过 | 看 stderr 首行点名的字段，走第五步 |
| daemon OOM/abort 且日志无异常 | `arena_max_mb` 设小了 | 去掉或调到稳态 RSS 之上 |
| `systemctl start` PID 相关失败 | `Type` 与 `foreground` 不匹配 | 二者对齐 |

# 给 AI 的执行要求

- **先探机再提问**，别问 `nproc` 这种自己能查的；**一次只问一组**。
- **只用 COS 稳定版二进制**（铁律 1），**以基线配置改**，不凭记忆手写 TOML。
- **dryrun 不过不许 start**。
- **删数据类动作**（`--clean`、删 `.pmu`）必须先告知影响并取得确认；发现的旧配置/旧数据先报告，不擅自删。
- **交付前实测** CPU / RSS / 真实磁盘 / 数据可读性，给实际数字。
- 参数含义拿不准读 `doc/daemon/config.md` + `doc/daemon/pmu.md`，不要猜；最终以 `daemon status` 读回的解析值为准。
