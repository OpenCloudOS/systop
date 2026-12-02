// SPDX-License-Identifier: (LGPL-2.1 OR BSD-2-Clause)
//
// trigger_sched_delay.bpf.c — Detect scheduling latency exceeding threshold
//
// Hooks:
//   tracepoint/sched/sched_wakeup  → record wakeup timestamp in hash map
//   tracepoint/sched/sched_switch  → check runqueue delay, emit event if > threshold
//
// Ring buffer event is emitted only when delay exceeds the configured threshold,
// so the overhead in the common (no-alert) path is minimal: one hash lookup + compare.

#include <linux/types.h>
#include "bpf_helpers.h"

// ============================================================================
// Shared event structure (must match Rust-side TriggerSchedDelayEvent exactly)
// ============================================================================

struct trigger_sched_event {
    __u64 timestamp_ns;     // Event timestamp (ktime)
    __u32 pid;              // Delayed process PID (tgid)
    __u32 tid;              // Delayed process TID
    __u64 delay_ns;         // Actual runqueue delay (ns)
    __u32 cpu;              // CPU where the process was finally scheduled
    __u32 prev_pid;         // Process that was occupying the CPU
    char  comm[16];         // Delayed process name
    char  prev_comm[16];    // CPU occupier name
};

// ============================================================================
// Maps
// ============================================================================

// Hash map: tid → wakeup timestamp (ktime_ns)
struct {
    __uint(type, BPF_MAP_TYPE_HASH);
    __uint(max_entries, 65536);
    __type(key, __u32);
    __type(value, __u64);
} wakeup_ts SEC(".maps");

// Ring buffer for events exceeding threshold (256KB)
struct {
    __uint(type, BPF_MAP_TYPE_RINGBUF);
    __uint(max_entries, 256 * 1024);
} events SEC(".maps");

// ============================================================================
// Global variables (set from user-space before loading)
// ============================================================================

// Threshold in nanoseconds. Default 10ms = 10_000_000 ns.
// User-space sets this via BPF global variable patching before load.
volatile const __u64 threshold_ns = 10000000;

// ============================================================================
// Tracepoint format structures
// ============================================================================

// tracepoint/sched/sched_wakeup format (from /sys/kernel/debug/tracing/events/sched/sched_wakeup/format):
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

// ============================================================================
// Programs
// ============================================================================

SEC("tracepoint/sched/sched_wakeup")
int handle_wakeup(struct sched_wakeup_args *ctx)
{
    __u32 pid = ctx->pid;
    __u64 ts = bpf_ktime_get_ns();
    bpf_map_update_elem(&wakeup_ts, &pid, &ts, BPF_ANY);
    return 0;
}

SEC("tracepoint/sched/sched_switch")
int handle_switch(struct sched_switch_args *ctx)
{
    __u32 next_pid = ctx->next_pid;

    // Look up wakeup timestamp for the process being scheduled in
    __u64 *tsp = bpf_map_lookup_elem(&wakeup_ts, &next_pid);
    if (!tsp)
        return 0;

    __u64 wakeup_time = *tsp;
    bpf_map_delete_elem(&wakeup_ts, &next_pid);

    __u64 now = bpf_ktime_get_ns();
    __u64 delay = now - wakeup_time;

    // Only report if delay exceeds threshold (fast path: most events are below)
    if (delay < threshold_ns)
        return 0;

    // Reserve ring buffer space
    struct trigger_sched_event *e = bpf_ringbuf_reserve(&events, sizeof(*e), 0);
    if (!e)
        return 0;

    e->timestamp_ns = now;
    e->pid = next_pid;
    e->tid = next_pid;
    e->delay_ns = delay;
    e->cpu = bpf_get_smp_processor_id();
    e->prev_pid = ctx->prev_pid;

    // Copy comm strings from tracepoint context
    __builtin_memcpy(e->comm, ctx->next_comm, 16);
    __builtin_memcpy(e->prev_comm, ctx->prev_comm, 16);

    bpf_ringbuf_submit(e, 0);
    return 0;
}

char LICENSE[] SEC("license") = "GPL";
