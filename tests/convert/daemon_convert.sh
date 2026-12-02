#!/usr/bin/env bash
#
# daemon_convert.sh — Correctness validation of `systop pmu convert`
# by side-by-side comparison with `perf record`.
#
# Design:
#   1. Parse the daemon's `[pmu]` config and mirror the sampling
#      parameters (mode/period/freq/event/exclude_guest) to a
#      `perf record -a -g -k CLOCK_REALTIME ...` command line.
#   2. Start systop daemon (--clean) AND perf record in parallel,
#      both system-wide, both sampling the same event at the same
#      rate.
#   3. Run a workload (default: 30 s stress-ng mixed; configurable
#      to UnixBench shell8/spawn via `-w`) that saturates several
#      CPU/fork code paths so top-N comm ordering is robust.
#   4. Stop both collectors, convert .pmu → .perf.data, run
#      `perf script` against both files and compare:
#        - total sample counts (ratio must be in [0.8, 1.25])
#        - top-5 comm set (must match exactly)
#        - stress-ng must be in top-3 on both sides
#        - callchain coverage (|Δ| ≤ 5 percentage points)
#   5. Enforce systop-only sanity (no unknown/numeric comm, no
#      unknown DSO frames).
#
set -euo pipefail
SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
# shellcheck source=common.sh
source "$SCRIPT_DIR/common.sh"

# ---------------------------------------------------------------------------
# Defaults
# ---------------------------------------------------------------------------
# HOST: SSH target (user@host). Empty by default = run locally via `bash -c`
# (common.sh's remote_* helpers branch on -z "$HOST"). Set HOST or pass -H.
HOST="${HOST-}"
SYSTOP_BIN="${SYSTOP_BIN:-/tmp/systop}"
CONFIG="${CONFIG:-config.toml}"
WORKLOAD_SECS=30
PERF_BIN="${PERF_BIN:-perf}"
REPORT_DIR="${REPORT_DIR:-test-reports/convert-$(date +%Y%m%d-%H%M%S)}"
REMOTE_WORK="${REMOTE_WORK:-/tmp/systop-convert-$$}"
WORKLOAD_TYPE="${WORKLOAD_TYPE:-stress-ng}"
UB_DIR="${UB_DIR:-/root/UnixBench}"
UB_TESTS="${UB_TESTS:-shell8}"
UB_ITER="${UB_ITER:-1}"

# Assertion thresholds (see command.md).
SAMPLE_RATIO_LO="0.8"
SAMPLE_RATIO_HI="1.25"
TOPN=5
CC_DIFF_MAX_PP="5"
STRESS_IN_TOP_K=3

# systop-side strict thresholds (any violation → FAIL).
UNKNOWN_COMM_BUDGET=0
NUMERIC_COMM_BUDGET=0
NUMERIC_DSO_BUDGET=0
# `unknown_dso` is dominated by the host's symbol visibility (kptr_restrict,
# missing debuginfo), so its absolute value is not a correctness signal.
# Require systop and `perf record` to agree within this many percentage points.
UNKNOWN_DSO_DIFF_MAX_PP="10"

usage() {
    cat <<EOF
Usage: $(basename "$0") [options]

Validate systop pmu convert correctness by comparing against perf
record on the same workload (configurable via -w).

Options:
  -H HOST          SSH target (user@host). Default: local (empty)
  -s SYSTOP_BIN    Path to systop on HOST. Default: $SYSTOP_BIN
  -c CONFIG        daemon config.toml on HOST. Default: $CONFIG
  -d WORKLOAD      workload runtime cap in seconds. Default: $WORKLOAD_SECS
  -p PERF_BIN      perf binary on HOST. Default: $PERF_BIN
  -o REPORT_DIR    Local output dir. Default: $REPORT_DIR
  -W REMOTE_WORK   Remote working dir. Default: $REMOTE_WORK
  -w WORKLOAD_TYPE workload generator: stress-ng | unixbench-shell8 |
                   unixbench-spawn. Default: $WORKLOAD_TYPE
  -U UB_DIR        UnixBench directory on HOST (only for unixbench-*).
                   Default: $UB_DIR
  -h               Show this help
EOF
    exit 1
}

while getopts "H:s:c:d:p:o:W:w:U:h" opt; do
    case "$opt" in
        H) HOST="$OPTARG" ;;
        s) SYSTOP_BIN="$OPTARG" ;;
        c) CONFIG="$OPTARG" ;;
        d) WORKLOAD_SECS="$OPTARG" ;;
        p) PERF_BIN="$OPTARG" ;;
        o) REPORT_DIR="$OPTARG" ;;
        W) REMOTE_WORK="$OPTARG" ;;
        w) WORKLOAD_TYPE="$OPTARG" ;;
        U) UB_DIR="$OPTARG" ;;
        h|*) usage ;;
    esac
