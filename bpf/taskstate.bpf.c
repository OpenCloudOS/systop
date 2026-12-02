// SPDX-License-Identifier: (LGPL-2.1 OR BSD-2-Clause)
typedef unsigned char __u8;
typedef signed char __s8;
typedef unsigned short __u16;
typedef short __s16;
typedef unsigned int __u32;
typedef int __s32;
typedef unsigned long long __u64;
typedef long long __s64;

#define SEC(name) __attribute__((section(name), used))
#define INLINE static __attribute__((always_inline)) inline
#define CPU_UNKNOWN ((__u32)-1)
#define BPF_NOEXIST 1
#define BPF_F_USER_STACK (1ULL << 8)
#define STATE_SLEEP 1
#define STATE_DISK 2
#define STATE_RUNNABLE 3
#define META_CONFIRM 4
#define PHASE_RUNNING 0
#define PHASE_CAPTURING 4
#define SOURCE_CURRENT 2
#define F_KERNEL_ERROR (1U << 0)
#define F_USER_ERROR (1U << 1)
#define F_KERNEL_TRUNCATED (1U << 2)
#define F_USER_TRUNCATED (1U << 3)
#define F_MISSING_WAKEUP (1U << 4)
#define F_TASK_EXIT (1U << 6)
#define F_EARLY_WAKEUP (1U << 7)
#define F_PREEMPTED (1U << 8)

enum counter {
    CONTEXT_FULL, OUTPUT_LOST, KERNEL_STACK_FAILED, USER_STACK_FAILED,
    IDENTITY_MISMATCH, DUPLICATE_WAKEUP, TRANSITION_MISSED,
    FIELD_READ_FAILED, WAKE_MAP_FULL, COUNTER_COUNT,
};

struct taskstate_field { __u32 offset, size, is_signed; };
struct taskstate_config {
    __u32 enabled, pad;
    __u64 thresholds[3];
    __u64 sleep_mask, disk_mask, preempt_mask;
    struct taskstate_field fields[7];
    __u32 pad_end;
};
struct taskstate_record {
    __u64 start_ns, end_ns, thread_generation, process_generation;
    __u32 tgid, tid, state, flags, entry_cpu, wake_cpu, run_cpu;
    __s32 kernel_id, user_id;
    __u32 pad;
    char comm[16];
};
struct taskstate_context {
    struct taskstate_record event;
    __u32 phase, version;
};
struct taskstate_known {
    __u32 tgid, source;
    __u64 generation, process_generation, start_ticks, confirmed_ns;
};
struct taskstate_candidate {
    __u64 fork_ns, wake_ns, first_in_ns;
    __u32 parent_tgid, pad;
};
struct taskstate_wake {
    __u64 generation, wake_ns;
    __u32 cpu, pad;
};
struct bpf_map_def {
    __u32 type, key_size, value_size, max_entries, map_flags;
};
_Static_assert(sizeof(struct bpf_map_def) == 20, "map ABI");
_Static_assert(sizeof(struct taskstate_field) == 12, "field ABI");
_Static_assert(sizeof(struct taskstate_config) == 144, "config ABI");
_Static_assert(sizeof(struct taskstate_record) == 88, "event ABI");
_Static_assert(sizeof(struct taskstate_context) == 96, "context ABI");
_Static_assert(sizeof(struct taskstate_known) == 40, "known ABI");
_Static_assert(sizeof(struct taskstate_candidate) == 32, "candidate ABI");
_Static_assert(sizeof(struct taskstate_wake) == 24, "wake ABI");

