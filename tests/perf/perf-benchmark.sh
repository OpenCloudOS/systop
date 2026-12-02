#!/usr/bin/env bash
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
# shellcheck source=perf-common.sh
source "$SCRIPT_DIR/perf-common.sh"

TEST_NAME="benchmark"
BENCHMARKS="${BENCHMARKS:-unixbench,stress-ng}"
SCENARIOS="${SCENARIOS:-baseline,systop-daemon,perf-record}"

usage() {
    cat <<EOF
Usage: $(basename "$0") [options]

Compare benchmark results with no collector, systop daemon, and perf record.

Options:
  --benchmarks LIST  comma-separated: unixbench,stress-ng (default: $BENCHMARKS)
  --scenarios LIST   comma-separated: baseline,systop-daemon,perf-record (default: $SCENARIOS)
  --perf-period N    perf record sample period (default: $PERF_PERIOD)
$(usage_common_options)
EOF
}

while [[ $# -gt 0 ]]; do
    case "$1" in
        --benchmarks) require_arg_value "$1" "${2:-}"; BENCHMARKS="$2"; shift 2 ;;
        --scenarios) require_arg_value "$1" "${2:-}"; SCENARIOS="$2"; shift 2 ;;
        --perf-period) require_arg_value "$1" "${2:-}"; PERF_PERIOD="$2"; shift 2 ;;
        *)
            consumed=0; parse_common_arg "$@" || consumed=$?
            if [[ "$consumed" == 64 ]]; then usage; exit 0; fi
            if [[ "$consumed" == 0 ]]; then usage; exit 1; fi
            shift "$consumed"
            ;;
    esac
done

validate_csv_list --benchmarks "$BENCHMARKS" "unixbench,stress-ng"
validate_csv_list --scenarios "$SCENARIOS" "baseline,systop-daemon,perf-record"
is_int "$PERF_PERIOD" && (( PERF_PERIOD >= 1 )) || fail "--perf-period must be a positive integer"
require_base_deps
require_systop
require_perf
init_results "$TEST_NAME"
record_param benchmarks "$BENCHMARKS"
record_param scenarios "$SCENARIOS"
install_cleanup_trap
check_conflicts 1

run_benchmark_workload() {
    local benchmark="$1" prefix="$2"
    case "$benchmark" in
        unixbench) run_unixbench_shell8 "$prefix" ;;
        stress-ng) run_stress_ng "$prefix" ;;
        *) return 2 ;;
    esac
}

extract_metric() {
    local benchmark="$1" prefix="$2"
    case "$benchmark" in
        unixbench) extract_unixbench_shell8_score "$prefix.log" ;;
        stress-ng) extract_stress_ng_bogo_ops "$prefix.log" ;;
        *) echo 0 ;;
    esac
}

