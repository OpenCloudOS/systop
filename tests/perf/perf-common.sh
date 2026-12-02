#!/usr/bin/env bash

if [[ -n "${SYSTOP_PERF_COMMON_LOADED:-}" ]]; then
    return 0
fi
SYSTOP_PERF_COMMON_LOADED=1

PERF_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "$PERF_DIR/../.." && pwd)"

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

log_info() { printf "${CYAN}[INFO]${NC}  %s\n" "$*"; }
log_pass() { printf "${GREEN}[PASS]${NC}  %s\n" "$*"; }
log_warn() { printf "${YELLOW}[WARN]${NC}  %s\n" "$*" >&2; }
log_fail() { printf "${RED}[FAIL]${NC}  %s\n" "$*" >&2; }
log_step() { printf "\n${BOLD}==> %s${NC}\n" "$*"; }
fail() { log_fail "$*"; exit 1; }

SYSTOP_BIN="${SYSTOP_BIN:-$REPO_ROOT/target/release/systop}"
[[ -x "$SYSTOP_BIN" ]] || SYSTOP_BIN="${SYSTOP_BIN_FALLBACK:-systop}"
SYSTOP_CONFIG="${SYSTOP_CONFIG:-$REPO_ROOT/config.toml}"
RESULT_ROOT="${RESULT_ROOT:-$PERF_DIR/results}"
RUNS="${RUNS:-1}"
JOBS="${JOBS:-$(nproc 2>/dev/null || echo 1)}"
DURATION="${DURATION:-60}"
STRESS_NG_ARGS="${STRESS_NG_ARGS:---cpu 0 --timeout ${DURATION}s --metrics-brief}"
UB_DIR="${UB_DIR:-}"
CPU_BUDGET="${CPU_BUDGET:-50}"
RSS_BUDGET_MB="${RSS_BUDGET_MB:-2048}"
PERF_PERIOD="${PERF_PERIOD:-10000000}"
PMU_INPUT="${PMU_INPUT:-}"
FROM="${FROM:-}"
TO="${TO:-}"
CPU_FILTER="${CPU_FILTER:-}"
NUMA_FILTER="${NUMA_FILTER:-}"
KEEP_DAEMON="${KEEP_DAEMON:-0}"
AUTO_INSTALL="${AUTO_INSTALL:-1}"
ASSUME_YES="${ASSUME_YES:-0}"
RESULT_DIR="${RESULT_DIR:-}"
SUMMARY_TSV=""
ENV_FILE=""
STARTED_PIDS=()
STARTED_DAEMON=0
FAILED_COUNT=0
SKIPPED_COUNT=0
UNPARSED_COUNT=0

is_int() { [[ "${1:-}" =~ ^[0-9]+$ ]]; }
have_cmd() { command -v "$1" >/dev/null 2>&1; }

usage_common_options() {
    cat <<EOF
Common options:
  --systop PATH        systop binary (default: $SYSTOP_BIN)
  --config PATH        daemon config.toml (default: $SYSTOP_CONFIG)
  --result-dir DIR     result directory (default: tests/perf/results/<test>-<time>)
  --runs N             repeat count (default: $RUNS)
  --jobs N             benchmark concurrency (default: $JOBS)
  --duration SEC       stress-ng duration (default: $DURATION)
  --stress-ng-args S   stress-ng arguments (default: $STRESS_NG_ARGS)
  --unixbench-dir DIR  UnixBench directory containing ./Run
  --pmu-input FILE     .pmu input file for convert/ps tests
  --from TIME          PMU window start, e.g. "2026-01-01 10:00:00"
  --to TIME            PMU window end, e.g. "2026-01-01 10:01:00"
  --cpus LIST          CPU filter for PMU tools
  --numa LIST          NUMA node filter for PMU tools
  --no-install         do not auto-install missing OS dependencies
  --yes                non-interactive package installation when supported
  --keep-daemon        keep systop daemon running after daemon scenarios
  -h, --help           show help
EOF
}

require_arg_value() {
    local option="$1" value="${2:-}"
    [[ -n "$value" && "$value" != --* ]] || fail "$option requires a value"
}

