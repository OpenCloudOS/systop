#!/usr/bin/env bash
#
# task_event_stress.sh — Task-event-dominated stress test for systop daemon.
#
# Drives the task-event pipeline (FORK / EXIT / COMM / MMAP2) by
# running UnixBench's fork-heavy subset.  UnixBench's process /
# shell-script tests produce thousands of fork+exec+exit per second
# and hundreds of MMAP2 events from shared-library loads, so the
# Task Writer and Dict Writer sit on the hot path:
#
#   1. Reader threads still pull samples (baseline cycles), but far
#      fewer than under `stress -c`.
#   2. Task Writer drains per-Reader `prepared_queue` and MMAP2 aux,
#      filling filename/template dicts and pushing DictWriteRequests.
#   3. Dict Writer inserts thousands of FNAM / TMPL entries and
#      applies fp-refcount deltas.
#
# What we assert — same shape as sample_stress.sh, with the addition
# of a "task event lost" check which is the single most informative
# symptom of Task Writer falling behind:
#
#   1. Resource ceiling:  daemon %CPU ≤ budget,  RSS ≤ budget
#   2. SLA:               ring / task writer / dict writer avg slice
#                         (expect higher pressure on task writer)
#   3. Correctness:       0 dropped samples AND 0 task_events_lost,
#                         samples/sec > 0,  fork events > 0
#
# Usage:
#   sudo bash tests/perf/task_event_stress.sh
#   sudo bash tests/perf/task_event_stress.sh -u /opt/UnixBench -i 2
#
# Exit codes:
#   0 — all assertions passed
#   1 — at least one FAIL-level assertion

set -euo pipefail
SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
# shellcheck source=common.sh
source "$SCRIPT_DIR/common.sh"

# ---------------------------------------------------------------------------
# Defaults
# ---------------------------------------------------------------------------
UB_DIR="${UB_DIR:-/root/UnixBench}"
UB_ITER=2                              # `./Run -i 2` — two iterations per test
UB_TESTS=${UB_TESTS:-"fstime fsbuffer fsdisk shell1 shell8 spawn execl"}
SYSTOP_BIN="${SYSTOP_BIN:-systop}"
CONFIG="${CONFIG:-config.toml}"
CPU_BUDGET="$SLA_CPU_PERCENT_DEFAULT"
RSS_BUDGET="$SLA_RSS_MB_DEFAULT"
WARMUP=5
SAMPLE_INTERVAL=15
REPORT_DIR="${REPORT_DIR:-/tmp/systop-task-stress-$$}"

usage() {
    cat <<EOF
Usage: $(basename "$0") [options]

Task-event-dominated stress test — runs a fork-heavy UnixBench subset,
measures daemon overhead and per-thread SLA compliance.

Options:
  -u UB_DIR       Path to UnixBench checkout (default: $UB_DIR)
  -i ITER         UnixBench iteration count -- ./Run -i N (default: $UB_ITER)
  -t TESTS        UnixBench test list (default: "$UB_TESTS")
  -s SYSTOP_BIN   Path to systop binary (default: $SYSTOP_BIN)
  -c CONFIG       Daemon config.toml path (default: $CONFIG)
  -C CPU_BUDGET   Aggregate daemon %CPU ceiling (default: $CPU_BUDGET)
  -M RSS_BUDGET   RSS ceiling in MB (default: $RSS_BUDGET)
  -o REPORT_DIR   Output directory (default: auto /tmp/...)
  -h              Show this help

Environment overrides: UB_DIR, SYSTOP_BIN, CONFIG, REPORT_DIR.
EOF
    exit 1
}

while getopts "u:i:t:s:c:C:M:o:h" opt; do
    case "$opt" in
        u) UB_DIR="$OPTARG" ;;
        i) UB_ITER="$OPTARG" ;;
        t) UB_TESTS="$OPTARG" ;;
        s) SYSTOP_BIN="$OPTARG" ;;
        c) CONFIG="$OPTARG" ;;
        C) CPU_BUDGET="$OPTARG" ;;
        M) RSS_BUDGET="$OPTARG" ;;
        o) REPORT_DIR="$OPTARG" ;;
        h|*) usage ;;
    esac
