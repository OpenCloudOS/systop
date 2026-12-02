#!/usr/bin/env bash
# ps_option_test.sh — coverage for every CLI option of `systop pmu ps`.
#
# Flow:
#   1. Build a tiny daemon config that points to /tmp/systop_ps_test_<pid>/.
#   2. Start daemon (foreground), let it collect for DURATION seconds, SIGINT.
#   3. Run `systop pmu ps --dump ...` with the full option matrix and
#      assert on stdout / exit codes.
#
# `pmu ps` requires an absolute --from/--to window (local wall-clock time).
# The suite uses a wide window so every record in the freshly captured .pmu
# is included. The dict is embedded in the .pmu file; there is no .dict.
#
# Usage:
#   bash tests/ps/ps_option_test.sh [SYSTOP_BIN] [DURATION]
#
# Defaults:
#   SYSTOP_BIN = target/x86_64-unknown-linux-musl/release/systop
#   DURATION   = 6 (seconds of daemon sampling)
#
# Requires: ability to run systop daemon (raises CAP via sudo -n if needed).

set -uo pipefail

SCRIPT_DIR="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)"
# shellcheck source=./common.sh
source "$SCRIPT_DIR/common.sh"

REPO_ROOT="$(cd -- "$SCRIPT_DIR/../.." && pwd)"
SYSTOP_BIN="${1:-$REPO_ROOT/target/x86_64-unknown-linux-musl/release/systop}"
DURATION="${2:-6}"

if [[ ! -x "$SYSTOP_BIN" ]]; then
    log_fail "systop binary not found or not executable: $SYSTOP_BIN"
    exit 2
fi

WORK_DIR="$(mktemp -d "/tmp/systop_ps_test_XXXXXX")"
trap 'cleanup' EXIT

cleanup() {
    local rc=$?
    # Stop any lingering daemon started by us (best effort).
    # Redirect stderr to silence "Killed" noise from subprocess tear-down.
    { sudo -n pkill -INT -f "systop daemon start.*$WORK_DIR" 2>/dev/null || true; } 2>/dev/null
    sleep 1
    { sudo -n pkill -KILL -f "systop daemon start.*$WORK_DIR" 2>/dev/null || true; } 2>/dev/null
    # Leave WORK_DIR for post-mortem if any test failed.
    if [[ "${FAIL_COUNT:-0}" -eq 0 ]]; then
        sudo -n rm -rf "$WORK_DIR" 2>/dev/null || rm -rf "$WORK_DIR" 2>/dev/null || true
    else
        log_info "preserved work dir for debug: $WORK_DIR"
    fi
    return $rc
}

CONFIG="$WORK_DIR/config.toml"
cat >"$CONFIG" <<EOF
[common]
log_level = "warn"
tick = 1000
output_dir = "$WORK_DIR"
foreground = true

[module]
enabled = []

[pmu]
enabled = true
mode = "period"
period = 10000000
event = "cycles"
exclude_idle = true
exclude_guest = false
ring_buffer_total_mb = 64
perf_ringbuf_kb = 128

[trigger]
enabled = false
EOF

# ---------------------------------------------------------------------------
# Launch daemon, wait, stop, find .pmu
# ---------------------------------------------------------------------------
log_step "Starting systop daemon for ${DURATION}s sampling"
DAEMON_LOG="$WORK_DIR/daemon.log"
if sudo -n true 2>/dev/null; then
    SUDO="sudo -n"
else
    SUDO=""
fi
$SUDO "$SYSTOP_BIN" daemon start -c "$CONFIG" --foreground >"$DAEMON_LOG" 2>&1 &
DAEMON_SHELL_PID=$!

sleep "$DURATION"
$SUDO pkill -INT -f "systop daemon start.*$WORK_DIR" 2>/dev/null || kill -INT "$DAEMON_SHELL_PID" 2>/dev/null || true
# Wait up to 5s for graceful flush
for _ in 1 2 3 4 5; do
    sleep 1
    if ! pgrep -f "systop daemon start.*$WORK_DIR" >/dev/null 2>&1; then
        break
    fi
done

PMU_FILE="$(ls -t "$WORK_DIR"/*.pmu 2>/dev/null | head -1)"

if [[ -z "$PMU_FILE" ]]; then
    log_fail "daemon did not produce a .pmu file (see $DAEMON_LOG)"
    exit 2
fi
$SUDO chmod a+r "$PMU_FILE" 2>/dev/null || true

log_info "pmu file : $PMU_FILE ($(stat -c%s "$PMU_FILE") bytes)"