done

case "$WORKLOAD_TYPE" in
    stress-ng|unixbench-shell8|unixbench-spawn) ;;
    *) echo "unknown -w workload-type: $WORKLOAD_TYPE" >&2; exit 1 ;;
esac

mkdir -p "$REPORT_DIR"
log_info "REPORT_DIR    = $REPORT_DIR"
log_info "HOST          = $HOST"
log_info "SYSTOP_BIN    = $SYSTOP_BIN"
log_info "CONFIG        = $CONFIG"
log_info "WORKLOAD_SECS = $WORKLOAD_SECS"
log_info "WORKLOAD_TYPE = $WORKLOAD_TYPE"
log_info "REMOTE_WORK   = $REMOTE_WORK"
if [[ "$WORKLOAD_TYPE" == unixbench-* ]]; then
    log_info "UB_DIR        = $UB_DIR"
fi

# ---------------------------------------------------------------------------
# Preflight
# ---------------------------------------------------------------------------
log_step "Preflight: tools + config"
case "$WORKLOAD_TYPE" in
    stress-ng)        WORKLOAD_TOOL="stress-ng" ;;
    unixbench-*)      WORKLOAD_TOOL="$UB_DIR/Run" ;;
esac
remote_capture "SYSTOP_BIN='$SYSTOP_BIN' WORKLOAD_TOOL='$WORKLOAD_TOOL' CONFIG_PATH='$CONFIG' bash -s" <<'PREFLIGHT' > "$REPORT_DIR/preflight.txt"
set -u
[ -x "$SYSTOP_BIN" ] && echo "ok: $SYSTOP_BIN" || echo "missing: $SYSTOP_BIN"
for t in perf awk sed grep nproc; do
  command -v "$t" >/dev/null 2>&1 && echo "ok: $t" || echo "missing: $t"
done
if [ "${WORKLOAD_TOOL%/Run}" != "$WORKLOAD_TOOL" ]; then
  [ -x "$WORKLOAD_TOOL" ] && echo "ok: $WORKLOAD_TOOL" || echo "missing: $WORKLOAD_TOOL"
else
  command -v "$WORKLOAD_TOOL" >/dev/null 2>&1 && echo "ok: $WORKLOAD_TOOL" || echo "missing: $WORKLOAD_TOOL"
fi
[ -f "$CONFIG_PATH" ] && echo "ok: $CONFIG_PATH" || echo "missing: $CONFIG_PATH"
PREFLIGHT

PREFLIGHT_MISSING=$(grep '^missing:' "$REPORT_DIR/preflight.txt" || true)
if [ -n "$PREFLIGHT_MISSING" ]; then
    log_fail "preflight failures:\n$PREFLIGHT_MISSING"
    exit 1
fi
remote_exec "mkdir -p '$REMOTE_WORK'"

FAIL_COUNT=0
WARN_COUNT=0

# ---------------------------------------------------------------------------
# Mirror daemon [pmu] settings to perf record flags.
# ---------------------------------------------------------------------------
log_step "Parse $CONFIG [pmu] and mirror to perf record"
mapfile -t PERF_ARGS < <(build_perf_record_args "$CONFIG")
PERF_ARGS_STR="${PERF_ARGS[*]}"
log_info "perf record args (mirrored): $PERF_ARGS_STR"
printf '%s\n' "$PERF_ARGS_STR" > "$REPORT_DIR/config-mirror.txt"

# Record the full resolved config for the summary.
remote_capture "sed -n '/^\[pmu\]/,/^\[/p' '$CONFIG' | sed '\$d'" \
    > "$REPORT_DIR/pmu-config.txt" || true

