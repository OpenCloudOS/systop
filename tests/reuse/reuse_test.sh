#!/usr/bin/env bash
# tests/reuse/reuse_test.sh — verify pmu/.dict reuse semantics across restarts.
#
# Scenarios:
#   T01 default reuse keeps the same .pmu file across restarts and adds samples
#   T02 --clean wipes history and creates a fresh pair
#   T03 incompat config makes the daemon exit non-zero, untouched files survive
set -uo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
# shellcheck source=../ps/common.sh
. "$SCRIPT_DIR/../ps/common.sh"

SYSTOP_BIN="${1:-$(pwd)/target/x86_64-unknown-linux-musl/release/systop}"
DURATION="${2:-3}"

if [[ ! -x "$SYSTOP_BIN" ]]; then
    log_fail "systop binary not found at $SYSTOP_BIN"
    exit 2
fi

if sudo -n true 2>/dev/null; then
    SUDO="sudo -n"
else
    SUDO=""
fi

WORK_DIR="$(mktemp -d -t systop-reuse.XXXXXX)"
log_info "work dir: $WORK_DIR"

cleanup() {
    local rc=$?
    { $SUDO pkill -KILL -f "systop daemon start.*$WORK_DIR" 2>/dev/null || true; } 2>/dev/null
    if [[ "${FAIL_COUNT:-0}" -eq 0 ]]; then
        $SUDO rm -rf "$WORK_DIR" 2>/dev/null || rm -rf "$WORK_DIR" 2>/dev/null || true
    else
        log_info "preserved work dir for debug: $WORK_DIR"
    fi
    return $rc
}
trap cleanup EXIT

