/* Host simulation of actual BPF C; this is not a verifier or live test. */
#include <stdint.h>
#include <stdio.h>
#include <string.h>
#include <stddef.h>
#include "../../bpf/taskstate.bpf.c"

#define CHECK(condition) do { \
    if (!(condition)) { \
        fprintf(stderr, "FAIL line %d: %s\n", __LINE__, #condition); \
        return 1; \
    } \
} while (0)
#define MS 1000000ULL
#define THREAD 2
#define CHILD 3
#define SLOTS 16

struct switch_event { __u64 common; __s32 prev_pid, next_pid; __u64 prev_state; };
struct wake_event { __u64 common; __s32 pid; };
struct fork_event { __u64 common; __s32 parent_pid, child_pid; };
static struct taskstate_config config;
static struct taskstate_context context[SLOTS], work[2];
static struct taskstate_known identities[SLOTS];
static struct taskstate_wake wake_records[SLOTS];
static struct taskstate_candidate candidate_records[SLOTS];
static unsigned char has_context[SLOTS], has_known[SLOTS], has_wake[SLOTS], has_candidate[SLOTS];
static struct taskstate_record output[64];
static __u64 counters[COUNTER_COUNT], clock_ns, anchor, current;
static __u32 current_cpu;
static int target_present, output_count, stack_calls;
static int context_full, output_full, probe_failure, wake_full, candidate_full, known_full;
static int kernel_error, user_success;
static __s64 probe_result[2];
static void (*during_stack)(void);

static void *lookup(void *map, const void *key)
{
    __u32 id = *(const __u32 *)key;
    if (map == &target_tgids)
        return id == 1 && target_present ? &anchor : NULL;
    if (map == &settings)
        return id == 0 ? &config : NULL;
    if (map == &probe)
        return id == 0 ? probe_result : NULL;
    if (map == &scratch)
        return id < 2 ? &work[id] : NULL;
    if (map == &counts)
        return id < COUNTER_COUNT ? &counters[id] : NULL;
    if (id >= SLOTS)
        return NULL;
    if (map == &contexts)
        return has_context[id] ? &context[id] : NULL;
    if (map == &known)
        return has_known[id] ? &identities[id] : NULL;
    if (map == &wakes)
        return has_wake[id] ? &wake_records[id] : NULL;
    if (map == &candidates)
        return has_candidate[id] ? &candidate_records[id] : NULL;
    return NULL;
}

static long update(void *map, const void *key, const void *value, __u64 flags)
{
    __u32 id = *(const __u32 *)key;
    if (id >= SLOTS)
        return -12;
    void *destination;
    unsigned char *present;
    size_t size;
    if (map == &contexts) {
        if (context_full)
            return -12;
        destination = &context[id]; present = &has_context[id]; size = sizeof(context[id]);
    } else if (map == &known) {
        if (known_full)
            return -12;
        destination = &identities[id]; present = &has_known[id]; size = sizeof(identities[id]);
    } else if (map == &wakes) {
        if (wake_full)
            return -12;
        destination = &wake_records[id]; present = &has_wake[id]; size = sizeof(wake_records[id]);
    } else if (map == &candidates) {
        if (candidate_full)
            return -12;
        destination = &candidate_records[id]; present = &has_candidate[id]; size = sizeof(candidate_records[id]);
    } else {
        return -1;
    }
    if (*present && flags == BPF_NOEXIST)
        return -17;
    memcpy(destination, value, size);
    *present = 1;
    return 0;
}

static long remove_entry(void *map, const void *key)
{
    __u32 id = *(const __u32 *)key;
    if (map == &target_tgids && id == 1)
        target_present = 0;
    if (id >= SLOTS)
        return 0;
    if (map == &contexts) has_context[id] = 0;
    if (map == &known) has_known[id] = 0;
    if (map == &wakes) has_wake[id] = 0;
    if (map == &candidates) has_candidate[id] = 0;
    return 0;
}