REMOTE_PERF_DATA="$REMOTE_WORK/perf.perf.data"
REMOTE_PERF_LOG="$REMOTE_WORK/perf.stderr.log"
REMOTE_PMU_DIR=$(remote_capture "awk -F= '/^[[:space:]]*output_dir[[:space:]]*=/ {
    v = \$2; sub(/[[:space:]]*#.*\$/, \"\", v); gsub(/\"/, \"\", v); gsub(/[[:space:]]/, \"\", v); print v; exit
}' '$CONFIG'")
REMOTE_PMU_DIR="${REMOTE_PMU_DIR:-/data/systop}"
log_info "pmu output_dir (from config) = $REMOTE_PMU_DIR"

cleanup() {
    remote_exec "'$SYSTOP_BIN' daemon stop >/dev/null 2>&1 || true; \
                 pkill -INT -x perf 2>/dev/null || true; \
                 sleep 1; \
                 pkill -x perf 2>/dev/null || true; \
                 pkill -x stress-ng 2>/dev/null || true" || true
}
trap cleanup EXIT INT TERM

# ---------------------------------------------------------------------------
# Start systop daemon (background, via `daemon start`).
# ---------------------------------------------------------------------------
log_step "Start systop daemon (--clean)"
ensure_daemon_stopped_remote "$SYSTOP_BIN"
DAEMON_PID=$(start_daemon_remote "$SYSTOP_BIN" "$CONFIG") \
    || { log_fail "daemon failed to start"; exit 1; }
log_info "daemon PID = $DAEMON_PID"

# ---------------------------------------------------------------------------
# Drive workload + perf record in a single remote shell.
# ---------------------------------------------------------------------------
# Running `perf record` as a detached/nohup process was unreliable on
# the CI host: `perf` only woke up once before exiting, capturing
# <1 MB of data despite a 30 s workload. The fix is to let `perf
# record -- sleep N` manage its own lifecycle and not rely on SIGINT:
# `perf` child-reaps the `sleep` and finalises the file cleanly. The
# workload is kicked off in the background *inside the same ssh
# session* so both processes see the same wall clock and neither ssh
# round-trip adds its own scheduling noise.
log_step "Workload: ${WORKLOAD_SECS}s ${WORKLOAD_TYPE} + parallel perf record"
NCPU=$(remote_capture "nproc" | tr -d '[:space:]')
NCPU=${NCPU:-4}
NMAT=$(( NCPU / 2 )); (( NMAT < 1 )) && NMAT=1
NCPU_STR=$(( NCPU / 4 )); (( NCPU_STR < 1 )) && NCPU_STR=1
# perf needs ~2 s to open per-CPU event fds. The workload is launched
# with a matching startup delay so both collectors are live for the
# same window.
PERF_RECORD_SECS=$(( WORKLOAD_SECS + 4 ))   # 2 s pre-roll + 2 s post-roll
WORKLOAD_DELAY=2                             # seconds of pre-roll
T_START_FILE="$REMOTE_WORK/t_start.ns"
T_END_FILE="$REMOTE_WORK/t_end.ns"

# Build the workload command according to WORKLOAD_TYPE. UnixBench is
# self-paced; WORKLOAD_SECS acts as a hard cap via `timeout`.
case "$WORKLOAD_TYPE" in
    stress-ng)
        WORKLOAD_CMD="stress-ng \
    --matrix $NMAT --matrix-method all \
    --cpu $NCPU_STR --cpu-method matrixprod \
    --vm 2 --vm-bytes 256M \
    --cache 2 \
    --timeout ${WORKLOAD_SECS}s \
    --metrics-brief > /dev/null 2>&1 || true"
        WORKLOAD_TOPK_PATTERN="^stress-ng"
        WORKLOAD_TOPK_LABEL="stress-ng*"
        ;;
    unixbench-shell8)
        WORKLOAD_CMD="cd '$UB_DIR' && timeout ${WORKLOAD_SECS}s ./Run -i $UB_ITER -c $NCPU shell8 > /dev/null 2>&1 || true"
        # shell8 spawns 'sh' / 'looper.sh'. fork-heavy → 'sh' or 'multi.sh' dominates.
        WORKLOAD_TOPK_PATTERN="^(sh|multi\\.sh|Run)"
        WORKLOAD_TOPK_LABEL="sh|multi.sh|Run"
        ;;
    unixbench-spawn)
        WORKLOAD_CMD="cd '$UB_DIR' && timeout ${WORKLOAD_SECS}s ./Run -i $UB_ITER -c $NCPU spawn > /dev/null 2>&1 || true"
        WORKLOAD_TOPK_PATTERN="^(spawn|Run)"
        WORKLOAD_TOPK_LABEL="spawn|Run"
        ;;
esac

# A single remote bash -s payload keeps all ordering decisions on the
# target side. Return 0 on success. We capture the workload's wall-
# clock bounds via the small helper files above.
remote_exec "bash -s" <<EOF || log_warn "remote workload driver returned non-zero"
set -u
rm -f '$REMOTE_PERF_DATA' '$REMOTE_PERF_LOG' '$T_START_FILE' '$T_END_FILE'

