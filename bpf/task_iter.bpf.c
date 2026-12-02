// SPDX-License-Identifier: GPL-2.0
//
// BPF Task Iterator — enumerates all processes/threads in the kernel
// via bpf_iter/task, replacing user-space /proc traversal.
//
// Output format: binary records written to seq_file, each record is
// a `struct task_iter_entry` (fixed size, no padding issues).
//
// CO-RE (Compile Once, Run Everywhere):
//   vmlinux.h applies `preserve_access_index` to all record types, so every
//   field access below (`task->pid`, `cred->uid`, `mm->total_vm`, ...) emits
//   a CO-RE relocation. The loader (aya) fixes up field offsets against the
//   target kernel's BTF at load time, so this object runs across kernel
//   versions without recompiling.
//
// Requirements:
//   - Linux 5.8+ (bpf_iter support)
//   - CONFIG_DEBUG_INFO_BTF (target kernel must expose /sys/kernel/btf/vmlinux)
//
// Compiled with:
//   clang -O2 -g -target bpf -D__TARGET_ARCH_x86 -I bpf/ \
//         -c bpf/task_iter.bpf.c -o bpf/task_iter.bpf.o

#include "vmlinux.h"

#define TASK_COMM_LEN 16

#ifndef NULL
#define NULL ((void *)0)
#endif

#define SEC(name) __attribute__((section(name), used))

/* Helper declarations (vmlinux.h provides types, not BPF helpers).
 * bpf_probe_read (#4) is used instead of bpf_probe_read_kernel (#113) for
 * wider kernel compatibility; both behave identically for kernel memory. */
static long (*bpf_probe_read)(void *dst, __u32 size,
                              const void *unsafe_ptr) = (void *)4;
static long (*bpf_seq_write)(struct seq_file *m, const void *data,
                              __u32 len) = (void *)127;

// ============================================================================
// Output record structure (shared layout with Rust user-space via #[repr(C)])
// ============================================================================

// Each task produces one of these records, written sequentially to seq_file.
// sizeof = 96 bytes, matching the Rust-side `TaskIterEntry`.
struct task_iter_entry {
    __u32 pid;              // offset  0 — thread id (tid)
    __u32 tgid;             // offset  4 — thread group leader (process id)
    __u32 uid;              // offset  8 — real UID
    __s32 nice;             // offset 12 — nice value (static_prio - 120)
    __u64 utime;            // offset 16 — user CPU time (nsec)
    __u64 stime;            // offset 24 — kernel CPU time (nsec)
    __u64 start_time;       // offset 32 — monotonic start time (nsec)
    __u32 flags;            // offset 40 — task flags (PF_*)
    __u32 num_threads;      // offset 44 — number of threads in thread group
    char  comm[TASK_COMM_LEN]; // offset 48 — command name
    // --- Extended fields ---
    __u32 state;            // offset 64 — process run state (unused: filled by /proc)
    __u32 processor;        // offset 68 — last CPU the task ran on
    __u64 gtime;            // offset 72 — guest CPU time (nsec)
    __u64 vsize_bytes;      // offset 80 — virtual memory size in bytes (mm->total_vm * PAGE_SIZE)
    __u64 rss_pages;        // offset 88 — RSS in pages (0 if unavailable)
};

SEC("iter/task")
int dump_task(struct bpf_iter__task *ctx)
{
    struct task_struct *task = ctx->task;
    if (!task)
        return 0;

    struct task_iter_entry entry = {};

    // pid (tid) and tgid (thread group leader)
    bpf_probe_read(&entry.pid, sizeof(entry.pid), &task->pid);
    bpf_probe_read(&entry.tgid, sizeof(entry.tgid), &task->tgid);

    // Skip kernel threads (pid 0) and idle tasks
    if (entry.pid == 0)
        return 0;

    // uid — task_struct::real_cred->uid (kuid_t is `struct { uid_t val; }`,
    // 4 bytes, so reading the whole kuid_t yields the uid value)
    const struct cred *cred = NULL;
    bpf_probe_read(&cred, sizeof(cred), &task->real_cred);
    if (cred)
        bpf_probe_read(&entry.uid, sizeof(entry.uid), &cred->uid);

    // nice = static_prio - 120
    int static_prio = 0;
    bpf_probe_read(&static_prio, sizeof(static_prio), &task->static_prio);
    entry.nice = static_prio - 120;

    bpf_probe_read(&entry.utime, sizeof(entry.utime), &task->utime);
    bpf_probe_read(&entry.stime, sizeof(entry.stime), &task->stime);
    bpf_probe_read(&entry.start_time, sizeof(entry.start_time), &task->start_time);
    bpf_probe_read(&entry.flags, sizeof(entry.flags), &task->flags);
    bpf_probe_read(&entry.comm, sizeof(entry.comm), &task->comm);

    // num_threads — from signal_struct (only valid for group leader)
    if (entry.pid == entry.tgid) {
        struct signal_struct *signal = NULL;
        bpf_probe_read(&signal, sizeof(signal), &task->signal);
        if (signal)
            bpf_probe_read(&entry.num_threads, sizeof(entry.num_threads),
                           &signal->nr_threads);
    }

    // state: intentionally NOT read here. The field was renamed `state` ->
    // `__state` in 5.14, which breaks a single CO-RE field name across
    // versions. supplement_stat fills it from /proc/{pid}/stat instead.
    entry.state = 0;

    // processor — task_struct::recent_used_cpu
    int recent_cpu = 0;
    bpf_probe_read(&recent_cpu, sizeof(recent_cpu), &task->recent_used_cpu);
    entry.processor = (__u32)(recent_cpu >= 0 ? recent_cpu : 0);

    // gtime — guest CPU time
    bpf_probe_read(&entry.gtime, sizeof(entry.gtime), &task->gtime);

    // vsize — mm->total_vm (unsigned long, pages), kernel threads have mm == NULL
    struct mm_struct *mm = NULL;
    bpf_probe_read(&mm, sizeof(mm), &task->mm);
    if (mm) {
        unsigned long total_vm = 0;
        bpf_probe_read(&total_vm, sizeof(total_vm), &mm->total_vm);
        entry.vsize_bytes = total_vm * 4096ULL;
    }
    // rss_pages stays 0; supplement_stat fills it from /proc when needed.

    bpf_seq_write(ctx->meta->seq, &entry, sizeof(entry));
    return 0;
}

char LICENSE[] SEC("license") = "GPL";
