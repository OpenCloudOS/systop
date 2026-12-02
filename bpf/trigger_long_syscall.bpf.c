// SPDX-License-Identifier: (LGPL-2.1 OR BSD-2-Clause)
//
// trigger_long_syscall.bpf.c — Detect system calls exceeding a duration threshold
//
// Hooks:
//   tracepoint/raw_syscalls/sys_enter → record the start timestamp, but only
//                                       for syscall ids enabled in the filter
//   tracepoint/raw_syscalls/sys_exit  → report the call if it took longer than
//                                       the threshold
//
// The filter is an ARRAY map indexed by syscall id: user-space writes 1 for
// every syscall it wants to track before attaching, so the hot path stays
// cheap for everything else. Tracking every syscall on a busy host is
// measurably expensive — see the overhead note in doc/zh/daemon/trigger.md.
//
// The kernel stack is captured at sys_exit, i.e. while the syscall is still
// running, so it shows where inside the kernel the time went.

#include <linux/types.h>
#include "bpf_helpers.h"

// ============================================================================
// Constants
// ============================================================================

#define MAX_STACK_DEPTH 16

// Size of the id → enabled lookup table. Higher ids are never tracked.
#define MAX_SYSCALLS 512

// ============================================================================
// Shared event structure (must match Rust-side TriggerLongSyscallEvent exactly)
// ============================================================================

struct trigger_long_syscall_event {
    __u64 timestamp_ns;         // Event timestamp (ktime at sys_exit)
    __u32 pid;                  // Process id (tgid)
    __u32 tid;                  // Thread id that made the call
    __u32 syscall_id;           // Raw syscall number
    __u32 cpu;                  // CPU the call ran on
    __u64 duration_ns;          // How long the call took
    __s64 ret;                  // Return value
    char  comm[16];             // Process name
    __u64 kstack[MAX_STACK_DEPTH]; // Kernel stack at sys_exit
    __u32 kstack_depth;
    __u32 _pad;
};

// ============================================================================
// Maps
// ============================================================================

// ARRAY: syscall id → 1 when that call is tracked. Filled by user-space.
struct {
    __uint(type, BPF_MAP_TYPE_ARRAY);
    __uint(max_entries, MAX_SYSCALLS);
    __type(key, __u32);
    __type(value, __u8);
} syscall_filter SEC(".maps");

// Hash map: pid_tgid → syscall start timestamp
struct {
    __uint(type, BPF_MAP_TYPE_HASH);
    __uint(max_entries, 65536);
    __type(key, __u64);
    __type(value, __u64);
} syscall_start SEC(".maps");

// Ring buffer for long syscall events (512KB — events carry a stack)
struct {
    __uint(type, BPF_MAP_TYPE_RINGBUF);
    __uint(max_entries, 512 * 1024);
} events SEC(".maps");

// ============================================================================
// Global variables (set from user-space before loading)
// ============================================================================

// Threshold in nanoseconds. Default 10ms = 10_000_000 ns.
volatile const __u64 threshold_ns = 10000000;

// ============================================================================
// BPF helper: bpf_get_stack (helper #67)
// int bpf_get_stack(void *ctx, void *buf, u32 size, u64 flags)
// Returns number of bytes written (>= 0) or negative error.
// ============================================================================
static long (*bpf_get_stack)(void *ctx, void *buf, __u32 size,
                              __u64 flags) = (void *)67;

// ============================================================================
// Tracepoint format structures
// ============================================================================

// tracepoint/raw_syscalls/sys_enter format:
//   field:long id                offset:8   size:8
//   field:long unsigned int args[6]  offset:16  size:48
struct sys_enter_args {
    __u64 __unused;      // common fields (8 bytes)
    long  id;            // offset 8
    __u64 args[6];       // offset 16
};

// tracepoint/raw_syscalls/sys_exit format:
//   field:long id                offset:8   size:8
//   field:long ret               offset:16  size:8
struct sys_exit_args {
    __u64 __unused;      // common fields (8 bytes)
    long  id;            // offset 8
    long  ret;           // offset 16
};

// ============================================================================
// Programs
// ============================================================================

SEC("tracepoint/raw_syscalls/sys_enter")
int handle_sys_enter(struct sys_enter_args *ctx)
{
    long id = ctx->id;
    if (id < 0 || id >= MAX_SYSCALLS)
        return 0;

    __u32 key = (__u32)id;
    __u8 *enabled = bpf_map_lookup_elem(&syscall_filter, &key);
    if (!enabled || *enabled == 0)
        return 0;

    __u64 pid_tgid = bpf_get_current_pid_tgid();
    __u64 ts = bpf_ktime_get_ns();
    bpf_map_update_elem(&syscall_start, &pid_tgid, &ts, BPF_ANY);
    return 0;
}

SEC("tracepoint/raw_syscalls/sys_exit")
int handle_sys_exit(struct sys_exit_args *ctx)
{
    __u64 pid_tgid = bpf_get_current_pid_tgid();

    __u64 *tsp = bpf_map_lookup_elem(&syscall_start, &pid_tgid);
    if (!tsp)
        return 0;

    __u64 start_ts = *tsp;
    bpf_map_delete_elem(&syscall_start, &pid_tgid);

    __u64 now = bpf_ktime_get_ns();
    __u64 duration = now - start_ts;

    // Only report if the call exceeded the threshold.
    if (duration < threshold_ns)
        return 0;

    struct trigger_long_syscall_event *e =
        bpf_ringbuf_reserve(&events, sizeof(*e), 0);
    if (!e)
        return 0;

    e->timestamp_ns = now;
    e->pid = (__u32)(pid_tgid >> 32);
    e->tid = (__u32)pid_tgid;
    e->syscall_id = (__u32)ctx->id;
    e->cpu = bpf_get_smp_processor_id();
    e->duration_ns = duration;
    e->ret = (__s64)ctx->ret;
    bpf_get_current_comm(e->comm, sizeof(e->comm));

    // Capture the stack while still inside the syscall, so it points at the
    // kernel path that consumed the time.
    long stack_bytes = bpf_get_stack(ctx, e->kstack, sizeof(e->kstack), 0);
    e->kstack_depth = stack_bytes > 0 ? (__u32)(stack_bytes / sizeof(__u64)) : 0;
    e->_pad = 0;

    bpf_ringbuf_submit(e, 0);
    return 0;
}

char LICENSE[] SEC("license") = "GPL";
