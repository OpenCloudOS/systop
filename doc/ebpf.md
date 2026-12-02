
# eBPF Backend 设计文档

**状态**: ✅ 已实现并验证（2026-03-05）  
**集成方案**: Aya 0.13.1 (纯 Rust BPF loader) + C 编写 BPF 程序 + 预编译 ELF 嵌入  
**Feature Gate**: `ebpf` (默认开启)，`--no-default-features` 可禁用

## 概述

eBPF backend 是进程采集三层 fallback 架构（Phase 7）的 Layer 1，使用 eBPF 在内核态事件驱动地聚合
per-pid CPU 时间，用户态零轮询读取 BPF map 数据。这是开销最低的进程采集方案。

## 技术选型：Aya（纯 Rust BPF Loader）

### 方案选择

| 方案 | 优点 | 缺点 | 结论 |
|------|------|------|------|
| **Aya（用户态 loader）** | 纯 Rust，零 C 依赖，天然静态链接，musl 支持 | BPF 程序仍需 C+clang 编译 | ✅ 选用 |
| libbpf-rs (vendored) | libbpf 标准生态，CO-RE 完善 | 引入 C 编译链（libbpf.a/libelf.a/libz.a），编译时间长 | ❌ 不选 |
| 纯 syscall 手写 | 极致控制，零依赖 | 实现复杂度极高（ELF 解析/relocation/verifier 调试困难） | ❌ 不选 |
| aya-bpf (Rust BPF) | BPF 程序也用 Rust，类型共享 | 需要 nightly + bpf-linker，生态不够成熟 | ❌ 不选 |

### 选择 Aya 的理由

1. **零 C 依赖**：aya 和 aya-obj 都是纯 Rust，不需要 libbpf/libelf/libz
2. **天然静态链接**：`cargo build --target x86_64-unknown-linux-musl` 直接产出完全静态二进制
3. **与项目风格一致**：systop 当前是纯 Rust 项目，保持零 C 依赖
4. **成熟的 ELF 解析 + relocation**：aya-obj 正确处理 BPF ELF relocation，避免手写 ELF 解析的坑
   （之前纯 syscall 方案遇到了 src_reg 位域错误、attr 布局问题等）
5. **Tracepoint attach 简洁**：aya 提供 `TracePoint::attach()` API，内部处理 perf_event_open + ioctl
6. **BTF 支持**：aya 自动解析 `/sys/kernel/btf/vmlinux`，支持 CO-RE（当前目标内核 5.4 有 BTF）
7. **musl 已安装**：项目已有 `x86_64-unknown-linux-musl` 和 `aarch64-unknown-linux-musl` target

### 不选 aya-bpf（Rust 写 BPF 程序）的理由

aya-bpf 用 `#[no_std]` Rust 编写 BPF 程序，理论上可以与用户态共享类型定义。但：
- 需要 **nightly Rust**（bpf target 不在 stable 上支持）
- 需要安装 `bpf-linker`（`cargo install bpf-linker`）
- 对某些 BPF helper 的封装还不如 C 完善
- BPF 程序很小（~100 行 C），用 C 写更成熟可靠

我们选择 **C 写 BPF 程序 + Aya 用户态加载** 的组合，兼顾可靠性和工程简洁性。

## 架构

```
┌─────────────────────────────────────────────────────────────────────┐
│  BPF 程序 (C)                                                       │
│  bpf/process_monitor.bpf.c                                          │
│  ├── sched_process_fork tracepoint → proc_map 插入新进程            │
│  ├── sched_process_exit tracepoint → proc_map 删除已退出进程        │
│  └── sched_switch tracepoint → cpu_state_map 记录 + proc_map 累加   │
│                                                                      │
│  编译: clang -O2 -target bpf → bpf/process_monitor.bpf.o            │
│  嵌入: include_bytes!("../../bpf/process_monitor.bpf.o")            │
└─────────────────────────────┬───────────────────────────────────────┘
                              │
┌─────────────────────────────▼───────────────────────────────────────┐
│  用户态 Rust (systop)                                                │
│  src/collector/ebpf_backend.rs                                       │
│                                                                      │
│  ┌────────────────────────────────────────────────────────────┐     │
│  │  EbpfBackend                                                │     │
│  │                                                             │     │
│  │  init():                                                    │     │
│  │    1. aya::Ebpf::load(BPF_OBJ)         // 解析 ELF + 创建 map  │
│  │    2. program.attach("sched", "sched_*") // attach tracepoint   │
│  │                                                             │     │
│  │  collect_raw():                                             │     │
│  │    1. HashMap<u32, ProcData>::iter()     // 遍历 BPF map       │
│  │    2. 转换为 Vec<RawProcessData>                              │
│  │    3. supplement_stat() 补充 RSS/VIRT/state                  │
│  │                                                             │     │
│  │  implements ProcessBackend trait                             │     │
│  └────────────────────────────────────────────────────────────┘     │
└─────────────────────────────────────────────────────────────────────┘
```