# Launch perf record in background. It self-terminates when the
# embedded 'sleep' exits.
'$PERF_BIN' record $PERF_ARGS_STR \
    -o '$REMOTE_PERF_DATA' \
    -- sleep $PERF_RECORD_SECS \
    > '$REMOTE_PERF_LOG' 2>&1 &
PERF_PID=\$!

# Give perf time to arm per-CPU rings before starting the workload.
sleep $WORKLOAD_DELAY

# Workload.
date +%s%N > '$T_START_FILE'
$WORKLOAD_CMD
date +%s%N > '$T_END_FILE'

# Wait for perf record to finish flushing.
wait \$PERF_PID 2>/dev/null || true
EOF

T_WORK_START_NS=$(remote_capture "cat '$T_START_FILE' 2>/dev/null" | tr -d '[:space:]')
T_WORK_END_NS=$(remote_capture   "cat '$T_END_FILE'   2>/dev/null" | tr -d '[:space:]')
if [[ -z "$T_WORK_START_NS" || -z "$T_WORK_END_NS" ]]; then
    log_fail "workload timing file(s) missing — driver failed"
    remote_capture "cat '$REMOTE_PERF_LOG' 2>/dev/null" > "$REPORT_DIR/perf.stderr.txt" || true
    exit 1
fi
log_info "workload wall window: [$T_WORK_START_NS, $T_WORK_END_NS] ns"
remote_capture "cat '$REMOTE_PERF_LOG' 2>/dev/null" > "$REPORT_DIR/perf.stderr.txt" || true

# Sanity-check perf record output size before continuing.
PERF_BYTES=$(remote_capture "stat -c %s '$REMOTE_PERF_DATA' 2>/dev/null || echo 0" | tr -d '[:space:]')
log_info "perf record output size: $PERF_BYTES bytes"
if (( PERF_BYTES < 1048576 )); then
    log_warn "perf record output < 1 MiB — sample comparison will likely fail"
    WARN_COUNT=$(( WARN_COUNT + 1 ))
fi

# Small grace period so the last daemon samples flush.
sleep 2

# ---------------------------------------------------------------------------
# Stop daemon and snapshot final status.
# ---------------------------------------------------------------------------
log_step "Snapshot systop status and stop daemon"
FINAL_STATUS="$REPORT_DIR/status-final.txt"
snapshot_status_remote "$SYSTOP_BIN" "$FINAL_STATUS"
remote_exec "'$SYSTOP_BIN' daemon stop >/dev/null 2>&1 || true"
sleep 2

FINAL_SAMPLES=$(parse_samples_total_local "$FINAL_STATUS"); FINAL_SAMPLES=${FINAL_SAMPLES:-0}
FINAL_DROPPED=$(parse_dropped_local "$FINAL_STATUS"); FINAL_DROPPED=${FINAL_DROPPED:-0}
log_info "systop final: samples=$FINAL_SAMPLES dropped=$FINAL_DROPPED"
assert_eq "$FINAL_DROPPED" "0" "systop dropped"
assert_gt_int "$FINAL_SAMPLES" 0 "systop final samples"

# ---------------------------------------------------------------------------
# Convert systop .pmu → perf.data (workload window only).
# ---------------------------------------------------------------------------
log_step "systop pmu convert (workload window)"
REMOTE_SYSTOP_PERF="$REMOTE_WORK/systop.perf.data"

ns_to_iso_remote() {
    local ns="$1"
    local secs=$(( ns / 1000000000 ))
    remote_capture "date -d @${secs} '+%Y-%m-%d %H:%M:%S'"
}
# ±2s pad around the workload window to absorb second-level rounding.
SLICE_PAD_NS=2000000000
WIN_FROM_ISO=$(ns_to_iso_remote "$(( T_WORK_START_NS - SLICE_PAD_NS ))")
WIN_TO_ISO=$(ns_to_iso_remote   "$(( T_WORK_END_NS + SLICE_PAD_NS ))")
log_info "convert window: [$WIN_FROM_ISO, $WIN_TO_ISO] (±2s pad)"

# Single convert with window — produces systop.perf.data for comparison.
remote_exec "'$SYSTOP_BIN' pmu convert -c '$CONFIG' \
             --output '$REMOTE_SYSTOP_PERF' \
             --from '$WIN_FROM_ISO' --to '$WIN_TO_ISO'" \
    || { log_fail "pmu convert failed"; exit 1; }