parse_common_arg() {
    case "${1:-}" in
        --systop) require_arg_value "$1" "${2:-}"; SYSTOP_BIN="$2"; return 2 ;;
        --config) require_arg_value "$1" "${2:-}"; SYSTOP_CONFIG="$2"; return 2 ;;
        --result-dir|-o) require_arg_value "$1" "${2:-}"; RESULT_DIR="$2"; return 2 ;;
        --runs|-r) require_arg_value "$1" "${2:-}"; RUNS="$2"; return 2 ;;
        --jobs|-j) require_arg_value "$1" "${2:-}"; JOBS="$2"; return 2 ;;
        --duration|-d) require_arg_value "$1" "${2:-}"; DURATION="$2"; STRESS_NG_ARGS="--cpu 0 --timeout ${DURATION}s --metrics-brief"; return 2 ;;
        --stress-ng-args) require_arg_value "$1" "${2:-}"; STRESS_NG_ARGS="$2"; return 2 ;;
        --unixbench-dir|-u) require_arg_value "$1" "${2:-}"; UB_DIR="$2"; return 2 ;;
        --pmu-input|-i) require_arg_value "$1" "${2:-}"; PMU_INPUT="$2"; return 2 ;;
        --from) require_arg_value "$1" "${2:-}"; FROM="$2"; return 2 ;;
        --to) require_arg_value "$1" "${2:-}"; TO="$2"; return 2 ;;
        --cpus) require_arg_value "$1" "${2:-}"; CPU_FILTER="$2"; return 2 ;;
        --numa) require_arg_value "$1" "${2:-}"; NUMA_FILTER="$2"; return 2 ;;
        --no-install) AUTO_INSTALL=0; return 1 ;;
        --yes|-y) ASSUME_YES=1; return 1 ;;
        --keep-daemon) KEEP_DAEMON=1; return 1 ;;
        -h|--help) return 64 ;;
        *) return 0 ;;
    esac
}

validate_csv_list() {
    local name="$1" value="$2" allowed="$3" item
    IFS=',' read -r -a _items <<< "$value"
    for item in "${_items[@]}"; do
        [[ -n "$item" ]] || fail "$name contains an empty item"
        [[ ",$allowed," == *",$item,"* ]] || fail "$name contains unsupported item: $item"
    done
}

validate_common() {
    is_int "$RUNS" && (( RUNS >= 1 )) || fail "--runs must be a positive integer"
    is_int "$JOBS" && (( JOBS >= 1 )) || fail "--jobs must be a positive integer"
    is_int "$DURATION" && (( DURATION >= 1 )) || fail "--duration must be a positive integer"
}

init_results() {
    local name="$1"
    validate_common
    if [[ -z "$RESULT_DIR" ]]; then
        RESULT_DIR="$RESULT_ROOT/${name}-$(date +%Y%m%d-%H%M%S)"
    fi
    mkdir -p "$RESULT_DIR/logs"
    SUMMARY_TSV="$RESULT_DIR/results.tsv"
    ENV_FILE="$RESULT_DIR/environment.tsv"
    printf 'test\tscenario\trun\tstatus\telapsed_sec\tuser_sec\tsys_sec\tmax_rss_kb\tmetric\tvalue\tlog\n' > "$SUMMARY_TSV"
    record_environment
    log_info "result dir: $RESULT_DIR"
}

