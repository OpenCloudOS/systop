# common.sh — shared helpers for systop daemon perf-stress scripts
#
# Source this file from sample_stress.sh / task_event_stress.sh.
# Defines: colours, logging, daemon-status parsing, RSS/%CPU sampling,
# and SLA assertion logic.
#
# Design choices:
# - Pure bash + awk/grep. No Python / jq dependency.
# - Every parse function reads from /tmp/<PREFIX>-status.txt so the
#   caller controls when a snapshot is taken.
# - All numeric parses default to 0 on absence (grep -c / awk empty),
#   so a young or idle daemon never explodes the caller's arithmetic.

# ---------------------------------------------------------------------------
# Colours (respect NO_COLOR + non-TTY)
# ---------------------------------------------------------------------------
if [[ -t 1 && -z "${NO_COLOR:-}" ]]; then
    RED='\033[0;31m'
    GREEN='\033[0;32m'
    YELLOW='\033[0;33m'
    CYAN='\033[0;36m'
    BOLD='\033[1m'
    NC='\033[0m'
else
    RED='' GREEN='' YELLOW='' CYAN='' BOLD='' NC=''
fi

log_info()  { printf "${CYAN}[INFO]${NC}  %s\n" "$*"; }
log_pass()  { printf "${GREEN}[PASS]${NC}  %s\n" "$*"; }
log_warn()  { printf "${YELLOW}[WARN]${NC}  %s\n" "$*"; }
log_fail()  { printf "${RED}[FAIL]${NC}  %s\n" "$*"; }
log_step()  { printf "\n${BOLD}==> %s${NC}\n" "$*"; }

# ---------------------------------------------------------------------------
# SLA constants (consistent with doc/zh/daemon/pmu.md target)
# ---------------------------------------------------------------------------
SLA_SLICE_NS=10000                       # 10 µs  — per-thread single-run budget
SLA_CPU_PERCENT_DEFAULT=50               # 50 %   — aggregate CPU
SLA_RSS_MB_DEFAULT=2048                  # 2 GiB  — memory ceiling

# ---------------------------------------------------------------------------
# Status snapshot / parsing
# ---------------------------------------------------------------------------
# Write `systop daemon status` (colour-stripped) to $1. Always creates
# the file even if the daemon is not running, so callers can grep
# without -e.
snapshot_status() {
    local out="$1"
    local systop_bin="${2:-systop}"
    "$systop_bin" daemon status 2>&1 | sed 's/\x1b\[[0-9;]*m//g' > "$out" || true
}

