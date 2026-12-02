#!/usr/bin/env bash
# tests/recover/recover_test.sh — verify .pmu reuse across daemon restarts.
# The callchain dict is embedded in the .pmu file (no standalone .dict).
#
# Self-contained: no external sourced files so it can be scp'd to a target
# machine and run standalone. Designed for execution as root on a host with
# CAP_PERFMON or `kernel.perf_event_paranoid <= 1`.
#
# Scenarios:
#   T01 default reuse keeps the same .pmu file across restarts and adds samples
#   T02 --clean wipes history and creates a fresh pair
#   T03 incompat config makes the daemon exit non-zero, untouched files survive
#
# Usage:
#   recover_test.sh <systop-binary> [run-duration-sec=5]
set -uo pipefail

if [[ -t 1 && -z "${NO_COLOR:-}" ]]; then
    RED='\033[0;31m'; GREEN='\033[0;32m'; CYAN='\033[0;36m'
    BOLD='\033[1m';   NC='\033[0m'
else
    RED='' GREEN='' CYAN='' BOLD='' NC=''
fi
PASS_COUNT=0
FAIL_COUNT=0
log_info() { printf "${CYAN}[INFO]${NC}  %s\n" "$*"; }
log_pass() { printf "${GREEN}[PASS]${NC}  %s\n" "$*"; PASS_COUNT=$((PASS_COUNT+1)); }
log_fail() { printf "${RED}[FAIL]${NC}  %s\n" "$*";  FAIL_COUNT=$((FAIL_COUNT+1)); }
log_step() { printf "\n${BOLD}==> %s${NC}\n" "$*"; }

assert_eq()        { [[ "$2" == "$3" ]] && log_pass "$1: $3" || log_fail "$1: expected=[$2] actual=[$3]"; }
assert_match()     { grep -qE -- "$2" <<<"$3" && log_pass "$1: pattern matched" \
                      || log_fail "$1: pattern [$2] not found in: $(head -c 200 <<<"$3")"; }

SYSTOP_BIN="${1:?usage: $0 <systop-bin> [duration-sec]}"
DURATION="${2:-5}"

if [[ ! -x "$SYSTOP_BIN" ]]; then
    log_fail "systop binary not executable: $SYSTOP_BIN"
    exit 2
fi

if [[ "$(id -u)" -ne 0 ]]; then
    log_fail "must run as root (PMU sampling requires CAP_PERFMON)"
    exit 2
fi

PARANOID_BEFORE=$(cat /proc/sys/kernel/perf_event_paranoid 2>/dev/null || echo 2)
if [[ "$PARANOID_BEFORE" -gt 1 ]]; then
    log_info "lowering perf_event_paranoid: $PARANOID_BEFORE -> 1 (will restore on exit)"
    echo 1 > /proc/sys/kernel/perf_event_paranoid
fi

WORK_DIR="$(mktemp -d -t systop-recover.XXXXXX)"
log_info "work dir: $WORK_DIR"
log_info "systop bin: $SYSTOP_BIN"
log_info "duration per run: ${DURATION}s"

cleanup() {
    pkill -KILL -f "systop daemon start.*$WORK_DIR" 2>/dev/null || true
    if [[ "$PARANOID_BEFORE" -gt 1 ]]; then
        echo "$PARANOID_BEFORE" > /proc/sys/kernel/perf_event_paranoid 2>/dev/null || true
    fi
    if [[ "$FAIL_COUNT" -eq 0 ]]; then
        rm -rf "$WORK_DIR" 2>/dev/null || true
    else
        log_info "preserved work dir for debug: $WORK_DIR"
    fi
}
trap cleanup EXIT

CONFIG="$WORK_DIR/config.toml"
write_config() {
    local period="$1"
    cat >"$CONFIG" <<EOF
[common]
log_level = "info"
tick = 1000
output_dir = "$WORK_DIR"
foreground = true

[module]
enabled = []

[pmu]
enabled = true
mode = "period"
period = $period
event = "cycles"
exclude_idle = true
exclude_guest = false
ring_buffer_total_mb = 64
perf_ringbuf_kb = 128

[trigger]
enabled = false
EOF
}

run_daemon() {
    local extra_args="$1" log_path="$2"
    : >"$log_path"
    "$SYSTOP_BIN" daemon start -c "$CONFIG" --foreground $extra_args \
        >"$log_path" 2>&1 &
    local pid=$!
    sleep "$DURATION"
    kill -INT "$pid" 2>/dev/null || true
    local waited=0
    while kill -0 "$pid" 2>/dev/null && (( waited < 10 )); do
        sleep 1
        ((waited++))
    done
    kill -KILL "$pid" 2>/dev/null || true
    wait "$pid" 2>/dev/null
    return $?
}

