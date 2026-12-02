# systop documentation

[Project home](../../README.md) · [中文文档](../zh/README.md)

## Getting started

- [User guide](usage.md): installation, recording/replay, PMU export, extended flame graphs, and deployment entry points
- [Homepage](homepage.md): panels, process/thread list, and details
- [Modules and metrics](modules.md): data sources, semantics, and keys
- [Keyboard reference](keybindings.md): shared live/replay keys and their differences
- [Snapshots and replay markers](snapshot.md)

## Feature guides

- [cgroups and containers](cgroup.md)
- [NUMA](numa.md)
- [CPU topology](topo.md)
- [Latency histograms](latency.md)
- [eBPF subsystem](ebpf.md)

## Daemon and post-incident analysis

- [Daemon overview](daemon/overview.md)
- [TOML configuration](daemon/config.md)
- [Historical replay](daemon/replay.md)
- [Process recording](daemon/process.md)
- [CPU overhead control](daemon/cpu_budget.md)
- [PMU sampling and analysis](daemon/pmu.md)
- [perf events and symbols](daemon/perf.md)
- [Trigger alerts](daemon/trigger.md)
- [Scheduling timelines](daemon/timeline.md)

## Development and deployment

- [Architecture](architecture.md)
- [`.dat` recording format](data_format.md)
- [AI-assisted deployment skill](skills/systop-deploy/SKILL.md)

Images and recordings are shared under `doc/assets/`. Repository-relative commands in the documentation are intended to run from the repository root.