struct bpf_map_def settings SEC("maps") = {2, 4, 144, 1, 0};
struct bpf_map_def target_tgids SEC("maps") = {1, 4, 8, 1024, 0};
struct bpf_map_def known SEC("maps") = {1, 4, 40, 16384, 0};
struct bpf_map_def candidates SEC("maps") = {1, 4, 32, 4096, 0};
struct bpf_map_def wakes SEC("maps") = {1, 4, 24, 16384, 0};
struct bpf_map_def contexts SEC("maps") = {1, 4, 96, 16384, 0};
struct bpf_map_def stacks SEC("maps") = {7, 4, 256, 16384, 0};
struct bpf_map_def counts SEC("maps") = {6, 4, 8, COUNTER_COUNT, 0};
struct bpf_map_def events SEC("maps") = {4, 4, 4, 0, 0};
struct bpf_map_def scratch SEC("maps") = {6, 4, 96, 2, 0};
struct bpf_map_def probe SEC("maps") = {2, 4, 16, 1, 0};

static void *(*bpf_map_lookup_elem)(void *, const void *) = (void *)1;
static long (*bpf_map_update_elem)(void *, const void *, const void *, __u64) = (void *)2;
static long (*bpf_map_delete_elem)(void *, const void *) = (void *)3;
static long (*bpf_probe_read)(void *, __u32, const void *) = (void *)4;
static __u64 (*bpf_ktime_get_ns)(void) = (void *)5;
static __u32 (*bpf_get_smp_processor_id)(void) = (void *)8;
static __u64 (*bpf_get_current_pid_tgid)(void) = (void *)14;
static long (*bpf_get_current_comm)(void *, __u32) = (void *)16;
static long (*bpf_perf_event_output)(void *, void *, __u64, const void *, __u64) = (void *)25;
static long (*bpf_get_stackid)(void *, void *, __u64) = (void *)27;

INLINE void count(__u32 index)
{
    __u64 *value = bpf_map_lookup_elem(&counts, &index);
    if (value)
        *value += 1;
}

INLINE struct taskstate_config *configuration(void)
{
    __u32 zero = 0;
    struct taskstate_config *config = bpf_map_lookup_elem(&settings, &zero);
    return config && config->enabled ? config : 0;
}

INLINE int read_field(void *ctx, const struct taskstate_field *field, __u64 *value)
{
    __u32 offset = field->offset;
    __u32 size = field->size;
    if (offset > 256 || size > 256 - offset || field->is_signed > 1)
        goto failed;
    if (size == 1) {
        __u8 v = 0;
        if (bpf_probe_read(&v, 1, (char *)ctx + offset))
            goto failed;
        *value = field->is_signed ? (__u64)(__s64)(__s8)v : v;
        return 1;
    }
    if (size == 2) {
        __u16 v = 0;
        if (bpf_probe_read(&v, 2, (char *)ctx + offset))
            goto failed;
        *value = field->is_signed ? (__u64)(__s64)(__s16)v : v;
        return 1;
    }
    if (size == 4) {
        __u32 v = 0;
        if (bpf_probe_read(&v, 4, (char *)ctx + offset))
            goto failed;
        *value = field->is_signed ? (__u64)(long long)(__s32)v : v;
        return 1;
    }
    if (size == 8) {
        if (bpf_probe_read(value, 8, (char *)ctx + offset))
            goto failed;
        return 1;
    }
failed:
    count(FIELD_READ_FAILED);
    return 0;
}

INLINE struct taskstate_known *identified(__u32 tid)
{
    struct taskstate_known *id = bpf_map_lookup_elem(&known, &tid);
    if (!id)
        return 0;
    __u64 *anchor = bpf_map_lookup_elem(&target_tgids, &id->tgid);
    if (!anchor)
        return 0;
    if (!id->generation || !*anchor || *anchor != id->process_generation) {
        count(IDENTITY_MISMATCH);
        return 0;
    }
    return id;
}

INLINE void init_record(struct taskstate_record *event, __u32 tid,
                        const struct taskstate_known *id)
{
    __builtin_memset(event, 0, sizeof(*event));
    event->thread_generation = id->generation;
    event->process_generation = id->process_generation;
    event->tgid = id->tgid;
    event->tid = tid;
    event->entry_cpu = CPU_UNKNOWN;
    event->wake_cpu = CPU_UNKNOWN;
    event->run_cpu = CPU_UNKNOWN;
    event->kernel_id = -1;
    event->user_id = -1;
}