record_environment() {
    {
        printf 'key\tvalue\n'
        printf 'date\t%s\n' "$(date -Iseconds)"
        printf 'host\t%s\n' "$(hostname 2>/dev/null || echo unknown)"
        printf 'kernel\t%s\n' "$(uname -r)"
        printf 'cpu_count\t%s\n' "$(nproc 2>/dev/null || echo unknown)"
        printf 'systop\t%s\n' "$SYSTOP_BIN"
        printf 'config\t%s\n' "$SYSTOP_CONFIG"
        printf 'runs\t%s\n' "$RUNS"
        printf 'jobs\t%s\n' "$JOBS"
        printf 'duration\t%s\n' "$DURATION"
        printf 'stress_ng_args\t%s\n' "$STRESS_NG_ARGS"
        printf 'unixbench_dir\t%s\n' "${UB_DIR:-}"
        printf 'pmu_input\t%s\n' "${PMU_INPUT:-}"
        printf 'from\t%s\n' "${FROM:-}"
        printf 'to\t%s\n' "${TO:-}"
        printf 'cpus\t%s\n' "${CPU_FILTER:-}"
        printf 'numa\t%s\n' "${NUMA_FILTER:-}"
        printf 'perf_period\t%s\n' "$PERF_PERIOD"
        printf 'auto_install\t%s\n' "$AUTO_INSTALL"
        printf 'keep_daemon\t%s\n' "$KEEP_DAEMON"
        for cmd in "$SYSTOP_BIN" perf stress-ng /usr/bin/time cc make git perl awk sed grep; do
            if command -v "$cmd" >/dev/null 2>&1; then
                printf 'cmd:%s\t%s\n' "$cmd" "$(command -v "$cmd")"
                printf 'version:%s\t%s\n' "$cmd" "$(command_version "$cmd")"
            elif [[ -x "$cmd" ]]; then
                printf 'cmd:%s\t%s\n' "$cmd" "$cmd"
                printf 'version:%s\t%s\n' "$cmd" "$(command_version "$cmd")"
            fi
        done
    } > "$ENV_FILE"
}

record_param() {
    local key="$1" value="${2:-}"
    [[ -n "$ENV_FILE" ]] || return 0
    printf '%s\t%s\n' "$key" "$value" >> "$ENV_FILE"
}

command_version() {
    local cmd="$1"
    case "$(basename "$cmd")" in
        perf) "$cmd" --version 2>&1 | head -n1 ;;
        stress-ng) "$cmd" --version 2>&1 | head -n1 ;;
        time) "$cmd" --version 2>&1 | head -n1 ;;
        systop) "$cmd" --version 2>&1 | head -n1 ;;
        *) "$cmd" --version 2>&1 | head -n1 || true ;;
    esac | tr '\t' ' ' | awk 'NF {print; found=1} END {if (!found) print "unknown"}'
}

append_result() {
    local test="$1" scenario="$2" run="$3" status="$4" time_file="$5" metric="$6" value="$7" log_file="$8"
    local elapsed=0 user=0 sys=0 rss=0
    if [[ -f "$time_file" ]]; then
        elapsed=$(awk '/^elapsed_sec / {print $2; found=1} END {if (!found) print 0}' "$time_file")
        user=$(awk '/^user_sec / {print $2; found=1} END {if (!found) print 0}' "$time_file")
        sys=$(awk '/^sys_sec / {print $2; found=1} END {if (!found) print 0}' "$time_file")
        rss=$(awk '/^max_rss_kb / {print $2; found=1} END {if (!found) print 0}' "$time_file")
    fi
    printf '%s\t%s\t%s\t%s\t%s\t%s\t%s\t%s\t%s\t%s\t%s\n' \
        "$test" "$scenario" "$run" "$status" "$elapsed" "$user" "$sys" "$rss" "$metric" "$value" "$log_file" >> "$SUMMARY_TSV"
    case "$status" in
        failed) FAILED_COUNT=$((FAILED_COUNT + 1)) ;;
        skipped) SKIPPED_COUNT=$((SKIPPED_COUNT + 1)) ;;
        unparsed) UNPARSED_COUNT=$((UNPARSED_COUNT + 1)) ;;
    esac
}

run_timed() {
    local time_file="$1" log_file="$2"
    shift 2
    /usr/bin/time -f 'elapsed_sec %e\nuser_sec %U\nsys_sec %S\nmax_rss_kb %M' -o "$time_file" "$@" > "$log_file" 2>&1
}