run_daemon_expect_fail() {
    local extra_args="$1" log_path="$2"
    : >"$log_path"
    "$SYSTOP_BIN" daemon start -c "$CONFIG" --foreground $extra_args \
        >"$log_path" 2>&1 &
    local pid=$!
    local rc="" waited=0
    while (( waited < 8 )); do
        if ! kill -0 "$pid" 2>/dev/null; then
            wait "$pid" 2>/dev/null
            rc=$?
            break
        fi
        sleep 1
        ((waited++))
    done
    if [[ -z "$rc" ]]; then
        kill -INT "$pid" 2>/dev/null || true
        wait "$pid" 2>/dev/null
        return 0
    fi
    return "$rc"
}

get_pmu_file() {
    ls -t "$WORK_DIR"/pmu-*.pmu 2>/dev/null | head -1
}

# --- T01 ----------------------------------------------------------------
log_step "T01 default behavior reuses the newest .pmu file"
write_config 10000000
LOG1="$WORK_DIR/run1.log"
run_daemon "" "$LOG1" || true

PMU_FILE_1="$(get_pmu_file)"
if [[ -z "$PMU_FILE_1" ]]; then
    log_fail "T01: first run produced no .pmu file"
    log_info "--- run1.log (last 50 lines) ---"
    tail -50 "$LOG1" || true
    cleanup
    printf "\n${BOLD}=== Summary ===${NC}\n  PASS=%d  FAIL=%d\n" "$PASS_COUNT" "$FAIL_COUNT"
    exit 1
fi
SIZE_1=$(stat -c%s "$PMU_FILE_1")
log_info "first run pmu = $PMU_FILE_1 ($SIZE_1 bytes)"
assert_match "T01 first run banner shows [NEW]" '\[NEW\]' "$(cat "$LOG1")"

sleep 2
LOG2="$WORK_DIR/run2.log"
run_daemon "" "$LOG2" || true

PMU_FILES_AFTER=$(ls "$WORK_DIR"/pmu-*.pmu 2>/dev/null | wc -l)
assert_eq "T01 still exactly one .pmu file" "1" "$PMU_FILES_AFTER"

PMU_FILE_2="$(get_pmu_file)"
assert_eq "T01 reused same .pmu path" "$PMU_FILE_1" "$PMU_FILE_2"

assert_match "T01 second run banner shows [REUSED]" '\[REUSED\]' "$(cat "$LOG2")"
assert_match "T01 second run logs reusing line" \
    'reusing existing \.pmu' "$(cat "$WORK_DIR/systop.log")"

# --- T02 ----------------------------------------------------------------
log_step "T02 --clean creates a fresh pair"
sleep 2
LOG3="$WORK_DIR/run3.log"
run_daemon "--clean" "$LOG3" || true

PMU_FILE_3="$(get_pmu_file)"
if [[ -z "$PMU_FILE_3" ]]; then
    log_fail "T02: --clean run produced no .pmu file"
    log_info "--- run3.log (last 50 lines) ---"
    tail -50 "$LOG3" || true
else
    assert_match "T02 --clean banner shows [NEW]" '\[NEW\]' "$(cat "$LOG3")"
    PMU_COUNT=$(ls "$WORK_DIR"/pmu-*.pmu 2>/dev/null | wc -l)
    assert_eq "T02 only one .pmu file after --clean" "1" "$PMU_COUNT"
fi

# --- T03 ----------------------------------------------------------------
log_step "T03 incompat config refuses to reuse and exits non-zero"
PMU_FILE_BEFORE="$PMU_FILE_3"
SIZE_BEFORE=$(stat -c%s "$PMU_FILE_BEFORE")
MTIME_BEFORE=$(stat -c%Y "$PMU_FILE_BEFORE")

write_config 5000000
sleep 1
LOG4="$WORK_DIR/run4.log"
if run_daemon_expect_fail "" "$LOG4"; then
    log_fail "T03: daemon did not exit on incompat config (log: $LOG4)"
    log_info "--- run4.log (last 30 lines) ---"
    tail -30 "$LOG4" || true
else
    log_pass "T03: daemon exited non-zero on incompat config"
fi

assert_match "T03 stderr mentions incompatible config" \
    'incompatible config' "$(cat "$LOG4")"
assert_match "T03 stderr mentions --clean hint" '--clean' "$(cat "$LOG4")"
assert_match "T03 mentions sample_freq mismatch" \
    'sample_freq' "$(cat "$LOG4")"