static long probe_read(void *destination, __u32 size, const void *source)
{
    if (probe_failure || !source)
        return -14;
    memcpy(destination, source, size);
    return 0;
}
static __u64 monotonic_time(void) { return clock_ns; }
static __u32 processor(void) { return current_cpu; }
static __u64 current_identity(void) { return current; }
static long current_comm(void *destination, __u32 size)
{
    memset(destination, 0, size);
    memcpy(destination, "test", size < 5 ? size : 5);
    return 0;
}
static long stack_id(void *ctx, void *map, __u64 flags)
{
    (void)ctx;
    if (map != &stacks || (flags != 0 && flags != BPF_F_USER_STACK))
        return -22;
    stack_calls++;
    if (during_stack) {
        void (*callback)(void) = during_stack;
        during_stack = NULL;
        callback();
    }
    return flags ? (user_success ? 8 : -14) : (kernel_error ? -12 : 7);
}
static long perf_output(void *ctx, void *map, __u64 flags, const void *event, __u64 size)
{
    (void)ctx;
    if (map != &events || flags != CPU_UNKNOWN || size != sizeof(output[0]) || output_full)
        return -28;
    memcpy(&output[output_count++], event, size);
    return 0;
}

static void reset(void)
{
    memset(context, 0, sizeof(context));
    memset(identities, 0, sizeof(identities));
    memset(wake_records, 0, sizeof(wake_records));
    memset(candidate_records, 0, sizeof(candidate_records));
    memset(has_context, 0, sizeof(has_context));
    memset(has_known, 0, sizeof(has_known));
    memset(has_wake, 0, sizeof(has_wake));
    memset(has_candidate, 0, sizeof(has_candidate));
    memset(counters, 0, sizeof(counters));
    memset(output, 0, sizeof(output));
    memset(&config, 0, sizeof(config));
    output_count = stack_calls = context_full = output_full = probe_failure = 0;
    wake_full = candidate_full = known_full = kernel_error = user_success = 0;
    probe_result[0] = probe_result[1] = (-9223372036854775807LL - 1);
    during_stack = NULL;
    clock_ns = 0;
    current = (1ULL << 32) | THREAD;
    target_present = 1;
    anchor = 1000;
    identities[THREAD] = (struct taskstate_known){
        .tgid = 1, .source = 1, .generation = 3000,
        .process_generation = 1000, .start_ticks = 23,
    };
    has_known[THREAD] = 1;
    config.enabled = 1;
    config.thresholds[0] = config.thresholds[1] = config.thresholds[2] = 10 * MS;
    config.sleep_mask = 1;
    config.disk_mask = 2;
    config.preempt_mask = 256;
    config.fields[0] = (struct taskstate_field){offsetof(struct switch_event, prev_pid), 4, 1};
    config.fields[1] = (struct taskstate_field){offsetof(struct switch_event, next_pid), 4, 1};
    config.fields[2] = (struct taskstate_field){offsetof(struct switch_event, prev_state), 8, 1};
    config.fields[3] = (struct taskstate_field){offsetof(struct wake_event, pid), 4, 1};
    config.fields[4] = (struct taskstate_field){offsetof(struct fork_event, parent_pid), 4, 1};
    config.fields[5] = (struct taskstate_field){offsetof(struct fork_event, child_pid), 4, 1};
    config.fields[6] = (struct taskstate_field){offsetof(struct wake_event, pid), 4, 1};
}

static void switch_task(int outgoing, __u64 time, int preempt, __u64 state)
{
    clock_ns = time;
    current_cpu = outgoing ? 1 : 3;
    current = outgoing ? (1ULL << 32) | THREAD : 0;
    struct switch_event event = {
        .prev_pid = outgoing ? THREAD : 0, .next_pid = outgoing ? 0 : THREAD,
        .prev_state = preempt ? 256 : state,
    };
    taskstate_switch(&event);
}
static void wake_tid(__u32 tid, __u64 time, int is_new)
{
    clock_ns = time;
    current_cpu = 2;
    struct wake_event event = {.pid = tid};
    if (is_new)
        taskstate_wakeup_new(&event);
    else
        taskstate_wakeup(&event);
}
static void wake_task(__u64 time) { wake_tid(THREAD, time, 0); }
static void exit_tid(__u32 tid, __u32 tgid, __u64 time)
{
    clock_ns = time;
    current = ((__u64)tgid << 32) | tid;
    struct wake_event event = {.pid = tid};
    taskstate_exit(&event);
}
static void fork_child(__u64 time)
{
    clock_ns = time;
    current = (1ULL << 32) | THREAD;
    struct fork_event event = {.parent_pid = THREAD, .child_pid = CHILD};
    taskstate_fork(&event);
}
static void child_switch(int outgoing, __u32 tgid, __u64 time)
{
    clock_ns = time;
    current_cpu = 3;
    current = outgoing ? ((__u64)tgid << 32) | CHILD : 0;
    struct switch_event event = {
        .prev_pid = outgoing ? CHILD : 0, .next_pid = outgoing ? 0 : CHILD,
        .prev_state = outgoing ? 1 : 0,
    };
    taskstate_switch(&event);
}
static void concurrent_wakeup(void)
{
    wake_task(clock_ns + MS);
}

