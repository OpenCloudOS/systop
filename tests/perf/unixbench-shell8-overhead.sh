#!/usr/bin/env bash
set -euo pipefail

if [[ -t 1 && -z "${NO_COLOR:-}" ]]; then
    BOLD='\033[1m'
    GREEN='\033[0;32m'
    YELLOW='\033[0;33m'
    RED='\033[0;31m'
    NC='\033[0m'
else
    BOLD='' GREEN='' YELLOW='' RED='' NC=''
fi

log() { printf '%b\n' "$*"; }
warn() { printf '%b\n' "${YELLOW}[WARN]${NC} $*" >&2; }
fail() { printf '%b\n' "${RED}[FAIL]${NC} $*" >&2; exit 1; }

UB_DIR="${UB_DIR:-$(pwd)}"
RUNS="${RUNS:-1}"
JOBS="${JOBS:-$(nproc)}"
SYSTOP_BIN="${SYSTOP_BIN:-systop}"
SYSTOP_CONFIG="${SYSTOP_CONFIG:-/root/config.toml}"
PERF_PERIOD="${PERF_PERIOD:-10000000}"
PERF_CALLGRAPH="${PERF_CALLGRAPH:--g}"
PERF_DRAIN_TIMEOUT="${PERF_DRAIN_TIMEOUT:-30}"
PERF_HOLDER_PERIOD="${PERF_HOLDER_PERIOD:-1000000000000}"
OUT_DIR="${OUT_DIR:-$UB_DIR/shell8-overhead-$(date +%Y%m%d-%H%M%S)}"
KEEP_DAEMON="${KEEP_DAEMON:-0}"
PERF_HOLDER_BIN=""

usage() {
    cat <<EOF
Usage: $(basename "$0") [options]

Run UnixBench shell8 three ways and compare overhead:
  1. baseline:                  UnixBench shell8 only
  2. perf-open-disabled:        perf_event_open fds held open but disabled
  3. perf-count-enabled:        perf_event_open counting events enabled, no reads
  4. perf-sample-enabled:       sampling events enabled with huge period, no reads
  5. perf-record:               perf record around UnixBench shell8
  6. systop-daemon:             systop daemon running while UnixBench shell8 runs

Run this script from the UnixBench directory, or pass -u /path/to/UnixBench.

Options:
  -u UB_DIR          UnixBench directory containing ./Run (default: current dir)
  -r RUNS            Repeat count per scenario (default: $RUNS)
  -j JOBS            UnixBench -c concurrency (default: nproc = $JOBS)
  -s SYSTOP_BIN      systop binary path/name (default: $SYSTOP_BIN)
  -c SYSTOP_CONFIG   systop daemon config path (default: $SYSTOP_CONFIG)
  -p PERF_PERIOD     perf record sample period (default: $PERF_PERIOD)
  -o OUT_DIR         output directory (default: $OUT_DIR)
  -k                 keep systop daemon running after the script
  -h                 show this help

Environment overrides: UB_DIR, RUNS, JOBS, SYSTOP_BIN, SYSTOP_CONFIG,
PERF_PERIOD, PERF_CALLGRAPH, PERF_DRAIN_TIMEOUT, PERF_HOLDER_PERIOD,
OUT_DIR, KEEP_DAEMON.
EOF
}

while getopts ':u:r:j:s:c:p:o:kh' opt; do
    case "$opt" in
        u) UB_DIR="$OPTARG" ;;
        r) RUNS="$OPTARG" ;;
        j) JOBS="$OPTARG" ;;
        s) SYSTOP_BIN="$OPTARG" ;;
        c) SYSTOP_CONFIG="$OPTARG" ;;
        p) PERF_PERIOD="$OPTARG" ;;
        o) OUT_DIR="$OPTARG" ;;
        k) KEEP_DAEMON=1 ;;
        h) usage; exit 0 ;;
        *) usage; exit 1 ;;
    esac
done

