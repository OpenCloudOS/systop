// SPDX-License-Identifier: (LGPL-2.1 OR BSD-2-Clause)
//
// trigger_long_vmexit.bpf.c — Detect VM exits exceeding a duration threshold
//
// Hooks:
//   tracepoint/kvm/kvm_exit   → record exit timestamp + context in hash map
//   tracepoint/kvm/kvm_entry  → check vmexit duration, emit event if > threshold
//
// When a VM exit takes longer than the configured threshold (default 10ms),
// an event is emitted to the ring buffer including the kernel stack trace
// at the time of kvm_entry (which represents the end of the vmexit handling).
//
// The kernel stack trace reveals which vmexit handler path was slow, making
// it invaluable for diagnosing virtualization performance issues.

#include <linux/types.h>
#include "bpf_helpers.h"

// ============================================================================
// Constants
// ============================================================================

#define MAX_STACK_DEPTH 16

// BPF_F_REUSE_STACKID — allow reuse of stack ids in stackmap
#define BPF_F_USER_STACK    (1ULL << 8)
#define BPF_F_FAST_STACK_CMP (1ULL << 9)

// ============================================================================
// Shared event structure (must match Rust-side TriggerLongVmexitEvent exactly)
// ============================================================================

struct trigger_long_vmexit_event {
    __u64 timestamp_ns;         // Event timestamp (ktime at kvm_entry)
    __u32 pid;                  // Host PID (QEMU/KVM vcpu thread)
    __u32 vcpu_id;              // vCPU ID
    __u32 exit_reason;          // VMX/SVM exit reason code
    __u32 cpu;                  // Physical CPU
    __u64 duration_ns;          // How long the vmexit handling took (ns)
    __u64 guest_rip;            // Guest RIP at the time of vmexit
    __u64 info1;                // Exit qualification / info1
    __u64 info2;                // Exit info2
    char  comm[16];             // Host process name (e.g. "qemu-kvm")
    __u64 kstack[MAX_STACK_DEPTH]; // Kernel stack trace (instruction pointers)
    __u32 kstack_depth;         // Number of valid stack frames
    __u32 _pad;                 // Padding for alignment
};

// ============================================================================
// Per-CPU exit context (saved at kvm_exit, read at kvm_entry)
// ============================================================================

struct exit_ctx {
    __u64 ts;                   // ktime_ns at kvm_exit
    __u32 exit_reason;
    __u32 vcpu_id;
    __u64 guest_rip;
    __u64 info1;
    __u64 info2;
};

// ============================================================================
// Maps
// ============================================================================

// Hash map: (pid << 32 | vcpu_id) → exit context
// Keyed by composite of host TID and vcpu_id to handle multiple VMs
struct {
    __uint(type, BPF_MAP_TYPE_HASH);
    __uint(max_entries, 4096);
    __type(key, __u64);
    __type(value, struct exit_ctx);
} exit_start SEC(".maps");

// Ring buffer for long vmexit events (512KB — events are larger due to stack)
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

// tracepoint/kvm/kvm_exit format:
//   field:unsigned int exit_reason    offset:8   size:4  signed:0
//   (4 bytes padding)
//   field:unsigned long guest_rip     offset:16  size:8  signed:0
//   field:u32 isa                     offset:24  size:4  signed:0
//   (4 bytes padding)
//   field:u64 info1                   offset:32  size:8  signed:0
//   field:u64 info2                   offset:40  size:8  signed:0
//   field:unsigned int vcpu_id        offset:48  size:4  signed:0
struct kvm_exit_args {
    __u64 __unused;              // common fields (8 bytes)
    __u32 exit_reason;           // offset 8
    __u32 __pad1;                // padding to align guest_rip
    __u64 guest_rip;             // offset 16
    __u32 isa;                   // offset 24
    __u32 __pad2;                // padding
    __u64 info1;                 // offset 32
    __u64 info2;                 // offset 40
    __u32 vcpu_id;               // offset 48
};

// tracepoint/kvm/kvm_entry format:
//   field:unsigned int vcpu_id        offset:8   size:4  signed:0
struct kvm_entry_args {
    __u64 __unused;              // common fields (8 bytes)
    __u32 vcpu_id;               // offset 8
};

// ============================================================================
// Programs
// ============================================================================

SEC("tracepoint/kvm/kvm_exit")
int handle_kvm_exit(struct kvm_exit_args *ctx)
{
    __u64 pid_tgid = bpf_get_current_pid_tgid();
    __u32 tid = (__u32)pid_tgid;

    // Composite key: tid (lower 32) | vcpu_id (upper 32)
    __u64 key = ((__u64)ctx->vcpu_id << 32) | tid;

    struct exit_ctx ec = {};
    ec.ts = bpf_ktime_get_ns();
    ec.exit_reason = ctx->exit_reason;
    ec.vcpu_id = ctx->vcpu_id;
    ec.guest_rip = ctx->guest_rip;
    ec.info1 = ctx->info1;
    ec.info2 = ctx->info2;

    bpf_map_update_elem(&exit_start, &key, &ec, BPF_ANY);
    return 0;
}

SEC("tracepoint/kvm/kvm_entry")
int handle_kvm_entry(struct kvm_entry_args *ctx)
{
    __u64 pid_tgid = bpf_get_current_pid_tgid();
    __u32 tid = (__u32)pid_tgid;
    __u32 tgid = (__u32)(pid_tgid >> 32);

    __u64 key = ((__u64)ctx->vcpu_id << 32) | tid;

    struct exit_ctx *ec = bpf_map_lookup_elem(&exit_start, &key);
    if (!ec)
        return 0;

    __u64 exit_ts = ec->ts;
    __u32 exit_reason = ec->exit_reason;
    __u32 vcpu_id = ec->vcpu_id;
    __u64 guest_rip = ec->guest_rip;
    __u64 info1 = ec->info1;
    __u64 info2 = ec->info2;

    bpf_map_delete_elem(&exit_start, &key);

    __u64 now = bpf_ktime_get_ns();
    __u64 duration = now - exit_ts;

    // Only report if duration exceeds threshold (fast path: most vmexits are short)
    if (duration < threshold_ns)
        return 0;

    // Reserve ring buffer space for the event
    struct trigger_long_vmexit_event *e =
        bpf_ringbuf_reserve(&events, sizeof(*e), 0);
    if (!e)
        return 0;

    e->timestamp_ns = now;
    e->pid = tgid;
    e->vcpu_id = vcpu_id;
    e->exit_reason = exit_reason;
    e->cpu = bpf_get_smp_processor_id();
    e->duration_ns = duration;
    e->guest_rip = guest_rip;
    e->info1 = info1;
    e->info2 = info2;

    // Get current process comm
    bpf_get_current_comm(e->comm, sizeof(e->comm));

    // Capture kernel stack trace at this point (end of vmexit handling).
    // This shows the KVM exit handler call chain, revealing exactly which
    // code path caused the long vmexit.
    // Flags = 0 means kernel stack only.
    long stack_bytes = bpf_get_stack(ctx, e->kstack,
                                      sizeof(e->kstack), 0);
    if (stack_bytes > 0) {
        e->kstack_depth = (__u32)(stack_bytes / sizeof(__u64));
    } else {
        e->kstack_depth = 0;
    }
    e->_pad = 0;

    bpf_ringbuf_submit(e, 0);
    return 0;
}

char LICENSE[] SEC("license") = "GPL";
