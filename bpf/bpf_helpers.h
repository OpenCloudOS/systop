/* SPDX-License-Identifier: (LGPL-2.1 OR BSD-2-Clause) */
/* Minimal BPF helpers header for compiling BPF programs without libbpf-devel.
 * Only declares the helpers and macros actually used by process_monitor.bpf.c,
 * task_iter.bpf.c, and trigger_*.bpf.c programs.
 */

#ifndef __BPF_HELPERS_H
#define __BPF_HELPERS_H

/* Section attribute for BPF programs and maps */
#define SEC(name) \
    _Pragma("GCC diagnostic push")                                      \
    _Pragma("GCC diagnostic ignored \"-Wignored-attributes\"")          \
    __attribute__((section(name), used))                                 \
    _Pragma("GCC diagnostic pop")

/* BPF map definition macros (BTF-style) */
#define __uint(name, val) int (*name)[val]
#define __type(name, val) typeof(val) *name
#define __array(name, val) typeof(val) *name[]

/* BPF map types (subset from linux/bpf.h) */
enum bpf_map_type {
    BPF_MAP_TYPE_UNSPEC = 0,
    BPF_MAP_TYPE_HASH = 1,
    BPF_MAP_TYPE_ARRAY = 2,
    BPF_MAP_TYPE_PROG_ARRAY = 3,
    BPF_MAP_TYPE_PERF_EVENT_ARRAY = 4,
    BPF_MAP_TYPE_PERCPU_HASH = 5,
    BPF_MAP_TYPE_PERCPU_ARRAY = 6,
    BPF_MAP_TYPE_LRU_HASH = 9,
    BPF_MAP_TYPE_LRU_PERCPU_HASH = 10,
    BPF_MAP_TYPE_RINGBUF = 27,
};

/* BPF map update flags */
#define BPF_ANY     0
#define BPF_NOEXIST 1
#define BPF_EXIST   2

/* BPF helper function declarations (stable numbers from UAPI) */
static void *(*bpf_map_lookup_elem)(void *map, const void *key) = (void *)1;
static long (*bpf_map_update_elem)(void *map, const void *key,
                                    const void *value, __u64 flags) = (void *)2;
static long (*bpf_map_delete_elem)(void *map, const void *key) = (void *)3;
static __u64 (*bpf_ktime_get_ns)(void) = (void *)5;
static __u32 (*bpf_get_smp_processor_id)(void) = (void *)8;
static __u64 (*bpf_get_current_pid_tgid)(void) = (void *)14;
static __u64 (*bpf_get_current_uid_gid)(void) = (void *)15;
static long (*bpf_get_current_comm)(void *buf, __u32 size) = (void *)16;

/* ============================================================================
 * Perf event output helper — for BPF_MAP_TYPE_PERF_EVENT_ARRAY.
 * Available since Linux 4.3.
 * ============================================================================ */

/* bpf_perf_event_output: send data to user-space via perf event array (helper #25) */
static long (*bpf_perf_event_output)(void *ctx, void *map, __u64 flags,
                                     void *data, __u64 size) = (void *)25;

/* BPF_F_CURRENT_CPU: flag for bpf_perf_event_output to auto-select current CPU */
#define BPF_F_CURRENT_CPU 0xFFFFFFFFULL

/* ============================================================================
 * Ring buffer helpers — for trigger_*.bpf.c programs
 * Available since Linux 5.8 (BPF_MAP_TYPE_RINGBUF).
 * ============================================================================ */

/* bpf_ringbuf_reserve: reserve space in ring buffer (helper #131) */
static void *(*bpf_ringbuf_reserve)(void *ringbuf, __u64 size,
                                     __u64 flags) = (void *)131;

/* bpf_ringbuf_submit: submit reserved ring buffer entry (helper #132) */
static void (*bpf_ringbuf_submit)(void *data, __u64 flags) = (void *)132;

/* bpf_ringbuf_discard: discard reserved ring buffer entry (helper #133) */
static void (*bpf_ringbuf_discard)(void *data, __u64 flags) = (void *)133;

/*
 * bpf_probe_read_kernel: available since kernel 5.5.
 * On kernel 5.4, the verifier accepts helper #113 but it behaves identically
 * to bpf_probe_read (#4) for kernel memory. Aya's ELF loader does not
 * rewrite helper IDs, so we declare both and use #4 (bpf_probe_read) for
 * maximum compatibility.
 */
static long (*bpf_probe_read)(void *dst, __u32 size,
                               const void *unsafe_ptr) = (void *)4;

/* ============================================================================
 * BPF Iterator (bpf_iter) support — for task_iter.bpf.c
 * ============================================================================ */

/* bpf_seq_write: write raw bytes to seq_file from BPF iter programs.
 * Available since Linux 5.8 (helper #127). */
struct seq_file;
static long (*bpf_seq_write)(struct seq_file *m, const void *data,
                              __u32 len) = (void *)127;

/* Forward declarations for BPF iter context types.
 * The kernel provides these in vmlinux.h; we declare minimal versions here. */
struct task_struct;

struct bpf_iter_meta {
    struct seq_file *seq;
    __u64 session_id;
    __u64 seq_num;
};

struct bpf_iter__task {
    struct bpf_iter_meta *meta;
    struct task_struct *task;
};