[[ -x "$UB_DIR/Run" ]] || fail "UnixBench Run not found or not executable: $UB_DIR/Run"
command -v perf >/dev/null 2>&1 || fail "perf not found"
command -v /usr/bin/time >/dev/null 2>&1 || fail "/usr/bin/time not found"
command -v cc >/dev/null 2>&1 || fail "cc not found; needed to build the embedded perf-event-holder helper"
command -v "$SYSTOP_BIN" >/dev/null 2>&1 || warn "systop not found in PATH; systop scenario will fail unless -s is an executable path"
[[ "$RUNS" =~ ^[0-9]+$ && "$RUNS" -ge 1 ]] || fail "RUNS must be a positive integer"
[[ "$JOBS" =~ ^[0-9]+$ && "$JOBS" -ge 1 ]] || fail "JOBS must be a positive integer"

mkdir -p "$OUT_DIR"
RESULTS_TSV="$OUT_DIR/results.tsv"
printf 'scenario\trun\tscore\telapsed_sec\tuser_sec\tsys_sec\tmax_rss_kb\tcollector_task_clock_ms\tcollector_cpu_sec\tperf_data_mb\tlog\n' > "$RESULTS_TSV"

cleanup() {
    pkill -f "$UB_DIR/pgms" 2>/dev/null || true
    pkill -f "$UB_DIR/Run" 2>/dev/null || true
    if [[ "$KEEP_DAEMON" != "1" ]]; then
        "$SYSTOP_BIN" daemon stop >/dev/null 2>&1 || true
    fi
}
trap cleanup EXIT INT TERM

extract_score() {
    awk '
        /Shell Scripts \(8 concurrent\)/ {
            for (i = NF; i >= 1; i--) {
                if ($i ~ /^[0-9]+(\.[0-9]+)?$/) { score = $i; break }
            }
        }
        END { if (score != "") print score; else print "0" }
    ' "$1"
}

extract_time_field() {
    local key="$1" file="$2"
    awk -v key="$key" '$0 ~ key { print $NF; found=1 } END { if (!found) print "0" }' "$file"
}

extract_perf_stat_field() {
    local pattern="$1" file="$2"
    awk -v pat="$pattern" '$0 ~ pat { gsub(/,/, "", $1); print $1; found=1 } END { if (!found) print "0" }' "$file"
}

run_unixbench() {
    local prefix="$1"
    /usr/bin/time -f 'elapsed_sec %e\nuser_sec %U\nsys_sec %S\nmax_rss_kb %M' \
        -o "$prefix.time" bash -c 'cd "$1" && ./Run -c "$2" -i 3 shell8' _ "$UB_DIR" "$JOBS" \
        > "$prefix.log" 2>&1
}