SIZE_AFTER=$(stat -c%s "$PMU_FILE_BEFORE")
MTIME_AFTER=$(stat -c%Y "$PMU_FILE_BEFORE")
assert_eq "T03 .pmu file size unchanged after refusal" "$SIZE_BEFORE" "$SIZE_AFTER"
assert_eq "T03 .pmu file mtime unchanged after refusal" "$MTIME_BEFORE" "$MTIME_AFTER"

# --- T04 ----------------------------------------------------------------
log_step "T04 reused .pmu still converts to a valid perf.data"
write_config 10000000

sleep 2
LOG5="$WORK_DIR/run5.log"
# Burn a few CPUs across both runs so the reused .pmu actually contains
# samples; otherwise `perf report` has nothing to show and T04 fails for
# reasons unrelated to reuse. `stress-ng` is optional: fall back to a
# portable shell busy loop.
T04_BURN_PIDS=()
if command -v stress-ng >/dev/null 2>&1; then
    stress-ng --cpu 8 --timeout "$((2 * DURATION + 10))s" >/dev/null 2>&1 &
    T04_BURN_PIDS+=("$!")
else
    for _ in $(seq 1 8); do
        ( while :; do :; done ) >/dev/null 2>&1 &
        T04_BURN_PIDS+=("$!")
    done
fi

T04_FROM="$(date +"%Y-%m-%d %H:%M:%S")"
run_daemon "--clean" "$LOG5" || true

sleep 2
LOG6="$WORK_DIR/run6.log"
run_daemon "" "$LOG6" || true
T04_TO="$(date +"%Y-%m-%d %H:%M:%S")"

for pid in "${T04_BURN_PIDS[@]}"; do kill "$pid" 2>/dev/null || true; done
wait "${T04_BURN_PIDS[@]}" 2>/dev/null || true

assert_match "T04 second run banner shows [REUSED]" '\[REUSED\]' "$(cat "$LOG6")"

PMU_T04="$(get_pmu_file)"
if [[ ! -s "$PMU_T04" ]]; then
    log_fail "T04: missing or empty .pmu file ($PMU_T04)"
else
    PERF_OUT="$WORK_DIR/reused.perf.data"
    CONV_LOG="$WORK_DIR/convert.log"
    if "$SYSTOP_BIN" pmu convert -i "$PMU_T04" -o "$PERF_OUT" \
            --from "$T04_FROM" --to "$T04_TO" >"$CONV_LOG" 2>&1; then
        log_pass "T04: pmu convert exited 0"
    else
        log_fail "T04: pmu convert failed"
        log_info "--- convert.log (last 40 lines) ---"
        tail -40 "$CONV_LOG" || true
    fi

    if [[ -s "$PERF_OUT" ]]; then
        PERF_SIZE=$(stat -c%s "$PERF_OUT")
        if (( PERF_SIZE > 1024 )); then
            log_pass "T04: perf.data non-trivial ($PERF_SIZE bytes)"
        else
            log_fail "T04: perf.data too small ($PERF_SIZE bytes)"
        fi
    else
        log_fail "T04: perf.data missing or empty"
    fi

    if command -v perf >/dev/null 2>&1 && [[ -s "$PERF_OUT" ]]; then
        HDR_LOG="$WORK_DIR/perf-header.log"
        if perf report --header-only -i "$PERF_OUT" >"$HDR_LOG" 2>&1; then
            log_pass "T04: perf report --header-only parsed perf.data"
        else
            log_fail "T04: perf report --header-only failed"
            log_info "--- perf-header.log (last 30 lines) ---"
            tail -30 "$HDR_LOG" || true
        fi

        SAMPLE_LOG="$WORK_DIR/perf-samples.log"
        if perf report --stdio -i "$PERF_OUT" >"$SAMPLE_LOG" 2>&1; then
            SAMPLE_LINES=$(grep -cE '^[[:space:]]*[0-9]' "$SAMPLE_LOG" || true)
            if (( SAMPLE_LINES > 0 )); then
                log_pass "T04: perf report shows $SAMPLE_LINES sample line(s)"
            else
                log_fail "T04: perf report produced no sample rows"
                log_info "--- perf-samples.log (last 30 lines) ---"
                tail -30 "$SAMPLE_LOG" || true
            fi
        else
            log_fail "T04: perf report --stdio failed"
            log_info "--- perf-samples.log (last 30 lines) ---"
            tail -30 "$SAMPLE_LOG" || true
        fi
    else
        log_info "T04: perf binary unavailable, skipping perf-report checks"
    fi
fi

# --- summary ------------------------------------------------------------
echo
printf "${BOLD}=== Summary ===${NC}\n"
printf "  ${GREEN}PASS${NC}=%d\n" "$PASS_COUNT"
printf "  ${RED}FAIL${NC}=%d\n" "$FAIL_COUNT"
exit $(( FAIL_COUNT > 0 ? 1 : 0 ))