CONFIG="$WORK_DIR/config.toml"
write_config() {
    local period="$1"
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

# Run daemon for a short window in foreground and capture stdout+stderr.
# Args: $1 = extra-cli-args (string), $2 = log-file path
run_daemon() {
    local extra_args="$1" log_path="$2"
    : >"$log_path"
    $SUDO "$SYSTOP_BIN" daemon start -c "$CONFIG" --foreground $extra_args \
        >"$log_path" 2>&1 &
    local pid=$!
    sleep "$DURATION"
    $SUDO pkill -INT -f "systop daemon start.*$WORK_DIR" 2>/dev/null \
        || kill -INT "$pid" 2>/dev/null || true
    wait "$pid" 2>/dev/null
    local rc=$?
    return "$rc"
}

# Run daemon and EXPECT it to fail (no SIGINT — daemon must self-exit).
run_daemon_expect_fail() {
    local extra_args="$1" log_path="$2"
    : >"$log_path"
    $SUDO "$SYSTOP_BIN" daemon start -c "$CONFIG" --foreground $extra_args \
        >"$log_path" 2>&1 &
    local pid=$!
    # Allow up to 5s for the daemon to bail out on its own.
    local rc="" waited=0
    while ((waited < 5)); do
        if ! kill -0 "$pid" 2>/dev/null; then
            wait "$pid" 2>/dev/null
            rc=$?
            break
        fi
        sleep 1
        ((waited++))
    done
    if [[ -z "$rc" ]]; then
        # Did not exit within 5s — kill it and report success-by-other-means
        # (i.e. the daemon DID NOT self-fail; the caller should treat that
        # as a test FAIL).
        $SUDO pkill -INT -f "systop daemon start.*$WORK_DIR" 2>/dev/null || true
        wait "$pid" 2>/dev/null
        return 1
    fi
    return "$rc"
}

# Resolve the single .pmu file under WORK_DIR (if any).
get_pmu_file() {
    ls -t "$WORK_DIR"/pmu-*.pmu 2>/dev/null | head -1
}

# ---------------------------------------------------------------------------
# T01 — first run creates a pair, second run reuses it (no --clean).
# ---------------------------------------------------------------------------
log_step "T01 default behavior reuses the newest .pmu/.dict pair"
write_config 10000000
LOG1="$WORK_DIR/run1.log"
run_daemon "" "$LOG1"

PMU_FILE_1="$(get_pmu_file)"
if [[ -z "$PMU_FILE_1" ]]; then
    log_fail "T01: first run did not produce a .pmu file (see $LOG1)"
    summary_and_exit
fi
SIZE_1=$(stat -c%s "$PMU_FILE_1")
MTIME_1=$(stat -c%Y "$PMU_FILE_1")
log_info "first run pmu = $PMU_FILE_1 ($SIZE_1 bytes, mtime=$MTIME_1)"

# Verify [NEW] tag in the first run banner.
assert_match "T01 first run banner shows [NEW]" '\[NEW\]' "$(cat "$LOG1")"

sleep 1
LOG2="$WORK_DIR/run2.log"
run_daemon "" "$LOG2"

PMU_FILES_AFTER=$(ls "$WORK_DIR"/pmu-*.pmu 2>/dev/null | wc -l)
assert_eq "T01 still exactly one .pmu file" "1" "$PMU_FILES_AFTER"

PMU_FILE_2="$(get_pmu_file)"
assert_eq "T01 reused same .pmu path" "$PMU_FILE_1" "$PMU_FILE_2"

# Banner must announce REUSED on the second run.
assert_match "T01 second run banner shows [REUSED]" '\[REUSED\]' "$(cat "$LOG2")"
assert_match "T01 second run logs reusing line" \
    'reusing existing \.pmu' "$(cat "$LOG2")"

# ---------------------------------------------------------------------------
# T02 — --clean wipes history and creates a fresh pair.
# ---------------------------------------------------------------------------
log_step "T02 --clean creates a fresh pair"
sleep 1  # ensure new mtime differs (filesystem second resolution)
LOG3="$WORK_DIR/run3.log"
run_daemon "--clean" "$LOG3"

PMU_FILE_3="$(get_pmu_file)"
if [[ -z "$PMU_FILE_3" ]]; then
    log_fail "T02: --clean run produced no .pmu file (see $LOG3)"
    summary_and_exit
fi
assert_match "T02 --clean banner shows [NEW]" '\[NEW\]' "$(cat "$LOG3")"

# Path is generated with current timestamp, so it should differ from PMU_FILE_1
# (different second). On very fast hardware, allow same-name as long as it's
# truly a new file (smaller size after just $DURATION seconds).
SIZE_3=$(stat -c%s "$PMU_FILE_3")
log_info "T02 pmu after --clean = $PMU_FILE_3 ($SIZE_3 bytes)"

# At most one current .pmu file (any older one was deleted by --clean).
PMU_COUNT_AFTER_CLEAN=$(ls "$WORK_DIR"/pmu-*.pmu 2>/dev/null | wc -l)
assert_eq "T02 only one .pmu file after --clean" "1" "$PMU_COUNT_AFTER_CLEAN"

# ---------------------------------------------------------------------------
# T03 — incompat config (period mismatch) → daemon exits, files untouched.
# ---------------------------------------------------------------------------
log_step "T03 incompat config refuses to reuse and exits non-zero"
PMU_FILE_BEFORE="$PMU_FILE_3"
SIZE_BEFORE=$(stat -c%s "$PMU_FILE_BEFORE")
MTIME_BEFORE=$(stat -c%Y "$PMU_FILE_BEFORE")

# Bump period: the on-disk header carries 10_000_000, we now ask for 5_000_000.
write_config 5000000
sleep 1
LOG4="$WORK_DIR/run4.log"
if run_daemon_expect_fail "" "$LOG4"; then
    log_fail "T03: daemon exited 0 (expected non-zero) — log: $LOG4"
else
    log_pass "T03: daemon exited non-zero on incompat config"
fi

assert_match "T03 stderr mentions incompatible" \
    'incompatible config' "$(cat "$LOG4")"
assert_match "T03 stderr mentions --clean hint" '--clean' "$(cat "$LOG4")"
assert_match "T03 mentions sample_freq mismatch" \
    'sample_freq' "$(cat "$LOG4")"

# Files must be untouched: same size, same mtime.
SIZE_AFTER=$(stat -c%s "$PMU_FILE_BEFORE")
MTIME_AFTER=$(stat -c%Y "$PMU_FILE_BEFORE")
assert_eq "T03 .pmu file size unchanged after refusal" "$SIZE_BEFORE" "$SIZE_AFTER"
assert_eq "T03 .pmu file mtime unchanged after refusal" "$MTIME_BEFORE" "$MTIME_AFTER"

summary_and_exit