build_perf_event_holder() {
    local src="$OUT_DIR/perf-event-holder.c"
    PERF_HOLDER_BIN="$OUT_DIR/perf-event-holder"
    cat > "$src" <<'EOF_C'
#define _GNU_SOURCE
#include <errno.h>
#include <linux/perf_event.h>
#include <sched.h>
#include <signal.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/ioctl.h>
#include <sys/syscall.h>
#include <sys/wait.h>
#include <unistd.h>

static long perf_event_open(struct perf_event_attr *attr, pid_t pid, int cpu, int group_fd, unsigned long flags)
{
    return syscall(__NR_perf_event_open, attr, pid, cpu, group_fd, flags);
}

static void usage(const char *prog)
{
    fprintf(stderr, "Usage: %s --mode open-disabled|count-enabled|sample-enabled [--period N] -- command [args...]\n", prog);
}

static void close_fds(int *fds, int n)
{
    for (int i = 0; i < n; i++) {
        if (fds[i] >= 0) {
            close(fds[i]);
        }
    }
}

int main(int argc, char **argv)
{
    const char *mode = NULL;
    uint64_t period = 1000000000000ULL;
    int cmd_idx = -1;

    for (int i = 1; i < argc; i++) {
        if (strcmp(argv[i], "--mode") == 0 && i + 1 < argc) {
            mode = argv[++i];
        } else if (strcmp(argv[i], "--period") == 0 && i + 1 < argc) {
            period = strtoull(argv[++i], NULL, 10);
        } else if (strcmp(argv[i], "--") == 0) {
            cmd_idx = i + 1;
            break;
        } else {
            usage(argv[0]);
            return 2;
        }
    }

    if (!mode || cmd_idx <= 0 || cmd_idx >= argc) {
        usage(argv[0]);
        return 2;
    }

    int enable = strcmp(mode, "open-disabled") != 0;
    int sampling = strcmp(mode, "sample-enabled") == 0;
    if (strcmp(mode, "open-disabled") != 0 && strcmp(mode, "count-enabled") != 0 && !sampling) {
        usage(argv[0]);
        return 2;
    }

    long cpus = sysconf(_SC_NPROCESSORS_ONLN);
    if (cpus <= 0) {
        perror("sysconf(_SC_NPROCESSORS_ONLN)");
        return 1;
    }

    int *fds = calloc((size_t)cpus, sizeof(*fds));
    if (!fds) {
        perror("calloc");
        return 1;
    }
    for (long i = 0; i < cpus; i++) {
        fds[i] = -1;
    }

    struct perf_event_attr attr;
    memset(&attr, 0, sizeof(attr));
    attr.type = PERF_TYPE_HARDWARE;
    attr.size = sizeof(attr);
    attr.config = PERF_COUNT_HW_CPU_CYCLES;
    attr.disabled = 1;
    attr.exclude_hv = 1;
    if (sampling) {
        attr.sample_period = period;
        attr.sample_type = PERF_SAMPLE_IP;
    }

    int opened = 0;
    for (long cpu = 0; cpu < cpus; cpu++) {
        int fd = (int)perf_event_open(&attr, -1, (int)cpu, -1, 0);
        if (fd < 0) {
            fprintf(stderr, "perf_event_open cpu %ld failed: %s\n", cpu, strerror(errno));
            close_fds(fds, opened);
            free(fds);
            return 1;
        }
        fds[opened++] = fd;
    }

    if (enable) {
        for (int i = 0; i < opened; i++) {
            if (ioctl(fds[i], PERF_EVENT_IOC_ENABLE, 0) < 0) {
                perror("PERF_EVENT_IOC_ENABLE");
                close_fds(fds, opened);
                free(fds);
                return 1;
            }
        }
    }

    pid_t child = fork();
    if (child < 0) {
        perror("fork");
        close_fds(fds, opened);
        free(fds);
        return 1;
    }
    if (child == 0) {
        execvp(argv[cmd_idx], &argv[cmd_idx]);
        perror("execvp");
        _exit(127);
    }

    int status = 0;
    while (waitpid(child, &status, 0) < 0) {
        if (errno != EINTR) {
            perror("waitpid");
            status = 1;
            break;
        }
    }

    close_fds(fds, opened);
    free(fds);

    if (WIFEXITED(status)) {
        return WEXITSTATUS(status);
    }
    if (WIFSIGNALED(status)) {
        return 128 + WTERMSIG(status);
    }
    return 1;
}
EOF_C
    cc -std=gnu99 -O2 -Wall -Wextra -o "$PERF_HOLDER_BIN" "$src"
}

record_row() {
    local scenario="$1" run="$2" bench_log="$3" time_log="$4" stat_log="${5:-}" perf_data="${6:-}"
    local score elapsed user sys rss task_clock_ms collector_cpu perf_mb
    score=$(extract_score "$bench_log")
    elapsed=$(extract_time_field '^elapsed_sec ' "$time_log")
    user=$(extract_time_field '^user_sec ' "$time_log")
    sys=$(extract_time_field '^sys_sec ' "$time_log")
    rss=$(extract_time_field '^max_rss_kb ' "$time_log")
    task_clock_ms=0
    collector_cpu=0
    if [[ -n "$stat_log" && -f "$stat_log" ]]; then
        task_clock_ms=$(extract_perf_stat_field 'task-clock' "$stat_log")
        collector_cpu=$(awk -v ms="$task_clock_ms" 'BEGIN { printf "%.3f", ms / 1000.0 }')
    fi
    perf_mb=0
    if [[ -n "$perf_data" && -f "$perf_data" ]]; then
        perf_mb=$(du -m "$perf_data" | awk '{print $1}')
    fi
    printf '%s\t%s\t%s\t%s\t%s\t%s\t%s\t%s\t%s\t%s\t%s\n' \
        "$scenario" "$run" "$score" "$elapsed" "$user" "$sys" "$rss" \
        "$task_clock_ms" "$collector_cpu" "$perf_mb" "$bench_log" >> "$RESULTS_TSV"
}

run_baseline_once() {
    local run="$1"
    local prefix="$OUT_DIR/baseline-$run"
    run_unixbench "$prefix"
    record_row baseline "$run" "$prefix.log" "$prefix.time"
}