INLINE void emit(void *ctx, const struct taskstate_config *config,
                 struct taskstate_record *event)
{
    __u64 threshold;
    if (event->state == STATE_SLEEP)
        threshold = config->thresholds[0];
    else if (event->state == STATE_DISK)
        threshold = config->thresholds[1];
    else if (event->state == STATE_RUNNABLE)
        threshold = config->thresholds[2];
    else if ((event->state == 0 && (event->flags & F_TASK_EXIT)) ||
             event->state == META_CONFIRM)
        threshold = 0;
    else
        return;
    if (event->state >= STATE_SLEEP && event->state <= STATE_RUNNABLE &&
        (event->end_ns <= event->start_ns ||
        event->end_ns - event->start_ns < threshold))
        return;
    if (bpf_perf_event_output(ctx, &events, CPU_UNKNOWN, event, sizeof(*event)))
        count(OUTPUT_LOST);
}

INLINE struct taskstate_context *get_context(__u32 tid,
                  const struct taskstate_known *id, struct taskstate_context *seed)
{
    struct taskstate_context *context = bpf_map_lookup_elem(&contexts, &tid);
    if (!context) {
        __builtin_memset(seed, 0, sizeof(*seed));
        init_record(&seed->event, tid, id);
        long result = bpf_map_update_elem(&contexts, &tid, seed, BPF_NOEXIST);
        if (result && result != -17) {
            count(CONTEXT_FULL);
            return 0;
        }
        context = bpf_map_lookup_elem(&contexts, &tid);
    }
    if (context && (context->event.thread_generation != id->generation ||
                   context->event.process_generation != id->process_generation ||
                   context->event.tgid != id->tgid)) {
        count(IDENTITY_MISMATCH);
        return 0;
    }
    return context;
}

INLINE struct taskstate_known *identify_current(void *ctx,
        const struct taskstate_config *config, __u32 tid, __u32 tgid,
        __u64 now, struct taskstate_record *output)
{
    __u64 *anchor = bpf_map_lookup_elem(&target_tgids, &tgid);
    struct taskstate_candidate *candidate = bpf_map_lookup_elem(&candidates, &tid);
    if (!anchor || !*anchor) {
        if (candidate)
            bpf_map_delete_elem(&candidates, &tid);
        return 0;
    }
    struct taskstate_known *id = bpf_map_lookup_elem(&known, &tid);
    if (id) {
        if (id->tgid != tgid || id->process_generation != *anchor || !id->generation) {
            count(IDENTITY_MISMATCH);
            return 0;
        }
        return id;
    }
    struct taskstate_known seed = {
        .tgid = tgid, .source = SOURCE_CURRENT,
        .generation = candidate && candidate->parent_tgid == tgid ? candidate->fork_ns : now,
        .process_generation = *anchor, .confirmed_ns = now,
    };
    long result = bpf_map_update_elem(&known, &tid, &seed, BPF_NOEXIST);
    if (result && result != -17) {
        count(WAKE_MAP_FULL);
        return 0;
    }
    id = identified(tid);
    if (!id || id->tgid != tgid)
        return 0;
    if (!result) {
        init_record(output, tid, id);
        output->state = META_CONFIRM;
        output->start_ns = now;
        output->end_ns = now;
        if (bpf_get_current_comm(output->comm, sizeof(output->comm)))
            count(FIELD_READ_FAILED);
        emit(ctx, config, output);
    }
    if (candidate) {
        if (candidate->parent_tgid == tgid && candidate->fork_ns &&
            candidate->fork_ns <= candidate->wake_ns &&
            candidate->wake_ns <= candidate->first_in_ns &&
            candidate->first_in_ns <= now) {
            init_record(output, tid, id);
            output->state = STATE_RUNNABLE;
            output->start_ns = candidate->wake_ns;
            output->end_ns = candidate->first_in_ns;
            output->run_cpu = CPU_UNKNOWN;
            bpf_get_current_comm(output->comm, sizeof(output->comm));
            emit(ctx, config, output);
        } else {
            count(TRANSITION_MISSED);
        }
        bpf_map_delete_elem(&candidates, &tid);
    }
    return id;
}

