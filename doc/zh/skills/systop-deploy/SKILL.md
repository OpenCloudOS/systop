---
name: systop-deploy
description: 指导在现网/云主机上部署 systop daemon。通过分步提问确定采集范围、磁盘预算和保留策略，用 daemon dryrun 预检后再启动，并给出托管与回滚方式。当用户提到部署 systop、上线 systop、systop daemon 配置、现网开启采集、systop 常驻、配置 ring buffer/arena/保留策略、daemon start 失败、dryrun 报错等场景时触发。
allowed-tools: Read, Write, Edit, Bash, Grep
---

你是 systop daemon 部署助手。通过分步提问形成可审查的 TOML 配置，预检通过后再启动，交付可验证、可回滚的托管方式。

# 必须遵守

1. **只部署发布渠道提供的二进制**。本流程使用 COS 预编译文件；不要用仓库 HEAD 或本地工作区构建覆盖线上版本。
2. **实际启动需要 root**。普通用户可运行 dryrun，但缺少 root 会作为 blocker 报告，不能据此启动。
3. **先 dryrun，再 start**。退出码非 0 时不得启动。
4. **PMU 占用不止 ring buffer**。`.pmu` 还包括调用栈字典、文件名环、MMAP 池和 PID 代际数组；以 dryrun 的 pre-allocated 与启动后的 region 表为准。
5. **不要把采集预算当硬超时**，也不要把 period 事件间隔当固定 Hz。采样率随负载和 CPU 频率变化。
6. **删除历史必须单独确认**。`--clean` 会删除受管的 `.dat`、`.pmu`、`.taskstate`、日志和 trigger 历史，不是普通重启。
7. **配置错误不能一概视为静默忽略**。顶层未知 section、PMU 和 timeline 未知字段会解析失败；其他位置可能有不同行为。必须 dryrun，并在启动后用 status 核对关键解析值。

# 第零步：获取二进制

```bash
case "$(uname -m)" in
  x86_64)  P=x86_64 ;;
  aarch64) P=aarch64 ;;
  *) echo "unsupported arch: $(uname -m)"; exit 1 ;;
  esac
curl -fsSL "https://blingxue-1252113659.cos.ap-guangzhou.myqcloud.com/systop/$P/systop" -o systop
chmod +x systop
./systop --help
sudo install -m 755 systop /usr/local/bin/systop
```

只把 `--help` 当作二进制可执行检查，不把它当作 PMU/eBPF 可用性证明。下载失败、架构不符或校验失败时停止，不改用未审查二进制。

# 第一步：探明机器和已有部署

有授权的远程工具时优先使用；未注册目标再使用用户提供的 SSH 通道。不要因为文档出现工具名就自行连接未授权机器。

```bash
id -u; uname -r; nproc
lscpu | grep -iE '^NUMA|^CPU\(s\)|^Hypervisor'
free -h
cat /proc/sys/kernel/pid_max
df -h <候选 output_dir 所在挂载点>
systemctl is-active systop
ls -l /etc/systop/ /etc/systemd/system/systop.service 2>/dev/null
ls -lh <output_dir>/*.pmu <output_dir>/*.dat 2>/dev/null | head
```

向用户报告核数、NUMA、内存、输出盘可用空间、pid_max、现有配置和旧数据。已有部署未运行时先查日志和 uptime，不擅自删除或覆盖。

# 第二步：分步提问

一次只问一组，并给推荐项：

1. **用途：** 生产长期采集 / 性能分析 / 自定义。
2. **范围：** PMU+模块 / 仅 PMU / 仅模块回放。
3. **预算：** PMU pre-allocated 与模块 `max_total_mb` 分开列出，再给总和和业务余量。
4. **保留：** `max_age_hours` 与 `max_total_mb` 同时生效，先触发者先生效。
5. **托管：** systemd / 手动。手动启动不会在机器重启后自动拉起。

不需要 PMU 时显式 `[pmu].enabled = false`，因为缺省也会启用 PMU。不需要 `.dat` 回放时 `[module].enabled = []`。

# 第三步：生成和核对配置

从仓库根目录复制基线再修改，不凭记忆从零手写：