run_perf_holder_once() {
    local scenario="$1"
    local mode="$2"
    local run="$3"
    local prefix="$OUT_DIR/$scenario-$run"
    "$PERF_HOLDER_BIN" --mode "$mode" --period "$PERF_HOLDER_PERIOD" -- \
        bash -c 'run_unixbench "$1"' _ "$prefix" > "$prefix.holder.stdout" 2> "$prefix.holder.stderr"
    record_row "$scenario" "$run" "$prefix.log" "$prefix.time"
}

run_perf_once() {
    local run="$1"
    local prefix="$OUT_DIR/perf-record-$run"
    local data="$prefix.perf.data"
    local wrapper_pid perf_pid stat_pid=""
    perf record $PERF_CALLGRAPH -a -c "$PERF_PERIOD" -o "$data" \
        -- bash -c 'run_unixbench "$1"' _ "$prefix" > "$prefix.perf.stdout" 2> "$prefix.perf.stderr" &
    wrapper_pid=$!
    sleep 0.5
    perf_pid=$(pgrep -P "$wrapper_pid" -x perf | head -n1 || true)
    [[ -z "$perf_pid" ]] && perf_pid="$wrapper_pid"
    if kill -0 "$perf_pid" 2>/dev/null; then
        perf stat -p "$perf_pid" -e task-clock,context-switches,cpu-migrations,page-faults,cycles,instructions \
            -o "$prefix.perfstat" -- bash -c 'while kill -0 "$1" 2>/dev/null; do sleep 0.2; done' _ "$perf_pid" &
        stat_pid=$!
    else
        : > "$prefix.perfstat"
    fi
    local waited=0
    while kill -0 "$wrapper_pid" 2>/dev/null; do
        [[ -s "$prefix.time" ]] || { sleep 1; continue; }
        (( waited >= PERF_DRAIN_TIMEOUT )) && break
        sleep 1
        waited=$(( waited + 1 ))
    done
    if kill -0 "$wrapper_pid" 2>/dev/null; then
        warn "perf record still draining after UnixBench finished; terminating PID $wrapper_pid"
        kill -TERM "$wrapper_pid" "$perf_pid" 2>/dev/null || true
        sleep 2
        kill -KILL "$wrapper_pid" "$perf_pid" 2>/dev/null || true
    fi
    if [[ -n "$stat_pid" ]]; then
        wait "$stat_pid" 2>/dev/null || true
    fi
    wait "$wrapper_pid" 2>/dev/null || true
    record_row perf-record "$run" "$prefix.log" "$prefix.time" "$prefix.perfstat" "$data"
}

daemon_pid() {
    "$SYSTOP_BIN" daemon status 2>&1 \
        | sed 's/\x1b\[[0-9;]*m//g' \
        | awk '/^systop daemon is running/ { if (match($0, /PID[[:space:]]+([0-9]+)/, m)) print m[1] }' \
        | head -n1
}

start_systop_daemon() {
    "$SYSTOP_BIN" daemon stop >/dev/null 2>&1 || true
    sleep 2
    "$SYSTOP_BIN" daemon start --config "$SYSTOP_CONFIG" --clean > "$OUT_DIR/systop-start.log" 2>&1
    sleep 3
    local pid
    pid=$(daemon_pid)
    [[ "$pid" =~ ^[0-9]+$ ]] || fail "systop daemon started but PID was not found; see $OUT_DIR/systop-start.log"
    printf '%s\n' "$pid"
}

run_systop_once() {
    local run="$1"
    local prefix="$OUT_DIR/systop-daemon-$run"
    local pid
    pid=$(start_systop_daemon)
    "$SYSTOP_BIN" daemon status > "$prefix.status.before" 2>&1 || true
    perf stat -p "$pid" -e task-clock,context-switches,cpu-migrations,page-faults,cycles,instructions \
        -o "$prefix.perfstat" -- bash -c 'run_unixbench "$1"' _ "$prefix"
    "$SYSTOP_BIN" daemon status > "$prefix.status.after" 2>&1 || true
    if [[ "$KEEP_DAEMON" != "1" ]]; then
        "$SYSTOP_BIN" daemon stop >/dev/null 2>&1 || true
    fi
    record_row systop-daemon "$run" "$prefix.log" "$prefix.time" "$prefix.perfstat"
}