# Wide, explicit window: `pmu ps` has no default for --from/--to.
PS_FROM="$(date -d '1 day ago' +'%Y-%m-%d %H:%M:%S')"
PS_TO="$(date -d '1 day' +'%Y-%m-%d %H:%M:%S')"
# Keep the command as an array so the quoted timestamps survive word splitting.
PS=("$SYSTOP_BIN" pmu ps --input "$PMU_FILE" --from "$PS_FROM" --to "$PS_TO")

# ---------------------------------------------------------------------------
# T01 — --help covers all new options
# ---------------------------------------------------------------------------
log_step "T01 --help covers new options"
HELP="$("$SYSTOP_BIN" pmu ps --help 2>&1)"
assert_match "help contains --dump"   '--dump'   "$HELP"
assert_match "help contains --format" '--format' "$HELP"
assert_match "help contains --filter" '--filter' "$HELP"
assert_match "help contains --sort"   '--sort'   "$HELP"
assert_match "help contains --limit"  '--limit'  "$HELP"

# ---------------------------------------------------------------------------
# T02 — --dump default (text) produces summary + header + rows
# ---------------------------------------------------------------------------
log_step "T02 default text dump"
TEXT_OUT="$("${PS[@]}" --dump 2>/dev/null)"
assert_match "text: summary line" '^# input=.*processes=[0-9]+ events=[0-9]+ samples=[0-9]+' "$TEXT_OUT"
assert_match "text: header row"   '^[[:space:]]*PID[[:space:]]+PPID[[:space:]]+SAMPLES' "$TEXT_OUT"
TEXT_ROWS="$(count_text_rows "$TEXT_OUT")"
assert_ge "text: at least one data row" 1 "$TEXT_ROWS"

# Parse summary's process_count from the "# " line
PROC_CNT_TEXT="$(awk -F'[= ]' '/^# input=/ {for(i=1;i<=NF;i++) if ($i=="processes") print $(i+1)}' <<<"$TEXT_OUT" | head -1)"
assert_ge "text: processes count > 0" 1 "${PROC_CNT_TEXT:-0}"

# ---------------------------------------------------------------------------
# T03 — --format json yields machine-parsable payload
# ---------------------------------------------------------------------------
log_step "T03 JSON dump structure"
JSON_OUT="$("${PS[@]}" --dump --format json 2>/dev/null)"
assert_match "json: starts with {\"summary\""  '^\{"summary":\{' "$JSON_OUT"
assert_match "json: has processes array"       '"processes":\[' "$JSON_OUT"

SUMMARY_PROC="$(json_field "$JSON_OUT" '.summary.process_count')"
SUMMARY_EVT="$(json_field  "$JSON_OUT" '.summary.event_count')"
ARRAY_CNT="$(count_json_processes "$JSON_OUT")"

assert_ge "json: summary.process_count > 0"    1 "${SUMMARY_PROC:-0}"
assert_ge "json: summary.event_count > 0"      1 "${SUMMARY_EVT:-0}"
assert_eq "json: array count == process_count" "$SUMMARY_PROC" "$ARRAY_CNT"

# ---------------------------------------------------------------------------
# T04 — invalid --format rejected by clap
# ---------------------------------------------------------------------------
log_step "T04 invalid --format rejected"
# shellcheck disable=SC2086
assert_cmd_fails "reject --format=bogus" "${PS[@]}" --dump --format bogus

# ---------------------------------------------------------------------------
# T05 — --sort samples produces non-increasing samples column (default)
# ---------------------------------------------------------------------------
log_step "T05 --sort samples descending"
SAMPLES_COL="$("${PS[@]}" --dump --sort samples 2>/dev/null | awk '/^[[:space:]]*[0-9]+[[:space:]]+[0-9]+/ {print $3}')"
NON_INC="$(awk 'BEGIN{prev=99999999999} { if ($1>prev) { print "BAD"; exit } prev=$1 } END{print "OK"}' <<<"$SAMPLES_COL")"
assert_eq "samples column non-increasing" "OK" "$NON_INC"

# ---------------------------------------------------------------------------
# T06 — --sort pid ascending
# ---------------------------------------------------------------------------
log_step "T06 --sort pid ascending"
PID_COL="$("${PS[@]}" --dump --sort pid 2>/dev/null | awk '/^[[:space:]]*[0-9]+[[:space:]]+[0-9]+/ {print $1}')"
NON_DEC="$(awk 'BEGIN{prev=-1} { if ($1<prev) { print "BAD"; exit } prev=$1 } END{print "OK"}' <<<"$PID_COL")"
assert_eq "pid column non-decreasing" "OK" "$NON_DEC"