# Extract the first integer (ns) inside `(avg <N>ns/slice)` for a
# named line; echo "0" if the line is missing or the daemon has not
# yet recorded any slice.
#
#   $1 : status file
#   $2 : thread key — one of "ring", "task writer", "dict writer"
parse_avg_slice_ns() {
    local file="$1"
    local key="$2"
    local v
    # The SLA value lives on a separate line under the section header.
    v=$(awk -v key="$key" '
        /^[[:space:]]*(ring|task writer|dict writer):[[:space:]]*$/ {
            hdr = $0; sub(/^[[:space:]]*/, "", hdr); sub(/:[[:space:]]*$/, "", hdr)
            section = hdr; next
        }
        section == key && /SLA:/ {
            s = $0; sub(/^.*avg[[:space:]]+/, "", s); sub(/ns\/slice.*$/, "", s)
            if (s ~ /^[0-9]+$/) { print s; exit }
        }
    ' "$file" 2>/dev/null | head -n1)
    echo "${v:-0}"
}

# Dropped counter from the PMU correctness line.
parse_dropped() {
    local v
    v=$(awk -F'dropped=' '/correctness:/ { split($2, a, /[^0-9]/); print a[1]; exit }' \
        "$1" 2>/dev/null)
    echo "${v:-0}"
}

# Task-event lost count from the PMU correctness line.
parse_task_lost() {
    local v
    v=$(awk -F'task_events_lost=' '/correctness:/ { split($2, a, /[^0-9]/); print a[1]; exit }' \
        "$1" 2>/dev/null)
    echo "${v:-0}"
}

# Total samples. Prefer the cumulative `total samples:` line; fall back to
# the ring throughput line for older status layouts.
parse_samples_total() {
    local v
    v=$(awk '/^[[:space:]]*total samples:/ { print $3; exit }' "$1" 2>/dev/null)
    if [[ -z "$v" ]]; then
        v=$(awk '/^[[:space:]]*throughput:[[:space:]]+[0-9]+[[:space:]]+samples/ { print $2; exit }' \
            "$1" 2>/dev/null)
    fi
    if [[ -z "$v" ]]; then
        v=$(awk '/^[[:space:]]*ring[[:space:]]+[0-9]+[[:space:]]+samples/ { print $2; exit }' \
            "$1" 2>/dev/null)
    fi
    echo "${v:-0}"
}

parse_samples_per_sec() {
    local v
    v=$(awk '/samples[[:space:]]+\([0-9]+\/s\)/ {
        s = $0; sub(/^.*\(/, "", s); sub(/\/s\).*$/, "", s); print s; exit
    }' "$1" 2>/dev/null)
    echo "${v:-0}"
}

parse_fork_count() {
    local v
    v=$(awk -F'fork=' '/^[[:space:]]*events:/ { split($2, a, /[^0-9]/); print a[1]; exit }' \
        "$1" 2>/dev/null)
    echo "${v:-0}"
}

parse_rss_mb() {
    local v
    v=$(awk '/^[[:space:]]+Memory\(RSS\):/ {
        for (i=1;i<=NF;i++) if ($i ~ /^[0-9]+(\.[0-9]+)?$/) { print $i; exit }
    }' "$1" 2>/dev/null | head -n1)
    echo "${v:-0}"
}

# ---------------------------------------------------------------------------
# Live process sampling (daemon's own CPU / memory via /proc/<pid>)
# ---------------------------------------------------------------------------

# Aggregate %CPU of pid $1 (across ALL its threads) sampled over $2 s,
# reported relative to one core (i.e. a fully-busy 8-thread daemon
# reports 800). Uses `/proc/<pid>/stat` field 14+15+16+17 — the kernel
# already sums utime/stime/cutime/cstime across ALL tasks in the
# thread group for the main-thread stat entry (field 14/15 include
# children only; but for a thread-group leader, glibc-level ps/top
# treats field 14/15 as process-wide). To be safe we re-read from
# each /proc/<pid>/task/<tid>/stat and sum.
sample_cpu_percent() {
    local pid="$1"
    local secs="${2:-5}"
    if [[ ! -d "/proc/$pid" ]]; then
        sleep "$secs"
        echo 0; return
    fi
    # Snapshot t0: sum utime+stime across every thread of the pid.
    # Guard every file read with `|| true` because short-lived threads
    # may disappear between glob expansion and the read — with
    # `set -euo pipefail` in the caller this would otherwise abort
    # the whole stress monitor loop (observed as "stress finished"
    # appearing right after the first snapshot).
    local tid_total_0=0
    local tid_total_1=0
    local t u s
    for t in /proc/"$pid"/task/*/stat; do
        [[ -r "$t" ]] || continue
        u=0; s=0
        read -r u s < <(sed 's/([^)]*)/_/' "$t" 2>/dev/null | awk '{print $14, $15}') || true
        tid_total_0=$(( tid_total_0 + ${u:-0} + ${s:-0} ))
    done
    local j0
    j0=$(awk '/^cpu / {t=0; for (i=2;i<=NF;i++) t+=$i; print t}' /proc/stat) || j0=0
    sleep "$secs"
    if [[ ! -d "/proc/$pid" ]]; then echo 0; return; fi
    for t in /proc/"$pid"/task/*/stat; do
        [[ -r "$t" ]] || continue
        u=0; s=0
        read -r u s < <(sed 's/([^)]*)/_/' "$t" 2>/dev/null | awk '{print $14, $15}') || true
        tid_total_1=$(( tid_total_1 + ${u:-0} + ${s:-0} ))
    done
    local j1
    j1=$(awk '/^cpu / {t=0; for (i=2;i<=NF;i++) t+=$i; print t}' /proc/stat) || j1=0
    local np; np=$(nproc)
    awk -v du="$(( tid_total_1 - tid_total_0 ))" -v dj="$(( j1 - j0 ))" -v np="$np" \
        'BEGIN { if (dj > 0) printf "%.1f\n", du * 100.0 * np / dj; else print "0" }'
}

# Instant RSS (MB) from /proc/<pid>/status.  Complements
# `parse_rss_mb` which reads from daemon status (may lag by up to
# the status flush interval, ~1 s).
sample_rss_mb_live() {
    local pid="$1"
    if [[ ! -r "/proc/$pid/status" ]]; then echo 0; return; fi
    awk '/^VmRSS:/ { printf "%.1f\n", $2 / 1024 }' "/proc/$pid/status"
}

# ---------------------------------------------------------------------------
# SLA assertions
# ---------------------------------------------------------------------------

# Returns 0 if the thread's avg slice is within budget; non-zero otherwise.
# Prints a PASS/WARN/FAIL line with the ratio.
#
#   $1 : label ("ring" / "task writer" / "dict writer")
#   $2 : avg_ns (parsed from status)
#   $3 : budget_ns (default SLA_SLICE_NS)
check_slice_sla() {
    local label="$1"
    local avg="$2"
    local budget="${3:-$SLA_SLICE_NS}"
    local rc=0
    if [[ -z "$avg" || "$avg" == "0" ]]; then
        log_warn "$label: avg slice not reported yet (0 ns) — skipping SLA check"
        return 0
    fi
    local ratio
    ratio=$(awk -v a="$avg" -v b="$budget" 'BEGIN { printf "%.2f", a/b }')
    if (( avg <= budget )); then
        log_pass "$label avg slice ${avg}ns ≤ budget ${budget}ns (×${ratio})"
    elif awk -v r="$ratio" 'BEGIN { exit !(r <= 2.0) }'; then
        log_warn "$label avg slice ${avg}ns > budget ${budget}ns but ≤ 2× (×${ratio})"
        rc=2
    else
        log_fail "$label avg slice ${avg}ns > 2× budget (×${ratio})"
        rc=1
    fi
    return $rc
}

check_resource() {
    local label="$1"
    local value="$2"
    local budget="$3"
    # awk-based compare so we can handle floats safely.
    if awk -v v="$value" -v b="$budget" 'BEGIN { exit !(v+0 <= b+0) }'; then
        log_pass "$label ${value} ≤ budget ${budget}"
        return 0
    else
        log_fail "$label ${value} > budget ${budget}"
        return 1
    fi
}

# ---------------------------------------------------------------------------
# daemon lifecycle helpers
# ---------------------------------------------------------------------------

ensure_daemon_stopped() {
    local systop_bin="${1:-systop}"
    "$systop_bin" daemon stop >/dev/null 2>&1 || true
    sleep 2
    # Safety net: if the stop command fails for any reason, kill leftover
    # processes so the next --clean start does not see stale state.
    pgrep -xf "$(basename "$systop_bin") daemon" >/dev/null 2>&1 \
        && pkill -x "$(basename "$systop_bin")" || true
    sleep 1
}

daemon_pid() {
    local systop_bin="${1:-systop}"
    "$systop_bin" daemon status 2>&1 \
        | sed 's/\x1b\[[0-9;]*m//g' \
        | awk '/^systop daemon is running/ {
              if (match($0, /PID[[:space:]]+([0-9]+)/, m)) print m[1]
          }' \
        | head -n1
}

start_daemon() {
    local systop_bin="${1:-systop}"
    local config="${2:-config.toml}"
    local extra="${3:-}"
    # Redirect daemon start stdout/stderr to /dev/null so this function's
    # stdout is the PID alone — callers do `PID=$(start_daemon ...)` and
    # any stray log line would poison the capture.
    # shellcheck disable=SC2086
    "$systop_bin" daemon start -c "$config" --clean $extra >/dev/null 2>&1 \
        || { log_fail "daemon start failed" >&2; return 1; }
    sleep 5
    local pid
    pid=$(daemon_pid "$systop_bin")
    if [[ -z "$pid" ]]; then
        log_fail "daemon started but PID not reported" >&2
        return 1
    fi
    # Verify the PID is a pure integer. If daemon_pid's pipeline returned
    # anything else (e.g. because the colour-strip failed), the callers'
    # /proc/<pid>/... lookups would silently fail.
    if ! [[ "$pid" =~ ^[0-9]+$ ]]; then
        log_fail "start_daemon: non-numeric PID '$pid' — command substitution likely polluted" >&2
        return 1
    fi
    echo "$pid"
}