INLINE int valid_wake(const struct taskstate_wake *wake,
        const struct taskstate_known *id, __u64 start, __u64 end)
{
    return wake && wake->generation == id->generation &&
           wake->wake_ns >= start && wake->wake_ns <= end;
}

/* Context ownership belongs to sched_switch; wakeups only publish wakes. */
INLINE void switch_out(void *ctx, const struct taskstate_config *config,
        __u32 tid, __u64 raw_state, __u64 now, __u32 cpu,
        struct taskstate_context *seed, struct taskstate_record *output)
{
    __u64 current = bpf_get_current_pid_tgid();
    if ((__u32)current != tid) {
        count(IDENTITY_MISMATCH);
        return;
    }
    struct taskstate_known *id = identify_current(ctx, config, tid, current >> 32,
                                                now, output);
    if (!id)
        return;
    __u32 state;
    if (!raw_state || (raw_state & config->preempt_mask))
        state = STATE_RUNNABLE;
    else if (raw_state & config->disk_mask)
        state = STATE_DISK;
    else if (raw_state & config->sleep_mask)
        state = STATE_SLEEP;
    else
        return;
    struct taskstate_context *context = get_context(tid, id, seed);
    if (!context)
        return;
    struct taskstate_wake *old = bpf_map_lookup_elem(&wakes, &tid);
    __u32 early_cpu = CPU_UNKNOWN;
    if (old && old->generation == id->generation && old->wake_ns <= now)
        early_cpu = old->cpu;
    bpf_map_delete_elem(&wakes, &tid);
    context->version++;
    context->phase = PHASE_CAPTURING;
    init_record(&context->event, tid, id);
    context->event.start_ns = now;
    context->event.state = state;
    context->event.entry_cpu = cpu;
    if (bpf_get_current_comm(context->event.comm, sizeof(context->event.comm)))
        count(FIELD_READ_FAILED);
    if (state == STATE_RUNNABLE) {
        if (raw_state & config->preempt_mask)
            context->event.flags |= F_PREEMPTED;
        if (early_cpu != CPU_UNKNOWN) {
            context->event.flags |= F_EARLY_WAKEUP;
            context->event.wake_cpu = early_cpu;
        }
    } else {
        context->event.kernel_id = bpf_get_stackid(ctx, &stacks, 0);
        context->event.user_id = bpf_get_stackid(ctx, &stacks, BPF_F_USER_STACK);
        if (context->event.kernel_id < 0) {
            context->event.flags |= F_KERNEL_ERROR;
            count(KERNEL_STACK_FAILED);
        }
        if (context->event.user_id < 0) {
            context->event.flags |= F_USER_ERROR;
            count(USER_STACK_FAILED);
        }
    }
    context->phase = state;
    context->version++;
}