int main(void)
{
    bpf_map_lookup_elem = lookup;
    bpf_map_update_elem = update;
    bpf_map_delete_elem = remove_entry;
    bpf_probe_read = probe_read;
    bpf_ktime_get_ns = monotonic_time;
    bpf_get_smp_processor_id = processor;
    bpf_get_current_pid_tgid = current_identity;
    bpf_get_current_comm = current_comm;
    bpf_get_stackid = stack_id;
    bpf_perf_event_output = perf_output;

    reset();
    CHECK(settings.value_size == 144 && contexts.value_size == 96 && scratch.max_entries == 2);
    CHECK(stacks.type == 7 && stacks.value_size == 256 && events.type == 4);
    switch_task(1, 100 * MS, 0, 1);
    wake_task(150 * MS);
    wake_task(200 * MS);
    switch_task(0, 250 * MS, 0, 0);
    CHECK(output_count == 2 && output[0].state == STATE_SLEEP);
    CHECK(output[0].start_ns == 100 * MS && output[0].end_ns == 150 * MS);
    CHECK(output[1].state == STATE_RUNNABLE && output[1].start_ns == 150 * MS);
    CHECK(output[1].end_ns == 250 * MS && output[1].kernel_id == -1 && output[1].user_id == -1);
    CHECK(output[0].kernel_id == 7 && output[0].user_id == -14 && (output[0].flags & F_USER_ERROR));
    CHECK(counters[DUPLICATE_WAKEUP] == 1 && stack_calls == 2);
    CHECK(output[0].thread_generation == 3000 && output[0].process_generation == 1000);
    CHECK(output[0].entry_cpu == 1 && output[0].wake_cpu == 2 && output[0].run_cpu == 3);
    CHECK(context[THREAD].phase == PHASE_RUNNING && context[THREAD].event.end_ns == 250 * MS);
    switch_task(1, 300 * MS, 1, 1);
    switch_task(0, 350 * MS, 0, 0);
    CHECK(output_count == 3 && output[2].state == STATE_RUNNABLE && (output[2].flags & F_PREEMPTED));
    CHECK(stack_calls == 2 && !(output[2].flags & (F_KERNEL_ERROR | F_USER_ERROR)));

    reset();
    config.enabled = 0;
    switch_task(1, 100 * MS, 0, 1);
    wake_task(150 * MS);
    fork_child(160 * MS);
    exit_tid(THREAD, 1, 170 * MS);
    CHECK(!has_context[THREAD] && !has_wake[THREAD] && !has_candidate[CHILD] && has_known[THREAD]);

    reset();
    anchor++;
    switch_task(1, 100 * MS, 0, 1);
    CHECK(!has_context[THREAD] && counters[IDENTITY_MISMATCH] > 0 && stack_calls == 0);
    reset();
    current = (7ULL << 32) | THREAD;
    struct switch_event mismatch = {.prev_pid = THREAD, .prev_state = 1};
    taskstate_switch(&mismatch);
    CHECK(!has_context[THREAD] && stack_calls == 0);
    reset();
    current = (1ULL << 32) | CHILD;
    taskstate_switch(&mismatch);
    CHECK(counters[IDENTITY_MISMATCH] == 1 && stack_calls == 0);

    reset();
    switch_task(1, 100 * MS, 0, 2);
    wake_task(110 * MS);
    switch_task(0, 120 * MS, 0, 0);
    CHECK(output_count == 2 && output[0].state == STATE_DISK && output[1].state == STATE_RUNNABLE);
    reset();
    switch_task(1, 100 * MS, 0, 2);
    wake_task(109 * MS);
    switch_task(0, 118 * MS, 0, 0);
    CHECK(output_count == 0);

    reset();
    wake_task(80 * MS);
    switch_task(1, 100 * MS, 0, 0);
    switch_task(0, 200 * MS, 0, 0);
    CHECK(output_count == 1 && output[0].start_ns == 100 * MS && (output[0].flags & F_EARLY_WAKEUP));
    reset();
    switch_task(1, 100 * MS, 0, 1);
    switch_task(0, 200 * MS, 0, 0);
    CHECK(output_count == 0 && counters[TRANSITION_MISSED] == 1);
    CHECK(context[THREAD].phase == PHASE_RUNNING);
    wake_task(220 * MS);
    switch_task(0, 250 * MS, 0, 0);
    CHECK(output_count == 0 && !has_wake[THREAD]);

    reset();
    switch_task(1, 100 * MS, 0, 1);
    wake_task(200 * MS);
    output_full = 1;
    switch_task(0, 300 * MS, 0, 0);
    CHECK(output_count == 0 && counters[OUTPUT_LOST] == 2);
    reset();
    context_full = 1;
    switch_task(1, 100 * MS, 0, 1);
    CHECK(counters[CONTEXT_FULL] == 1 && !has_context[THREAD] && stack_calls == 0);
    reset();
    wake_full = 1;
    wake_task(100 * MS);
    CHECK(counters[WAKE_MAP_FULL] == 1 && !has_wake[THREAD]);

    reset();
    config.thresholds[0] = 50 * MS;
    config.thresholds[1] = 80 * MS;
    config.thresholds[2] = 120 * MS;
    switch_task(1, 100 * MS, 0, 1);
    wake_task(150 * MS);
    switch_task(0, 200 * MS, 0, 0);
    switch_task(1, 300 * MS, 0, 2);
    wake_task(350 * MS);
    switch_task(0, 500 * MS, 0, 0);
    CHECK(output_count == 2 && output[0].state == STATE_SLEEP);
    CHECK(output[1].state == STATE_RUNNABLE && output[1].start_ns == 350 * MS);

    reset();
    kernel_error = 1;
    switch_task(1, 100 * MS, 0, 1);
    wake_task(150 * MS);
    switch_task(0, 200 * MS, 0, 0);
    CHECK(output[0].kernel_id == -12 && output[0].user_id == -14);
    CHECK(counters[KERNEL_STACK_FAILED] == 1 && counters[USER_STACK_FAILED] == 1);
    reset();
    probe_failure = 1;
    switch_task(1, 100 * MS, 0, 1);
    CHECK(counters[FIELD_READ_FAILED] == 1 && stack_calls == 0);
    reset();
    config.fields[0].offset = 257;
    taskstate_switch(&mismatch);
    CHECK(counters[FIELD_READ_FAILED] == 1);
    reset();
    config.fields[0].size = 3;
    taskstate_switch(&mismatch);
    CHECK(counters[FIELD_READ_FAILED] == 1);
    reset();
    config.fields[0].offset = 252;
    config.fields[0].size = 8;
    taskstate_switch(&mismatch);
    CHECK(counters[FIELD_READ_FAILED] == 1);
    reset();
    config.fields[0].is_signed = 2;
    taskstate_switch(&mismatch);
    CHECK(counters[FIELD_READ_FAILED] == 1);
    reset();
    __u64 value = 0;
    struct wake_event signed_event = {.pid = -1};
    CHECK(read_field(&signed_event, &config.fields[3], &value) && value == ~0ULL);

    reset();
    during_stack = concurrent_wakeup;
    switch_task(1, 100 * MS, 0, 1);
    CHECK(has_wake[THREAD] && context[THREAD].phase == STATE_SLEEP);
    switch_task(0, 150 * MS, 0, 0);
    CHECK(output_count == 1 && output[0].state == STATE_RUNNABLE && output[0].start_ns == 101 * MS);

    reset();
    wake_task(80 * MS);
    switch_task(0, 100 * MS, 0, 0);
    CHECK(output_count == 1 && output[0].state == STATE_RUNNABLE && !has_wake[THREAD]);
    CHECK(output[0].start_ns == 80 * MS && output[0].end_ns == 100 * MS);
    CHECK(context[THREAD].phase == PHASE_RUNNING && context[THREAD].event.end_ns == 100 * MS);
    wake_task(110 * MS);
    switch_task(0, 115 * MS, 0, 0);
    CHECK(output_count == 1 && !has_wake[THREAD]);
    exit_tid(THREAD, 1, 120 * MS);
    CHECK(output_count == 2 && output[1].state == 0 && (output[1].flags & F_TASK_EXIT));
    CHECK(!has_known[THREAD] && !has_wake[THREAD] && target_present);
    reset();
    switch_task(1, 100 * MS, 0, 1);
    wake_task(150 * MS);
    exit_tid(THREAD, 1, 200 * MS);
    CHECK(output_count == 3 && output[2].state == 0 && !has_context[THREAD] && !has_known[THREAD]);
    reset();
    identities[1] = identities[THREAD];
    identities[1].generation = 1001;
    has_known[1] = 1;
    exit_tid(1, 1, 100 * MS);
    CHECK(target_present && output_count == 1 && !has_known[1]);
    switch_task(1, 150 * MS, 0, 1);
    CHECK(stack_calls == 2 && has_context[THREAD]);
    wake_task(200 * MS);
    switch_task(0, 250 * MS, 0, 0);
    CHECK(output_count == 3 && output[1].state == STATE_SLEEP);

    reset();
    has_known[THREAD] = 0;
    wake_task(90 * MS);
    CHECK(!has_wake[THREAD] && !has_known[THREAD] && stack_calls == 0);
    switch_task(1, 100 * MS, 0, 1);
    CHECK(has_known[THREAD] && identities[THREAD].source == SOURCE_CURRENT);
    CHECK(identities[THREAD].generation == 100 * MS && identities[THREAD].start_ticks == 0);
    CHECK(stack_calls == 2);
    reset();
    has_known[THREAD] = 0;
    known_full = 1;
    switch_task(1, 100 * MS, 0, 1);
    CHECK(!has_known[THREAD] && stack_calls == 0 && counters[WAKE_MAP_FULL] == 1);

    reset();
    fork_child(50 * MS);
    CHECK(has_candidate[CHILD] && !has_known[CHILD]);
    wake_tid(CHILD, 80 * MS, 1);
    wake_tid(CHILD, 90 * MS, 0);
    child_switch(0, 1, 100 * MS);
    CHECK(!has_known[CHILD] && !has_context[CHILD] && stack_calls == 0);
    child_switch(1, 1, 150 * MS);
    CHECK(has_known[CHILD] && identities[CHILD].generation == 50 * MS && !has_candidate[CHILD]);
    CHECK(output_count == 2 && output[0].state == META_CONFIRM && output[1].state == STATE_RUNNABLE);
    CHECK(output[0].tid == CHILD && output[0].start_ns == 150 * MS && output[0].end_ns == 150 * MS);
    CHECK(output[1].start_ns == 80 * MS && output[1].end_ns == 100 * MS);
    CHECK(output[1].kernel_id == -1 && output[1].run_cpu == CPU_UNKNOWN);
    reset();
    fork_child(50 * MS);
    wake_tid(CHILD, 80 * MS, 1);
    child_switch(0, 1, 100 * MS);
    exit_tid(CHILD, 1, 110 * MS);
    CHECK(output_count == 3 && output[0].state == META_CONFIRM && output[1].state == STATE_RUNNABLE && output[2].state == 0);
    CHECK(output[1].start_ns == 80 * MS && output[1].end_ns == 100 * MS && stack_calls == 0);
    reset();
    has_known[CHILD] = has_context[CHILD] = has_wake[CHILD] = 1;
    fork_child(50 * MS);
    CHECK(!has_known[CHILD] && !has_context[CHILD] && !has_wake[CHILD] && has_candidate[CHILD]);
    reset();
    config.enabled = 2;
    switch_task(1, 100 * MS, 0, 1);
    CHECK(stack_calls == 0 && output_count == 0);
    exit_tid(THREAD, 1, 110 * MS);
    CHECK(!has_known[THREAD] && output_count == 0);
    reset();
    fork_child(50 * MS);
    wake_tid(CHILD, 80 * MS, 1);
    child_switch(0, 7, 100 * MS);
    child_switch(1, 7, 150 * MS);
    CHECK(!has_candidate[CHILD] && !has_known[CHILD] && output_count == 0 && stack_calls == 0);
    reset();
    fork_child(50 * MS);
    child_switch(0, 1, 70 * MS);
    wake_tid(CHILD, 80 * MS, 1);
    child_switch(1, 1, 150 * MS);
    CHECK(output_count == 1 && output[0].state == META_CONFIRM && counters[TRANSITION_MISSED] == 1 && has_known[CHILD]);
    reset();
    candidate_full = 1;
    fork_child(50 * MS);
    CHECK(!has_candidate[CHILD] && counters[WAKE_MAP_FULL] == 1);

    reset();
    switch_task(1, 100 * MS, 0, 1);
    wake_task(150 * MS);
    wake_records[THREAD].generation++;
    switch_task(0, 200 * MS, 0, 0);
    CHECK(output_count == 0 && counters[TRANSITION_MISSED] == 1);
    reset();
    switch_task(1, 100 * MS, 0, 1);
    context[THREAD].event.thread_generation++;
    switch_task(0, 200 * MS, 0, 0);
    CHECK(output_count == 0 && counters[IDENTITY_MISMATCH] == 1);

    reset();
    config.pad = 1;
    target_present = 0;
    user_success = 1;
    CHECK(probe.type == 2 && probe.value_size == 16 && probe.max_entries == 1);
    CHECK(probe_result[0] == (-9223372036854775807LL - 1));
    switch_task(1, 100 * MS, 0, 1);
    CHECK(probe_result[0] == 7 && probe_result[1] == 8 && stack_calls == 2);
    CHECK(!has_context[THREAD] && output_count == 0);
    reset();
    config.pad = 1;
    switch_task(1, 100 * MS, 1, 1);
    CHECK(stack_calls == 0 && probe_result[0] == (-9223372036854775807LL - 1));
    switch_task(1, 150 * MS, 0, 2);
    CHECK(probe_result[0] == 7 && probe_result[1] == -14 && output_count == 0);
    reset();
    config.pad = 7;
    switch_task(1, 100 * MS, 0, 1);
    CHECK(stack_calls == 0 && probe_result[1] == (-9223372036854775807LL - 1));

    reset();
    __u8 byte = 255;
    __u16 half = 65535;
    struct taskstate_field small = {.size = 1, .is_signed = 1};
    CHECK(read_field(&byte, &small, &value) && value == ~0ULL);
    small.is_signed = 0;
    CHECK(read_field(&byte, &small, &value) && value == 255);
    small.size = 2;
    small.is_signed = 1;
    CHECK(read_field(&half, &small, &value) && value == ~0ULL);
    small.is_signed = 0;
    CHECK(read_field(&half, &small, &value) && value == 65535);
    identities[THREAD].confirmed_ns = 90 * MS;
    wake_task(80 * MS);
    switch_task(0, 100 * MS, 0, 0);
    CHECK(output_count == 0 && context[THREAD].phase == PHASE_RUNNING);

    reset();
    has_known[THREAD] = 0;
    switch_task(1, 100 * MS, 0, 1);
    CHECK(output_count == 1 && output[0].state == META_CONFIRM);
    CHECK(output[0].start_ns == 100 * MS && output[0].end_ns == 100 * MS);
    CHECK(output[0].thread_generation == 100 * MS && output[0].process_generation == anchor);
    CHECK(output[0].tgid == 1 && output[0].tid == THREAD && output[0].kernel_id == -1);

    reset();
    switch_task(1, 100 * MS, 0, 1);
    wake_task(150 * MS);
    struct taskstate_context frozen_context = context[THREAD];
    struct taskstate_wake frozen_wake = wake_records[THREAD];
    config.enabled = 0;
    switch_task(0, 200 * MS, 0, 0);
    wake_task(210 * MS);
    fork_child(220 * MS);
    exit_tid(THREAD, 1, 230 * MS);
    CHECK(!memcmp(&frozen_context, &context[THREAD], sizeof(frozen_context)));
    CHECK(!memcmp(&frozen_wake, &wake_records[THREAD], sizeof(frozen_wake)));
    CHECK(has_known[THREAD] && !has_candidate[CHILD] && output_count == 0);

    puts("PASS: portable tracepoint BPF host state simulations; no verifier/live guarantee");
    return 0;
}