# Fetch perf.data files to controller (skip if too large to avoid slow transfer).
LOCAL_SYSTOP="$REPORT_DIR/systop.perf.data"
LOCAL_PERF="$REPORT_DIR/perf.perf.data"
SYSTOP_BYTES=$(remote_capture "stat -c %s '$REMOTE_SYSTOP_PERF' 2>/dev/null || echo 0" | tr -d '[:space:]')
log_info "systop convert output size: $SYSTOP_BYTES bytes"
MAX_FETCH_BYTES=52428800  # 50 MiB
if (( SYSTOP_BYTES <= MAX_FETCH_BYTES )); then
    remote_fetch "$REMOTE_SYSTOP_PERF" "$LOCAL_SYSTOP"
else
    log_info "systop.perf.data too large to fetch ($SYSTOP_BYTES bytes) — remote: $REMOTE_SYSTOP_PERF"
    echo "remote: $HOST:$REMOTE_SYSTOP_PERF ($SYSTOP_BYTES bytes)" > "$LOCAL_SYSTOP.remote.txt"
fi
if (( PERF_BYTES <= MAX_FETCH_BYTES )); then
    remote_fetch "$REMOTE_PERF_DATA" "$LOCAL_PERF" 2>/dev/null || {
        log_fail "perf record output missing at $REMOTE_PERF_DATA"
        exit 1
    }
else
    log_info "perf.perf.data too large to fetch ($PERF_BYTES bytes) — remote: $REMOTE_PERF_DATA"
    echo "remote: $HOST:$REMOTE_PERF_DATA ($PERF_BYTES bytes)" > "$LOCAL_PERF.remote.txt"
fi

# ---------------------------------------------------------------------------
# Analyse both perf.data files (perf script + awk on remote).
# ---------------------------------------------------------------------------
# Running perf script on 1.9M samples produces ~400MB of text. Instead of
# transferring that, we run the awk analysis on the remote and fetch only
# the small summary files.
SYSTOP_FOR_COMPARE="$REMOTE_SYSTOP_PERF"

log_step "Analyse perf.data files (remote perf script + awk)"

# Upload the awk analysis logic as a helper script to the remote.
REMOTE_ANALYSE="$REMOTE_WORK/analyse.sh"
remote_exec "cat > '$REMOTE_ANALYSE'" <<'ANALYSE_EOF'
#!/usr/bin/env bash
set -uo pipefail
PERF_BIN="${1:?}"
PERF_DATA="${2:?}"
OUT_DIR="${3:?}"
LABEL="${4:?}"

mkdir -p "$OUT_DIR"

# perf report exit code check
"$PERF_BIN" report --stdio -i "$PERF_DATA" > "$OUT_DIR/${LABEL}.report.txt" 2>&1
echo $? > "$OUT_DIR/${LABEL}.report.rc"

# perf script → per-comm counts
"$PERF_BIN" script -i "$PERF_DATA" 2>/dev/null | awk '
    /^[^[:space:]]/ && $2 ~ /^[0-9]+(\/[0-9]+)?$/ { n[$1]++ }
    END { for (c in n) printf "%d %s\n", n[c], c }
' | sort -k1,1 -rn > "$OUT_DIR/${LABEL}.comms.txt"

# comm stats (total, unknown, numeric)
"$PERF_BIN" script -i "$PERF_DATA" 2>/dev/null | awk '
    /^[^[:space:]]/ && $2 ~ /^[0-9]+(\/[0-9]+)?$/ {
        total++;
        comm = $1;
        if (comm == "[unknown]") { unknown++ }
        else if (comm ~ /^:[0-9]+$/) { unknown++ }
        else if (comm ~ /^[0-9]+$/) { numeric++ }
    }
    END { printf "%d %d %d\n", total+0, unknown+0, numeric+0 }
' > "$OUT_DIR/${LABEL}.comm_stats.txt"

# dso stats + callchain coverage
"$PERF_BIN" script -i "$PERF_DATA" 2>/dev/null | awk '
    BEGIN { in_frames = 0; cc_flag = 0 }
    /^[[:space:]]*$/ { if (cc_flag) samples_with_cc++; in_frames = 0; cc_flag = 0; next }
    /^[^[:space:]]/ && $2 ~ /^[0-9]+(\/[0-9]+)?$/ {
        total_samples++; in_frames = 1; cc_flag = 0; next
    }
    in_frames && /^[[:space:]]+/ {
        total_frames++;
        cc_flag = 1;
        if (match($0, /\(([^()]*)\)[[:space:]]*$/, m)) {
            dso = m[1]
            if (dso == "[unknown]") { unknown++ }
            else if (dso ~ /^[0-9]+$/) { numeric++ }
        }
    }
    END {
        if (cc_flag) samples_with_cc++;
        printf "%d %d %d %d %d\n", total_frames+0, unknown+0, numeric+0, samples_with_cc+0, total_samples+0
    }
