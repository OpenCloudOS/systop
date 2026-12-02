// SPDX-License-Identifier: (LGPL-2.1 OR BSD-2-Clause)
//
// runq_latency.bpf.c — Run queue (scheduling wait) latency histogram
//
// Hooks:
//   tracepoint/sched/sched_wakeup      → record wakeup timestamp per tid
//   tracepoint/sched/sched_wakeup_new  → same, for newly created tasks
//   tracepoint/sched/sched_switch      → on switch-in, bucket (now - wakeup)
//
// Like bio_latency, the distribution is accumulated in-kernel. The histogram is
// a single global log2 histogram stored in a PERCPU_ARRAY (one u64 per slot);
// user space sums each slot across CPUs.

#include <linux/types.h>
#include "bpf_helpers.h"

#define MAX_SLOTS 64

// ============================================================================
// Maps
// ============================================================================

// tid → wakeup timestamp (ktime ns)
struct {
    __uint(type, BPF_MAP_TYPE_HASH);
    __uint(max_entries, 65536);
    __type(key, __u32);
    __type(value, __u64);
} wakeup_ts SEC(".maps");

// Global log2 histogram: index = slot (0..63), value = count. PERCPU so the
// hot path increment is lock-free; user space folds across CPUs.
struct {
    __uint(type, BPF_MAP_TYPE_PERCPU_ARRAY);
    __uint(max_entries, MAX_SLOTS);
    __type(key, __u32);
    __type(value, __u64);
} hist SEC(".maps");

// ============================================================================
// Tracepoint context structures (offsets from sched/*/format)
// ============================================================================

struct sched_wakeup_args {
    __u64 _pad0;        // common (8 bytes)
    char  comm[16];     // offset 8
    __u32 pid;          // offset 24
    __u32 prio;         // offset 28
    __u32 success;      // offset 32
    __u32 target_cpu;   // offset 36
};

struct sched_switch_args {
    __u64 _pad0;        // common (8 bytes)
    char  prev_comm[16];// offset 8
    __u32 prev_pid;     // offset 24
    __u32 prev_prio;    // offset 28
    __u64 prev_state;   // offset 32
    char  next_comm[16];// offset 40
    __u32 next_pid;     // offset 56
    __u32 next_prio;    // offset 60
};

// ============================================================================
// Helpers
// ============================================================================

static __u32 log2l(__u64 v)
{
    __u32 r = 0;
    #pragma unroll
    for (int i = 5; i >= 0; i--) {
        __u32 shift = 1U << i;
        if (v >> shift) {
            v >>= shift;
            r |= shift;
        }
    }
    return r;
}

static void record_wakeup(__u32 pid)
{
    __u64 ts = bpf_ktime_get_ns();
    bpf_map_update_elem(&wakeup_ts, &pid, &ts, BPF_ANY);
}

// ============================================================================
// Programs
// ============================================================================

SEC("tracepoint/sched/sched_wakeup")
int handle_wakeup(struct sched_wakeup_args *ctx)
{
    record_wakeup(ctx->pid);
    return 0;
}

SEC("tracepoint/sched/sched_wakeup_new")
int handle_wakeup_new(struct sched_wakeup_args *ctx)
{
    record_wakeup(ctx->pid);
    return 0;
}

SEC("tracepoint/sched/sched_switch")
int handle_switch(struct sched_switch_args *ctx)
{
    __u32 next_pid = ctx->next_pid;
    if (next_pid == 0)
        return 0;  // idle task

    __u64 *tsp = bpf_map_lookup_elem(&wakeup_ts, &next_pid);
    if (!tsp)
        return 0;

    __u64 now = bpf_ktime_get_ns();
    __u64 delta_ns = now - *tsp;
    bpf_map_delete_elem(&wakeup_ts, &next_pid);

    __u64 delta_us = delta_ns / 1000;
    __u32 slot = log2l(delta_us);
    if (slot >= MAX_SLOTS)
        slot = MAX_SLOTS - 1;

    __u64 *cnt = bpf_map_lookup_elem(&hist, &slot);
    if (cnt)
        __sync_fetch_and_add(cnt, 1);
    return 0;
}

char LICENSE[] SEC("license") = "GPL";