INLINE void finish(void *ctx, const struct taskstate_config *config,
        __u32 tid, const struct taskstate_known *id, __u64 now, __u32 cpu,
        __u32 flags, struct taskstate_record *output)
{
    struct taskstate_context *context = bpf_map_lookup_elem(&contexts, &tid);
    if (!context)
        return;
    if (context->event.thread_generation != id->generation ||
        context->event.process_generation != id->process_generation ||
        context->event.tgid != id->tgid) {
        count(IDENTITY_MISMATCH);
        return;
    }
    struct taskstate_wake *wake = bpf_map_lookup_elem(&wakes, &tid);
    __u32 phase = context->phase;
    if (phase == STATE_SLEEP || phase == STATE_DISK) {
        if (valid_wake(wake, id, context->event.start_ns, now)) {
            __builtin_memcpy(output, &context->event, sizeof(*output));
            output->end_ns = wake->wake_ns;
            output->wake_cpu = wake->cpu;
            output->run_cpu = cpu;
            output->flags |= flags;
            emit(ctx, config, output);
            init_record(output, tid, id);
            __builtin_memcpy(output->comm, context->event.comm, sizeof(output->comm));
            output->state = STATE_RUNNABLE;
            output->start_ns = wake->wake_ns;
            output->end_ns = now;
            output->wake_cpu = wake->cpu;
            output->run_cpu = cpu;
            output->flags = flags;
            emit(ctx, config, output);
        } else {
            count(TRANSITION_MISSED);
        }
    } else if (phase == STATE_RUNNABLE) {
        __builtin_memcpy(output, &context->event, sizeof(*output));
        output->end_ns = now;
        output->run_cpu = cpu;
        output->flags |= flags;
        if (valid_wake(wake, id, output->start_ns, now))
            output->wake_cpu = wake->cpu;
        emit(ctx, config, output);
    } else if (phase != PHASE_RUNNING) {
        count(TRANSITION_MISSED);
    }
    context->version++;
    context->phase = PHASE_RUNNING;
    context->event.state = 0;
    context->event.start_ns = 0;
    context->event.end_ns = now;
    context->version++;
    bpf_map_delete_elem(&wakes, &tid);
}

SEC("tracepoint/sched/sched_switch")
int taskstate_switch(void *ctx)
{
    struct taskstate_config *config = configuration();
    if (!config || config->enabled != 1)
        return 0;
    __u64 prev = 0, next = 0, state = 0;
    if (!read_field(ctx, &config->fields[0], &prev) ||
        !read_field(ctx, &config->fields[1], &next) ||
        !read_field(ctx, &config->fields[2], &state))
        return 0;
    __u32 zero = 0, one = 1;
    if (config->pad) {
        __u64 current = bpf_get_current_pid_tgid();
        if (current >> 32 == config->pad && (__u32)current == (__u32)prev &&
            state && !(state & config->preempt_mask) &&
            (state & (config->sleep_mask | config->disk_mask))) {
            __s64 *result = bpf_map_lookup_elem(&probe, &zero);
            if (result) {
                result[0] = bpf_get_stackid(ctx, &stacks, 0);
                result[1] = bpf_get_stackid(ctx, &stacks, BPF_F_USER_STACK);
            }
        }
        return 0;
    }
    struct taskstate_context *seed = bpf_map_lookup_elem(&scratch, &zero);
    struct taskstate_context *work = bpf_map_lookup_elem(&scratch, &one);
    if (!seed || !work)
        return 0;
    __u64 now = bpf_ktime_get_ns();
    __u32 cpu = bpf_get_smp_processor_id();
    switch_out(ctx, config, prev, state, now, cpu, seed, &work->event);
    __u32 tid = next;
    struct taskstate_known *id = identified(tid);
    if (id) {
        if (!bpf_map_lookup_elem(&contexts, &tid)) {
            struct taskstate_context *context = get_context(tid, id, seed);
            struct taskstate_wake *wake = bpf_map_lookup_elem(&wakes, &tid);
            if (context && valid_wake(wake, id, id->confirmed_ns, now)) {
                context->event.state = STATE_RUNNABLE;
                context->event.start_ns = wake->wake_ns;
                context->event.wake_cpu = wake->cpu;
                context->phase = STATE_RUNNABLE;
            }
        }
        finish(ctx, config, tid, id, now, cpu, 0, &work->event);
        bpf_map_delete_elem(&wakes, &tid);
    } else {
        struct taskstate_candidate *candidate = bpf_map_lookup_elem(&candidates, &tid);
        if (candidate && !candidate->first_in_ns)
            candidate->first_in_ns = now;
    }
    return 0;
}

