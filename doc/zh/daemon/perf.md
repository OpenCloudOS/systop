# perf 事件与用户态符号

[English](../../en/daemon/perf.md)

本文只描述 systop 当前使用的 perf 记录和符号路径，不作为 Linux `perf_event_type` 的完整 ABI 清单。完整常量和布局以运行内核的 UAPI 与 `src/daemon/pmu/perf.rs` 为准。

## systop 使用的记录

| 记录 | 产生方式 | 当前用途 |
|---|---|---|
| `PERF_RECORD_SAMPLE` | 采样事件触发 | IP、PID/TID、时间和调用栈；写入 sample ring |
| `PERF_RECORD_FORK` / `EXIT` | `attr.task = 1` | 任务生命周期与 PID 代际 |
| `PERF_RECORD_COMM` | `attr.comm = 1` | 任务名变化 |
| `PERF_RECORD_MMAP` | `attr.mmap = 1` | 初始和运行时映射，用于地址到 ELF 的转换 |
| `PERF_RECORD_LOST` | ring 溢出时自动产生 | 暴露丢失，而不是把残缺数据当作完整样本 |

当前 task ring **只订阅 MMAP，不订阅 MMAP2**。FORK/EXIT/COMM 在 Reader 中更新 `TaskEventIndex`；MMAP 和 LOST 经有界队列交给 Systop Writer。MMAP 文件名进入内嵌 metadata filename ring，映射写入全局 `MmapSlot` FIFO；task ring LOST 累加到 `stats_task_events_lost`。

sample ring 也会处理 LOST，并累加到 `stats_dropped`。因此不能写成“sample ring 只处理 SAMPLE”或“只有 task ring 统计 LOST”。THROTTLE/UNTHROTTLE、NAMESPACES、CGROUP、KSYMBOL、BPF_EVENT 等当前没有对应的完整产品数据路径。

## 地址如何变成函数名

符号解析分为两个阶段：

```text
采集时：
  SAMPLE(IP, PID/TID, TIME, CALLCHAIN)
  + FORK/EXIT/COMM
  + MMAP(addr, len, pgoff, filename)
  → 单一 .pmu 文件

分析时：
  按历史任务身份和 MMAP 找 ELF + 文件偏移
  → 读取本地 ELF 符号
  → perf script / report 或内置火焰图
```

不会为每个 sample 重新读取 `/proc/<pid>/maps`。任务身份和映射来自采集记录，离线转换只读取 `.pmu`；实际符号通常在分析时读取 ELF。`.pmu` 不保存完整符号表。

## 当前四条路径

- **daemon 普通采样：** 保存 SAMPLE、调用栈、任务身份和 MMAP；不在采集热路径解析所有函数名。
- **daemon 可选 DWARF：** `live_dwarf_unwind = true` 时为进程缓存映射并展开用户栈，增加 CPU 和内存成本。
- **离线 `pmu convert`：** 从同一 `.pmu` 读取内嵌字典、任务代际和 `MmapSlot`，重建并输出标准 `perf.data`；不需要访问采集时的 `/proc`。
- **实时进程详情：** 进入详情时建立该进程的映射/符号缓存；这类一次性缓存对运行中新加载库的覆盖能力不同于 daemon 的持续 MMAP 记录。

## 常见符号问题

- **保留原路径 ELF：** `perf.data` 没有 `PERF_RECORD_BUILD_ID`，二进制或共享库被移走后，补 build-id 缓存也不能恢复原始内容。
- **运行时映射：** 必须保持 `mmap_events = true`；关闭后只剩地址，无法可靠解析用户态模块。
- **帧指针：** 省略帧指针的目标程序可能只剩叶子帧。需要完整用户栈时，为后续录制考虑 `live_dwarf_unwind`。
- **guest 与 JIT：** 不要把宿主机 ELF 套到 guest 地址；JIT、脚本语言栈和运行时符号不属于这条普通 ELF 路径的完整支持范围。

具体导出命令见[使用指南](../usage.md#pmu-导出与扩展火焰图)，采样实现见 [PMU 文档](pmu.md)。