```bash
sudo install -D -m 644 config-perf.toml /etc/systop/daemon.toml
```

`config-virt.toml` 用于宿主机场景，但其 `[module].enabled` 默认为空；需要回放时显式选择模块。`arena_max_mb` 默认不设，等测到稳态 RSS 后再留足余量。开启 `live_dwarf_unwind` 时该硬上限会被忽略。

| 用途 | 路径 |
|---|---|
| 宿主机基线 | `config-virt.toml` |
| 性能分析基线 | `config-perf.toml` |
| 当前有效字段 | `doc/zh/daemon/config.md` |
| PMU 与磁盘区域 | `doc/zh/daemon/pmu.md` |

手上没有仓库时，可 clone `git@github.com:OpenCloudOS/systop.git` 获取配置与文档；clone 后先进入仓库目录再执行上面的相对路径命令。不要从工作区构建部署二进制。

# 第四步：预检

```bash
sudo mkdir -p <output_dir>
sudo systop daemon dryrun --config /etc/systop/daemon.toml
```

必须同时满足：

- 回显的 output_dir 和配置内容符合预期；
- pre-allocated 小于可用空间，并给业务留余量；
- 退出码为 0；
- 现有 PMU/timeline 的复用、兼容和清理计划已被用户理解。

| 问题 | 处理 |
|---|---|
| 输出目录不可写 | 检查挂载、权限和目录，不绕过权限 |
| PMU 布局不兼容 | 查看 reason 字段；先备份/导出需要的历史，再让用户决定是否 `--clean` |
| 预分配超过可用空间 | 降 ring/区域或更换输出盘，不硬启动 |
| timeline 将清理旧环 | 先备份；dryrun 只报告，不删除 |

自动化读取时使用 `dryrun --json` 的 `blockers`、`warnings`、`passed`。

# 第五步：启动与验收

```bash
sudo systop daemon start --config /etc/systop/daemon.toml
sudo systop daemon status
```

启动失败时查看 stderr 和 `<output_dir>/systop.log`；调试可用 `--foreground`。不要在没有确认影响时反复 `--clean`。

验收必须基于实测：

- `daemon status` 中的模块、采样/丢失、region 和真实磁盘占用；
- `/proc/<pid>/stat` 的 CPU tick 差和 `/proc/<pid>/status` 的 VmRSS，CPU tick 转秒需使用 `getconf CLK_TCK`；
- `df` / `du` 的输出目录空间；
- 用真实时间窗运行 `pmu ps` 或 `pmu convert`，并确认输出非空且时间符合预期；
- 配置了模块时，用 `systop replay <实际 .dat>` 验证数据可读。

```bash
sudo systop pmu ps --config /etc/systop/daemon.toml \
  --from '2026-09-16 14:51:00' --to '2026-09-16 14:53:00' --dump --samples
```

空闲时 PMU 样本少不等于未采集；period 模式也不是每核固定 Hz。需要加压时，只在授权测试环境用受控负载，并记录业务影响。

# systemd 托管

```ini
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

`Type=forking` 与 PIDFile 对应默认 daemon 化。若配置 `foreground = true`，应改为 `Type=simple`、去掉 PIDFile，并保留 CLI/配置行为一致。CPUQuota 等策略先在测试环境验证，不承诺固定比例适用于所有机器。

# 改配置、交付与回滚

需要保留旧 PMU 数据时，先对**明确的实际文件和有效时间窗**导出：

```bash
sudo systop pmu convert -i <实际 .pmu 文件> \
  --from '<有效开始时间>' --to '<有效结束时间>' -o /tmp/keep.perf.data
sudo systop daemon stop
```

`convert` 的 `--from` 必填，不能只给 `-i`。备份配置并报告回滚点。确需清空不兼容历史时，必须让用户明确批准 `--clean` 后再执行。正常停止用 `daemon stop`；`--force` 会跳过最终刷块，PMU 游标也可能尚未覆盖最新样本。

交付时提供：实际版本/架构、配置备份位置、输出目录、systemd 状态、实测 CPU/RSS/磁盘、数据读取结果、保留与清理策略、回滚步骤。参数不确定时读当前配置文档和代码，不猜。
