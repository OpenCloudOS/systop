# eBPF subsystem

[简体中文](../zh/ebpf.md)

systop writes BPF programs in **C, precompiles them with clang, and loads them from userspace with Aya**. `Cargo.toml` currently uses Aya 0.14 and aya-obj 0.3. Userspace does not link the libbpf C library, but rebuilding BPF objects still requires clang with BPF-target support.

## Current programs

| Program | Purpose | Documentation |
|---|---|---|
| `task_iter.bpf.c` | Kernel task enumeration as an alternative process backend | [Process](daemon/process.md) |
| `sched_delay.bpf.c` | Scheduling waits above a threshold | [Trigger](daemon/trigger.md) |
| `trigger_long_vmexit.bpf.c` | Long VM exits and kernel stacks | [Trigger](daemon/trigger.md) |
| `trigger_long_dstate.bpf.c` | Long D-state waits | [Trigger](daemon/trigger.md) |
| `trigger_long_syscall.bpf.c` | Long duration of selected syscalls | [Trigger](daemon/trigger.md) |
| `bio_latency.bpf.c` / `runq_latency.bpf.c` | I/O and run-queue latency histograms | [Latency](latency.md) |
| `kvm_exit_stat.bpf.c` | Architecture-specific VM-exit reason counts | [Module reference](modules.md) |
| `oncpu_runtime.bpf.c` | Per-CPU, per-TID runtime from `sched_switch` | [Module reference](modules.md) |
| `taskstate.bpf.c` | Long target-thread waits and entry stacks | [Timeline](daemon/timeline.md) |

The repository contains **neither** the old `bpf/process_monitor.bpf.c` nor `src/collector/ebpf_backend.rs`. The current process-backend selector has only `task_iter` and procfs; do not infer an additional standalone eBPF process backend from stale comments.

## Building and embedding

```bash
make bpf                 # All objects
make bpf-taskstate       # taskstate only
make bpf-trigger         # Trigger objects only
make bpf-latency         # bio / runq
make bpf-kvm-exit        # Separate x86_64 and aarch64 KVM objects
```

Object files are committed and embedded with `include_bytes!` during Rust compilation. Building systop does not invoke clang on the target machine; rebuild objects only after changing BPF C sources.

`include_bytes!` guarantees byte alignment only, while Aya's ELF parser requires stronger alignment. Loaders therefore use an explicit aligned wrapper / `aligned_bpf!`. Do not assume a raw byte array is naturally ELF-aligned in new loading paths.

The `ebpf` feature is enabled by default. To build a live-only version without eBPF:

```bash
cargo build --no-default-features --features top
```

Features such as `trigger` and `timeline` also pull in `ebpf`. Use `Cargo.toml` and the actual build to validate custom feature combinations.

## Loading and availability

A typical flow reads the embedded ELF, creates maps, loads programs through the verifier, attaches tracepoints/iterators, and performs necessary self-checks. Failure of a required step preserves the underlying error and disables that capability; not every failure should be reported as insufficient privilege.

- **task_iter:** Linux 5.8+ is the documented baseline, but kernel configuration, distro backports, and iterator completeness also matter.
- **Trigger:** currently uses Aya `RingBuf`. There is no automatic PERF_EVENT_ARRAY fallback for Linux 5.4; a failed rule is skipped with a warning.
- **Timeline:** uses ordinary tracepoints and tracefs configuration rather than BTF-based CO-RE. Actual events, helpers, maps, and verifier behavior determine support.
- **Latency:** uses fixed block/sched tracepoints, with no fentry alternative path.

## Privileges and resources

Root is typical. Depending on kernel and distro policy, `CAP_BPF`, `CAP_PERFMON`, and possibly `CAP_SYS_ADMIN` may be required. Lockdown, `RLIMIT_MEMLOCK`, tracefs, and kernel configuration also affect loading. Checking only `perf_event_paranoid` is insufficient.

Kernel BPF-map memory is not included in daemon userspace RSS, and daemon CPU time does not represent the entire system cost of BPF hot paths. Report permission errors, verifier errors, and event loss separately.

## Validation

```bash
cargo test --lib
cargo test --test native_symbols
```

These suites include many synthetic fixtures and do not replace real root capture. Run the appropriate live scripts only on an explicitly authorized test host, retaining logs, loss counters, and kernel information. Fixed microsecond timings, old Aya object sizes, or single historical runs are not performance promises for the current version.
