#!/usr/bin/env bash
#
# sample_stress.sh — Sample-dominated stress test for systop daemon.
#
# Drives the PMU sample pipeline to steady-state by pinning N `stress`
# worker processes across all online CPUs.  These workers spin in
# userspace (SQRT loop by default) and produce essentially zero
# fork/exec/mmap traffic, so the only work the daemon does is:
#
#   1. Reader threads consuming samples from per-CPU perf rings;
#   2. Dict Writer inserting new callchain fingerprints;
#   3. NUMA shared-ring writers committing slots.
#
# The Task Writer should stay essentially idle — any non-trivial work
# it does in this scenario is a smoking gun (sample-to-task leakage,
# ProcessMap churn, etc.).
#
# What we assert:
#   1. Resource ceiling:  daemon %CPU ≤ budget,  RSS ≤ budget
#   2. SLA:               ring / task writer / dict writer avg slice ≤ 10 µs
#                         (WARN if ≤ 2× budget, FAIL if > 2× budget)
#   3. Correctness:       0 dropped samples,  samples/sec > 0
#
# Usage:
#   sudo bash tests/perf/sample_stress.sh                # defaults
#   sudo bash tests/perf/sample_stress.sh -d 60 -w 0     # w=0 → all CPUs
#   sudo bash tests/perf/sample_stress.sh -c /path/to/config.toml
#
# Exit codes:
#   0 — all assertions passed (WARN-level SLA violations still pass)
#   1 — at least one FAIL-level assertion

set -euo pipefail
SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
# shellcheck source=common.sh
source "$SCRIPT_DIR/common.sh"

# ---------------------------------------------------------------------------
# Defaults
# ---------------------------------------------------------------------------
DURATION=60
WORKERS=0                              # 0 → nproc
SYSTOP_BIN="${SYSTOP_BIN:-systop}"
CONFIG="${CONFIG:-config.toml}"
CPU_BUDGET="$SLA_CPU_PERCENT_DEFAULT"  # aggregate (%*ncpu), e.g. 50 → 50% of one core
RSS_BUDGET="$SLA_RSS_MB_DEFAULT"       # MB
WARMUP=5                               # seconds between daemon start and load
SAMPLE_INTERVAL=10                     # status-snapshot interval during load
REPORT_DIR="${REPORT_DIR:-/tmp/systop-sample-stress-$$}"

usage() {
    cat <<EOF
Usage: $(basename "$0") [options]

Sample-dominated stress test — burns all CPUs with stress workers,
measures daemon overhead and per-thread SLA compliance.

Options:
  -d DURATION     Load duration in seconds (default: $DURATION)
  -w WORKERS      stress -c worker count (default: nproc)
  -s SYSTOP_BIN   Path to systop binary (default: $SYSTOP_BIN)
  -c CONFIG       Daemon config.toml path (default: $CONFIG)
  -C CPU_BUDGET   Aggregate daemon %CPU ceiling (default: $CPU_BUDGET)
  -M RSS_BUDGET   RSS ceiling in MB (default: $RSS_BUDGET)
  -o REPORT_DIR   Output directory (default: auto /tmp/...)
  -h              Show this help

Environment overrides: SYSTOP_BIN, CONFIG, REPORT_DIR.
EOF
    exit 1
}

while getopts "d:w:s:c:C:M:o:h" opt; do
    case "$opt" in
        d) DURATION="$OPTARG" ;;
        w) WORKERS="$OPTARG" ;;
        s) SYSTOP_BIN="$OPTARG" ;;
        c) CONFIG="$OPTARG" ;;
        C) CPU_BUDGET="$OPTARG" ;;
        M) RSS_BUDGET="$OPTARG" ;;
        o) REPORT_DIR="$OPTARG" ;;
        h|*) usage ;;
    esac
done

if [[ "$WORKERS" == "0" ]]; then
    WORKERS=$(nproc)
fi

# ---------------------------------------------------------------------------
# Preflight
# ---------------------------------------------------------------------------
command -v stress >/dev/null 2>&1 \
    || { log_fail "stress not found — apt-get install stress / yum install stress"; exit 1; }
command -v "$SYSTOP_BIN" >/dev/null 2>&1 \
    || { log_fail "systop binary not found: $SYSTOP_BIN"; exit 1; }
