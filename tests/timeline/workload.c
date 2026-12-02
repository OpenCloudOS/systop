#define _GNU_SOURCE
#include <errno.h>
#include <math.h>
#include <pthread.h>
#include <sched.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/prctl.h>
#include <sys/resource.h>
#include <sys/syscall.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>

static _Thread_local volatile unsigned long sink;
static int request_pipe[2];
static int reply_pipe[2];
static pthread_barrier_t running_start;

static uint64_t now_ns(void) {
    struct timespec ts;
    if (clock_gettime(CLOCK_MONOTONIC, &ts)) {
        perror("clock_gettime");
        exit(1);
    }
    return (uint64_t)ts.tv_sec * 1000000000 + ts.tv_nsec;
}

static int transfer(int fd, int writing) {
    char byte = 0;
    ssize_t n;
    do {
        n = writing ? write(fd, &byte, 1) : read(fd, &byte, 1);
    } while (n < 0 && errno == EINTR);
    return n == 1;
}

__attribute__((noinline)) static void burn(uint64_t until) {
    while (now_ns() < until)
        for (unsigned int i = 0; i < 1000; i++) sink = sink * 1664525 + 1013904223;
}

__attribute__((noinline)) static int block_c(int mode) {
    if (mode == 6) burn(now_ns() + 3000000);
    if (mode == 0 || mode == 3 || mode == 6) {
        struct timespec ts = {.tv_nsec = mode == 3 ? 50000000 : 1000000};
        int result;
        do {
            result = nanosleep(&ts, &ts);
        } while (result && errno == EINTR);
        if (result) return 0;
    } else if (mode == 1) {
        if (sched_yield()) return 0;
    } else if (mode == 2) {
        if (!transfer(request_pipe[1], 1) || !transfer(reply_pipe[0], 0)) return 0;
    } else {
        for (unsigned int i = 0; i < 100000; i++) sink = sink * 1664525 + 1013904223;
    }
    sink++;
    return 1;
}

__attribute__((noinline)) static int block_b(int mode) {
    int result = block_c(mode);
    sink += 3;
    return result;
}

__attribute__((noinline)) static int block_a(int mode) {
    int result = block_b(mode);
    sink += 7;
    return result;
}

static void *responder(void *unused) {
    (void)unused;
    prctl(PR_SET_NAME, "tl-ping");
    while (transfer(request_pipe[0], 0)) {
        if (!transfer(reply_pipe[1], 1)) break;
    }
    return NULL;
}

struct competitor {
    uint64_t deadline;
    unsigned long iterations;
    int mode;
    long tid;
};

static void *compete(void *argument) {
    struct competitor *worker = argument;
    worker->tid = syscall(SYS_gettid);
    prctl(PR_SET_NAME, worker->mode == 3 ? "tl-thread" : worker->mode == 6 ? "tl-running" : "tl-runnable");
    if (worker->mode == 6) pthread_barrier_wait(&running_start);
    while (now_ns() < worker->deadline) {
        block_a(worker->mode);
        worker->iterations++;
    }
    return NULL;
}

static double seconds(struct timeval tv) {
    return tv.tv_sec + tv.tv_usec / 1000000.0;
}

