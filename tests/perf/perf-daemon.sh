#!/usr/bin/env bash
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
# shellcheck source=perf-common.sh
source "$SCRIPT_DIR/perf-common.sh"

TEST_NAME="daemon"
SCENARIOS="${SCENARIOS:-unixbench,stress-ng}"
SAMPLE_INTERVAL="${SAMPLE_INTERVAL:-10}"

usage() {
    cat <<EOF
Usage: $(basename "$0") [options]

Measure systop daemon RSS, CPU time, average CPU, per-slice time,
sample throughput, and loss counters under UnixBench shell8 and stress-ng.

Options:
  --scenarios LIST       comma-separated: unixbench,stress-ng (default: $SCENARIOS)
  --sample-interval SEC  daemon sampling interval (default: $SAMPLE_INTERVAL)
$(usage_common_options)
EOF
}

while [[ $# -gt 0 ]]; do
    case "$1" in
        --scenarios) require_arg_value "$1" "${2:-}"; SCENARIOS="$2"; shift 2 ;;
        --sample-interval) require_arg_value "$1" "${2:-}"; SAMPLE_INTERVAL="$2"; shift 2 ;;
        *)
            consumed=0; parse_common_arg "$@" || consumed=$?
            if [[ "$consumed" == 64 ]]; then usage; exit 0; fi
            if [[ "$consumed" == 0 ]]; then usage; exit 1; fi
            shift "$consumed"
            ;;
    esac
done

validate_csv_list --scenarios "$SCENARIOS" "unixbench,stress-ng"
is_int "$SAMPLE_INTERVAL" && (( SAMPLE_INTERVAL >= 1 )) || fail "--sample-interval must be a positive integer"
require_base_deps
require_systop
init_results "$TEST_NAME"
record_param scenarios "$SCENARIOS"
record_param sample_interval "$SAMPLE_INTERVAL"
install_cleanup_trap
check_conflicts 1

run_daemon_scenario() {
    local scenario="$1" run="$2" prefix="$RESULT_DIR/logs/${scenario}-${run}"
    log_step "daemon $scenario run $run/$RUNS"
    local pid status_before status_after cpu_time_before cpu_time_after cpu_time elapsed avg_cpu rss ring task_writer dict_writer samples sps dropped lost status=pass
    pid=$(start_systop_daemon)
    status_before="$prefix.status.before"
    status_after="$prefix.status.after"
    snapshot_status "$status_before"
    cpu_time_before=$(sample_cpu_time_sec "$pid")

    case "$scenario" in
        unixbench)
            run_unixbench_shell8 "$prefix" || status=failed
            ;;
        stress-ng)
            run_stress_ng "$prefix" || status=failed
            ;;
        *)
            log_warn "unknown daemon scenario: $scenario"
            append_result "$TEST_NAME" "$scenario" "$run" skipped /dev/null scenario unknown "$prefix.log"
            stop_systop_daemon
            return
            ;;
    esac

    cpu_time_after=$(sample_cpu_time_sec "$pid")
    cpu_time=$(awk -v after="$cpu_time_after" -v before="$cpu_time_before" 'BEGIN {d = after - before; if (d < 0) d = 0; printf "%.3f", d}')
    elapsed=$(awk '/^elapsed_sec / {print $2; found=1} END {if (!found) print 0}' "$prefix.time" 2>/dev/null || echo 0)
    avg_cpu=$(awk -v cpu="$cpu_time" -v elapsed="$elapsed" 'BEGIN {if (elapsed > 0) printf "%.2f", cpu * 100.0 / elapsed; else print "0"}')
    rss=$(sample_rss_mb "$pid")
    snapshot_status "$status_after"
    ring=$(parse_status_metric "$status_after" ring_ns)
    task_writer=$(parse_status_metric "$status_after" task_writer_ns)
    dict_writer=$(parse_status_metric "$status_after" dict_writer_ns)
    samples=$(parse_status_metric "$status_after" samples_total)
    sps=$(parse_status_metric "$status_after" samples_per_sec)
    dropped=$(parse_status_metric "$status_after" dropped)
    lost=$(parse_status_metric "$status_after" task_events_lost)
    stop_systop_daemon

    append_result "$TEST_NAME" "$scenario" "$run" "$status" "$prefix.time" rss_mb "$rss" "$prefix.log"
    append_result "$TEST_NAME" "$scenario" "$run" "$status" "$prefix.time" cpu_time_sec "$cpu_time" "$prefix.log"
    append_result "$TEST_NAME" "$scenario" "$run" "$status" "$prefix.time" avg_cpu_percent "$avg_cpu" "$prefix.log"
    append_result "$TEST_NAME" "$scenario" "$run" "$status" "$prefix.time" ring_ns "$ring" "$status_after"
    append_result "$TEST_NAME" "$scenario" "$run" "$status" "$prefix.time" task_writer_ns "$task_writer" "$status_after"
    append_result "$TEST_NAME" "$scenario" "$run" "$status" "$prefix.time" dict_writer_ns "$dict_writer" "$status_after"
    append_result "$TEST_NAME" "$scenario" "$run" "$status" "$prefix.time" samples_total "$samples" "$status_after"
    append_result "$TEST_NAME" "$scenario" "$run" "$status" "$prefix.time" samples_per_sec "$sps" "$status_after"
    append_result "$TEST_NAME" "$scenario" "$run" "$status" "$prefix.time" dropped "$dropped" "$status_after"
    append_result "$TEST_NAME" "$scenario" "$run" "$status" "$prefix.time" task_events_lost "$lost" "$status_after"
}

IFS=',' read -r -a scenario_list <<< "$SCENARIOS"
for scenario in "${scenario_list[@]}"; do
    for ((run = 1; run <= RUNS; run++)); do
        run_daemon_scenario "$scenario" "$run"
    done
done

finish_results