[[ -f "$CONFIG" ]] || { log_fail "config not found: $CONFIG"; exit 1; }
[[ "$(id -u)" == "0" ]] \
    || { log_warn "running without root — perf_event_open may return EACCES"; }

mkdir -p "$REPORT_DIR"
log_info "report dir: $REPORT_DIR"
log_info "duration=${DURATION}s  workers=${WORKERS}  budget(cpu=${CPU_BUDGET}%, rss=${RSS_BUDGET}MB)"

# Collected samples & exit status
STATUS_SNAPSHOTS=()
FAIL_COUNT=0
WARN_COUNT=0
STRESS_PID=""

cleanup() {
    # Always try to stop stress before the daemon so the last
    # status snapshot reflects idle state.
    if [[ -n "$STRESS_PID" ]] && kill -0 "$STRESS_PID" 2>/dev/null; then
        kill "$STRESS_PID" 2>/dev/null || true
        wait "$STRESS_PID" 2>/dev/null || true
    fi
    pkill -x stress 2>/dev/null || true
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

# Baseline snapshot (idle)
BASELINE_FILE="$REPORT_DIR/status-baseline.txt"
snapshot_status "$BASELINE_FILE" "$SYSTOP_BIN"
log_info "baseline RSS = $(parse_rss_mb "$BASELINE_FILE") MB"

# ---------------------------------------------------------------------------
# Kick off stress load
# ---------------------------------------------------------------------------
log_step "Starting stress -c ${WORKERS} for ${DURATION}s"
stress -c "$WORKERS" --timeout "${DURATION}s" \
    > "$REPORT_DIR/stress.log" 2>&1 &
STRESS_PID=$!
log_info "stress PID = $STRESS_PID"

# ---------------------------------------------------------------------------
# Monitor loop — keep sampling until stress exits. Using the actual
# workload process as the loop bound (not a computed END_TS) guarantees
# the monitor cannot outlive the workload even if `stress --timeout N`
# is interpreted differently across distros.
# ---------------------------------------------------------------------------
sleep 3
log_step "Sampling daemon status every ${SAMPLE_INTERVAL}s"
idx=0
while kill -0 "$STRESS_PID" 2>/dev/null; do
    snapshot_file="$REPORT_DIR/status-${idx}.txt"
    snapshot_status "$snapshot_file" "$SYSTOP_BIN"
    STATUS_SNAPSHOTS+=("$snapshot_file")
    cpu_pct=$(sample_cpu_percent "$DAEMON_PID" 2)
    rss=$(sample_rss_mb_live "$DAEMON_PID")
    ring=$(parse_avg_slice_ns "$snapshot_file" "ring")
    taskw=$(parse_avg_slice_ns "$snapshot_file" "task writer")
    dictw=$(parse_avg_slice_ns "$snapshot_file" "dict writer")
    sps=$(parse_samples_per_sec "$snapshot_file")
    dropped=$(parse_dropped "$snapshot_file")
    printf "  #%02d  CPU=%s%%  RSS=%sMB  ring=%sns  tw=%sns  dw=%sns  sps=%s  drop=%s\n" \
        "$idx" "$cpu_pct" "$rss" "$ring" "$taskw" "$dictw" "$sps" "$dropped"
    idx=$(( idx + 1 ))
    # sample_cpu_percent already slept 2s — top up to SAMPLE_INTERVAL.
    remain=$(( SAMPLE_INTERVAL - 2 ))
    (( remain > 0 )) && sleep "$remain"
done

# Ensure stress terminated
wait "$STRESS_PID" 2>/dev/null || true
STRESS_PID=""
log_info "stress finished"

# Final snapshot under load tail (before daemon stop, cache still hot)
FINAL_FILE="$REPORT_DIR/status-final.txt"
snapshot_status "$FINAL_FILE" "$SYSTOP_BIN"
FINAL_CPU=$(sample_cpu_percent "$DAEMON_PID" 3)
FINAL_RSS=$(sample_rss_mb_live "$DAEMON_PID")

# ---------------------------------------------------------------------------
# Stop daemon (so the `dropped`/`lost` fields in the log reach final value)
# ---------------------------------------------------------------------------
"$SYSTOP_BIN" daemon stop >/dev/null 2>&1 || true
sleep 2

# ---------------------------------------------------------------------------
# Assertions — use the final-under-load snapshot
# ---------------------------------------------------------------------------
log_step "Asserting resource ceiling"
if ! check_resource "daemon %CPU (final)" "$FINAL_CPU"  "$CPU_BUDGET"; then
    FAIL_COUNT=$(( FAIL_COUNT + 1 ))
fi
if ! check_resource "daemon RSS (MB, final)" "$FINAL_RSS" "$RSS_BUDGET"; then
    FAIL_COUNT=$(( FAIL_COUNT + 1 ))
fi

log_step "Asserting SLA (single-run ≤ ${SLA_SLICE_NS}ns)"
FINAL_RING=$(parse_avg_slice_ns   "$FINAL_FILE" "ring")
FINAL_TW=$(parse_avg_slice_ns     "$FINAL_FILE" "task writer")
FINAL_DW=$(parse_avg_slice_ns     "$FINAL_FILE" "dict writer")
rc=0; check_slice_sla "ring"          "$FINAL_RING" || rc=$?
case $rc in 1) FAIL_COUNT=$(( FAIL_COUNT + 1 )) ;; 2) WARN_COUNT=$(( WARN_COUNT + 1 )) ;; esac
rc=0; check_slice_sla "task writer"   "$FINAL_TW"   || rc=$?
case $rc in 1) FAIL_COUNT=$(( FAIL_COUNT + 1 )) ;; 2) WARN_COUNT=$(( WARN_COUNT + 1 )) ;; esac
rc=0; check_slice_sla "dict writer"   "$FINAL_DW"   || rc=$?
case $rc in 1) FAIL_COUNT=$(( FAIL_COUNT + 1 )) ;; 2) WARN_COUNT=$(( WARN_COUNT + 1 )) ;; esac