# ---------------------------------------------------------------------------
# T07 — --sort comm ascending (LC_ALL=C to avoid locale surprises)
# ---------------------------------------------------------------------------
log_step "T07 --sort comm ascending (C locale)"
COMM_COL="$("${PS[@]}" --dump --sort comm 2>/dev/null | awk '/^[[:space:]]*[0-9]+[[:space:]]+[0-9]+/ {for(i=7;i<=NF;i++) printf "%s%s", $i, (i==NF?"\n":" ")}')"
SORTED_COMM="$(LC_ALL=C sort <<<"$COMM_COL")"
if [[ "$COMM_COL" == "$SORTED_COMM" ]]; then
    log_pass "comm column lexicographically sorted"
else
    log_fail "comm column NOT sorted"
fi

# ---------------------------------------------------------------------------
# T08 — --sort fork_time ascending
# ---------------------------------------------------------------------------
log_step "T08 --sort fork_time ascending"
FT_COL="$("${PS[@]}" --dump --sort fork_time 2>/dev/null | awk '/^[[:space:]]*[0-9]+[[:space:]]+[0-9]+/ {print $4}')"
NON_DEC_FT="$(awk 'BEGIN{prev=-1} { if ($1<prev) { print "BAD"; exit } prev=$1 } END{print "OK"}' <<<"$FT_COL")"
assert_eq "fork_time column non-decreasing" "OK" "$NON_DEC_FT"

# ---------------------------------------------------------------------------
# T09 — --limit N truncates to exactly N rows
# ---------------------------------------------------------------------------
log_step "T09 --limit 5"
L5="$("${PS[@]}" --dump --limit 5 2>/dev/null)"
L5_ROWS="$(count_text_rows "$L5")"
# If total processes < 5, cap to min(5, total)
EXPECTED_L5=$(( PROC_CNT_TEXT < 5 ? PROC_CNT_TEXT : 5 ))
assert_eq "limit 5 row count" "$EXPECTED_L5" "$L5_ROWS"

# ---------------------------------------------------------------------------
# T10 — --limit 0 means unlimited
# ---------------------------------------------------------------------------
log_step "T10 --limit 0 unlimited"
L0_ROWS="$(count_text_rows "$TEXT_OUT")"
assert_eq "limit 0 row count == processes" "$PROC_CNT_TEXT" "$L0_ROWS"

# ---------------------------------------------------------------------------
# T11 — --filter pid=X returns exactly that PID
# ---------------------------------------------------------------------------
log_step "T11 --filter pid=X"
# Pick the first PID from the default sort
TARGET_PID="$(awk '/^[[:space:]]*[0-9]+[[:space:]]+[0-9]+/ {print $1; exit}' <<<"$TEXT_OUT")"
PID_FILTER_JSON="$("${PS[@]}" --dump --format json --filter "pid=$TARGET_PID" 2>/dev/null)"
PID_FILTER_CNT="$(count_json_processes "$PID_FILTER_JSON")"
PID_FILTER_FIRST="$(json_field "$PID_FILTER_JSON" '.processes[0].pid')"
assert_eq "filter pid: row count == 1"           "1"           "$PID_FILTER_CNT"
assert_eq "filter pid: .processes[0].pid matches" "$TARGET_PID" "$PID_FILTER_FIRST"

# ---------------------------------------------------------------------------
# T12 — --filter comm=<exact>
# ---------------------------------------------------------------------------
log_step "T12 --filter comm=<exact>"
TARGET_COMM="$(awk '/^[[:space:]]*[0-9]+[[:space:]]+[0-9]+/ {for(i=7;i<=NF;i++) printf "%s%s", $i, (i==NF?"\n":" "); exit}' <<<"$TEXT_OUT")"
if [[ -n "$TARGET_COMM" ]]; then
    COMM_EXACT="$("${PS[@]}" --dump --filter "comm=$TARGET_COMM" 2>/dev/null)"
    CNT_EXACT="$(count_text_rows "$COMM_EXACT")"
    assert_ge "filter comm=$TARGET_COMM: at least 1 row" 1 "$CNT_EXACT"
    # every returned comm should equal TARGET_COMM
    BAD="$(awk -v target="$TARGET_COMM" '
        /^[[:space:]]*[0-9]+[[:space:]]+[0-9]+/ {
            c = ""; for(i=7;i<=NF;i++) c = c (i>7?" ":"") $i
            if (c != target) { print c; exit }
        }' <<<"$COMM_EXACT")"
    if [[ -z "$BAD" ]]; then
        log_pass "filter comm= exact match (all rows match)"
    else
        log_fail "filter comm= exact match: unexpected row [$BAD]"
    fi