## BPF Map 设计

| Map | 类型 | Key | Value | 容量 | 用途 |
|-----|------|-----|-------|------|------|
| `proc_map` | HASH | `u32` (pid) | `ProcData` (64B) | 65536 | per-pid 聚合数据 |
| `cpu_state_map` | PERCPU_ARRAY | `u32` (0) | `CpuState` (16B) | 1 | per-CPU 正在运行的 task |
| `stats_map` | ARRAY | `u32` (idx) | `u64` (count) | 4 | fork/exit/switch 计数器 |

### ProcData 结构体（BPF 侧，64 字节）

```c
struct proc_data {
    __u32 pid;              // offset  0, 4B
    __u32 uid;              // offset  4, 4B
    __s32 nice;             // offset  8, 4B
    // 4B padding           // offset 12, 4B (alignment for u64)
    __u64 cpu_time_ns;      // offset 16, 8B — cumulative on-CPU time
    __u64 io_read_bytes;    // offset 24, 8B — reserved for future vfs tracing
    __u64 io_write_bytes;   // offset 32, 8B — reserved for future vfs tracing
    __u64 start_ns;         // offset 40, 8B — first seen timestamp
    char comm[16];          // offset 48, 16B — task comm
};                          // total: 64B
```

### CpuState 结构体（BPF 侧，16 字节）

```c
struct cpu_state {
    __u32 pid;              // offset  0, 4B — currently running pid
    // 4B padding           // offset  4, 4B (alignment for u64)
    __u64 start_ns;         // offset  8, 8B — when it started running
};                          // total: 16B
```

## Tracepoint 挂载点

| Tracepoint | 功能 | 数据流 |
|------------|------|--------|
| `sched/sched_process_fork` | 新进程创建 | 从 args 读 child_pid/child_comm → 插入 proc_map |
| `sched/sched_process_exit` | 进程退出 | 从 args 读 pid → 删除 proc_map entry |
| `sched/sched_switch` | 上下文切换 | prev 进程累加 CPU 时间，next 进程记录开始时间 |

### sched_switch 工作流

```
prev_pid 被切换出去:
  delta = now - cpu_state_map[cpu].start_ns
  proc_map[prev_pid].cpu_time_ns += delta

next_pid 被切换上来:
  cpu_state_map[cpu].pid = next_pid
  cpu_state_map[cpu].start_ns = now
  if next_pid not in proc_map:
    proc_map[next_pid] = new ProcData  // 补录BPF启动前已存在的进程
```

## 依赖变更

### Cargo.toml

```toml
[dependencies]
# eBPF loader (pure Rust, no libbpf/libelf/libz dependency)
aya = { version = "0.13", default-features = false }
```

**说明**：
- `aya` 0.13 仅依赖 `aya-obj`（ELF 解析）+ `libc`（bpf() syscall），纯 Rust 实现
- `default-features = false` 避免拉入不需要的 async-io/tokio 等依赖
- aya 使用同步 API（不依赖 async runtime），与 systop 现有的同步采集模型一致
- 二进制体积增量约 200KB（ELF 解析 + BTF 处理逻辑）

### 构建流程

BPF C 程序需要预编译（不在 cargo build 中自动编译）：

```bash
# 编译 BPF 程序（开发者手动执行，产物提交到 git）
make bpf

# 或手动：
clang -O2 -target bpf -D__TARGET_ARCH_x86 \
    -I bpf/ \
    -c bpf/process_monitor.bpf.c \
    -o bpf/process_monitor.bpf.o

# 产物 bpf/process_monitor.bpf.o 通过 include_bytes! 嵌入到 Rust 二进制中
```

