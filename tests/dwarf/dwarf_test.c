/*
 * DWARF unwind test program.
 *
 * Compiled WITHOUT frame pointers (-fomit-frame-pointer) to simulate
 * the same condition as glibc (which is built without -fno-omit-frame-pointer).
 *
 * Call chain: main -> deep_call_a -> deep_call_b -> deep_call_c -> hot_loop
 *
 * The hot_loop function burns CPU so that PMU sampling can capture it.
 * With FP-only unwind, the stack will break at the first -fomit-frame-pointer
 * frame. With DWARF unwind, we should see the full chain.
 *
 * Build:
 *   gcc -O2 -fomit-frame-pointer -g -o dwarf_test tests/dwarf_test.c
 *
 * The -g flag ensures .eh_frame (DWARF unwind info) is present.
 * The -fomit-frame-pointer flag removes frame pointers, breaking FP unwind.
 */

#include <stdio.h>
#include <stdlib.h>
#include <unistd.h>

/* Prevent inlining so each function appears as a separate frame.
 *
 * Also defeats gcc's tail-call optimization: each wrapper performs a
 * non-trivial post-call operation on the returned value so gcc must
 * emit a real `call` (not `jmp`) and keep the frame on the stack.
 * Without this, -O2 rewrites `return foo(n)` into `jmp foo` and the
 * intermediate frames disappear at runtime — which would make any
 * unwinder look broken even though it is faithfully reporting the
 * actual (shorter) stack.
 */
__attribute__((noinline)) volatile int hot_loop(int n) {
    volatile int sum = 0;
    for (int i = 0; i < n; i++) {
        sum += i * i;
        /* Add some complexity to prevent vectorization */
        if (sum > 1000000000) sum = 0;
    }
    return sum;
}

/* A global sink the optimizer can't see through — keeps the post-call
 * arithmetic alive and thus the caller frame on the stack. */
volatile int dwarf_test_sink;

__attribute__((noinline)) int deep_call_c(int n) {
    int r = hot_loop(n);
    dwarf_test_sink += r;            /* post-call side effect → no TCO */
    return r ^ (n & 0x1);
}

__attribute__((noinline)) int deep_call_b(int n) {
    int r = deep_call_c(n);
    dwarf_test_sink ^= r;
    return r + (n & 0x3);
}

__attribute__((noinline)) int deep_call_a(int n) {
    int r = deep_call_b(n);
    dwarf_test_sink -= r;
    return r - (n & 0x7);
}

/* Also test going through libc: malloc/free in the call chain */
__attribute__((noinline)) int libc_call_chain(int n) {
    /* This calls malloc -> ... -> mmap/brk (libc internals without FP) */
    volatile char *buf = malloc(4096);
    if (buf) {
        for (int i = 0; i < 4096; i++) {
            buf[i] = (char)(i & 0xFF);
        }
        int result = hot_loop(n / 10);
        free((void*)buf);
        return result;
    }
    return 0;
}

int main(int argc, char *argv[]) {
    int iterations = 100000000;
    if (argc > 1) {
        iterations = atoi(argv[1]);
    }

    printf("DWARF unwind test program (PID: %d)\n", getpid());
    printf("Running with %d iterations per loop...\n", iterations);
    printf("Compile flags: -O2 -fomit-frame-pointer -g\n");
    printf("Press Ctrl+C to stop.\n\n");

    volatile int result = 0;
    while (1) {
        /* Path 1: deep call chain without FP */
        result += deep_call_a(iterations);

        /* Path 2: call chain through libc (malloc/free) */
        result += libc_call_chain(iterations);

        /* Prevent dead code elimination */
        if (result == -1) {
            printf("result: %d\n", result);
        }
    }

    return 0;
}
