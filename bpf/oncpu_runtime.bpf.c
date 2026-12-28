// SPDX-License-Identifier: (LGPL-2.1 OR BSD-2-Clause)
//
// oncpu_runtime.bpf.c — exact per-CPU task runtime accounting.
//
// Hook:
//   tracepoint/sched/sched_switch → account the outgoing task's runtime
//
// The map is keyed by TID with one cumulative nanosecond counter per CPU.
// User space reads the delta for the selected CPU each second and resolves
// TIDs to processes through /proc, so the BPF program needs no BTF/CO-RE.

#include <linux/types.h>
#include "bpf_helpers.h"

struct cpu_state {
    __u32 tid;
    __u32 _pad;
    __u64 started_ns;
};

struct {
    __uint(type, BPF_MAP_TYPE_PERCPU_ARRAY);
    __uint(max_entries, 1);
    __type(key, __u32);
    __type(value, struct cpu_state);
} running SEC(".maps");

struct {
    __uint(type, BPF_MAP_TYPE_LRU_PERCPU_HASH);
    __uint(max_entries, 16384);
    __type(key, __u32);
    __type(value, __u64);
} runtime SEC(".maps");

struct sched_switch_args {
    __u64 _pad0;
    char prev_comm[16];
    __u32 prev_pid;
    __u32 prev_prio;
    __u64 prev_state;
    char next_comm[16];
    __u32 next_pid;
    __u32 next_prio;
};

SEC("tracepoint/sched/sched_switch")
int handle_switch(struct sched_switch_args *ctx)
{
    __u32 cpu = bpf_get_smp_processor_id();
    __u32 key = 0;
    struct cpu_state *state = bpf_map_lookup_elem(&running, &key);
    if (!state)
        return 0;

    __u64 now = bpf_ktime_get_ns();
    if (state->tid != 0 && now > state->started_ns) {
        __u64 *ns = bpf_map_lookup_elem(&runtime, &state->tid);
        if (ns) {
            *ns += now - state->started_ns;
        } else {
            __u64 elapsed = now - state->started_ns;
            bpf_map_update_elem(&runtime, &state->tid, &elapsed, BPF_ANY);
        }
    }

    state->tid = ctx->next_pid;
    state->started_ns = now;
    return 0;
}

char LICENSE[] SEC("license") = "GPL";
