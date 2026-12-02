// SPDX-License-Identifier: (LGPL-2.1 OR BSD-2-Clause)
//
// kvm_exit_stat.bpf.c — count KVM VM-exits per QEMU process, split by reason
//
// Hook:
//   tracepoint/kvm/kvm_exit
//
// Why this exists:
//   On aarch64 the per-VM debugfs directory only exposes a handful of
//   counters (`exits`, `wfi_exit_stat`, `wfe_exit_stat`, `hvc_exit_stat`,
//   `mmio_exit_user`, `mmio_exit_kernel`). Every other exit class — IRQ
//   delivery, SYS64 system-register traps, FP/ASIMD traps, ... — has no
//   counter file, so `exits` keeps growing while every reason counter stays
//   flat. Counting from the tracepoint gives the full breakdown at the cost
//   of one atomic hash increment per exit (no ring buffer, no copying).
//
// Portability:
//   The tracepoint argument layout is architecture specific, so this file is
//   compiled twice (see `make bpf-kvm-exit`) and the matching object is
//   selected at runtime:
//     aarch64: ret (ARM_EXCEPTION_*) | esr_ec | vcpu_pc
//     x86    : exit_reason | vcpu_id | guest_rip | info1 | info2
//
// Key layout: (tgid << 32) | reason, where `tgid` is the QEMU process pid so
// per-VM attribution needs no tid→pid map in user space.

#include <linux/types.h>
#include "bpf_helpers.h"

/* ARM exception classes (arch/arm64/kvm/handle_exit.c) */
#define ARM_EXCEPTION_IRQ      0
#define ARM_EXCEPTION_SERROR   1
#define ARM_EXCEPTION_TRAP     2
#define ARM_EXCEPTION_HYP_GONE 0xbadca11

/* Reason encoding (< 0x100 is an ESR_ELx_EC; >= 0x100 is an exception class) */
#define REASON_IRQ      0x100
#define REASON_SERROR   0x101
#define REASON_HYP_GONE 0x102
#define REASON_OTHER    0x1ff

struct {
    __uint(type, BPF_MAP_TYPE_HASH);
    __uint(max_entries, 8192);
    __type(key, __u64);   /* (tgid << 32) | reason */
    __type(value, __u64); /* cumulative exit count */
} exit_count SEC(".maps");

#if defined(__TARGET_ARCH_arm64)
struct kvm_exit_args {
    __u64 pad; /* common_type/flags/preempt_count/pid (8 bytes) */
    __s32 ret;
    __u32 esr_ec;
    __u64 vcpu_pc;
};
#else
struct kvm_exit_args {
    __u64 pad;
    __u32 exit_reason;
    __u32 vcpu_id;
    __u64 guest_rip;
    __u64 info1;
    __u64 info2;
};
#endif

SEC("tracepoint/kvm/kvm_exit")
int handle_kvm_exit(struct kvm_exit_args *ctx)
{
    __u64 pid_tgid = bpf_get_current_pid_tgid();
    __u32 tgid = (__u32)(pid_tgid >> 32);
    __u32 reason;

#if defined(__TARGET_ARCH_arm64)
    if (ctx->ret == ARM_EXCEPTION_TRAP)
        reason = ctx->esr_ec & 0xff;
    else if (ctx->ret == ARM_EXCEPTION_IRQ)
        reason = REASON_IRQ;
    else if (ctx->ret == ARM_EXCEPTION_SERROR)
        reason = REASON_SERROR;
    else if (ctx->ret == ARM_EXCEPTION_HYP_GONE)
        reason = REASON_HYP_GONE;
    else
        reason = REASON_OTHER;
#else
    reason = ctx->exit_reason;
#endif

    __u64 key = ((__u64)tgid << 32) | (__u64)reason;

    __u64 *cnt = bpf_map_lookup_elem(&exit_count, &key);
    if (cnt) {
        __sync_fetch_and_add(cnt, 1);
    } else {
        __u64 one = 1;
        bpf_map_update_elem(&exit_count, &key, &one, BPF_ANY);
    }
    return 0;
}

char LICENSE[] SEC("license") = "GPL";
