# systop

[![Build & test](https://github.com/OpenCloudOS/systop/actions/workflows/rust.yml/badge.svg?branch=master)](https://github.com/OpenCloudOS/systop/actions/workflows/rust.yml)
[![License: GPL-3.0-or-later](https://img.shields.io/badge/license-GPL--3.0--or--later-blue?style=flat-square)](LICENSE)
[![Rust 1.88+](https://img.shields.io/badge/rust-1.88%2B-orange?style=flat-square)](Cargo.toml)
[![Linux](https://img.shields.io/badge/platform-linux-2ea44f?style=flat-square)](doc/en/usage.md#installation-and-requirements)
[![x86_64 / aarch64](https://img.shields.io/badge/arch-x86__64%20%2F%20aarch64-blueviolet?style=flat-square)](doc/en/usage.md#installation-and-requirements)
[![Static binary](https://img.shields.io/badge/distribution-static%20binary-6f42c1?style=flat-square)](doc/en/usage.md#installation-and-requirements)

English | [简体中文](README.zh-CN.md)

**A low-overhead, high-performance continuous profiler in a single statically linked binary.**

Use `systop` to investigate bottlenecks across processes, CPU, memory, disk I/O and network activity. Watch a system live, or enable recording to step through its state later. On KVM hosts, you can also inspect vCPU activity and VM exit reasons.

![Replay archive-demo's CPU spike, export PMU samples for that window, and filter the resulting flame graph by CPU and time.](doc/assets/replay-pmu-flame.gif)

*Example: tracing a CPU spike to the functions behind it. Real tools, synthetic workload.* [Follow the walkthrough](doc/en/usage.md#recording-and-replay)

## Quick start

Download the static Linux binary for your architecture: [x86_64](https://blingxue-1252113659.cos.ap-guangzhou.myqcloud.com/systop/x86_64/systop) · [aarch64](https://blingxue-1252113659.cos.ap-guangzhou.myqcloud.com/systop/aarch64/systop). Save it as `systop` and run:

```bash
chmod +x systop && ./systop
```

The overview needs neither root nor a daemon. Press `q` to quit, or start directly in a specific view: `./systop io` for block device I/O or `./systop net` for network traffic.

## Where next?

| I want to… | Start here |
|---|---|
| See what happened around an alert | [Record host metrics and replay a `.dat` file](doc/en/usage.md#recording-and-replay) |
| Find the functions behind a CPU spike | [Export a PMU time window and build an extended flame graph](doc/en/usage.md#pmu-export-and-extended-flame-graphs) |
| Understand a metric or capture a snapshot | [Module reference](doc/en/modules.md) · [Snapshots](doc/en/snapshot.md) · [Key bindings](doc/en/keybindings.md) |

[Documentation](doc/en/README.md) · [User guide](doc/en/usage.md) · [Daemon configuration](doc/en/daemon/config.md) · [Development and benchmarks](doc/en/usage.md#deployment-development-and-benchmarks)

License: [GPL-3.0-or-later](LICENSE)
