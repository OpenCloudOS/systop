#!/usr/bin/env bash
#
# daemon_old.sh — Longevity / ring-buffer recycling validation for systop daemon.
#
#
# What the test proves
# --------------------
# The PMU ring buffer is a fixed-capacity slab indexed by a monotonically
# advancing `ring_head`. Once `ring_head` exceeds the slab capacity the
# ring wraps and old sample slots get physically overwritten by new
# ones. Each slot owns a refcount on the task events (FORK / EXIT /
# COMM / MMAP2) it points into; when the last slot referencing a task
# event is overwritten its refcount hits zero and the task event region
# is meant to reclaim the slot via the free-list.
#
# This script drives that recycling end-to-end on a deliberately-tiny
# ring (`ring_buffer_total_mb = $RING_MB`, ~1 MB/NUMA on small hosts) so the
# ring wraps in seconds, then
# asserts:
#
#   1. `daemon status` reports at least one NUMA ring as `wrapped` (or
#      fill_pct ≥ 99%) within a bounded wall-clock budget.
#   2. The per-NUMA sample time-range MIN monotonically advances while
#      we keep sampling — i.e. old sample slots really are being
#      reclaimed by newer samples, not just the ring_head moving while
#      the slot contents stall.
#   3. After convert, the FORK records associated with the initial
#      fork storm (which preceded the ring wrap by ≥ 60s) have been
#      evicted from the perf.data file — their refcounts went to zero
#      and the task-event region recycled their slots.
#
# Flow
# ----
#   Phase A  Fork baseline   UnixBench `spawn -i 1 -c 2` (≈30 s on a busy
#                            host). Gives us a deterministic, fork-heavy
#                            initial burst without picking up the noise
#                            of an arbitrary stress-ng run.
#   Phase B  Sample burn     UnixBench fork-heavy subset (spawn, execl,
#                            shell1, shell8, fstime, fsbuffer, fsdisk)
#                            launched async with `-i 1 -c $(nproc)`.
#                            Polls `daemon status` every 2 s until at
#                            least one NUMA ring reports `wrapped`.
#                            Under real production-ish load on a 200-ish
#                            CPU host this typically wraps in 15-30 s.
#   Phase C  Aging           Keep the workload alive for AGING_SECS
#                            (default 60 s), polling status every 10 s.
#                            If the Phase-B UnixBench has already exited
#                            we spin up another `./Run -i 1 spawn execl`
#                            to keep the sample pipeline saturated.
#   Phase D  Stop, convert, inspect task events for recycling.
#
# Why UnixBench (vs. a hand-rolled stress-ng pipeline)?
# -----------------------------------------------------
# UnixBench is the canonical fork/exec-heavy server workload and is
# already trusted by the per-thread SLA perf suite. Keeping it as the
# only driver removes a whole class of "did the workload really fire"
# sanity checks and gives us a tunable set of sub-tests that map
# cleanly onto FORK / EXIT / COMM / MMAP2 code paths.
#
# Usage
#   bash tests/old/daemon_old.sh -H user@your-test-host \
#        -s /tmp/systop -c config.toml -u /root/UnixBench
#
# Exit codes
#   0 — all assertions passed (WARN allowed)
#   1 — at least one FAIL

set -euo pipefail
SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
# shellcheck source=../convert/common.sh
source "$SCRIPT_DIR/../convert/common.sh"

# ---------------------------------------------------------------------------
# Defaults
# ---------------------------------------------------------------------------
HOST=""                                 # empty → local
SYSTOP_BIN="${SYSTOP_BIN:-systop}"
CONFIG_SRC="${CONFIG_SRC:-config.toml}" # template config (controller side)
PERF_BIN="${PERF_BIN:-perf}"

RING_MB=4                               # forced small total ring for fast wrap (~1MB/NUMA on ≤4-NUMA hosts)
WAIT_AFTER_PHASE_A_SECS=2               # settle window between phases A/B
WRAP_POLL_INTERVAL=2                    # Phase B: status poll interval
WRAP_WAIT_MAX=180                       # Phase B: max seconds to wait for wrap
AGING_SECS=60                           # Phase C: observation window
AGING_POLL_INTERVAL=10                  # Phase C: status poll interval

UB_DIR="${UB_DIR:-/root/UnixBench}"
UB_ITER="${UB_ITER:-1}"                 # UnixBench -i N; 1 keeps the test short
UB_PHASE_A_TESTS="${UB_PHASE_A_TESTS:-spawn}"
UB_PHASE_A_COPIES="${UB_PHASE_A_COPIES:-2}"   # -c N for Phase A
UB_PHASE_B_TESTS="${UB_PHASE_B_TESTS:-fstime fsbuffer shell1 shell8 spawn execl fsdisk}"
UB_PHASE_C_TESTS="${UB_PHASE_C_TESTS:-spawn execl}"

REPORT_DIR="${REPORT_DIR:-test-reports/old-$(date +%Y%m%d-%H%M%S)}"
REMOTE_WORK="${REMOTE_WORK:-/tmp/systop-old-$$}"