done

# ---------------------------------------------------------------------------
# Preflight
# ---------------------------------------------------------------------------
[[ -x "$UB_DIR/Run" ]] \
    || { log_fail "UnixBench Run script not found at $UB_DIR/Run"; exit 1; }
command -v "$SYSTOP_BIN" >/dev/null 2>&1 \
    || { log_fail "systop binary not found: $SYSTOP_BIN"; exit 1; }
[[ -f "$CONFIG" ]] || { log_fail "config not found: $CONFIG"; exit 1; }
[[ "$(id -u)" == "0" ]] \
    || { log_warn "running without root — perf_event_open may return EACCES"; }

mkdir -p "$REPORT_DIR"
log_info "report dir: $REPORT_DIR"
log_info "UB_DIR=$UB_DIR  iter=$UB_ITER  tests='$UB_TESTS'"
log_info "budget(cpu=${CPU_BUDGET}%, rss=${RSS_BUDGET}MB)"

FAIL_COUNT=0
WARN_COUNT=0
UB_PID=""
MONITOR_PID=""

cleanup() {
    if [[ -n "$MONITOR_PID" ]] && kill -0 "$MONITOR_PID" 2>/dev/null; then
        kill "$MONITOR_PID" 2>/dev/null || true
        wait "$MONITOR_PID" 2>/dev/null || true
    fi
    if [[ -n "$UB_PID" ]] && kill -0 "$UB_PID" 2>/dev/null; then
        kill -TERM "$UB_PID" 2>/dev/null || true
    fi
    # Belt-and-braces: UnixBench's perl driver forks many bench binaries
    # as grand-children; a simple SIGTERM to the driver may not reach
    # them before the driver dies. Match on the pgms path which only
    # UnixBench-launched processes carry.
    pkill -f "UnixBench/pgms" 2>/dev/null || true
    pkill -f "UnixBench/Run"  2>/dev/null || true
    "$SYSTOP_BIN" daemon stop >/dev/null 2>&1 || true
}
trap cleanup EXIT INT TERM

# ---------------------------------------------------------------------------
# Start daemon
# ---------------------------------------------------------------------------
log_step "Starting systop daemon"
ensure_daemon_stopped "$SYSTOP_BIN"
DAEMON_PID=$(start_daemon "$SYSTOP_BIN" "$CONFIG") \
    || { log_fail "daemon failed to start"; exit 1; }
log_info "daemon PID = $DAEMON_PID"
log_info "warm-up ${WARMUP}s (no load)"
sleep "$WARMUP"

BASELINE_FILE="$REPORT_DIR/status-baseline.txt"
snapshot_status "$BASELINE_FILE" "$SYSTOP_BIN"
BASELINE_FORKS=$(parse_fork_count "$BASELINE_FILE")
log_info "baseline RSS = $(parse_rss_mb "$BASELINE_FILE") MB  forks=$BASELINE_FORKS"

# ---------------------------------------------------------------------------
# Launch UnixBench asynchronously, monitor status in foreground.
# ---------------------------------------------------------------------------
log_step "Launching UnixBench: ./Run -i $UB_ITER -c $(nproc) $UB_TESTS"
# Run UnixBench directly in the background so `$!` is the PID of
# ./Run itself (not a subshell wrapper that exits the moment it exec's
# its child). Earlier we used `( cd X && setsid ./Run ... ) &` which
# made `$!` point to the subshell; the subshell disappeared as soon
# as it exec'd `setsid`, so `kill -0 $UB_PID` returned false on the
# very next iteration and the monitor loop exited after a single
# snapshot. `pushd`/`popd` keeps the parent shell as the parent of
# ./Run so both `kill -0` and `wait` work correctly.
#
# No `setsid`: UnixBench's children are plain Bash/perl forks, and the
# cleanup handler already uses `pkill -f 'UnixBench/pgms'` as a
# belt-and-braces second pass if `kill -TERM -- -PID` misses any.
pushd "$UB_DIR" >/dev/null
# shellcheck disable=SC2086  # UB_TESTS must word-split into Run's argv
./Run -i "$UB_ITER" -c "$(nproc)" $UB_TESTS \
    > "$REPORT_DIR/unixbench.log" 2>&1 &