**为什么不用 build.rs 自动编译？**
- 避免 build-time 依赖 clang（目标部署机器可能没有）
- BPF 程序很少变动，预编译 + git 提交是更简洁的方案
- aya-bpf-macros 的 build.rs 方案需要 nightly，我们不用

## Feature Gate

eBPF 后端通过 Cargo feature 控制，默认开启：

```toml
[features]
default = ["ebpf"]
ebpf = ["aya"]
```

不需要 eBPF 的环境可以 `--no-default-features` 编译，这样 ebpf_backend.rs 回退到 stub 实现。

## 内核兼容性

| 需求 | 最低内核 | 当前环境 |
|------|----------|----------|
| BPF 系统调用 | 3.18+ | ✅ 5.4 |
| BPF_MAP_TYPE_HASH | 3.19+ | ✅ 5.4 |
| BPF_MAP_TYPE_PERCPU_ARRAY | 4.6+ | ✅ 5.4 |
| tracepoint 程序 | 4.7+ | ✅ 5.4 |
| BTF (CO-RE) | 5.2+ | ✅ 5.4 (`/sys/kernel/btf/vmlinux` 存在) |
| bpf_map_lookup_batch | 5.6+ | ❌ 5.4（降级为逐 key 遍历） |

### bpf_map_lookup_batch 降级

内核 5.4 不支持 `bpf_map_lookup_batch`（5.6+ 引入）。用户态遍历 BPF hash map 有两种方式：

1. **batch API**（5.6+）：一次系统调用读取所有 entry，最高效
2. **逐 key 迭代**（3.19+）：`BPF_MAP_GET_NEXT_KEY` 循环，每个 key 一次 syscall

Aya 的 `HashMap::iter()` 已经封装了这个逻辑，会自动选择可用的方式。在 5.4 上会使用
逐 key 迭代，性能略低但完全可用。

预估开销对比（~150 进程, TencentOS 3.2 kernel 5.4.241, 128 CPU）：
- batch API：~1 次 bpf() syscall + N 次 pread → 预计 ~50µs（5.6+ 内核）
- 逐 key 迭代（当前 5.4）：~2N 次 bpf() syscall + N 次 pread → 实测 **~69µs**（raw）/ **~112µs**（含 /proc supplement）

实际 bench 数据（`systop bench --filter backend`）：

| 后端 | raw collect | 含 /proc 补充 | 相对 eBPF |
|------|------------|---------------|-----------|
| **ebpf_backend** | **69µs** | **112µs** | **1x** |
| taskstats_backend | 1.73ms | 6.33ms | 25x / 56x |
| procfs_backend | 4.12ms | 13.23ms | 60x / 118x |

## 权限要求

- **CAP_BPF + CAP_PERFMON**（内核 5.8+）或 **CAP_SYS_ADMIN**（内核 < 5.8）
- 当前目标环境内核 5.4，需要 **root** 或 **CAP_SYS_ADMIN**
- systop 通常在运维场景下以 root 运行，满足权限要求
- RLIMIT_MEMLOCK 需要足够大（BPF map 65536 entries × 64B ≈ 4MB）
- EbpfBackend::init() 自动调用 `setrlimit(RLIMIT_MEMLOCK, RLIM_INFINITY)`，失败则降级到 128MiB

## 可用性探测

EbpfBackend::new() 中执行完整的探测流程：

1. 检查内核是否支持 BPF（尝试创建 BPF map）
2. 加载 BPF ELF 并创建所有 map
3. 加载所有 BPF 程序（verifier 检查通过）
4. 附着到 tracepoints

如果任何一步失败，标记 `available() = false`，ProcessBackendSelector 自动降级到
taskstats 或 procfs。失败原因记录到日志。

## 文件结构

```
systop/
├── bpf/
│   ├── bpf_helpers.h              # Minimal BPF helper declarations
│   ├── process_monitor.bpf.c      # BPF C program source
│   └── process_monitor.bpf.o      # Pre-compiled BPF ELF (committed to git)
├── src/
│   └── collector/
│       └── ebpf_backend.rs        # Aya-based EbpfBackend implementation
├── Cargo.toml                     # aya dependency + ebpf feature
└── Makefile                       # bpf target for compiling BPF program
```

## 验证结果

### 端到端测试

在 TencentOS Server 3.2 (kernel 5.4.241, 128 CPU) 上以 root 运行：