install_packages() {
    (( AUTO_INSTALL == 1 )) || return 1
    local packages=("$@")
    local sudo_cmd=()
    [[ "$(id -u)" == "0" ]] || sudo_cmd=(sudo)
    local yes_flag=()
    (( ASSUME_YES == 1 )) && yes_flag=(-y)

    if have_cmd apt-get; then
        "${sudo_cmd[@]}" apt-get update
        "${sudo_cmd[@]}" apt-get install "${yes_flag[@]}" "${packages[@]}"
    elif have_cmd dnf; then
        "${sudo_cmd[@]}" dnf install "${yes_flag[@]}" "${packages[@]}"
    elif have_cmd yum; then
        "${sudo_cmd[@]}" yum install "${yes_flag[@]}" "${packages[@]}"
    else
        return 1
    fi
}

require_cmd() {
    local cmd="$1" package="${2:-$1}"
    if have_cmd "$cmd" || [[ -x "$cmd" ]]; then
        return 0
    fi
    log_warn "$cmd not found; trying to install $package"
    install_packages "$package" || fail "$cmd not found and automatic installation failed"
    have_cmd "$cmd" || [[ -x "$cmd" ]] || fail "$cmd still unavailable after installation"
}

require_base_deps() {
    require_cmd /usr/bin/time time
    require_cmd awk awk
    require_cmd sed sed
    require_cmd grep grep
}

require_systop() {
    if [[ -x "$SYSTOP_BIN" ]] || have_cmd "$SYSTOP_BIN"; then
        return 0
    fi
    if [[ -f "$REPO_ROOT/Cargo.toml" ]] && have_cmd cargo; then
        log_info "building systop release binary"
        cargo build --release --manifest-path "$REPO_ROOT/Cargo.toml"
        SYSTOP_BIN="$REPO_ROOT/target/release/systop"
    fi
    [[ -x "$SYSTOP_BIN" ]] || have_cmd "$SYSTOP_BIN" || fail "systop binary not found: $SYSTOP_BIN"
}

require_perf() { require_cmd perf linux-tools-common; }
require_stress_ng() { require_cmd stress-ng stress-ng; }

ensure_unixbench() {
    if [[ -n "$UB_DIR" && -x "$UB_DIR/Run" ]]; then
        return 0
    fi
    for dir in "$REPO_ROOT/UnixBench" "$PERF_DIR/UnixBench" /root/UnixBench /opt/UnixBench; do
        if [[ -x "$dir/Run" ]]; then
            UB_DIR="$dir"
            return 0
        fi
    done
    (( AUTO_INSTALL == 1 )) || fail "UnixBench not found; pass --unixbench-dir"
    require_cmd git git
    require_cmd make make
    require_cmd cc gcc
    require_cmd perl perl
    UB_DIR="$PERF_DIR/UnixBench"
    if [[ ! -d "$UB_DIR" ]]; then
        git clone --depth 1 https://github.com/kdlucas/byte-unixbench.git "$UB_DIR"
    fi
    (cd "$UB_DIR/UnixBench" && make)
    if [[ -x "$UB_DIR/UnixBench/Run" ]]; then
        UB_DIR="$UB_DIR/UnixBench"
    fi
    [[ -x "$UB_DIR/Run" ]] || fail "UnixBench build failed; pass --unixbench-dir"
}

check_conflicts() {
    local strict="${1:-0}"
    local found=0
    for pattern in 'systop daemon' 'stress-ng' 'perf record' 'UnixBench/Run'; do
        if pgrep -af "$pattern" >/dev/null 2>&1; then
            log_warn "possible conflicting process: $pattern"
            found=1
        fi
    done
    (( strict == 0 || found == 0 )) || fail "conflicting benchmark or collector processes detected; stop them or rerun after they finish"
}

track_pid() { STARTED_PIDS+=("$1"); }
cleanup_started() {
    local pid
    for pid in "${STARTED_PIDS[@]:-}"; do
        if [[ -n "$pid" ]] && kill -0 "$pid" 2>/dev/null; then
            kill -TERM "$pid" 2>/dev/null || true
            sleep 1
            kill -KILL "$pid" 2>/dev/null || true
        fi
    done
    pkill -f 'UnixBench/pgms' 2>/dev/null || true
    pkill -f 'UnixBench/Run' 2>/dev/null || true
    pkill -x stress-ng 2>/dev/null || true
    if (( STARTED_DAEMON == 1 )) && [[ "$KEEP_DAEMON" != "1" ]]; then
        "$SYSTOP_BIN" daemon stop >/dev/null 2>&1 || true
    fi
}