UB_PID=$!
popd >/dev/null
log_info "UnixBench PID = $UB_PID"

# Monitor loop — keep sampling until UnixBench exits.
log_step "Sampling daemon status every ${SAMPLE_INTERVAL}s (while UnixBench runs)"
idx=0
while kill -0 "$UB_PID" 2>/dev/null; do
    snapshot_file="$REPORT_DIR/status-${idx}.txt"
    snapshot_status "$snapshot_file" "$SYSTOP_BIN"
    cpu_pct=$(sample_cpu_percent "$DAEMON_PID" 2)
    rss=$(sample_rss_mb_live "$DAEMON_PID")
    ring=$(parse_avg_slice_ns   "$snapshot_file" "ring")
    taskw=$(parse_avg_slice_ns  "$snapshot_file" "task writer")
    dictw=$(parse_avg_slice_ns  "$snapshot_file" "dict writer")
    forks=$(parse_fork_count    "$snapshot_file")
    lost=$(parse_task_lost      "$snapshot_file")
    dropped=$(parse_dropped     "$snapshot_file")
    printf "  #%02d  CPU=%s%%  RSS=%sMB  ring=%sns  tw=%sns  dw=%sns  forks=%s  task_lost=%s  drop=%s\n" \
        "$idx" "$cpu_pct" "$rss" "$ring" "$taskw" "$dictw" "$forks" "$lost" "$dropped"
    idx=$(( idx + 1 ))
    # 2s already spent inside sample_cpu_percent
    remain=$(( SAMPLE_INTERVAL - 2 ))
    (( remain > 0 )) && sleep "$remain"
done
wait "$UB_PID" 2>/dev/null || true
UB_EXIT=$?
UB_PID=""
log_info "UnixBench finished (exit=$UB_EXIT)"

# Final snapshot taken right after UnixBench exits — daemon may still
# be draining a tail burst of task events.  Give it 3 s to settle so
# the per-slice averages reflect a coherent end-state.
sleep 3
FINAL_FILE="$REPORT_DIR/status-final.txt"
snapshot_status "$FINAL_FILE" "$SYSTOP_BIN"
FINAL_CPU=$(sample_cpu_percent "$DAEMON_PID" 3)
FINAL_RSS=$(sample_rss_mb_live "$DAEMON_PID")

"$SYSTOP_BIN" daemon stop >/dev/null 2>&1 || true
sleep 2

# ---------------------------------------------------------------------------
# Assertions
# ---------------------------------------------------------------------------
log_step "Asserting resource ceiling"
if ! check_resource "daemon %CPU (final)" "$FINAL_CPU" "$CPU_BUDGET"; then
    FAIL_COUNT=$(( FAIL_COUNT + 1 ))
fi
if ! check_resource "daemon RSS (MB, final)" "$FINAL_RSS" "$RSS_BUDGET"; then
    FAIL_COUNT=$(( FAIL_COUNT + 1 ))
fi

log_step "Asserting SLA (single-run ≤ ${SLA_SLICE_NS}ns)"
FINAL_RING=$(parse_avg_slice_ns   "$FINAL_FILE" "ring")
FINAL_TW=$(parse_avg_slice_ns     "$FINAL_FILE" "task writer")
FINAL_DW=$(parse_avg_slice_ns     "$FINAL_FILE" "dict writer")
rc=0; check_slice_sla "ring"        "$FINAL_RING" || rc=$?
case $rc in 1) FAIL_COUNT=$(( FAIL_COUNT + 1 )) ;; 2) WARN_COUNT=$(( WARN_COUNT + 1 )) ;; esac
rc=0; check_slice_sla "task writer" "$FINAL_TW" || rc=$?
case $rc in 1) FAIL_COUNT=$(( FAIL_COUNT + 1 )) ;; 2) WARN_COUNT=$(( WARN_COUNT + 1 )) ;; esac
rc=0; check_slice_sla "dict writer" "$FINAL_DW" || rc=$?
case $rc in 1) FAIL_COUNT=$(( FAIL_COUNT + 1 )) ;; 2) WARN_COUNT=$(( WARN_COUNT + 1 )) ;; esac

