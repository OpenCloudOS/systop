# systop documentation

[Project home](../README.md) · [中文文档](zh/README.md)

The default documentation language is English. The complete English and Chinese guides mirror each other under `en/` and `zh/`; shared images and recordings live in `assets/`.

## Getting started

- [User guide](en/usage.md): installation, recording/replay, PMU export, extended flame graphs, and deployment entry points
- [Homepage](en/homepage.md): panels, process/thread list, and details
- [Modules and metrics](en/modules.md): data sources, semantics, and keys
- [Keyboard reference](en/keybindings.md)
- [Snapshots and replay markers](en/snapshot.md)

## Feature guides

- [cgroups and containers](en/cgroup.md)
- [NUMA](en/numa.md)
- [CPU topology](en/topo.md)
- [Latency histograms](en/latency.md)
- [eBPF subsystem](en/ebpf.md)

## Daemon and post-incident analysis

- [Daemon overview](en/daemon/overview.md)
- [TOML configuration](en/daemon/config.md)
- [Historical replay](en/daemon/replay.md)
- [Process recording](en/daemon/process.md)
- [CPU overhead control](en/daemon/cpu_budget.md)
- [PMU sampling and analysis](en/daemon/pmu.md)
- [perf events and symbols](en/daemon/perf.md)
- [Trigger alerts](en/daemon/trigger.md)
- [Scheduling timelines](en/daemon/timeline.md)

## Development and deployment

- [Architecture](en/architecture.md)
- [`.dat` recording format](en/data_format.md)
- [AI-assisted deployment skill](en/skills/systop-deploy/SKILL.md)

Repository-relative commands in the documentation are intended to run from the repository root.