handle_signal() {
    local sig="$1"
    log_warn "received $sig; cleaning up started processes"
    cleanup_started
    exit 130
}

install_cleanup_trap() {
    trap cleanup_started EXIT
    trap 'handle_signal INT' INT
    trap 'handle_signal TERM' TERM
}

snapshot_status() {
    local out="$1"
    "$SYSTOP_BIN" daemon status 2>&1 | sed 's/\x1b\[[0-9;]*m//g' > "$out" || true
}

daemon_pid() {
    "$SYSTOP_BIN" daemon status 2>&1 \
        | sed 's/\x1b\[[0-9;]*m//g' \
        | awk '/^systop daemon is running/ { if (match($0, /PID[[:space:]]+([0-9]+)/, m)) print m[1] }' \
        | head -n1
}

start_systop_daemon() {
    require_systop
    [[ -f "$SYSTOP_CONFIG" ]] || fail "config not found: $SYSTOP_CONFIG"
    "$SYSTOP_BIN" daemon stop >/dev/null 2>&1 || true
    sleep 1
    "$SYSTOP_BIN" daemon start --config "$SYSTOP_CONFIG" --clean > "$RESULT_DIR/logs/systop-daemon-start.log" 2>&1 \
        || fail "systop daemon start failed; see $RESULT_DIR/logs/systop-daemon-start.log"
    STARTED_DAEMON=1
    sleep 3
    local pid
    pid=$(daemon_pid)
    [[ "$pid" =~ ^[0-9]+$ ]] || fail "systop daemon PID not found"
    printf '%s\n' "$pid"
}

stop_systop_daemon() {
    if [[ "$KEEP_DAEMON" != "1" ]]; then
        "$SYSTOP_BIN" daemon stop >/dev/null 2>&1 || true
        STARTED_DAEMON=0
    fi
}

sample_cpu_percent() {
    local pid="$1" secs="${2:-2}"
    [[ -d "/proc/$pid" ]] || { sleep "$secs"; echo 0; return; }
    local t0 t1 j0 j1 hz
    hz=$(getconf CLK_TCK 2>/dev/null || echo 100)
    t0=$(awk '{print $14 + $15}' "/proc/$pid/stat" 2>/dev/null || echo 0)
    j0=$(awk '/^cpu / {for (i=2;i<=NF;i++) t+=$i; print t}' /proc/stat)
    sleep "$secs"
    [[ -d "/proc/$pid" ]] || { echo 0; return; }
    t1=$(awk '{print $14 + $15}' "/proc/$pid/stat" 2>/dev/null || echo 0)
    j1=$(awk '/^cpu / {for (i=2;i<=NF;i++) t+=$i; print t}' /proc/stat)
    awk -v dt="$(( t1 - t0 ))" -v dj="$(( j1 - j0 ))" -v hz="$hz" -v n="$(nproc 2>/dev/null || echo 1)" \
        'BEGIN { if (dj > 0) printf "%.2f", dt * 100.0 * n / dj; else print "0" }'
}

sample_rss_mb() {
    local pid="$1"
    awk '/^VmRSS:/ {printf "%.1f", $2 / 1024; found=1} END {if (!found) print 0}' "/proc/$pid/status" 2>/dev/null || echo 0
}

sample_cpu_time_sec() {
    local pid="$1" hz
    hz=$(getconf CLK_TCK 2>/dev/null || echo 100)
    awk -v hz="$hz" '{printf "%.3f", ($14 + $15) / hz}' "/proc/$pid/stat" 2>/dev/null || echo 0
}