avg_field() {
    local scenario="$1" col="$2"
    awk -F '\t' -v scenario="$scenario" -v col="$col" '
        NR > 1 && $1 == scenario && $col + 0 > 0 { sum += $col; n++ }
        END { if (n) printf "%.3f", sum / n; else print "0" }
    ' "$RESULTS_TSV"
}

print_summary() {
    local baseline_score baseline_elapsed
    baseline_score=$(avg_field baseline 3)
    baseline_elapsed=$(avg_field baseline 4)

    log ""
    log "${BOLD}UnixBench shell8 overhead summary${NC}"
    log "output: $OUT_DIR"
    log "jobs=$JOBS runs=$RUNS perf_period=$PERF_PERIOD systop_config=$SYSTOP_CONFIG"
    log ""
    printf '%-15s %12s %12s %12s %14s %14s %12s\n' \
        'scenario' 'score' 'score_delta' 'elapsed_s' 'elapsed_ovh' 'collector_cpu' 'perf_data'

    for scenario in baseline perf-open-disabled perf-count-enabled perf-sample-enabled perf-record systop-daemon; do
        local score elapsed collector_cpu perf_mb score_delta elapsed_ovh
        score=$(avg_field "$scenario" 3)
        elapsed=$(avg_field "$scenario" 4)
        collector_cpu=$(avg_field "$scenario" 9)
        perf_mb=$(avg_field "$scenario" 10)
        score_delta=$(awk -v s="$score" -v b="$baseline_score" 'BEGIN { if (b > 0) printf "%+.2f%%", (s - b) * 100.0 / b; else print "n/a" }')
        elapsed_ovh=$(awk -v e="$elapsed" -v b="$baseline_elapsed" 'BEGIN { if (b > 0) printf "%+.2f%%", (e - b) * 100.0 / b; else print "n/a" }')
        printf '%-15s %12.1f %12s %12.2f %14s %14.3f %9.1fMB\n' \
            "$scenario" "$score" "$score_delta" "$elapsed" "$elapsed_ovh" "$collector_cpu" "$perf_mb"
    done

    log ""
    log "Raw results: $RESULTS_TSV"
    log "Key logs:"
    log "  baseline:      $OUT_DIR/baseline-*.log"
    log "  perf holders:  $OUT_DIR/perf-*-*.holder.stderr"
    log "  perf record:   $OUT_DIR/perf-record-*.perf.data"
    log "  systop daemon: $OUT_DIR/systop-daemon-*.perfstat and *.status.after"
}

export UB_DIR JOBS
export -f run_unixbench

build_perf_event_holder

log "${BOLD}==> Preflight${NC}"
log "UnixBench: $UB_DIR"
log "Output:    $OUT_DIR"
log "Runs:      $RUNS"
log "Iterations: 3"
log "Jobs:      $JOBS"
log "Systop:    $SYSTOP_BIN"
log "Config:    $SYSTOP_CONFIG"
log "Holder:    $PERF_HOLDER_BIN"

for ((i = 1; i <= RUNS; i++)); do
    log "${BOLD}==> baseline run $i/$RUNS${NC}"
    run_baseline_once "$i"
done

for ((i = 1; i <= RUNS; i++)); do
    log "${BOLD}==> perf open-disabled run $i/$RUNS${NC}"
    run_perf_holder_once perf-open-disabled open-disabled "$i"
done

for ((i = 1; i <= RUNS; i++)); do
    log "${BOLD}==> perf count-enabled run $i/$RUNS${NC}"
    run_perf_holder_once perf-count-enabled count-enabled "$i"
done

for ((i = 1; i <= RUNS; i++)); do
    log "${BOLD}==> perf sample-enabled run $i/$RUNS${NC}"
    run_perf_holder_once perf-sample-enabled sample-enabled "$i"
done

for ((i = 1; i <= RUNS; i++)); do
    log "${BOLD}==> perf record run $i/$RUNS${NC}"
    run_perf_once "$i"
done

for ((i = 1; i <= RUNS; i++)); do
    log "${BOLD}==> systop daemon run $i/$RUNS${NC}"
    run_systop_once "$i"
done

print_summary
