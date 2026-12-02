# systop

[![Build & test](https://github.com/OpenCloudOS/systop/actions/workflows/rust.yml/badge.svg?branch=master)](https://github.com/OpenCloudOS/systop/actions/workflows/rust.yml)
[![License: GPL-3.0-or-later](https://img.shields.io/badge/license-GPL--3.0--or--later-blue?style=flat-square)](LICENSE)
[![Rust 1.88+](https://img.shields.io/badge/rust-1.88%2B-orange?style=flat-square)](Cargo.toml)
[![Linux](https://img.shields.io/badge/platform-linux-2ea44f?style=flat-square)](doc/zh/usage.md#安装和环境要求)
[![x86_64 / aarch64](https://img.shields.io/badge/arch-x86__64%20%2F%20aarch64-blueviolet?style=flat-square)](doc/zh/usage.md#安装和环境要求)
[![Static binary](https://img.shields.io/badge/distribution-static%20binary-6f42c1?style=flat-square)](doc/zh/usage.md#安装和环境要求)

[English](README.md) | 简体中文

**一个低开销高性能的单二进制静态链接持续性能分析工具。**

用 `systop` 在终端查看进程、CPU、内存、磁盘 I/O 和网络活动，排查系统瓶颈。可以实时观察，也可以提前录制，事后回到问题发生的时刻逐帧查看。在 KVM 宿主机上，还能查看 vCPU 活动和虚拟机退出原因。

![回放 archive-demo 的 CPU 峰值，导出对应时段的 PMU 样本，再按 CPU 和时间筛选火焰图。](doc/assets/replay-pmu-flame.gif)

*排查示例：从 CPU 峰值追到热点函数（合成负载，真实录屏）。* [查看演示步骤](doc/zh/usage.md#录制和回放)

## 快速开始

下载适合本机的 Linux 静态二进制：[x86_64](https://blingxue-1252113659.cos.ap-guangzhou.myqcloud.com/systop/x86_64/systop) · [aarch64](https://blingxue-1252113659.cos.ap-guangzhou.myqcloud.com/systop/aarch64/systop)。保存为 `systop`，在终端运行：

```bash
chmod +x systop && ./systop
```

查看总览无需 root 或后台服务。按 `q` 退出；也可以直接运行 `./systop io` 查看块设备 I/O，或运行 `./systop net` 查看网卡流量。

## 接下来做什么？

| 我想… | 从这里开始 |
|---|---|
| 回看告警前后的主机状态 | [配置录制并回放 `.dat`](doc/zh/usage.md#录制和回放) |
| 找出 CPU 峰值期间的热点函数 | [按时间导出 PMU 样本，生成扩展火焰图](doc/zh/usage.md#pmu-导出与扩展火焰图) |
| 读懂某个指标或保存现场 | [模块指标](doc/zh/modules.md) · [快照](doc/zh/snapshot.md) · [快捷键](doc/zh/keybindings.md) |

[文档目录](doc/zh/README.md) · [完整使用指南](doc/zh/usage.md) · [Daemon 配置参考](doc/zh/daemon/config.md) · [开发与开销测量](doc/zh/usage.md#部署开发与开销测量)

许可证：[GPL-3.0-or-later](LICENSE)