parse_status_metric() {
    local file="$1" metric="$2"
    case "$metric" in
        ring_ns) awk '/^[[:space:]]*ring:/ { if (match($0, /avg[[:space:]]+([0-9]+)ns\/slice/, m)) print m[1] }' "$file" | head -n1 ;;
        task_writer_ns) awk '/^[[:space:]]*task writer:/ { if (match($0, /avg[[:space:]]+([0-9]+)ns\/slice/, m)) print m[1] }' "$file" | head -n1 ;;
        dict_writer_ns) awk '/^[[:space:]]*dict writer:/ { if (match($0, /avg[[:space:]]+([0-9]+)ns\/slice/, m)) print m[1] }' "$file" | head -n1 ;;
        samples_total) awk '/^[[:space:]]*ring[[:space:]]+[0-9]+[[:space:]]+samples/ {print $2; exit}' "$file" ;;
        samples_per_sec) awk '/^[[:space:]]*ring[[:space:]]+[0-9]+[[:space:]]+samples/ { if (match($0, /\(([0-9]+)\/s\)/, m)) print m[1] }' "$file" | head -n1 ;;
        dropped) awk -F'dropped=' '/correctness:/ {split($2,a,/[^0-9]/); print a[1]; exit}' "$file" ;;
        task_events_lost) awk -F'task_events_lost=' '/correctness:/ {split($2,a,/[^0-9]/); print a[1]; exit}' "$file" ;;
        *) echo 0 ;;
    esac | awk 'NF {print; found=1} END {if (!found) print 0}'
}

run_unixbench_shell8() {
    local prefix="$1"
    ensure_unixbench
    run_timed "$prefix.time" "$prefix.log" bash -c 'cd "$1" && ./Run -c "$2" -i 3 shell8' _ "$UB_DIR" "$JOBS"
}

extract_unixbench_shell8_score() {
    awk '/Shell Scripts \(8 concurrent\)/ { for (i=NF; i>=1; i--) if ($i ~ /^[0-9]+(\.[0-9]+)?$/) {score=$i; break} } END {if (score != "") print score; else print 0}' "$1"
}

run_stress_ng() {
    local prefix="$1"
    require_stress_ng
    # shellcheck disable=SC2086
    run_timed "$prefix.time" "$prefix.log" stress-ng $STRESS_NG_ARGS
}

extract_stress_ng_bogo_ops() {
    # stress-ng --metrics-brief prints a header containing "bogo ops" and a
    # separate data row (e.g. "stress-ng: info: [pid] cpu 508755 20.00 ...").
    # Match the data row by its numeric columns, not the header text.
    awk '$0 ~ /stress-ng:/ && $4 ~ /^[a-z]/ && $5 ~ /^[0-9]+(\.[0-9]+)?$/ {v=$5} END {if (v != "") print v; else print 0}' "$1"
}

avg_result_value() {
    local test="$1" scenario="$2" metric="$3"
    awk -F '\t' -v t="$test" -v s="$scenario" -v m="$metric" '
        NR > 1 && $1 == t && $2 == s && $9 == m && $10 + 0 > 0 {sum += $10; n++}
        END {if (n) printf "%.3f", sum / n; else print "0"}
    ' "$SUMMARY_TSV"
}

print_result_table() {
    log_step "Result summary"
    column -t -s $'\t' "$SUMMARY_TSV" 2>/dev/null || cat "$SUMMARY_TSV"
    log_info "raw results: $SUMMARY_TSV"
    log_info "environment: $ENV_FILE"
}

write_status_summary() {
    local status_file="$RESULT_DIR/status-summary.tsv"
    awk -F '\t' '
        NR == 1 {next}
        {count[$4]++}
        END {
            print "status\tcount"
            print "pass\t" count["pass"] + 0
            print "failed\t" count["failed"] + 0
            print "skipped\t" count["skipped"] + 0
            print "unparsed\t" count["unparsed"] + 0
        }
    ' "$SUMMARY_TSV" > "$status_file"
    log_info "status summary: $status_file"
}

finish_results() {
    print_result_table
    write_status_summary
    if (( FAILED_COUNT > 0 )); then
        log_fail "$FAILED_COUNT failed result rows recorded"
        return 1
    fi
    if (( UNPARSED_COUNT > 0 )); then
        log_warn "$UNPARSED_COUNT unparsed result rows recorded"
    fi
    if (( SKIPPED_COUNT > 0 )); then
        log_warn "$SKIPPED_COUNT skipped result rows recorded"
    fi
    return 0
}