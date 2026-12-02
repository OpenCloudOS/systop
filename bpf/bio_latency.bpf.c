// SPDX-License-Identifier: (LGPL-2.1 OR BSD-2-Clause)
//
// bio_latency.bpf.c — Block I/O latency histogram (biolatency-style)
//
// Hooks:
//   tracepoint/block/block_rq_issue     → record issue timestamp keyed by (dev,sector)
//   tracepoint/block/block_rq_complete  → compute latency, bump a log2 bucket
//
// Histograms are accumulated entirely in-kernel (no ring buffer, no wakeups):
// the hot path does one hash lookup + a log2 + an atomic increment. User space
// periodically reads the `hists` map and folds it into per-device latency
// distributions.

#include <linux/types.h>
#include "bpf_helpers.h"

// ============================================================================
// Shared structures (must match the Rust side exactly)
// ============================================================================

// Histogram key: device (major:minor packed dev_t) + direction (0=read 1=write).
struct hist_key {
    __u32 dev;
    __u32 rwflag;
};

// One log2 histogram: slots[i] counts events with latency in [2^(i-1), 2^i) us.
#define MAX_SLOTS 64
struct hist {
    __u64 slots[MAX_SLOTS];
};

// ============================================================================
// Maps
// ============================================================================

// start timestamp keyed by (dev<<32 | sector-low) — approximates the request.
struct {
    __uint(type, BPF_MAP_TYPE_HASH);
    __uint(max_entries, 65536);
    __type(key, __u64);
    __type(value, __u64);
} start_ts SEC(".maps");

// (dev,rw) → histogram. Regular HASH so user space can iterate keys.
struct {
    __uint(type, BPF_MAP_TYPE_HASH);
    __uint(max_entries, 1024);
    __type(key, struct hist_key);
    __type(value, struct hist);
} hists SEC(".maps");

// Per-CPU scratch holding a single zeroed histogram, used to initialize new
// `hists` entries without putting a 512-byte buffer on the BPF stack.
struct {
    __uint(type, BPF_MAP_TYPE_PERCPU_ARRAY);
    __uint(max_entries, 1);
    __type(key, __u32);
    __type(value, struct hist);
} hist_zero SEC(".maps");

// ============================================================================
// Tracepoint context structures (from .../events/block/*/format)
//   block_rq_issue / block_rq_complete share dev/sector layout:
//     common header (8 bytes), dev offset 8, sector offset 16, nr_sector 24
//   complete additionally exposes `error` but we don't need it.
// ============================================================================

struct block_rq_issue_args {
    __u64 _pad0;       // common fields (8 bytes)
    __u32 dev;         // offset 8
    __u32 _pad1;       // padding to align sector at offset 16
    __u64 sector;      // offset 16
    __u32 nr_sector;   // offset 24
    __u32 bytes;       // offset 28
    char  rwbs[8];     // offset 32
};

struct block_rq_complete_args {
    __u64 _pad0;       // common fields (8 bytes)
    __u32 dev;         // offset 8
    __u32 _pad1;
    __u64 sector;      // offset 16
    __u32 nr_sector;   // offset 24
    __u32 error;       // offset 28 
    char  rwbs[8];     // offset 32 (layout differs slightly but rwbs[0] gives R/W)
};

// ============================================================================
// Helpers
// ============================================================================

// Integer log2 of a 64-bit value (returns 0..63). Branchless-ish; the verifier
// accepts the bounded loop because the shift count is masked.
static __u32 log2l(__u64 v)
{
    __u32 r = 0;
    // unrolled-ish: find highest set bit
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

// Compose the start_ts key from dev and sector (sector low bits are enough to
// disambiguate in-flight requests for the same device in practice).
static __u64 req_key(__u32 dev, __u64 sector)
{
    return ((__u64)dev << 32) | (sector & 0xffffffffULL);
}

// Read direction flag from rwbs: 'W'/'w'/'D' (discard) treated as write.
static __u32 rw_from_rwbs(const char *rwbs)
{
    char c = rwbs[0];
    if (c == 'W' || c == 'w' || c == 'D' || c == 'd')
        return 1;
    return 0;
}

// ============================================================================
// Programs
// ============================================================================

SEC("tracepoint/block/block_rq_issue")
int handle_issue(struct block_rq_issue_args *ctx)
{
    __u64 key = req_key(ctx->dev, ctx->sector);
    __u64 ts = bpf_ktime_get_ns();
    bpf_map_update_elem(&start_ts, &key, &ts, BPF_ANY);
    return 0;
}

SEC("tracepoint/block/block_rq_complete")
int handle_complete(struct block_rq_complete_args *ctx)
{
    __u64 key = req_key(ctx->dev, ctx->sector);
    __u64 *tsp = bpf_map_lookup_elem(&start_ts, &key);
    if (!tsp)
        return 0;

    __u64 now = bpf_ktime_get_ns();
    __u64 delta_ns = now - *tsp;
    bpf_map_delete_elem(&start_ts, &key);

    // Convert to microseconds and bucket by log2.
    __u64 delta_us = delta_ns / 1000;
    __u32 slot = log2l(delta_us);
    if (slot >= MAX_SLOTS)
        slot = MAX_SLOTS - 1;

    struct hist_key hkey = {};
    hkey.dev = ctx->dev;
    hkey.rwflag = rw_from_rwbs(ctx->rwbs);

    struct hist *h = bpf_map_lookup_elem(&hists, &hkey);
    if (!h) {
        // Initialize a new entry from the per-CPU zero template (avoids a
        // large on-stack struct that would exceed the 512-byte BPF stack).
        __u32 zkey = 0;
        struct hist *zero = bpf_map_lookup_elem(&hist_zero, &zkey);
        if (!zero)
            return 0;
        bpf_map_update_elem(&hists, &hkey, zero, BPF_ANY);
        h = bpf_map_lookup_elem(&hists, &hkey);
        if (!h)
            return 0;
    }
    __sync_fetch_and_add(&h->slots[slot], 1);
    return 0;
}

char LICENSE[] SEC("license") = "GPL";