log_step "Asserting correctness"
DROPPED=$(parse_dropped        "$FINAL_FILE")
SAMPLES=$(parse_samples_total  "$FINAL_FILE")
if [[ "$DROPPED" == "0" ]]; then
    log_pass "dropped samples = 0"
else
    log_fail "dropped samples = $DROPPED (expected 0)"
    FAIL_COUNT=$(( FAIL_COUNT + 1 ))
fi
if [[ "$SAMPLES" != "0" ]]; then
    log_pass "total samples = $SAMPLES (> 0 under CPU load)"
else
    log_fail "total samples = 0 (CPU load should have produced samples)"
    FAIL_COUNT=$(( FAIL_COUNT + 1 ))
fi

# ---------------------------------------------------------------------------
# Markdown summary
# ---------------------------------------------------------------------------
SUMMARY="$REPORT_DIR/summary.md"
{
    printf "# Sample Stress Report\n\n"
    printf -- "- Date: %s\n"            "$(date -Iseconds)"
    printf -- "- Host: %s (%s CPUs)\n"  "$(hostname)" "$(nproc)"
    printf -- "- Duration: %ss  Workers: %s\n" "$DURATION" "$WORKERS"
    printf -- "- Budget: CPU <= %s%%  RSS <= %s MB  slice <= %s ns\n\n" \
           "$CPU_BUDGET" "$RSS_BUDGET" "$SLA_SLICE_NS"
    printf "## Final snapshot\n\n"
    printf "| metric | value |\n|---|---:|\n"
    printf "| daemon %%CPU          | %s |\n"    "$FINAL_CPU"
    printf "| daemon RSS (MB)       | %s |\n"    "$FINAL_RSS"
    printf "| ring avg slice (ns)   | %s |\n"    "$FINAL_RING"
    printf "| task writer avg (ns)  | %s |\n"    "$FINAL_TW"
    printf "| dict writer avg (ns)  | %s |\n"    "$FINAL_DW"
    printf "| samples total         | %s |\n"    "$SAMPLES"
    printf "| samples dropped       | %s |\n\n"  "$DROPPED"
    printf "## Verdict\n\n"
    printf -- "- FAIL count: %s\n" "$FAIL_COUNT"
    printf -- "- WARN count: %s\n" "$WARN_COUNT"
} > "$SUMMARY"
log_info "summary → $SUMMARY"

# ---------------------------------------------------------------------------
# Exit
# ---------------------------------------------------------------------------
if (( FAIL_COUNT > 0 )); then
    log_fail "overall: $FAIL_COUNT failure(s), $WARN_COUNT warning(s)"
    exit 1
fi
if (( WARN_COUNT > 0 )); then
    log_warn "overall: 0 failure, $WARN_COUNT warning(s) — pass with SLA drift"
fi
log_pass "overall: all checks passed"
exit 0