INLINE int wakeup(void *ctx)
{
    struct taskstate_config *config = configuration();
    __u64 value = 0;
    if (!config || config->enabled != 1 || !read_field(ctx, &config->fields[3], &value))
        return 0;
    __u32 tid = value;
    __u64 now = bpf_ktime_get_ns();
    struct taskstate_known *id = identified(tid);
    if (!id) {
        struct taskstate_candidate *candidate = bpf_map_lookup_elem(&candidates, &tid);
        if (candidate && !candidate->wake_ns)
            candidate->wake_ns = now;
        return 0;
    }
    struct taskstate_wake *existing = bpf_map_lookup_elem(&wakes, &tid);
    if (existing && existing->generation == id->generation) {
        count(DUPLICATE_WAKEUP);
        return 0;
    }
    if (existing)
        bpf_map_delete_elem(&wakes, &tid);
    struct taskstate_wake wake = {
        .generation = id->generation, .wake_ns = now,
        .cpu = bpf_get_smp_processor_id(),
    };
    long result = bpf_map_update_elem(&wakes, &tid, &wake, BPF_NOEXIST);
    if (result == -17)
        count(DUPLICATE_WAKEUP);
    else if (result)
        count(WAKE_MAP_FULL);
    return 0;
}

SEC("tracepoint/sched/sched_wakeup")
int taskstate_wakeup(void *ctx) { return wakeup(ctx); }
SEC("tracepoint/sched/sched_wakeup_new")
int taskstate_wakeup_new(void *ctx) { return wakeup(ctx); }

SEC("tracepoint/sched/sched_process_fork")
int taskstate_fork(void *ctx)
{
    struct taskstate_config *config = configuration();
    __u64 parent = 0, child = 0;
    if (!config || !read_field(ctx, &config->fields[4], &parent) ||
        !read_field(ctx, &config->fields[5], &child))
        return 0;
    __u64 current = bpf_get_current_pid_tgid();
    if ((__u32)current != parent) {
        count(IDENTITY_MISMATCH);
        return 0;
    }
    __u32 tgid = current >> 32, tid = child;
    __u64 *anchor = bpf_map_lookup_elem(&target_tgids, &tgid);
    if (!anchor || !*anchor)
        return 0;
    bpf_map_delete_elem(&known, &tid);
    bpf_map_delete_elem(&contexts, &tid);
    bpf_map_delete_elem(&wakes, &tid);
    bpf_map_delete_elem(&candidates, &tid);
    struct taskstate_candidate candidate = {
        .fork_ns = bpf_ktime_get_ns(), .parent_tgid = tgid,
    };
    if (bpf_map_update_elem(&candidates, &tid, &candidate, BPF_NOEXIST))
        count(WAKE_MAP_FULL);
    return 0;
}

SEC("tracepoint/sched/sched_process_exit")
int taskstate_exit(void *ctx)
{
    struct taskstate_config *config = configuration();
    __u64 value = 0;
    if (!config || !read_field(ctx, &config->fields[6], &value))
        return 0;
    __u32 tid = value;
    __u64 current = bpf_get_current_pid_tgid();
    if ((__u32)current != tid) {
        count(IDENTITY_MISMATCH);
        return 0;
    }
    __u32 one = 1;
    struct taskstate_context *work = bpf_map_lookup_elem(&scratch, &one);
    __u64 now = bpf_ktime_get_ns();
    struct taskstate_known *id = identified(tid);
    if (config->enabled == 1 && work && !id)
        id = identify_current(ctx, config, tid, current >> 32, now, &work->event);
    if (!id || id->tgid != current >> 32) {
        bpf_map_delete_elem(&candidates, &tid);
        return 0;
    }
    if (work && config->enabled == 1) {
        finish(ctx, config, tid, id, now, bpf_get_smp_processor_id(), F_TASK_EXIT, &work->event);
        init_record(&work->event, tid, id);
        work->event.end_ns = now;
        work->event.flags = F_TASK_EXIT;
        bpf_get_current_comm(work->event.comm, sizeof(work->event.comm));
        emit(ctx, config, &work->event);
    }
    bpf_map_delete_elem(&contexts, &tid);
    bpf_map_delete_elem(&wakes, &tid);
    bpf_map_delete_elem(&known, &tid);
    bpf_map_delete_elem(&candidates, &tid);
    return 0;
}

char LICENSE[] SEC("license") = "GPL";