```
$ sudo bash -c 'ulimit -l unlimited; RUST_LOG=info ./target/debug/examples/test_ebpf'
=== eBPF Backend Test ===
[1] Creating EbpfBackend (triggers load + attach)...
    name:      ebpf (event-driven)
    available: true
[2] Waiting 500ms for BPF to observe scheduler events...
[3] Collecting process data from BPF map...
    collected 145 processes from BPF map
[OK] eBPF backend working!
```

### 性能对比 (bench)

```
$ sudo systop bench --filter process_collect -n 3
  process_collect_auto (→ ebpf)            240.01 µs
  process_collect_taskstats                  5.45 ms     (23x slower)
  process_collect_procfs                    12.33 ms     (51x slower)
```

| 后端 | 采集耗时 | 相对 eBPF | 系统调用模式 |
|------|----------|-----------|-------------|
| **eBPF** | **~240µs** | **1x** | bpf() map iter + pread |
| taskstats | ~5.5ms | ~23x | netlink + pread |
| procfs | ~12.3ms | ~51x | readdir + open/read/close |

### Aya 加载流程验证

从 debug log 确认的完整加载流程：
1. ✅ ELF 解析：14888 bytes BPF ELF，正确识别 3 个 map + 3 个程序
2. ✅ BTF 处理：`.maps` DATASEC fixup（proc_map/stats_map/cpu_state_map 偏移修复）
3. ✅ Map relocation：9 处 map 引用全部正确重定位（symbol index 匹配）
4. ✅ 程序加载：handle_fork(49 insn)/handle_exit(26 insn)/handle_switch(84 insn) 全部通过 verifier
5. ✅ Tracepoint attach：sched_process_fork/sched_process_exit/sched_switch 全部成功
6. ✅ Feature detection：bpf_name/bpf_probe_read_kernel/bpf_global_data/btf 全部可用

### 权限与 RLIMIT 验证

- 非 root 用户：`EPERM`（BPF map 创建权限不足），自动降级到 taskstats
- root + 默认 RLIMIT_MEMLOCK (64KB)：`EPERM`（memlock 不足）
- root + `ulimit -l unlimited`：✅ 完全正常
- `EbpfBackend::init()` 自动 `setrlimit(RLIMIT_MEMLOCK, RLIM_INFINITY)` 或降级到 128MiB

## 已解决的问题

### 1. include_bytes! ELF 对齐问题

**症状**：`Ebpf::load(BPF_OBJ)` 报 `Invalid ELF header size or alignment`

**根因**：`include_bytes!` 不保证任何对齐，嵌入的 BPF ELF 字节可能只有 2 字节对齐。
但 `object` crate 的 ELF 解析器要求至少 8 字节对齐（因为 `Elf64_Ehdr` 中包含 `u64` 字段）。

**解决**：使用 `#[repr(C, align(8))]` wrapper 结构体保证对齐：

```rust
#[repr(C, align(8))]
struct AlignedBpfObj {
    data: [u8; include_bytes!("../../bpf/process_monitor.bpf.o").len()],
}
static ALIGNED_OBJ: AlignedBpfObj = AlignedBpfObj {
    data: *include_bytes!("../../bpf/process_monitor.bpf.o"),
};
const BPF_OBJ: &[u8] = &ALIGNED_OBJ.data;
```

### 2. RLIMIT_MEMLOCK 不足

**症状**：`Ebpf::load()` map 创建失败 EPERM

**根因**：内核 5.4 上 BPF map 创建受 `RLIMIT_MEMLOCK` 限制，默认 64KB 不够。

**解决**：`init()` 中先尝试 `setrlimit(RLIMIT_MEMLOCK, RLIM_INFINITY)`，
失败则降级到 128MiB。

### 3. BPF .o 文件编译选项

**要求**：必须带 `-g` 编译（生成 BTF section），aya-obj 需要 BTF 来解析 `.maps` 中的
BTF-style map 定义。可选用 `llvm-strip --strip-debug` 去掉 DWARF 但保留 BTF。

当前 Makefile 使用 `-g` 编译（15KB），实际只需 BTF 部分（~9KB strip 后）。

## 依赖树

```
aya 0.13.1
├── aya-obj 0.2.1     # ELF + BTF 解析，纯 Rust
│   ├── object 0.36   # ELF 格式解析
│   └── bytes         # 零拷贝缓冲区
├── libc              # bpf() / perf_event_open() syscall
└── log               # 调试日志
```

全部纯 Rust，无 C 编译链依赖。