run_one() {
    local benchmark="$1" scenario="$2" run="$3" prefix="$RESULT_DIR/logs/${benchmark}-${scenario}-${run}"
    local status=pass metric_value=0 perf_data="" perf_size=0 pid
    log_step "$benchmark $scenario run $run/$RUNS"

    case "$scenario" in
        baseline)
            run_benchmark_workload "$benchmark" "$prefix" || status=failed
            ;;
        systop-daemon)
            pid=$(start_systop_daemon)
            perf stat -p "$pid" -e task-clock,context-switches,cpu-migrations,page-faults,cycles,instructions \
                -o "$prefix.collector.perfstat" -- bash -c 'run_benchmark_workload "$1" "$2"' _ "$benchmark" "$prefix" || status=failed
            snapshot_status "$prefix.status.after"
            stop_systop_daemon
            ;;
        perf-record)
            perf_data="$prefix.perf.data"
            # PERF_EXTRA: extra args injected before `--` so callers can align
            # perf record's attr with systop (e.g. `--call-graph fp -m 256`).
            # shellcheck disable=SC2086
            /usr/bin/time -f 'elapsed_sec %e\nuser_sec %U\nsys_sec %S\nmax_rss_kb %M' -o "$prefix.perf.time" \
                perf record -a -c "$PERF_PERIOD" ${PERF_EXTRA:-} -o "$perf_data" -- bash -c 'run_benchmark_workload "$1" "$2"' _ "$benchmark" "$prefix" \
                > "$prefix.perf.stdout" 2> "$prefix.perf.stderr" || status=failed
            if [[ -f "$perf_data" ]]; then
                perf_size=$(du -k "$perf_data" | awk '{print $1}')
            fi
            ;;
        *)
            append_result "$TEST_NAME" "$benchmark-$scenario" "$run" skipped /dev/null benchmark unknown "$prefix.log"
            return
            ;;
    esac

    metric_value=$(extract_metric "$benchmark" "$prefix")
    if [[ "$status" == "pass" && "$metric_value" == "0" ]]; then
        status=unparsed
        metric_value=unavailable
    fi
    append_result "$TEST_NAME" "$benchmark-$scenario" "$run" "$status" "$prefix.time" score_or_ops "$metric_value" "$prefix.log"
    if [[ "$scenario" == "perf-record" ]]; then
        perf_elapsed=$(awk '/^elapsed_sec / {print $2; found=1} END {if (!found) print 0}' "$prefix.perf.time" 2>/dev/null || echo 0)
        append_result "$TEST_NAME" "$benchmark-$scenario" "$run" "$status" "$prefix.perf.time" perf_elapsed_sec "$perf_elapsed" "$prefix.perf.stderr"
        append_result "$TEST_NAME" "$benchmark-$scenario" "$run" "$status" "$prefix.perf.time" perf_data_kb "$perf_size" "$perf_data"
    fi
}

print_overhead_summary() {
    local benchmark baseline scenario value delta elapsed baseline_elapsed scenario_key
    log_step "Overhead summary"
    IFS=',' read -r -a benchmark_list <<< "$BENCHMARKS"
    for benchmark in "${benchmark_list[@]}"; do
        baseline=$(avg_result_value "$TEST_NAME" "$benchmark-baseline" score_or_ops)
        baseline_elapsed=$(awk -F '\t' -v s="$benchmark-baseline" '$2 == s && $9 == "score_or_ops" && $5 + 0 > 0 {sum += $5; n++} END {if (n) printf "%.3f", sum / n; else print "0"}' "$SUMMARY_TSV")
        for scenario in systop-daemon perf-record; do
            scenario_key="$benchmark-$scenario"
            value=$(avg_result_value "$TEST_NAME" "$scenario_key" score_or_ops)
            elapsed=$(awk -F '\t' -v s="$scenario_key" '$2 == s && $9 == "score_or_ops" && $5 + 0 > 0 {sum += $5; n++} END {if (n) printf "%.3f", sum / n; else print "0"}' "$SUMMARY_TSV")
            delta=$(awk -v v="$value" -v b="$baseline" 'BEGIN {if (b > 0) printf "%+.2f%%", (v - b) * 100.0 / b; else print "n/a"}')
            elapsed_delta=$(awk -v v="$elapsed" -v b="$baseline_elapsed" 'BEGIN {if (b > 0) printf "%+.2f%%", (v - b) * 100.0 / b; else print "n/a"}')
            printf '%s\t%s\tscore_delta=%s\telapsed_delta=%s\n' "$benchmark" "$scenario" "$delta" "$elapsed_delta"
        done
    done | tee "$RESULT_DIR/overhead-summary.tsv"
}

export -f run_benchmark_workload run_unixbench_shell8 run_stress_ng extract_unixbench_shell8_score extract_stress_ng_bogo_ops run_timed ensure_unixbench require_stress_ng require_cmd install_packages have_cmd log_warn fail
export UB_DIR JOBS STRESS_NG_ARGS AUTO_INSTALL ASSUME_YES

IFS=',' read -r -a benchmark_list <<< "$BENCHMARKS"
IFS=',' read -r -a scenario_list <<< "$SCENARIOS"
for benchmark in "${benchmark_list[@]}"; do
    [[ "$benchmark" == "unixbench" ]] && ensure_unixbench
    [[ "$benchmark" == "stress-ng" ]] && require_stress_ng
    for scenario in "${scenario_list[@]}"; do
        for ((run = 1; run <= RUNS; run++)); do
            run_one "$benchmark" "$scenario" "$run"
        done
    done
done

print_overhead_summary
finish_results