int main(int argc, char **argv) {
    if (argc < 3 || argc > 4 || (argc == 4 && strcmp(argv[3], "gated"))) {
        fprintf(stderr, "usage: %s sleep|yield|pingpong|longsleep|runnable|lifecycle|running seconds [gated]\n", argv[0]);
        return 2;
    }
    int mode;
    const char *name;
    if (!strcmp(argv[1], "sleep")) {
        mode = 0;
        name = "tl-sleep";
    } else if (!strcmp(argv[1], "yield")) {
        mode = 1;
        name = "tl-yield";
    } else if (!strcmp(argv[1], "pingpong")) {
        mode = 2;
        name = "tl-ping";
    } else if (!strcmp(argv[1], "longsleep")) {
        mode = 3;
        name = "tl-longsleep";
    } else if (!strcmp(argv[1], "runnable")) {
        mode = 4;
        name = "tl-runnable";
    } else if (!strcmp(argv[1], "lifecycle")) {
        mode = 5;
        name = "tl-lifecycle";
    } else if (!strcmp(argv[1], "running")) {
        mode = 6;
        name = "tl-running";
    } else {
        fprintf(stderr, "invalid workload mode\n");
        return 2;
    }
    char *end;
    errno = 0;
    double duration = strtod(argv[2], &end);
    if (errno || !*argv[2] || *end || !isfinite(duration) || duration < 0.01 || duration > 60) {
        fprintf(stderr, "seconds must be in 0.01..60\n");
        return 2;
    }
    if (prctl(PR_SET_NAME, name)) {
        perror("prctl");
        return 1;
    }
    int cpu = -1;
    if (mode == 4) {
        cpu_set_t allowed, selected;
        if (sched_getaffinity(0, sizeof(allowed), &allowed)) {
            perror("sched_getaffinity");
            return 1;
        }
        for (int i = 0; i < CPU_SETSIZE; i++) {
            if (CPU_ISSET(i, &allowed)) {
                cpu = i;
                break;
            }
        }
        if (cpu < 0) {
            fprintf(stderr, "no allowed CPU\n");
            return 1;
        }
        CPU_ZERO(&selected);
        CPU_SET(cpu, &selected);
        if (sched_setaffinity(0, sizeof(selected), &selected)) {
            perror("sched_setaffinity");
            return 1;
        }
    }
    int workers = mode == 6 ? 2 : mode == 4 || mode == 5;
    pthread_t threads[2];
    struct competitor worker[2];
    if (mode == 6) {
        pthread_barrier_init(&running_start, NULL, workers + 1);
        for (int i = 0; i < workers; i++) {
            worker[i] = (struct competitor){.mode = 6};
            int error = pthread_create(&threads[i], NULL, compete, &worker[i]);
            if (error) {
                fprintf(stderr, "pthread_create: %s\n", strerror(error));
                return 1;
            }
        }
    }
    if (argc == 4) {
        char ready;
        ssize_t n;
        printf("READY pid=%d\n", getpid());
        fflush(stdout);
        do {
            n = read(STDIN_FILENO, &ready, 1);
        } while (n < 0 && errno == EINTR);
        if (n != 1) {
            fprintf(stderr, "missing start signal\n");
            return 1;
        }
    }
    pthread_t thread;
    if (mode == 2) {
        if (pipe(request_pipe) || pipe(reply_pipe)) {
            perror("pipe");
            return 1;
        }
        int error = pthread_create(&thread, NULL, responder, NULL);
        if (error) {
            fprintf(stderr, "pthread_create: %s\n", strerror(error));
            return 1;
        }
    }
    struct rusage before, after;
    getrusage(RUSAGE_SELF, &before);
    uint64_t start = now_ns();
    uint64_t deadline = start + (uint64_t)(duration * 1000000000.0);
    pid_t child = -1;
    if (mode == 5) {
        child = fork();
        if (child < 0) { perror("fork"); return 1; }
        if (child == 0) {
            prctl(PR_SET_NAME, "tl-child");
            do { if (!block_a(3)) _exit(1); } while (now_ns() < deadline);
            _exit(0);
        }
    }
    if (mode == 6) {
        for (int i = 0; i < workers; i++) worker[i].deadline = deadline;
        pthread_barrier_wait(&running_start);
    }
    for (int i = 0; mode != 6 && i < workers; i++) {
        worker[i] = (struct competitor){.deadline = deadline, .mode = mode == 5 ? 3 : 4};
        int error = pthread_create(&threads[i], NULL, compete, &worker[i]);
        if (error) {
            fprintf(stderr, "pthread_create: %s\n", strerror(error));
            return 1;
        }
    }
    unsigned long iterations = 0;
    while (now_ns() < deadline) {
        if (!block_a(mode == 5 ? 3 : mode)) {
            fprintf(stderr, "workload operation failed\n");
            return 1;
        }
        iterations++;
    }
    for (int i = 0; i < workers; i++) {
        pthread_join(threads[i], NULL);
        iterations += worker[i].iterations;
    }
    if (mode == 5) {
        int status;
        pid_t waited;
        do { waited = waitpid(child, &status, 0); } while (waited < 0 && errno == EINTR);
        if (waited < 0 || !WIFEXITED(status) || WEXITSTATUS(status)) { fprintf(stderr, "lifecycle child failed\n"); return 1; }
        printf("thread_tid=%ld thread_tgid=%d child_pid=%d child_exit=0\n", worker[0].tid, getpid(), child);
    }
    uint64_t finish = now_ns();
    uint64_t elapsed = finish - start;
    getrusage(RUSAGE_SELF, &after);
    if (mode == 2) {
        close(request_pipe[1]);
        pthread_join(thread, NULL);
        close(request_pipe[0]);
        close(reply_pipe[0]);
        close(reply_pipe[1]);
    }
    printf("mode=%s pid=%d iterations=%lu elapsed_s=%.6f start_ns=%llu finish_ns=%llu cpu_s=%.6f voluntary_cs=%ld involuntary_cs=%ld\n",
           argv[1], getpid(), iterations, elapsed / 1000000000.0,
           (unsigned long long)start, (unsigned long long)finish,
           seconds(after.ru_utime) + seconds(after.ru_stime) - seconds(before.ru_utime) - seconds(before.ru_stime),
           after.ru_nvcsw - before.ru_nvcsw, after.ru_nivcsw - before.ru_nivcsw);
    if (mode == 4) printf("cpu=%d threads=2 worker_iterations=%lu\n", cpu, worker[0].iterations);
    return 0;
}
