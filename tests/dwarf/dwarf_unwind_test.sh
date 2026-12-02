#!/usr/bin/env bash
# dwarf_unwind_test.sh — verify DWARF unwind via A/B comparison.
#
# Experiment A (baseline): live_dwarf_unwind = false
#   Expect: shallow callchains (FP unwind breaks at -fomit-frame-pointer frames)
# Experiment B (treatment): live_dwarf_unwind = true, dwarf_stack_size = 16384
#   Expect: full 5-level chain visible (main → deep_call_a → b → c → hot_loop)
#
# The fixture `dwarf_test.c` is compiled with -O2 -fomit-frame-pointer -g
# so that DWARF (.eh_frame) is the ONLY way to reconstruct the stack.
#
# Usage:
#   bash tests/dwarf/dwarf_unwind_test.sh [SYSTOP_BIN] [DURATION]
# Defaults:
#   SYSTOP_BIN = target/x86_64-unknown-linux-musl/release/systop
#   DURATION   = 10 (seconds of per-experiment sampling)

set -uo pipefail

SCRIPT_DIR="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)"
# shellcheck source=./common.sh
source "$SCRIPT_DIR/common.sh"

REPO_ROOT="$(cd -- "$SCRIPT_DIR/../.." && pwd)"
SYSTOP_BIN="${1:-$REPO_ROOT/target/x86_64-unknown-linux-musl/release/systop}"
DURATION="${2:-10}"

FIXTURE_SRC="$SCRIPT_DIR/dwarf_test.c"
FIXTURE_BIN="$SCRIPT_DIR/dwarf_test"

WORK_DIR="$(mktemp -d "/tmp/systop_dwarf_test_XXXXXX")"

# ---------------------------------------------------------------------------
# Pre-flight
# ---------------------------------------------------------------------------
preflight() {
    [[ -x "$SYSTOP_BIN" ]] || { log_fail "systop binary not found: $SYSTOP_BIN"; exit 2; }
    [[ -f "$FIXTURE_SRC" ]] || { log_fail "fixture source not found: $FIXTURE_SRC"; exit 2; }
    command -v gcc  >/dev/null || { log_fail "gcc not installed"; exit 2; }
    command -v perf >/dev/null || { log_fail "perf not installed"; exit 2; }
}

# ---------------------------------------------------------------------------
# Cleanup
# ---------------------------------------------------------------------------
FIXTURE_PID=""
DAEMON_SHELL_PID=""

cleanup() {
    local rc=$?
    [[ -n "$FIXTURE_PID" ]] && kill "$FIXTURE_PID" 2>/dev/null || true
    { sudo -n pkill -INT -f "systop daemon start.*$WORK_DIR" 2>/dev/null || true; } 2>/dev/null
    sleep 1
    { sudo -n pkill -KILL -f "systop daemon start.*$WORK_DIR" 2>/dev/null || true; } 2>/dev/null
    { sudo -n pkill -KILL -f "dwarf_test[[:space:]]" 2>/dev/null || true; } 2>/dev/null
    if [[ "${FAIL_COUNT:-0}" -eq 0 ]]; then
        sudo -n rm -rf "$WORK_DIR" 2>/dev/null || rm -rf "$WORK_DIR" 2>/dev/null || true
    else
        log_info "preserved work dir for debug: $WORK_DIR"
    fi
    return $rc
}
trap 'cleanup' EXIT

preflight

# ---------------------------------------------------------------------------
# Build fixture (no frame pointers, with DWARF info)
# ---------------------------------------------------------------------------
log_step "Build fixture with -fomit-frame-pointer -g"
gcc -O2 -fomit-frame-pointer -g -o "$FIXTURE_BIN" "$FIXTURE_SRC" 2>&1 | sed 's/^/    /' || {
    log_fail "gcc build failed"
    exit 2
}
EH_FRAME_COUNT="$(readelf -S "$FIXTURE_BIN" | grep -c eh_frame || true)"
log_info "fixture: $FIXTURE_BIN  .eh_frame sections = $EH_FRAME_COUNT"
assert_ge ".eh_frame present (DWARF unwind info embedded)" 1 "$EH_FRAME_COUNT"

# ---------------------------------------------------------------------------
# Experiment runner
# ---------------------------------------------------------------------------
# Writes a per-experiment config, launches daemon for $DURATION s,
# generates <experiment>.pmu in $WORK_DIR/<tag>/. Produces $WORK_DIR/<tag>/perf.data
# and $WORK_DIR/<tag>/script.fixture.txt with only the fixture's samples.

if sudo -n true 2>/dev/null; then SUDO="sudo -n"; else SUDO=""; fi