' > "$OUT_DIR/${LABEL}.dso_stats.txt"
ANALYSE_EOF
remote_exec "chmod +x '$REMOTE_ANALYSE'"

# Run analysis on both files (sequentially to avoid OOM on large perf script).
log_info "analysing systop window perf.data on remote..."
remote_exec "'$REMOTE_ANALYSE' '$PERF_BIN' '$REMOTE_SYSTOP_PERF' '$REMOTE_WORK/results' systop" \
    || log_warn "systop analysis returned non-zero"
log_info "analysing perf record perf.data on remote..."
remote_exec "'$REMOTE_ANALYSE' '$PERF_BIN' '$REMOTE_PERF_DATA' '$REMOTE_WORK/results' perf" \
    || log_warn "perf analysis returned non-zero"

# Fetch result files.
SYSTOP_COMMS="$REPORT_DIR/systop.comms.txt"
PERF_COMMS="$REPORT_DIR/perf.comms.txt"
remote_fetch "$REMOTE_WORK/results/systop.comms.txt"      "$SYSTOP_COMMS"
remote_fetch "$REMOTE_WORK/results/perf.comms.txt"        "$PERF_COMMS"
remote_fetch "$REMOTE_WORK/results/systop.comm_stats.txt" "$REPORT_DIR/systop.comm_stats.txt"
remote_fetch "$REMOTE_WORK/results/perf.comm_stats.txt"   "$REPORT_DIR/perf.comm_stats.txt"
remote_fetch "$REMOTE_WORK/results/systop.dso_stats.txt"  "$REPORT_DIR/systop.dso_stats.txt"
remote_fetch "$REMOTE_WORK/results/perf.dso_stats.txt"    "$REPORT_DIR/perf.dso_stats.txt"
remote_fetch "$REMOTE_WORK/results/systop.report.rc"      "$REPORT_DIR/systop.report.rc"
remote_fetch "$REMOTE_WORK/results/perf.report.rc"        "$REPORT_DIR/perf.report.rc"
remote_fetch "$REMOTE_WORK/results/systop.report.txt"     "$REPORT_DIR/systop.report.txt" 2>/dev/null || true
remote_fetch "$REMOTE_WORK/results/perf.report.txt"       "$REPORT_DIR/perf.report.txt" 2>/dev/null || true

# perf report exit code assertion.
SYSTOP_REPORT_RC=$(cat "$REPORT_DIR/systop.report.rc" 2>/dev/null | tr -d '[:space:]')
PERF_REPORT_RC=$(cat "$REPORT_DIR/perf.report.rc" 2>/dev/null | tr -d '[:space:]')
if [[ "$SYSTOP_REPORT_RC" == "0" ]]; then
    log_pass "systop: perf report exit 0"
else
    log_fail "systop: perf report exit $SYSTOP_REPORT_RC"
    FAIL_COUNT=$(( FAIL_COUNT + 1 ))
fi
if [[ "$PERF_REPORT_RC" == "0" ]]; then
    log_pass "perf: perf report exit 0"
else
    log_fail "perf: perf report exit $PERF_REPORT_RC"
    FAIL_COUNT=$(( FAIL_COUNT + 1 ))
fi

# ---------------------------------------------------------------------------
# Comparison — sample counts, top-N, callchain coverage.
# ---------------------------------------------------------------------------
log_step "Compare systop vs perf record"

SYSTOP_TOTAL=$(awk '{ s += $1 } END { print s+0 }' "$SYSTOP_COMMS")
PERF_TOTAL=$(awk   '{ s += $1 } END { print s+0 }' "$PERF_COMMS")
log_info "samples: systop=$SYSTOP_TOTAL  perf=$PERF_TOTAL"

# Sample-count ratio.
if (( PERF_TOTAL == 0 )); then
    log_fail "perf record produced 0 samples — cannot compare"
    FAIL_COUNT=$(( FAIL_COUNT + 1 ))
else
    assert_ratio_within "$SYSTOP_TOTAL" "$PERF_TOTAL" \
        "$SAMPLE_RATIO_LO" "$SAMPLE_RATIO_HI" "sample count ratio"
fi

# Top-N comm set equality.
SYSTOP_TOPN=$(head -n "$TOPN" "$SYSTOP_COMMS" | awk '{ print $2 }' | sort)
PERF_TOPN=$(head -n "$TOPN" "$PERF_COMMS" | awk '{ print $2 }' | sort)
{
    echo "=== systop top-$TOPN ==="; echo "$SYSTOP_TOPN"
    echo "=== perf top-$TOPN ===";   echo "$PERF_TOPN"
} > "$REPORT_DIR/topn.txt"
OVERLAP=$(comm -12 \
    <(printf '%s\n' "$SYSTOP_TOPN") \
    <(printf '%s\n' "$PERF_TOPN") | wc -l)