log_step "Asserting correctness"
DROPPED=$(parse_dropped        "$FINAL_FILE")
TASK_LOST=$(parse_task_lost    "$FINAL_FILE")
SAMPLES=$(parse_samples_total  "$FINAL_FILE")
FINAL_FORKS=$(parse_fork_count "$FINAL_FILE")
NEW_FORKS=$(( FINAL_FORKS - BASELINE_FORKS ))

if [[ "$DROPPED" == "0" ]]; then
    log_pass "sample dropped = 0"
else
    log_fail "sample dropped = $DROPPED (expected 0)"
    FAIL_COUNT=$(( FAIL_COUNT + 1 ))
fi
if [[ "$TASK_LOST" == "0" ]]; then
    log_pass "task_events_lost = 0"
else
    log_fail "task_events_lost = $TASK_LOST (expected 0 — kernel ring overflow)"
    FAIL_COUNT=$(( FAIL_COUNT + 1 ))
fi
if (( NEW_FORKS >= 1000 )); then
    log_pass "fork events generated = $NEW_FORKS (≥ 1000 — workload covered task pipeline)"
else
    log_warn "fork events generated = $NEW_FORKS (< 1000 — UnixBench may have been short-circuited)"
    WARN_COUNT=$(( WARN_COUNT + 1 ))
fi
if [[ "$SAMPLES" != "0" ]]; then
    log_pass "total samples = $SAMPLES (> 0)"
else
    log_fail "total samples = 0"
    FAIL_COUNT=$(( FAIL_COUNT + 1 ))
fi

# ---------------------------------------------------------------------------
# Markdown summary
# ---------------------------------------------------------------------------
SUMMARY="$REPORT_DIR/summary.md"
{
    printf "# Task-Event Stress Report\n\n"
    printf -- "- Date: %s\n"           "$(date -Iseconds)"
    printf -- "- Host: %s (%s CPUs)\n" "$(hostname)" "$(nproc)"
    printf -- "- UnixBench: %s  iter=%s  tests='%s'\n" "$UB_DIR" "$UB_ITER" "$UB_TESTS"
    printf -- "- Budget: CPU <= %s%%  RSS <= %s MB  slice <= %s ns\n\n" \
           "$CPU_BUDGET" "$RSS_BUDGET" "$SLA_SLICE_NS"
    printf "## Final snapshot\n\n"
    printf "| metric | value |\n|---|---:|\n"
    printf "| daemon %%CPU          | %s |\n"    "$FINAL_CPU"
    printf "| daemon RSS (MB)       | %s |\n"    "$FINAL_RSS"
    printf "| ring avg slice (ns)   | %s |\n"    "$FINAL_RING"
    printf "| task writer avg (ns)  | %s |\n"    "$FINAL_TW"
    printf "| dict writer avg (ns)  | %s |\n"    "$FINAL_DW"
    printf "| forks delta           | %s |\n"    "$NEW_FORKS"
    printf "| samples total         | %s |\n"    "$SAMPLES"
    printf "| samples dropped       | %s |\n"    "$DROPPED"
    printf "| task_events_lost      | %s |\n\n"  "$TASK_LOST"
    printf "## Verdict\n\n"
    printf -- "- FAIL count: %s\n" "$FAIL_COUNT"
    printf -- "- WARN count: %s\n" "$WARN_COUNT"
} > "$SUMMARY"
log_info "summary → $SUMMARY"

if (( FAIL_COUNT > 0 )); then
    log_fail "overall: $FAIL_COUNT failure(s), $WARN_COUNT warning(s)"
    exit 1
fi
if (( WARN_COUNT > 0 )); then
    log_warn "overall: 0 failure, $WARN_COUNT warning(s) — pass with SLA drift"
fi
log_pass "overall: all checks passed"
exit 0
