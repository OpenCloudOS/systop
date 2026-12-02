// Multi-characterization micro-benchmark for validating FE/BE metrics.
// Modes:
//   compute  - pure ALU/integer math, high IPC, low FE/BE (pipeline full)
//   mem      - random pointer-chasing over a large array -> backend/mem bound
//   branch   - heavy branchy bit work -> frontend/decode pressure
// Usage: bench <compute|mem|branch> <seconds>

#define _GNU_SOURCE
#include <stdio.h>
#include <stdlib.h>
#include <time.h>

static volatile unsigned sink = 0;

static double now(void) {
    struct timespec t;
    clock_gettime(CLOCK_MONOTONIC, &t);
    return (double)t.tv_sec + t.tv_nsec * 1e-9;
}

static void bench_compute(double dur) {
    long n = 0;
    double s = now();
    while (now() - s < dur) {
        unsigned long x = 0x9e3779b97f4a7c15UL;
        for (int i = 0; i < 200000; i++) {
            x = (x * 1103515245UL + 12345UL) ^ (x >> 13) ^ (x << 7);
        }
        sink += (unsigned)(x & 0xff);
        n++;
    }
    printf("compute iters=%ld\n", n);
}

static void bench_mem(double dur) {
    const size_t SZ = 256UL * 1024 * 1024; // 256 MB
    unsigned *a = malloc(SZ);
    if (!a) { fprintf(stderr, "malloc failed\n"); exit(1); }
    for (size_t i = 0; i < SZ / sizeof(unsigned); i++) a[i] = (unsigned)i;
    size_t idx = 0; unsigned sum = 0;
    double s = now();
    while (now() - s < dur) {
        // pseudo-random walk -> heavy L2/L3 misses (backend bound)
        idx = (idx * 1103515245UL + 12345UL) % (SZ / sizeof(unsigned));
        sum += a[idx];
    }
    sink += sum;
    printf("mem sum=%u\n", sum);
}

static void bench_branch(double dur) {
    double s = now();
    long cnt = 0;
    while (now() - s < dur) {
        for (int i = 0; i < 100000; i++) {
            int v = i, p = 0;
            while (v) { if (v & 1) p ^= 1; v >>= 1; }
            if (p) cnt++;
        }
    }
    sink += (unsigned)(cnt & 0xff);
    printf("branch cnt=%ld\n", cnt);
}

int main(int argc, char **argv) {
    const char *mode = argc > 1 ? argv[1] : "compute";
    double dur = argc > 2 ? atof(argv[2]) : 3.0;
    if (mode[0] == 'c') bench_compute(dur);
    else if (mode[0] == 'm') bench_mem(dur);
    else if (mode[0] == 'b') bench_branch(dur);
    else { fprintf(stderr, "modes: compute|mem|branch\n"); return 1; }
    return 0;
}
