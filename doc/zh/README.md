# systop 中文文档

[项目首页](../../README.zh-CN.md) · [English documentation](../en/README.md)

## 开始使用

- [使用指南](usage.md)：安装、录制回放、PMU 导出、扩展火焰图和部署入口
- [总览页](homepage.md)：面板、进程/线程列表和详情
- [模块与指标](modules.md)：各模块的数据来源、口径和键位
- [键位规范](keybindings.md)：实时与 replay 的共用及差异
- [快照与回放标记](snapshot.md)

## 专题

- [cgroup 与容器](cgroup.md)
- [NUMA](numa.md)
- [CPU 拓扑](topo.md)
- [延迟直方图](latency.md)
- [eBPF 子系统](ebpf.md)

## Daemon 与事后分析

- [Daemon 总览](daemon/overview.md)
- [TOML 配置](daemon/config.md)
- [历史回放](daemon/replay.md)
- [Process 录制](daemon/process.md)
- [CPU 开销控制](daemon/cpu_budget.md)
- [PMU 采样与分析](daemon/pmu.md)
- [perf 事件与符号](daemon/perf.md)
- [Trigger 告警](daemon/trigger.md)
- [调度时间线](daemon/timeline.md)

## 开发与部署

- [总体架构](architecture.md)
- [`.dat` 录制格式](data_format.md)
- [AI 辅助部署 skill](skills/systop-deploy/SKILL.md)

图片与录屏位于双语共用的 `doc/assets/`。文档中的仓库相对命令默认从仓库根目录执行。