usage() {
    cat <<EOF
Usage: $(basename "$0") [options]

Longevity / ring-buffer recycling validation for systop daemon,
driven by UnixBench as the fork-heavy workload.

Options:
  -H HOST               SSH target (user@ip). Omit for local.
  -s SYSTOP_BIN         Path to systop on HOST (default: $SYSTOP_BIN)
  -c CONFIG_SRC         Template config.toml on the controller
                        (default: $CONFIG_SRC). Gets copied to HOST with
                        ring_buffer_total_mb=$RING_MB forced.
  -p PERF_BIN           perf binary on the controller (default: $PERF_BIN)
  -u UB_DIR             UnixBench checkout on HOST (default: $UB_DIR)
  -I UB_ITER            UnixBench -i N iterations per test (default: $UB_ITER)
  -A UB_PHASE_A_TESTS   Phase A test list (default: "$UB_PHASE_A_TESTS")
  -B UB_PHASE_B_TESTS   Phase B test list (default: "$UB_PHASE_B_TESTS")
  -C UB_PHASE_C_TESTS   Phase C refill test list (default: "$UB_PHASE_C_TESTS")
  -r RING_MB            Force ring_buffer_total_mb (default: $RING_MB).
                        Keep small so the ring wraps within WRAP_WAIT_MAX.
  -W WRAP_WAIT_MAX      Max wall-clock seconds for ring wrap (default: $WRAP_WAIT_MAX)
  -a AGING_SECS         Post-wrap aging window (default: $AGING_SECS)
  -o REPORT_DIR         Local report directory (default: auto-dated)
  -h                    Show this help
EOF
    exit 1
}

while getopts "H:s:c:p:u:I:A:B:C:r:W:a:o:h" opt; do
    case "$opt" in
        H) HOST="$OPTARG" ;;
        s) SYSTOP_BIN="$OPTARG" ;;
        c) CONFIG_SRC="$OPTARG" ;;
        p) PERF_BIN="$OPTARG" ;;
        u) UB_DIR="$OPTARG" ;;
        I) UB_ITER="$OPTARG" ;;
        A) UB_PHASE_A_TESTS="$OPTARG" ;;
        B) UB_PHASE_B_TESTS="$OPTARG" ;;
        C) UB_PHASE_C_TESTS="$OPTARG" ;;
        r) RING_MB="$OPTARG" ;;
        W) WRAP_WAIT_MAX="$OPTARG" ;;
        a) AGING_SECS="$OPTARG" ;;
        o) REPORT_DIR="$OPTARG" ;;
        h|*) usage ;;
    esac
done

mkdir -p "$REPORT_DIR"
log_info "REPORT_DIR       = $REPORT_DIR"
log_info "HOST             = ${HOST:-local}"
log_info "SYSTOP_BIN       = $SYSTOP_BIN"
log_info "CONFIG_SRC       = $CONFIG_SRC (controller)"
log_info "RING_MB forced   = $RING_MB"
log_info "UnixBench        = $UB_DIR  -i $UB_ITER"
log_info "  Phase A tests  = $UB_PHASE_A_TESTS  (copies=$UB_PHASE_A_COPIES)"
log_info "  Phase B tests  = $UB_PHASE_B_TESTS  (copies=nproc)"
log_info "  Phase C refill = $UB_PHASE_C_TESTS  (copies=nproc)"
log_info "wait for wrap    ≤ ${WRAP_WAIT_MAX}s  (poll every ${WRAP_POLL_INTERVAL}s)"
log_info "aging window     = ${AGING_SECS}s    (poll every ${AGING_POLL_INTERVAL}s)"
log_info "REMOTE_WORK      = $REMOTE_WORK"

# ---------------------------------------------------------------------------
# Aging-test-specific helpers (layered on top of convert/common.sh)
# ---------------------------------------------------------------------------

# parse_numa_max_fill_pct FILE  →  "NN.NN" (float, max across NUMA rings)
# Returns the highest per-NUMA fill % seen in a status dump. If nothing
# matched the regex, prints 0.
parse_numa_max_fill_pct() {
    awk '
        # Match lines like:
        #   ring buffer [N2]       0x20001000     256.0 MB  (9728 samples, 0.12%)
        /ring buffer \[N[0-9]+\]/ {
            if (match($0, /([0-9]+\.[0-9]+)%/, m)) {
                pct = m[1] + 0
                if (pct > mx) mx = pct
            }
        }
        END { printf "%.2f\n", mx+0 }
    ' "$1" 2>/dev/null
}

# parse_any_numa_wrapped FILE  →  "1" if any ring carries ", wrapped", else "0"
parse_any_numa_wrapped() {
    awk '
        /ring buffer \[N[0-9]+\].*wrapped/ { wrapped = 1 }
        END { print (wrapped ? 1 : 0) }
    ' "$1" 2>/dev/null
}

# parse_time_window_iso FILE  →  prints "<from_iso> <to_iso>" (local
# datetime strings), or "0 0" on miss. Matches the exact formatter in
# status.rs / print_pmu_file_details:
#   "        time window:   2026-05-04 18:33:12 → 2026-05-04 18:34:17 (...)"
parse_time_window_iso() {
    awk '
        /time window:/ {
            if (match($0, /([0-9]{4}-[0-9]{2}-[0-9]{2} [0-9]{2}:[0-9]{2}:[0-9]{2}).*→.*([0-9]{4}-[0-9]{2}-[0-9]{2} [0-9]{2}:[0-9]{2}:[0-9]{2})/, m)) {
                print m[1], m[2]; exit
            }
        }
        END { if (!NR) print "0 0" }
    ' "$1" 2>/dev/null | head -n1
    # awk END block runs even if the file was empty; if the file had
    # no match the explicit `exit` above did not fire, so we emit the
    # fallback here.
}

