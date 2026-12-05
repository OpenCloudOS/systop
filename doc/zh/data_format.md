# Daemon `.dat` 录制格式

[English](../en/data_format.md)

`.dat` 保存支持的 daemon 模块快照。文件按时间轮转，并受年龄和可选总容量策略清理；不是“100 MB、最多 10 个文件”的固定策略。实际路径和保留参数见[配置参考](daemon/config.md)。

## 文件头与记录头

每个文件都以 32 字节 `FileHeader` 开始，多字节字段为 Little-Endian，头部使用 `#[repr(C, packed)]`，没有对齐填充。

| 偏移 | 字段 | 类型 | 说明 |
|---|---|---|---|
| 0 | `magic` | `[u8;4]` | 固定 `STRC` |
| 4 | `version` | `u16` | 1 = 裸记录；2 = 块格式 |
| 6 | `flags` | `u16` | 预留 |
| 8 | `start_timestamp` | `u64` | Unix 毫秒 |
| 16 | `tick` | `u32` | 调度 tick，毫秒 |
| 20 | `module_mask` | `u32` | 模块 ID 位掩码 |
| 24 | `reserved` | `[u8;8]` | 预留 |

v1 在文件头后直接连接记录。每条记录以 13 字节 `RecordHeader` 开始：

| 偏移 | 字段 | 类型 | 说明 |
|---|---|---|---|
| 0 | `timestamp` | `u64` | Unix 毫秒 |
| 8 | `module_id` | `u8` | 模块 ID |
| 9 | `data_len` | `u32` | 后续 payload 字节数 |

## v2 块格式

默认 `compress = true` 时写入：

```text
[FileHeader 32B][BlockHeader 32B][payload][BlockHeader 32B][payload]...
```

`BlockHeader` 同样为 32 字节：

| 字段 | 类型 | 说明 |
|---|---|---|
| `magic` | `[u8;4]` | `SBLK` = LZ4；`SRAW` = 原文存储 |
| `uncompressed_len` | `u32` | 解压后 payload 大小 |
| `compressed_len` | `u32` | 磁盘 payload 大小 |
| `record_count` | `u32` | 块内记录数 |
| `first_ts` / `last_ts` | `u64` | 块内首末记录时间 |

解压后的 `SBLK` payload 仍是 `[RecordHeader][data]` 记录流。压缩无收益时使用 `SRAW`，reader 不需要猜测。

块头未压缩，含首末时间，因此 DataPlayer 可从块头建立索引，**不需要在建索引时解压每个块**。顺序读取只解压当前块，跳转时解压目标块。块不跨轮转文件；崩溃或强停可能丢失尚未写出的当前块，截断尾块会被跳过，之前完整块仍可读。

## 模块 ID

| ID | 模块 | 说明 |
|---|---|---|
| 0 | CPU | 每核使用率、频率与拓扑 |
| 1 | VMM | VM、vCPU 线程、exit 与内存字段 |
| 2 | Process | 进程展示和预计算指标 |
| 3 | IRQ | 硬中断和软中断 |
| 4 | MSR | perf/PMC 指标 |
| 5 | Network | 接口、协议、全局速率和按 CPU 的 softnet 诊断 |
| 6 | IO | 设备、进程 I/O 和全局速率 |
| 7 | Memory | NUMA 节点内存、大页和 vmstat |
| 8 | Home | 保留枚举值 |
| 9 | Numa | 有序列化类型，但当前 daemon 工厂不创建 |

## bincode 编码

payload 使用 `bincode::serialize()` 的 bincode 1.3 legacy 配置：Little-Endian、**固定宽度整数**。这与 `DefaultOptions` 的 varint 配置不同，解析器不能混用。

| Rust 类型 | 编码 |
|---|---|
| 整数 / 浮点 | 对应固定宽度，Little-Endian |
| `bool` | 1 字节 |
| `String` / `Vec<T>` | `u64` 长度 + 连续元素 |
| `Option<T>` | 1 字节 tag + 可选值 |
| struct / tuple | 按声明顺序编码字段 |
| enum | `u32` variant index + variant 数据 |

完整 payload 不是自描述格式。必须按对应 Rust 类型和版本解码，不能只看字段名猜测布局。

## 主要 payload

| 模块 | 当前序列化结构 |
|---|---|
| CPU | `Vec<CpuUsage>` |
| VMM | 首字节 `0x5A` + `VmmPayloadV2` |
| Process | `DaemonProcessSnapshot` |
| IRQ | 首字节 `0xA5` + `IrqPayloadV3` |
| MSR | `(metrics, summary, cpu_info, source, availability, platform)` |
| Network | 接口/协议列表、四个全局速率和 `SoftnetStats` 组成的 11 元组 |
| IO | 设备、进程 I/O 与四个全局 IOPS/字节速率组成的 6 元组 |
| Memory | `(Vec<NumaNodeMemory>, GlobalHugepages, VmstatInfo, total_kb)` |

MSR 和 Network 载荷是无版本标记的 bincode 元组；字段发生变化后，旧版本录制的 `.dat` 不能被新版本回放。接口详情的 qdisc 数据是 live-only，不属于 Network 载荷。

Process 中的 `uid`、原始 CPU tick、guest tick 和 `starttime` 当前为保留零值；预计算百分比才是主要回放字段，详见 [Process 文档](daemon/process.md)。

VMM 的 `memory_bytes` 来自 `statm` 的虚拟地址空间大小，不是 QEMU `-m` 配置内存。THP、HugeTLB 和 RSS 分别来自 `smaps_rollup`、`status` 和 `statm`。

IRQ v3 用共享名称表和非零槽位稀疏向量：

```text
count:LEB128, then count × (index:LEB128, value:LEB128)
```

该编码自包含，不依赖上一 tick，因此可任意跳转。历史上的 768 核、35 秒样例曾从 97,603,389 字节降到 942,964 字节；这是特定 IRQ 稀疏布局对旧布局的测量，不是所有录制的通用压缩比。

## 兼容与解析建议

- 文件层用 `FileHeader.version` 区分 v1/v2。
- VMM/IRQ payload 用首字节 tag 区分新布局；无 tag 时按代码中的旧布局顺序回退。旧二进制不一定能读新 payload。
- 每个 `.dat` 有独立文件头。重建长时间历史时应按时间戳和轮转关系处理，不只依赖文件名字典序。
- 时间戳是 UTC epoch 毫秒，TUI 按系统本地时区显示。

仓库**没有** `doc/parse_systop.py` 或通用 `BincodeReader`。不要执行旧文档中的解析命令。优先用 `systop replay` 查看录制；编写离线解析器时，从 `src/daemon/module/{recorder,block,player}.rs` 和各模块 `snapshot()` 的实际 Rust 类型出发，并用合成样本验证。
