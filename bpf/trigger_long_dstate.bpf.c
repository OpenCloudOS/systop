// SPDX-License-Identifier: (LGPL-2.1 OR BSD-2-Clause)
//
// trigger_long_dstate.bpf.c — Detect processes stuck in D state (TASK_UNINTERRUPTIBLE)
//
// Hooks:
//   tracepoint/sched/sched_switch → prev_state has TASK_UNINTERRUPTIBLE:
//                                   record the start time and the kernel stack
//                                   that led into the sleep
//   tracepoint/sched/sched_wakeup → the process is being woken: report the
//                                   total time spent in D state if it exceeds
//                                   the threshold
//
// The stack is captured when the process *enters* the sleep, which is the
// point that shows why it blocked (io_schedule, __wait_on_buffer, ...). A
// stack taken at wakeup time would only show the waker's path.
//
// A process that never wakes up produces no event by design — the duration is
// only known once the sleep ends.

#include <linux/types.h>
#include "bpf_helpers.h"

// ============================================================================
// Constants
// ============================================================================

#define MAX_STACK_DEPTH 16

// TASK_UNINTERRUPTIBLE from include/linux/sched.h
#define TASK_UNINTERRUPTIBLE 2

// ============================================================================
// Shared event structure (must match Rust-side TriggerLongDstateEvent exactly)
// ============================================================================

struct trigger_long_dstate_event {
    __u64 timestamp_ns;         // Event timestamp (ktime at wakeup)
    __u32 pid;                  // Thread id that was blocked
    __u32 tid;
    __u64 duration_ns;          // Time spent in D state
    __u32 cpu;                  // CPU that ran the waker
    __u32 _pad;
    char  comm[16];             // Blocked process name
    __u64 kstack[MAX_STACK_DEPTH]; // Kernel stack captured when it blocked
    __u32 kstack_depth;
    __u32 _pad2;
};

// ============================================================================
// Per-thread D-state context (saved at sched_switch, read at sched_wakeup)
// ============================================================================

struct dstate_ctx {
    __u64 ts;                           // ktime_ns when it entered D state
    __u64 kstack[MAX_STACK_DEPTH];      // stack at that moment
    __u32 depth;
};

// ============================================================================
// Maps
// ============================================================================

// Hash map: tid → D-state context. Sized for a heavily loaded host; entries
// are removed on wakeup, and a process that never wakes keeps its slot.
struct {
    __uint(type, BPF_MAP_TYPE_HASH);
    __uint(max_entries, 16384);
    __type(key, __u32);
    __type(value, struct dstate_ctx);
} dstate_start SEC(".maps");

// Ring buffer for long D-state events (512KB — events carry a stack)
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

// tracepoint/sched/sched_switch format:
//   field:char prev_comm[16]      offset:8   size:16
//   field:pid_t prev_pid          offset:24  size:4
//   field:int prev_prio           offset:28  size:4
//   field:long prev_state         offset:32  size:8
//   field:char next_comm[16]      offset:40  size:16
//   field:pid_t next_pid          offset:56  size:4
//   field:int next_prio           offset:60  size:4
struct sched_switch_args {
    __u64 __unused;          // common fields (8 bytes)
    char  prev_comm[16];     // offset 8
    __u32 prev_pid;          // offset 24
    __u32 prev_prio;         // offset 28
    __u64 prev_state;        // offset 32
    char  next_comm[16];     // offset 40
    __u32 next_pid;          // offset 56
    __u32 next_prio;         // offset 60
};

// tracepoint/sched/sched_wakeup format:
//   field:char comm[16]           offset:8   size:16
//   field:pid_t pid               offset:24  size:4
//   field:int prio                offset:28  size:4
//   field:int success             offset:32  size:4
//   field:int target_cpu          offset:36  size:4
struct sched_wakeup_args {
    __u64 __unused;          // common fields (8 bytes)
    char  comm[16];          // offset 8
    __u32 pid;               // offset 24
    __u32 prio;              // offset 28
    __u32 success;           // offset 32
    __u32 target_cpu;        // offset 36
};

// ============================================================================
// Programs
// ============================================================================

SEC("tracepoint/sched/sched_switch")
int handle_switch(struct sched_switch_args *ctx)
{
    // Only uninterruptible sleeps matter; S/R/T states are not "stuck".
    if (!(ctx->prev_state & TASK_UNINTERRUPTIBLE))
        return 0;

    __u32 prev_pid = ctx->prev_pid;
    if (prev_pid == 0)
        return 0;

    struct dstate_ctx ec = {};
    ec.ts = bpf_ktime_get_ns();

    // Capture the stack of the task being switched out: this is the call
    // chain that led into the uninterruptible sleep.
    long stack_bytes = bpf_get_stack(ctx, ec.kstack, sizeof(ec.kstack), 0);
    ec.depth = stack_bytes > 0 ? (__u32)(stack_bytes / sizeof(__u64)) : 0;

    bpf_map_update_elem(&dstate_start, &prev_pid, &ec, BPF_ANY);
    return 0;
}

SEC("tracepoint/sched/sched_wakeup")
int handle_wakeup(struct sched_wakeup_args *ctx)
{
    __u32 pid = ctx->pid;

    struct dstate_ctx *ec = bpf_map_lookup_elem(&dstate_start, &pid);
    if (!ec)
        return 0;

    __u64 start_ts = ec->ts;
    struct dstate_ctx saved = *ec;
    bpf_map_delete_elem(&dstate_start, &pid);

    __u64 now = bpf_ktime_get_ns();
    __u64 duration = now - start_ts;

    // Only report if the D state lasted longer than the threshold.
    if (duration < threshold_ns)
        return 0;

    struct trigger_long_dstate_event *e =
        bpf_ringbuf_reserve(&events, sizeof(*e), 0);
    if (!e)
        return 0;

    e->timestamp_ns = now;
    e->pid = pid;
    e->tid = pid;
    e->duration_ns = duration;
    e->cpu = bpf_get_smp_processor_id();
    e->_pad = 0;

    // comm comes from the tracepoint: the woken task, not the waker.
    __builtin_memcpy(e->comm, ctx->comm, 16);

    __builtin_memcpy(e->kstack, saved.kstack, sizeof(e->kstack));
    e->kstack_depth = saved.depth;
    e->_pad2 = 0;

    bpf_ringbuf_submit(e, 0);
    return 0;
}

char LICENSE[] SEC("license") = "GPL";