# parse_numa_range_min_iso FILE NUMA  →  prints "<from_iso>" (or "0")
# Matches:
#   "        numa 2 range: 2026-05-04 18:33:21 → 2026-05-04 18:34:16 (...)"
parse_numa_range_min_iso() {
    local file="$1"; local numa="$2"
    awk -v n="$numa" '
        $0 ~ ("^[[:space:]]*numa " n " range:") {
            if (match($0, /([0-9]{4}-[0-9]{2}-[0-9]{2} [0-9]{2}:[0-9]{2}:[0-9]{2})/, m)) {
                print m[1]; exit
            }
        }
    ' "$file" 2>/dev/null | head -n1
}

# iso_to_epoch "YYYY-MM-DD HH:MM:SS"  →  seconds since epoch (local TZ)
iso_to_epoch() {
    local iso="$1"
    [[ -z "$iso" || "$iso" == "0" ]] && { echo 0; return; }
    date -d "$iso" +%s 2>/dev/null || echo 0
}

# count_fork_events SCRIPT_FILE  →  "<total_fork_records> <unique_pids>"
# Scans `perf script --show-task-events` output for lines like:
#   "stress-ng 12345/12345 [003] 123.456789: PERF_RECORD_FORK(12345:12345):(1:1)"
# Portable across perf versions; we anchor on the literal token
# "PERF_RECORD_FORK" so COMM/EXIT/MMAP2 lines are ignored.
count_fork_events() {
    awk '
        /PERF_RECORD_FORK/ {
            total++
            # Extract the parent PID from `FORK(pid:tid):(ppid:ptid)`; we
            # actually want the *child* pid (first number inside the
            # first parentheses) because that is the new task being
            # tracked by the daemon.
            if (match($0, /PERF_RECORD_FORK\(([0-9]+):/, m)) {
                pid = m[1]
                if (!(pid in seen)) {
                    seen[pid] = 1
                    unique++
                }
            }
        }
        END { printf "%d %d\n", total+0, unique+0 }
    ' "$1" 2>/dev/null
}

# count_fork_events_in_window SCRIPT_FILE FROM_SECS TO_SECS
# Same as count_fork_events but the perf-script timestamp (seconds.ns
# since boot / ktime) must lie within [FROM_SECS, TO_SECS]. We pass
# ktime in seconds; the caller is responsible for converting from ISO
# wall-clock to ktime via the realtime_offset published in the .pmu
# header (see `header.realtime_offset_ns`). Because computing that
# offset on the shell side is brittle, callers typically use the
# per-NUMA ts range recorded during Phase A (from status snapshots)
# and look up their *ktime* equivalents here.
count_fork_events_in_window() {
    local script="$1"; local from="$2"; local to="$3"
    awk -v f="$from" -v t="$to" '
        /PERF_RECORD_FORK/ {
            # Timestamp token ends with ":" — perf-script default is
            # "<secs>.<frac>:" at field 4 (cpu present) or 3 (cpu absent).
            ts = 0
            for (i=3; i<=5; i++) {
                if ($i ~ /^[0-9]+\.[0-9]+:$/) {
                    sub(/:$/, "", $i); ts = $i + 0; break
                }
            }
            if (ts >= f && ts <= t) total++
        }
        END { printf "%d\n", total+0 }
    ' "$script" 2>/dev/null
}

# ---------------------------------------------------------------------------
# Preflight
# ---------------------------------------------------------------------------
log_step "Preflight"

[[ -f "$CONFIG_SRC" ]] \
    || { log_fail "controller CONFIG_SRC not found: $CONFIG_SRC"; exit 1; }

for tool in "$SYSTOP_BIN" awk sed grep date perl; do
    remote_capture "command -v '$tool' >/dev/null 2>&1 && echo ok || echo missing" \
        | grep -q ok \
        || { log_fail "remote tool not found: $tool"; exit 1; }
done
command -v "$PERF_BIN" >/dev/null 2>&1 \
    || { log_fail "controller perf not found: $PERF_BIN"; exit 1; }
remote_capture "[ -x '$UB_DIR/Run' ] && echo ok || echo missing" | grep -q ok \
    || { log_fail "UnixBench Run script not executable on remote: $UB_DIR/Run"; exit 1; }

remote_exec "mkdir -p '$REMOTE_WORK'"

# Derive a config with ring_buffer_total_mb=$RING_MB (idempotent: if the
# source already has that value the sed is a no-op). Use `#` as sed
# delimiter to avoid path collisions.
LOCAL_CFG="$REPORT_DIR/config-old.toml"
sed -E "s#^[[:space:]]*ring_buffer_total_mb[[:space:]]*=.*#ring_buffer_total_mb = $RING_MB#" \
    "$CONFIG_SRC" > "$LOCAL_CFG"
# Defensive: if the key was missing from the source altogether, append.
grep -q '^ring_buffer_total_mb' "$LOCAL_CFG" \
    || printf '\nring_buffer_total_mb = %d\n' "$RING_MB" >> "$LOCAL_CFG"
# Point output_dir at our isolated remote work dir so we don't collide
# with any long-running daemon's regular output. Same idempotent sed.
sed -Ei "s#^[[:space:]]*output_dir[[:space:]]*=.*#output_dir = \"$REMOTE_WORK\"#" \
    "$LOCAL_CFG"
grep -q '^output_dir' "$LOCAL_CFG" \
    || printf '\noutput_dir = "%s"\n' "$REMOTE_WORK" >> "$LOCAL_CFG"

REMOTE_CFG="$REMOTE_WORK/config-old.toml"
remote_put "$LOCAL_CFG" "$REMOTE_CFG"
log_info "pushed config → $REMOTE_CFG (ring_buffer_total_mb=$RING_MB, output_dir=$REMOTE_WORK)"

FAIL_COUNT=0
WARN_COUNT=0

cleanup() {
    # Kill every UnixBench session we might have launched via the
    # recorded pidfiles; resolve to session ids so we don't rely on
    # `pkill -f` (which would match our own ssh cmdline).
    remote_exec "'$SYSTOP_BIN' daemon stop >/dev/null 2>&1 || true; \
                 for pf in '$REMOTE_WORK'/ub-*.pid; do \
                     [ -f \"\$pf\" ] || continue; \
                     pid=\$(cat \"\$pf\" 2>/dev/null); \
                     [ -z \"\$pid\" ] && continue; \
                     sid=\$(ps -o sid= -p \"\$pid\" 2>/dev/null | tr -d '[:space:]'); \
                     [ -z \"\$sid\" ] && sid=\"\$pid\"; \
                     kill -TERM -- -\"\$sid\" 2>/dev/null || true; \
                 done" || true
}
trap cleanup EXIT INT TERM

# ---------------------------------------------------------------------------
# Start daemon
# ---------------------------------------------------------------------------
log_step "Starting daemon (--clean)"
ensure_daemon_stopped_remote "$SYSTOP_BIN"
DAEMON_PID=$(start_daemon_remote "$SYSTOP_BIN" "$REMOTE_CFG") \
    || { log_fail "daemon failed to start"; exit 1; }
log_info "daemon PID = $DAEMON_PID"

STATUS_INITIAL="$REPORT_DIR/status-initial.txt"
snapshot_status_remote "$SYSTOP_BIN" "$STATUS_INITIAL"

# ---------------------------------------------------------------------------
# Helpers for launching UnixBench asynchronously on the remote host.
# ---------------------------------------------------------------------------
# ub_launch_remote TAG TESTS COPIES
#   Starts `./Run -i $UB_ITER -c COPIES TESTS` under setsid, detached,
#   redirected to $REMOTE_WORK/ub-<TAG>.log, and records its pid in
#   $REMOTE_WORK/ub-<TAG>.pid. Echos the pid on stdout (best effort).
#
# Implementation detail: the recorded pid is the setsid leader, so the
# whole process group can be tracked by querying `ps -s $pid` — this
# avoids the classic `pgrep -f` pitfall where our own ssh cmdline
# contains the search pattern and matches itself.
ub_launch_remote() {
    local tag="$1"; local tests="$2"; local copies="$3"
    local log="$REMOTE_WORK/ub-${tag}.log"
    local pidf="$REMOTE_WORK/ub-${tag}.pid"
    if [[ -z "${HOST:-}" ]]; then
        # Local path — straight setsid + disown is enough, no ssh fd
        # semantics to worry about.
        ( cd "$UB_DIR" && \
          nohup setsid sh -c "echo \$\$ > \"$pidf\"; exec ./Run -i $UB_ITER -c $copies $tests" \
              >"$log" 2>&1 </dev/null & disown ) || true
    else
        # Remote path: use ssh directly (not remote_exec) and
        # explicitly redirect all three fds away from the ssh channel,
        # otherwise sshd will keep the channel open until the child
        # closes stdout/stderr — and a backgrounded `setsid sh &
        # disown` inherits the channel fds by default, which pins
        # the ssh connection open for the whole UnixBench run. `-f`
        # puts ssh into the background after auth so it returns to us
        # immediately.
        # shellcheck disable=SC2016,SC2086  # SC2086: SSH_OPTS word-splits
        ssh $SSH_OPTS -n -f "$HOST" "
            cd '$UB_DIR' &&
            nohup setsid sh -c 'echo \$\$ > \"$pidf\"; exec ./Run -i $UB_ITER -c $copies $tests' \
                >'$log' 2>&1 </dev/null &
            disown
        " </dev/null >/dev/null 2>&1 || true
    fi
    # Wait for the pidfile to appear (bounded) — setsid + exec takes
    # just a few ms, but a heavily loaded target box may need longer.
    local waited=0
    while (( waited < 10 )); do
        local pid
        pid=$(remote_capture "cat '$pidf' 2>/dev/null" | tr -d '[:space:]')
        if [[ "$pid" =~ ^[0-9]+$ ]]; then
            echo "$pid"
            return 0
        fi
        sleep 1
        waited=$(( waited + 1 ))
    done
    echo ""
    return 0
}

# ub_is_running TAG  →  prints "1" if any process in the UnixBench
# session we launched is still around, else "0".
#
# The pidfile holds the setsid leader pid. Anything in the same
# session (ps -s $sid) is a UnixBench descendant (Run driver, perl
# helpers, pgms binaries, their sub-benchmark children). This is
# robust against the `pgrep -f` / `pkill -f` self-match problem
# because we query by numeric session id, never by cmdline pattern.
ub_is_running() {
    local tag="$1"
    local pidf="$REMOTE_WORK/ub-${tag}.pid"
    remote_capture "
        pid=\$(cat '$pidf' 2>/dev/null | tr -d '[:space:]')
        [ -z \"\$pid\" ] && { echo 0; exit 0; }
        sid=\$(ps -o sid= -p \"\$pid\" 2>/dev/null | tr -d '[:space:]')
        [ -z \"\$sid\" ] && sid=\"\$pid\"
        n=\$(ps -o pid= -s \"\$sid\" 2>/dev/null | wc -l)
        if [ \"\$n\" -gt 0 ]; then echo 1; else echo 0; fi
    " | tr -d '[:space:]'
}

# ub_wait_remote TAG TIMEOUT_SECS  →  returns 0 if exited, 1 on timeout.
ub_wait_remote() {
    local tag="$1"; local timeout="$2"
    local waited=0
    while (( waited < timeout )); do
        if [[ "$(ub_is_running "$tag")" != "1" ]]; then
            return 0
        fi
        sleep 2
        waited=$(( waited + 2 ))
    done
    return 1
}

# ---------------------------------------------------------------------------
# Phase A — UnixBench fork baseline (spawn, ~30 s)
# ---------------------------------------------------------------------------
log_step "Phase A: UnixBench baseline — '$UB_PHASE_A_TESTS' -i $UB_ITER -c $UB_PHASE_A_COPIES"
PHASE_A_START_NS=$(remote_capture "date +%s%N")

UB_PID_A=$(ub_launch_remote "phaseA" "$UB_PHASE_A_TESTS" "$UB_PHASE_A_COPIES")
log_info "Phase A UnixBench pid = ${UB_PID_A:-?}"

# Cap Phase A so a very slow UnixBench iteration can't hang the script.
# `spawn -i 1 -c 2` on a 200-CPU box finishes in ~30-40 s; 180 s is safe.
if ! ub_wait_remote "phaseA" 180; then
    log_warn "Phase A UnixBench did not finish in 180s; killing its session"
    remote_exec "pid=\$(cat '$REMOTE_WORK/ub-phaseA.pid' 2>/dev/null); \
                 sid=\$(ps -o sid= -p \"\$pid\" 2>/dev/null | tr -d '[:space:]'); \
                 [ -n \"\$sid\" ] && kill -TERM -- -\"\$sid\" 2>/dev/null || true" || true
fi
PHASE_A_END_NS=$(remote_capture "date +%s%N")
log_info "Phase A wall-clock: [$PHASE_A_START_NS, $PHASE_A_END_NS] ns"

STATUS_AFTER_A="$REPORT_DIR/status-after-forkstorm.txt"
sleep "$WAIT_AFTER_PHASE_A_SECS"
snapshot_status_remote "$SYSTOP_BIN" "$STATUS_AFTER_A"

# Sanity: daemon counted a meaningful number of FORK events from Phase A.
FORK_COUNT_AFTER_A=$(awk '/process events:/ {
    if (match($0, /fork=([0-9]+)/, m)) { print m[1]; exit }
}' "$STATUS_AFTER_A" 2>/dev/null)
FORK_COUNT_AFTER_A=${FORK_COUNT_AFTER_A:-0}
log_info "fork events recorded after Phase A: $FORK_COUNT_AFTER_A"
assert_gt_int "$FORK_COUNT_AFTER_A" 100 "Phase A: fork event count"

# ---------------------------------------------------------------------------
# Phase B — sample burn: UnixBench fork-heavy subset, wait for ring wrap
# ---------------------------------------------------------------------------
log_step "Phase B: UnixBench sample burn — '$UB_PHASE_B_TESTS' (wait for wrap ≤ ${WRAP_WAIT_MAX}s)"
PHASE_B_START_NS=$(remote_capture "date +%s%N")

# Phase B uses -c nproc so every CPU has at least one busy fork/exec
# worker; that maximises sample rate into every NUMA ring.
UB_COPIES_B=$(remote_capture "nproc" | tr -d '[:space:]')
UB_COPIES_B=${UB_COPIES_B:-1}
UB_PID_B=$(ub_launch_remote "phaseB" "$UB_PHASE_B_TESTS" "$UB_COPIES_B")
log_info "Phase B UnixBench pid = ${UB_PID_B:-?}  copies=$UB_COPIES_B"

WRAPPED=0
ELAPSED_B=0
PHASE_B_STATUS="$REPORT_DIR/status-phase-b.txt"
while (( ELAPSED_B < WRAP_WAIT_MAX )); do
    sleep "$WRAP_POLL_INTERVAL"
    ELAPSED_B=$(( ELAPSED_B + WRAP_POLL_INTERVAL ))
    snapshot_status_remote "$SYSTOP_BIN" "$PHASE_B_STATUS"
    FILL=$(parse_numa_max_fill_pct "$PHASE_B_STATUS")
    WRAPPED=$(parse_any_numa_wrapped "$PHASE_B_STATUS")
    UB_RUNNING=$(ub_is_running "phaseB")
    log_info "  +${ELAPSED_B}s: max fill=${FILL}%  wrapped=$WRAPPED  ub_running=$UB_RUNNING"
    if [[ "$WRAPPED" == "1" ]]; then
        break
    fi
    # Secondary fallback: in extreme cases the wrapped flag comes a
    # poll-tick late (per_numa_samples vs slots_per_ring race). Treat
    # fill_pct ≥ 99% the same way and break out.
    FILL_INT=$(awk -v f="$FILL" 'BEGIN { printf "%d", f+0 }')
    if (( FILL_INT >= 99 )); then
        log_info "  max fill ${FILL}% ≥ 99% — treating as wrapped"
        WRAPPED=1
        break
    fi
    # If UnixBench finished before we wrapped we need more load to keep
    # samples flowing — restart a lighter fork-heavy subset.
    if [[ "$UB_RUNNING" != "1" ]]; then
        log_info "  UnixBench exited before wrap — restarting with '$UB_PHASE_C_TESTS'"
        UB_PID_B=$(ub_launch_remote "phaseB-refill" "$UB_PHASE_C_TESTS" "$UB_COPIES_B")
    fi
done
PHASE_B_END_NS=$(remote_capture "date +%s%N")

if [[ "$WRAPPED" == "1" ]]; then
    log_pass "Phase B: ring wrapped within ${ELAPSED_B}s"
else
    log_fail "Phase B: ring did NOT wrap within ${WRAP_WAIT_MAX}s (max fill=${FILL}%)"
    FAIL_COUNT=$(( FAIL_COUNT + 1 ))
fi

# Capture the post-wrap baseline for Phase C comparison.
STATUS_WRAP="$REPORT_DIR/status-at-wrap.txt"
cp "$PHASE_B_STATUS" "$STATUS_WRAP"
WRAP_WINDOW_FROM=$(parse_time_window_iso "$STATUS_WRAP" | awk '{print $1" "$2}')
WRAP_WINDOW_TO=$(parse_time_window_iso "$STATUS_WRAP" | awk '{print $3" "$4}')
log_info "wrap-moment time window: [$WRAP_WINDOW_FROM → $WRAP_WINDOW_TO]"

# Per-NUMA range MIN at the wrap moment — baseline for monotonic-advance
# assertion below. NUMA count is whatever the daemon reported; we scan
# 0..7 defensively and record only the ones with parseable timestamps.
declare -A WRAP_MIN_BY_NUMA
for n in 0 1 2 3 4 5 6 7; do
    iso=$(parse_numa_range_min_iso "$STATUS_WRAP" "$n")
    if [[ -n "$iso" ]]; then
        WRAP_MIN_BY_NUMA[$n]="$iso"
        log_info "  NUMA $n wrap-moment range MIN: $iso"
    fi
done

# ---------------------------------------------------------------------------
# Phase C — aging: keep sampling, verify range MIN advances
# ---------------------------------------------------------------------------
log_step "Phase C: aging (${AGING_SECS}s, poll every ${AGING_POLL_INTERVAL}s)"

# Snapshot schedule: AGING_SECS / AGING_POLL_INTERVAL samples. At each
# poll we also check the UnixBench driver; if it exited we respawn a
# light fork-heavy subset so samples keep flowing into the ring.
declare -a AGING_SNAPSHOTS
SLICE_IDX=0
ELAPSED_C=0
C_REFILL_IDX=0
while (( ELAPSED_C < AGING_SECS )); do
    sleep "$AGING_POLL_INTERVAL"
    ELAPSED_C=$(( ELAPSED_C + AGING_POLL_INTERVAL ))
    SNAP="$REPORT_DIR/status-aging-$(printf '%02d' "$SLICE_IDX").txt"
    snapshot_status_remote "$SYSTOP_BIN" "$SNAP"
    AGING_SNAPSHOTS+=("$SNAP")
    FILL=$(parse_numa_max_fill_pct "$SNAP")
    # Keep the load alive: anything still running from Phase B counts;
    # otherwise spin up another short UnixBench to bridge the gap.
    UB_RUNNING_B=$(ub_is_running "phaseB")
    UB_RUNNING_B_RF=$(ub_is_running "phaseB-refill")
    UB_RUNNING_C=$(ub_is_running "phaseC-$C_REFILL_IDX")
    if [[ "$UB_RUNNING_B" != "1" && "$UB_RUNNING_B_RF" != "1" && "$UB_RUNNING_C" != "1" ]]; then
        C_REFILL_IDX=$(( C_REFILL_IDX + 1 ))
        log_info "  UnixBench idle — launching refill '$UB_PHASE_C_TESTS' tag=phaseC-$C_REFILL_IDX"
        ub_launch_remote "phaseC-$C_REFILL_IDX" "$UB_PHASE_C_TESTS" "$UB_COPIES_B" >/dev/null
    fi
    log_info "  +${ELAPSED_C}s: max fill=${FILL}% → $(basename "$SNAP")"
    SLICE_IDX=$(( SLICE_IDX + 1 ))
done

# Assertion: for each NUMA we recorded at wrap-moment, its range MIN in
# the LAST aging snapshot must be strictly later (newer) than the
# wrap-moment MIN. Equal timestamps count as FAIL because the ring is
# still capped at 1 MB and we just ran ${AGING_SECS}s of CPU burn — any
# non-advance means the old samples weren't recycled.
LAST_AGING="${AGING_SNAPSHOTS[-1]}"
ADVANCED_COUNT=0
STALL_COUNT=0
MISSING_COUNT=0
for n in "${!WRAP_MIN_BY_NUMA[@]}"; do
    wrap_iso="${WRAP_MIN_BY_NUMA[$n]}"
    last_iso=$(parse_numa_range_min_iso "$LAST_AGING" "$n")
    if [[ -z "$last_iso" ]]; then
        log_warn "NUMA $n: last aging snapshot has no range MIN"
        WARN_COUNT=$(( WARN_COUNT + 1 ))
        MISSING_COUNT=$(( MISSING_COUNT + 1 ))
        continue
    fi
    wrap_s=$(iso_to_epoch "$wrap_iso")
    last_s=$(iso_to_epoch "$last_iso")
    if (( last_s > wrap_s )); then
        delta=$(( last_s - wrap_s ))
        log_pass "NUMA $n: range MIN advanced ${delta}s ($wrap_iso → $last_iso)"
        ADVANCED_COUNT=$(( ADVANCED_COUNT + 1 ))
    else
        log_fail "NUMA $n: range MIN did NOT advance ($wrap_iso → $last_iso)"
        FAIL_COUNT=$(( FAIL_COUNT + 1 ))
        STALL_COUNT=$(( STALL_COUNT + 1 ))
    fi
done
if (( ADVANCED_COUNT == 0 && STALL_COUNT == 0 )); then
    log_warn "Phase C: no NUMA had a wrap-moment MIN to compare against"
    WARN_COUNT=$(( WARN_COUNT + 1 ))
fi

# ---------------------------------------------------------------------------
# Phase D — stop, convert, verify FORK events from Phase A were evicted
# ---------------------------------------------------------------------------
log_step "Phase D: stop daemon, convert, inspect task events"

STATUS_FINAL="$REPORT_DIR/status-final.txt"
snapshot_status_remote "$SYSTOP_BIN" "$STATUS_FINAL"
remote_exec "'$SYSTOP_BIN' daemon stop >/dev/null 2>&1 || true"
sleep 2
# Kill any remaining UnixBench session; use the recorded pidfiles so
# we look up session ids by pid rather than pattern-matching cmdlines.
remote_exec "for pf in '$REMOTE_WORK'/ub-*.pid; do \
                 [ -f \"\$pf\" ] || continue; \
                 pid=\$(cat \"\$pf\" 2>/dev/null); \
                 [ -z \"\$pid\" ] && continue; \
                 sid=\$(ps -o sid= -p \"\$pid\" 2>/dev/null | tr -d '[:space:]'); \
                 [ -z \"\$sid\" ] && sid=\"\$pid\"; \
                 kill -TERM -- -\"\$sid\" 2>/dev/null || true; \
             done; true" || true

FINAL_DROPPED=$(parse_dropped_local "$STATUS_FINAL"); FINAL_DROPPED=${FINAL_DROPPED:-0}
FINAL_SAMPLES=$(parse_samples_total_local "$STATUS_FINAL"); FINAL_SAMPLES=${FINAL_SAMPLES:-0}
log_info "final: samples=$FINAL_SAMPLES dropped=$FINAL_DROPPED"
assert_eq "$FINAL_DROPPED" "0" "final dropped"
assert_gt_int "$FINAL_SAMPLES" 0 "final samples"

REMOTE_PERF="$REMOTE_WORK/old.perf.data"
remote_exec "'$SYSTOP_BIN' pmu convert -c '$REMOTE_CFG' --output '$REMOTE_PERF'" \
    || { log_fail "pmu convert failed"; exit 1; }

LOCAL_PERF="$REPORT_DIR/old.perf.data"
REMOTE_PERF_SIZE=$(remote_capture "stat -c %s '$REMOTE_PERF' 2>/dev/null" | tr -d '[:space:]')
REMOTE_PERF_SIZE=${REMOTE_PERF_SIZE:-0}
log_info "fetching perf.data ($(( REMOTE_PERF_SIZE / 1024 / 1024 )) MB) from remote — may take a while..."
remote_fetch "$REMOTE_PERF" "$LOCAL_PERF"
log_info "perf.data fetched → $LOCAL_PERF ($(stat -c '%s' "$LOCAL_PERF") bytes)"

# Fetch every UnixBench driver log we generated so the report dir is
# self-contained (ignore missing ones — not every phase always runs).
for tag in phaseA phaseB phaseB-refill phaseC-1 phaseC-2 phaseC-3 phaseC-4; do
    remote_fetch "$REMOTE_WORK/ub-${tag}.log" "$REPORT_DIR/ub-${tag}.log" 2>/dev/null || true
done

SCRIPT_TXT="$REPORT_DIR/old.script.txt"
if ! "$PERF_BIN" script --show-task-events --show-mmap-events \
        -i "$LOCAL_PERF" > "$SCRIPT_TXT" 2>/dev/null; then
    log_fail "perf script --show-task-events exit $?"
    FAIL_COUNT=$(( FAIL_COUNT + 1 ))
fi

# Total FORK records emitted after convert.
read -r FORK_TOTAL FORK_UNIQUE <<< "$(count_fork_events "$SCRIPT_TXT")"
log_info "perf.data FORK records: total=$FORK_TOTAL unique_pids=$FORK_UNIQUE"

# Compare to Phase A's fork count. The Phase A UnixBench spawn test
# produced FORK_COUNT_AFTER_A events; after the ring wraps those
# samples should be reclaimed and their task events recycled.
# Interpretation is tricky because Phase B/C *also* produce new FORKs
# (UnixBench fork-heavy subset keeps forking), so the post-convert
# number is
#
#     FORK_TOTAL ≈ (recycled_residue_from_A) + (Phase B/C forks)
#
# We use a two-tier budget, both expressed as a ratio of Phase A's fork
# count (which sets the order of magnitude for the whole test):
#
#   * WARN if FORK_TOTAL > FORK_RECYCLE_WARN_RATIO % of Phase A
#     → recycling happened but appears sluggish
#   * FAIL if FORK_TOTAL > FORK_RECYCLE_FAIL_RATIO % of Phase A
#     → recycling effectively not working
FORK_RECYCLE_WARN_RATIO=50     # percent — below this is healthy
FORK_RECYCLE_FAIL_RATIO=150    # percent — above this is broken
if (( FORK_COUNT_AFTER_A > 0 )); then
    warn_ceil=$(( FORK_COUNT_AFTER_A * FORK_RECYCLE_WARN_RATIO / 100 ))
    fail_ceil=$(( FORK_COUNT_AFTER_A * FORK_RECYCLE_FAIL_RATIO / 100 ))
    if (( FORK_TOTAL <= warn_ceil )); then
        log_pass "FORK recycling: post-convert $FORK_TOTAL ≤ ${warn_ceil} (${FORK_RECYCLE_WARN_RATIO}% of Phase A $FORK_COUNT_AFTER_A) — healthy"
    elif (( FORK_TOTAL <= fail_ceil )); then
        log_warn "FORK recycling: post-convert $FORK_TOTAL is ${warn_ceil}..${fail_ceil} (${FORK_RECYCLE_WARN_RATIO}-${FORK_RECYCLE_FAIL_RATIO}% of Phase A) — sluggish; inspect dict eviction counters"
        WARN_COUNT=$(( WARN_COUNT + 1 ))
    else
        log_fail "FORK recycling: post-convert $FORK_TOTAL > ${fail_ceil} (${FORK_RECYCLE_FAIL_RATIO}% of Phase A $FORK_COUNT_AFTER_A) — recycling broken"
        FAIL_COUNT=$(( FAIL_COUNT + 1 ))
    fi
else
    log_warn "Phase A fork count was 0 — skipping recycling ratio check"
    WARN_COUNT=$(( WARN_COUNT + 1 ))
fi

# ---------------------------------------------------------------------------
# Summary
# ---------------------------------------------------------------------------
SUMMARY="$REPORT_DIR/summary.md"
{
    echo "# systop daemon longevity / ring-buffer recycling validation"
    echo
    echo "- Date: $(date -Iseconds)"
    echo "- Host: ${HOST:-local}"
    echo "- Config: $REMOTE_CFG (ring_buffer_total_mb=$RING_MB)"
    echo "- systop: $SYSTOP_BIN"
    echo "- UnixBench: $UB_DIR  -i $UB_ITER"
    echo "  - Phase A tests: \`$UB_PHASE_A_TESTS\` (copies=$UB_PHASE_A_COPIES)"
    echo "  - Phase B tests: \`$UB_PHASE_B_TESTS\` (copies=nproc)"
    echo "  - Phase C refill: \`$UB_PHASE_C_TESTS\` (copies=nproc)"
    echo
    echo "## Phase timings"
    echo
    echo "| phase | duration (s) | outcome |"
    echo "|---|---:|---|"
    phase_a_secs=$(( (PHASE_A_END_NS - PHASE_A_START_NS) / 1000000000 ))
    echo "| A UnixBench baseline | $phase_a_secs | fork=$FORK_COUNT_AFTER_A |"
    echo "| B wait for wrap | $ELAPSED_B | wrapped=$WRAPPED |"
    echo "| C aging | $AGING_SECS | advanced=$ADVANCED_COUNT stall=$STALL_COUNT missing=$MISSING_COUNT |"
    echo "| D convert | — | final_samples=$FINAL_SAMPLES final_dropped=$FINAL_DROPPED |"
    echo
    echo "## FORK recycling"
    echo
    echo "| metric | value |"
    echo "|---|---:|"
    echo "| Phase A recorded fork events | $FORK_COUNT_AFTER_A |"
    echo "| perf.data FORK records (post-convert) | $FORK_TOTAL |"
    echo "| unique pids in FORK records | $FORK_UNIQUE |"
    echo "| WARN ceiling (${FORK_RECYCLE_WARN_RATIO}% of Phase A) | $(( FORK_COUNT_AFTER_A * FORK_RECYCLE_WARN_RATIO / 100 )) |"
    echo "| FAIL ceiling (${FORK_RECYCLE_FAIL_RATIO}% of Phase A) | $(( FORK_COUNT_AFTER_A * FORK_RECYCLE_FAIL_RATIO / 100 )) |"
    echo
    echo "## Verdict"
    echo
    echo "- FAIL: $FAIL_COUNT"
    echo "- WARN: $WARN_COUNT"
    echo
    echo "## Artifacts"
    echo
    for f in config-old.toml status-initial.txt status-after-forkstorm.txt \
             status-phase-b.txt status-at-wrap.txt status-final.txt \
             old.perf.data old.script.txt ; do
        [[ -e "$REPORT_DIR/$f" ]] && echo "- \`$f\`"
    done
    for f in "${AGING_SNAPSHOTS[@]}"; do
        echo "- \`$(basename "$f")\`"
    done
    for f in "$REPORT_DIR"/ub-*.log; do
        [[ -e "$f" ]] && echo "- \`$(basename "$f")\`"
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