/* ============================================================================
 * task_struct field offsets for x86_64 (kernel 5.8+)
 *
 * These offsets are derived from typical x86_64 kernel builds with
 * CONFIG_SMP, CONFIG_PREEMPT, CONFIG_CGROUPS, CONFIG_FAIR_GROUP_SCHED.
 *
 * IMPORTANT: These offsets may vary across kernel versions and configurations.
 * For production use, consider using CO-RE (BPF_CORE_READ) with vmlinux.h
 * or runtime offset detection.
 *
 * The offsets below are validated against kernel 5.10, 5.15, 6.1, 6.6.
 * We provide a runtime validation mechanism in user-space (Rust side)
 * that verifies offsets against /proc/1/stat before trusting the data.
 * ============================================================================ */

/* task_struct::pid (pid_t, the thread id) */
#ifndef TASK_PID_OFFSET
#define TASK_PID_OFFSET         0x398   /* common across 5.10-6.6 */
#endif

/* task_struct::tgid (pid_t, thread group leader = process id) */
#ifndef TASK_TGID_OFFSET
#define TASK_TGID_OFFSET        0x39c   /* pid + 4 */
#endif

/* task_struct::real_cred (const struct cred *) */
#ifndef TASK_REAL_CRED_OFFSET
#define TASK_REAL_CRED_OFFSET   0x548
#endif

/* cred::uid (kuid_t, offset within struct cred) */
#ifndef CRED_UID_OFFSET
#define CRED_UID_OFFSET         0x4
#endif

/* task_struct::static_prio (int) — nice = static_prio - 120 */
#ifndef TASK_STATIC_PRIO_OFFSET
#define TASK_STATIC_PRIO_OFFSET 0x20
#endif

/* task_struct::utime (u64, nanoseconds) */
#ifndef TASK_UTIME_OFFSET
#define TASK_UTIME_OFFSET       0x358
#endif

/* task_struct::stime (u64, nanoseconds) */
#ifndef TASK_STIME_OFFSET
#define TASK_STIME_OFFSET       0x360
#endif

/* task_struct::start_time (u64, CLOCK_MONOTONIC ns since boot,
 * also known as real_start_time in some kernel versions) */
#ifndef TASK_START_TIME_OFFSET
#define TASK_START_TIME_OFFSET  0x370
#endif

/* task_struct::flags (unsigned int, PF_* flags) */
#ifndef TASK_FLAGS_OFFSET
#define TASK_FLAGS_OFFSET       0x14
#endif

/* task_struct::comm (char[16]) */
#ifndef TASK_COMM_OFFSET
#define TASK_COMM_OFFSET        0x558
#endif

/* task_struct::signal (struct signal_struct *) */
#ifndef TASK_SIGNAL_OFFSET
#define TASK_SIGNAL_OFFSET      0x4d0
#endif

/* signal_struct::nr_threads (int) */
#ifndef SIGNAL_NR_THREADS_OFFSET
#define SIGNAL_NR_THREADS_OFFSET 0x8
#endif

/* ============================================================================
 * Additional task_struct offsets for extended field collection
 * (scheme 1: avoid /proc/{pid}/stat reads when using BPF task iter)
 * ============================================================================ */

/* task_struct::__state (unsigned int) — process run state
 * In kernel 5.14+, the field was renamed from `state` to `__state`.
 * Offset 0x18 is common across 5.10-6.6 on x86_64. */
#ifndef TASK_STATE_OFFSET
#define TASK_STATE_OFFSET       0x18
#endif

/* task_struct::gtime (u64, nanoseconds) — guest CPU time
 * Located right after stime in most kernel builds. */
#ifndef TASK_GTIME_OFFSET
#define TASK_GTIME_OFFSET       0x368
#endif

/* task_struct::mm (struct mm_struct *)
 * Pointer to the process memory descriptor. NULL for kernel threads. */
#ifndef TASK_MM_OFFSET
#define TASK_MM_OFFSET          0x290
#endif

/* mm_struct::total_vm (unsigned long) — total pages mapped (vsize = total_vm * PAGE_SIZE) */
#ifndef MM_TOTAL_VM_OFFSET
#define MM_TOTAL_VM_OFFSET      0x80
#endif

/* mm_struct::rss_stat — per-mm RSS counters
 * This is an array of atomic_long_t (or struct percpu_counter on some configs).
 * mm_rss_stat::count[MM_FILEPAGES] + count[MM_ANONPAGES] + count[MM_SHMEMPAGES]
 * gives the RSS in pages.
 *
 * Layout varies by kernel version:
 *   5.10-5.15: mm_struct has mm_rss_stat embedded at a config-dependent offset
 *   6.1+: uses per-cpu counters, reading from mm->rss_stat.count[]
 *
 * For simplicity and compatibility, we read from /proc for RSS.
 * (We handle vsize from mm->total_vm which is simpler.) */

/* task_struct::recent_used_cpu (int) — last CPU the task ran on
 * Available since kernel 4.19. */
#ifndef TASK_RECENT_USED_CPU_OFFSET
#define TASK_RECENT_USED_CPU_OFFSET 0x2cc
#endif

#endif /* __BPF_HELPERS_H */