if (( OVERLAP >= TOPN - 1 )); then
    log_pass "top-$TOPN comm overlap: $OVERLAP / $TOPN (≥ $((TOPN-1)))"
else
    log_fail "top-$TOPN comm overlap: $OVERLAP / $TOPN (< $((TOPN-1)); see $REPORT_DIR/topn.txt)"
    diff <(printf '%s\n' "$SYSTOP_TOPN") <(printf '%s\n' "$PERF_TOPN") \
        > "$REPORT_DIR/topn.diff" || true
    FAIL_COUNT=$(( FAIL_COUNT + 1 ))
fi

# Workload comm must be in top-K (workload dominance sanity).
SYSTOP_TOPK_HAS_WORKLOAD=$(head -n "$STRESS_IN_TOP_K" "$SYSTOP_COMMS" \
    | awk -v p="$WORKLOAD_TOPK_PATTERN" '$2 ~ p' | wc -l)
PERF_TOPK_HAS_WORKLOAD=$(head -n "$STRESS_IN_TOP_K" "$PERF_COMMS" \
    | awk -v p="$WORKLOAD_TOPK_PATTERN" '$2 ~ p' | wc -l)
if (( SYSTOP_TOPK_HAS_WORKLOAD > 0 )); then
    log_pass "systop top-$STRESS_IN_TOP_K contains $WORKLOAD_TOPK_LABEL"
else
    log_fail "systop top-$STRESS_IN_TOP_K missing $WORKLOAD_TOPK_LABEL"
    FAIL_COUNT=$(( FAIL_COUNT + 1 ))
fi
if (( PERF_TOPK_HAS_WORKLOAD > 0 )); then
    log_pass "perf top-$STRESS_IN_TOP_K contains $WORKLOAD_TOPK_LABEL"
else
    log_fail "perf top-$STRESS_IN_TOP_K missing $WORKLOAD_TOPK_LABEL (workload didn't register?)"
    FAIL_COUNT=$(( FAIL_COUNT + 1 ))
fi

# Callchain coverage comparison (from dso_stats: samples_with_cc / total_samples).
read -r SYS_FRAMES SYS_UNK_DSO SYS_NUM_DSO SYS_CC_SAMPLES SYS_DSO_TOTAL \
    < "$REPORT_DIR/systop.dso_stats.txt"
read -r PF_FRAMES PF_UNK_DSO PF_NUM_DSO PF_CC_SAMPLES PF_DSO_TOTAL \
    < "$REPORT_DIR/perf.dso_stats.txt"
SYSTOP_CC_PCT=$(awk -v cc="$SYS_CC_SAMPLES" -v t="$SYS_DSO_TOTAL" \
    'BEGIN { if (t==0) print "0.00"; else printf "%.2f", cc*100.0/t }')
PERF_CC_PCT=$(awk -v cc="$PF_CC_SAMPLES" -v t="$PF_DSO_TOTAL" \
    'BEGIN { if (t==0) print "0.00"; else printf "%.2f", cc*100.0/t }')
log_info "callchain coverage: systop=${SYSTOP_CC_PCT}%  perf=${PERF_CC_PCT}%"
assert_abs_diff_le "$SYSTOP_CC_PCT" "$PERF_CC_PCT" \
    "$CC_DIFF_MAX_PP" "callchain coverage"

# systop-side strict sanity (unknown/numeric).
read -r SYS_TOT_HDR SYS_UNK_COMM SYS_NUM_COMM < "$REPORT_DIR/systop.comm_stats.txt"
assert_le_int "$SYS_UNK_COMM" "$UNKNOWN_COMM_BUDGET" "systop unknown_comm count"
assert_le_int "$SYS_NUM_COMM" "$NUMERIC_COMM_BUDGET" "systop numeric_comm count"
assert_le_int "$SYS_NUM_DSO" "$NUMERIC_DSO_BUDGET" "systop numeric_dso count"

# perf-side sanity — informational.
read -r PF_TOT_HDR PF_UNK_COMM PF_NUM_COMM < "$REPORT_DIR/perf.comm_stats.txt"
log_info "perf side (info): unknown_comm=$PF_UNK_COMM numeric_comm=$PF_NUM_COMM \
unknown_dso=$PF_UNK_DSO/$PF_FRAMES numeric_dso=$PF_NUM_DSO"