fi

# ---------------------------------------------------------------------------
# T13 — --filter comm~<substr>
# ---------------------------------------------------------------------------
log_step "T13 --filter comm~<substr>"
# Use first 2 chars of TARGET_COMM as substring
if [[ -n "${TARGET_COMM:-}" && ${#TARGET_COMM} -ge 2 ]]; then
    SUBSTR="${TARGET_COMM:0:2}"
    COMM_SUB="$("${PS[@]}" --dump --filter "comm~$SUBSTR" 2>/dev/null)"
    CNT_SUB="$(count_text_rows "$COMM_SUB")"
    assert_ge "filter comm~$SUBSTR: at least 1 row" 1 "$CNT_SUB"
    BAD="$(awk -v needle="$SUBSTR" '
        /^[[:space:]]*[0-9]+[[:space:]]+[0-9]+/ {
            c = ""; for(i=7;i<=NF;i++) c = c (i>7?" ":"") $i
            if (index(c, needle) == 0) { print c; exit }
        }' <<<"$COMM_SUB")"
    if [[ -z "$BAD" ]]; then
        log_pass "filter comm~ substring: every row contains '$SUBSTR'"
    else
        log_fail "filter comm~ substring: unexpected row [$BAD]"
    fi
fi

# ---------------------------------------------------------------------------
# T14 — --filter status=alive / status=exited
# ---------------------------------------------------------------------------
log_step "T14 --filter status=alive / status=exited"
ALIVE="$("${PS[@]}" --dump --filter "status=alive" 2>/dev/null)"
BAD="$(awk '/^[[:space:]]*[0-9]+[[:space:]]+[0-9]+/ {if ($6 != "alive") {print $6; exit}}' <<<"$ALIVE")"
if [[ -z "$BAD" ]]; then log_pass "status=alive: all rows alive"; else log_fail "status=alive: saw [$BAD]"; fi

EXITED="$("${PS[@]}" --dump --filter "status=exited" 2>/dev/null)"
BAD="$(awk '/^[[:space:]]*[0-9]+[[:space:]]+[0-9]+/ {if ($6 != "exited") {print $6; exit}}' <<<"$EXITED")"
if [[ -z "$BAD" ]]; then log_pass "status=exited: all rows exited"; else log_fail "status=exited: saw [$BAD]"; fi

# ---------------------------------------------------------------------------
# T15 — --filter min_samples=N
# ---------------------------------------------------------------------------
log_step "T15 --filter min_samples=N"
MIN_N=2
MIN_OUT="$("${PS[@]}" --dump --filter "min_samples=$MIN_N" 2>/dev/null)"
BAD="$(awk -v n="$MIN_N" '/^[[:space:]]*[0-9]+[[:space:]]+[0-9]+/ {if ($3 < n) {print $3; exit}}' <<<"$MIN_OUT")"
if [[ -z "$BAD" ]]; then log_pass "min_samples=$MIN_N: all rows have samples >= $MIN_N"; else log_fail "min_samples=$MIN_N: saw sample=[$BAD]"; fi

# ---------------------------------------------------------------------------
# T16 — --filter compound (AND semantics)
# ---------------------------------------------------------------------------
log_step "T16 --filter compound AND"
COMP="$("${PS[@]}" --dump --filter "status=alive,min_samples=1" 2>/dev/null)"
BAD="$(awk '/^[[:space:]]*[0-9]+[[:space:]]+[0-9]+/ {if ($6 != "alive" || $3 < 1) {print; exit}}' <<<"$COMP")"
if [[ -z "$BAD" ]]; then log_pass "compound filter: alive AND samples>=1"; else log_fail "compound filter: [$BAD]"; fi

# ---------------------------------------------------------------------------
# T17/T18/T19 — error paths (non-zero exit)
# ---------------------------------------------------------------------------
log_step "T17-T19 error paths"
# shellcheck disable=SC2086
assert_cmd_fails "unknown filter key rejected"      "${PS[@]}" --dump --filter "foo=1"
# shellcheck disable=SC2086
assert_cmd_fails "'~' on non-comm key rejected"     "${PS[@]}" --dump --filter "pid~123"
assert_cmd_fails "nonexistent input path rejected" \
    "$SYSTOP_BIN" pmu ps --input "/nonexistent_$(date +%s).pmu" \
    --from "$PS_FROM" --to "$PS_TO" --dump

# ---------------------------------------------------------------------------
# Summary
# ---------------------------------------------------------------------------
summary_and_exit