run_experiment() {
    local tag="$1"; shift
    local dwarf_enabled="$1"; shift
    local stack_size="$1"; shift

    local exp_dir="$WORK_DIR/$tag"
    mkdir -p "$exp_dir"
    local cfg="$exp_dir/config.toml"

    cat >"$cfg" <<EOF
[common]
log_level = "warn"
tick = 1000
output_dir = "$exp_dir"
foreground = true

[module]
enabled = []

[pmu]
enabled = true
mode = "freq"
freq = 999
event = "cycles"
exclude_idle = true
exclude_guest = false
ring_buffer_total_mb = 64
perf_ringbuf_kb = 128
live_dwarf_unwind = $dwarf_enabled
dwarf_stack_size = $stack_size

[trigger]
enabled = false
EOF

    log_step "Experiment [$tag]  dwarf=$dwarf_enabled stack=$stack_size  (${DURATION}s)"

    # Capture the export-window start BEFORE launching the daemon. The
    # daemon's first samples land within ~1s of start; default --to=from+60s
    # comfortably covers a $DURATION-second run (assuming DURATION < 60).
    local from_ts
    from_ts="$(date '+%Y-%m-%d %H:%M:%S')"

    # Fixture already running; just start a fresh daemon per-experiment
    $SUDO "$SYSTOP_BIN" daemon start -c "$cfg" --foreground >"$exp_dir/daemon.log" 2>&1 &
    DAEMON_SHELL_PID=$!
    sleep "$DURATION"
    $SUDO pkill -INT -f "systop daemon start.*$exp_dir" 2>/dev/null || true
    for _ in 1 2 3 4 5 6; do
        sleep 1
        pgrep -f "systop daemon start.*$exp_dir" >/dev/null 2>&1 || break
    done

    local pmu_file
    pmu_file="$(ls -t "$exp_dir"/*.pmu 2>/dev/null | head -1 || true)"
    if [[ -z "$pmu_file" ]]; then
        log_fail "[$tag] daemon did not produce .pmu file (see $exp_dir/daemon.log)"
        return 1
    fi
    $SUDO chmod a+r "$exp_dir"/*.pmu "$exp_dir"/*.dict 2>/dev/null || true

    log_info "[$tag] pmu: $pmu_file  ($(stat -c%s "$pmu_file") bytes)"

    # Convert → perf.data. `pmu convert` requires --from (window start);
    # default --to is from+60s, which covers our $DURATION-second sampling.
    local perf_data="$exp_dir/perf.data"
    "$SYSTOP_BIN" pmu convert --from "$from_ts" --input "$pmu_file" --output "$perf_data" \
        >"$exp_dir/convert.log" 2>&1 || {
        log_fail "[$tag] pmu convert failed (see $exp_dir/convert.log)"
        return 1
    }

    # perf script → filter fixture samples
    local script_raw="$exp_dir/script.raw.txt"
    local script_fx="$exp_dir/script.fixture.txt"
    perf script -i "$perf_data" -F comm,pid,tid,cpu,time,ip,sym,dso \
        >"$script_raw" 2>"$exp_dir/script.err" || {
        log_warn "[$tag] perf script returned non-zero (see $exp_dir/script.err); continuing"
    }
    perf_script_filter_comm "$script_raw" "$script_fx" "dwarf_test"
    log_info "[$tag] fixture-scoped samples: $(grep -cE '^dwarf_test' "$script_fx" || true)"
}

# ---------------------------------------------------------------------------
# Start the fixture once, run BOTH experiments against the same process
# ---------------------------------------------------------------------------
log_step "Start fixture (dwarf_test)"
"$FIXTURE_BIN" 50000000 >"$WORK_DIR/fixture.log" 2>&1 &
FIXTURE_PID=$!
sleep 1
kill -0 "$FIXTURE_PID" 2>/dev/null || { log_fail "fixture failed to start"; exit 2; }
log_info "fixture pid=$FIXTURE_PID"

run_experiment "no_dwarf" "false" "8192"  || true
run_experiment "dwarf_on" "true"  "16384" || true

# ---------------------------------------------------------------------------
# Analyze
# ---------------------------------------------------------------------------
log_step "Analyze callchains"

# Each experiment: callchain_stats prints:
#   samples frames max_depth deep_a deep_b deep_c hot_loop main
parse_stats() {
    local file="$1"
    if [[ ! -s "$file" ]]; then
        echo "0 0 0 0 0 0 0 0 0"
        return
    fi
    callchain_stats "$file"
}

STATS_A="$(parse_stats "$WORK_DIR/no_dwarf/script.fixture.txt")"
STATS_B="$(parse_stats "$WORK_DIR/dwarf_on/script.fixture.txt")"

read -r A_SAMPLES A_FRAMES A_MAX A_DA A_DB A_DC A_HOT A_MAIN A_EMPTY <<<"$STATS_A"
read -r B_SAMPLES B_FRAMES B_MAX B_DA B_DB B_DC B_HOT B_MAIN B_EMPTY <<<"$STATS_B"

A_AVG="$(avg_depth "$A_SAMPLES" "$A_FRAMES")"
B_AVG="$(avg_depth "$B_SAMPLES" "$B_FRAMES")"

A_DA_PCT="$(pct "$A_DA" "$A_SAMPLES")"
B_DA_PCT="$(pct "$B_DA" "$B_SAMPLES")"
B_DB_PCT="$(pct "$B_DB" "$B_SAMPLES")"
B_DC_PCT="$(pct "$B_DC" "$B_SAMPLES")"
B_HOT_PCT="$(pct "$B_HOT" "$B_SAMPLES")"
B_MAIN_PCT="$(pct "$B_MAIN" "$B_SAMPLES")"
A_EMPTY_PCT="$(pct "$A_EMPTY" "$A_SAMPLES")"
B_EMPTY_PCT="$(pct "$B_EMPTY" "$B_SAMPLES")"

printf "\n${BOLD}Experiment results${NC}\n"
printf "%-28s %12s %12s\n" "metric" "no_dwarf" "dwarf_on"
printf "%-28s %12s %12s\n" "fixture samples"          "$A_SAMPLES"      "$B_SAMPLES"
printf "%-28s %11s%% %11s%%\n" "empty-callchain samples" "$A_EMPTY_PCT" "$B_EMPTY_PCT"
printf "%-28s %12s %12s\n" "avg callchain depth"      "$A_AVG"          "$B_AVG"
printf "%-28s %12s %12s\n" "max callchain depth"      "$A_MAX"          "$B_MAX"
printf "%-28s %12s %12s\n" "deep_call_a hit (count)"  "$A_DA"           "$B_DA"
printf "%-28s %12s %12s\n" "deep_call_b hit (count)"  "$A_DB"           "$B_DB"
printf "%-28s %12s %12s\n" "deep_call_c hit (count)"  "$A_DC"           "$B_DC"
printf "%-28s %12s %12s\n" "hot_loop hit (count)"     "$A_HOT"          "$B_HOT"
printf "%-28s %12s %12s\n" "main hit (count)"         "$A_MAIN"         "$B_MAIN"

# ---------------------------------------------------------------------------
# Assertions
# ---------------------------------------------------------------------------
log_step "Assertions"

# --- Sanity: we collected fixture samples in BOTH experiments ---
assert_ge "A: fixture samples >= 20"                      20 "$A_SAMPLES"
assert_ge "B: fixture samples >= 20"                      20 "$B_SAMPLES"

# --- Critical DWARF liveness check ---
#   If B has high empty-sample ratio, DWARF unwind itself is broken
#   (kernel delivered PERF_SAMPLE_STACK_USER but systop failed to unwind it,
#   or the IP was zeroed by the pipeline).  >= 50% empty ⇒ hard fail.
assert_le "B: empty-callchain ratio <= 50%"              50 "$B_EMPTY_PCT"

# --- Depth: DWARF should produce rich callchains when it works ---
#   5 user frames + libc wrapper + _start + kernel entry → avg depth >= 5.
assert_ge "B: avg callchain depth >= 5"                   5 "$(printf "%.0f" "$B_AVG")"

# --- Symbol coverage: the full chain MUST be visible under DWARF ---
#   10% coverage is a conservative floor; healthy runs show 60-100%.
assert_ge "B: deep_call_a coverage >= 10%"               10 "$B_DA_PCT"
assert_ge "B: deep_call_b coverage >= 10%"               10 "$B_DB_PCT"
assert_ge "B: deep_call_c coverage >= 10%"               10 "$B_DC_PCT"
assert_ge "B: hot_loop coverage >= 30%"                  30 "$B_HOT_PCT"
assert_ge "B: main coverage >= 20%"                      20 "$B_MAIN_PCT"

# --- A/B contrast: DWARF must be strictly better than FP-only ---
if awk -v a="$A_AVG" -v b="$B_AVG" 'BEGIN{exit !(b+0 > a+0)}'; then
    log_pass "A/B: dwarf_on avg depth ($B_AVG) > no_dwarf avg depth ($A_AVG)"
else
    log_fail "A/B: dwarf_on avg depth ($B_AVG) NOT greater than no_dwarf ($A_AVG)"
fi

# DWARF should capture deep_call_a MUCH more often than FP-only
if [[ "$A_DA" -eq 0 ]]; then
    assert_ge "A/B: deep_call_a count >= 5 (A=0, B must discover)" 5 "$B_DA"
else
    assert_ge_ratio "A/B: deep_call_a count >= 2× baseline" 2 "$A_DA" "$B_DA"
fi

summary_and_exit