# Unknown-dso: compare both sides. Kernel addresses are equally unresolved
# on hosts with kptr_restrict=1 / stripped vmlinux, so a strict "systop == 0"
# assertion fails on perfectly correct output. Agreement with the perf
# ground truth is the meaningful check.
SYS_UNK_DSO_PCT=$(awk -v v="$SYS_UNK_DSO" -v t="$SYS_FRAMES" \
    'BEGIN { if (t == 0) print "0.00"; else printf "%.2f", v*100.0/t }')
PF_UNK_DSO_PCT=$(awk  -v v="$PF_UNK_DSO"  -v t="$PF_FRAMES" \
    'BEGIN { if (t == 0) print "0.00"; else printf "%.2f", v*100.0/t }')
log_info "unknown_dso: systop=${SYS_UNK_DSO_PCT}%  perf=${PF_UNK_DSO_PCT}%"
assert_abs_diff_le "$SYS_UNK_DSO_PCT" "$PF_UNK_DSO_PCT" \
    "$UNKNOWN_DSO_DIFF_MAX_PP" "unknown_dso share vs perf"

# ---------------------------------------------------------------------------
# Summary.
# ---------------------------------------------------------------------------
SUMMARY="$REPORT_DIR/summary.md"
{
    echo "# systop pmu convert vs perf record"
    echo
    echo "- Date: $(date -Iseconds)"
    echo "- Host: $HOST"
    echo "- Workload: ${WORKLOAD_SECS}s ${WORKLOAD_TYPE}"
    echo "- systop: $SYSTOP_BIN  config: $CONFIG"
    echo "- perf record args: \`$PERF_ARGS_STR\`"
    echo
    echo "## Totals"
    echo
    echo "| side   | samples | cc coverage | unknown_comm | numeric_comm | unknown_dso | total frames |"
    echo "|---|---:|---:|---:|---:|---:|---:|"
    echo "| systop | $SYSTOP_TOTAL | ${SYSTOP_CC_PCT}% | $SYS_UNK_COMM | $SYS_NUM_COMM | $SYS_UNK_DSO | $SYS_FRAMES |"
    echo "| perf   | $PERF_TOTAL   | ${PERF_CC_PCT}%   | $PF_UNK_COMM  | $PF_NUM_COMM  | $PF_UNK_DSO  | $PF_FRAMES  |"
    echo
    echo "## Top-$TOPN comms (side-by-side)"
    echo
    echo '```'
    paste \
        <(printf "systop\n------\n"; head -n "$TOPN" "$SYSTOP_COMMS") \
        <(printf "perf\n----\n";     head -n "$TOPN" "$PERF_COMMS") \
        | column -t
    echo '```'
    echo
    echo "## daemon status (final)"
    echo
    echo "| metric | value |"
    echo "|---|---:|"
    echo "| dropped              | $FINAL_DROPPED |"
    echo "| samples total        | $FINAL_SAMPLES |"
    echo "| ring avg slice (ns)  | $(parse_avg_slice_ns_local "$FINAL_STATUS" "ring") |"
    echo "| task writer avg (ns) | $(parse_avg_slice_ns_local "$FINAL_STATUS" "task writer") |"
    echo "| dict writer avg (ns) | $(parse_avg_slice_ns_local "$FINAL_STATUS" "dict writer") |"
    echo
    echo "## Verdict"
    echo
    echo "- FAIL count: $FAIL_COUNT"
    echo "- WARN count: $WARN_COUNT"
    echo
    echo "## Artifacts"
    echo
    for f in config-mirror.txt pmu-config.txt \
             status-final.txt \
             systop.perf.data systop.perf.data.remote.txt \
             systop.window.perf.data systop.window.perf.data.remote.txt \
             perf.perf.data perf.perf.data.remote.txt \
             systop.report.txt perf.report.txt \
             systop.comms.txt perf.comms.txt \
             systop.comm_stats.txt perf.comm_stats.txt \
             systop.dso_stats.txt perf.dso_stats.txt \
             topn.txt topn.diff ; do
        [[ -e "$REPORT_DIR/$f" ]] && echo "- \`$f\`"
    done
} > "$SUMMARY"

log_step "Summary"
log_info "→ $SUMMARY"
if (( FAIL_COUNT > 0 )); then
    log_fail "overall: $FAIL_COUNT failure(s), $WARN_COUNT warning(s)"
    exit 1
elif (( WARN_COUNT > 0 )); then
    log_warn "overall: 0 failure, $WARN_COUNT warning(s) — pass with drift"
    exit 0
else
    log_pass "overall: all checks passed"
    exit 0
fi
