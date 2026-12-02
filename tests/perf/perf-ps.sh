#!/usr/bin/env bash
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
# shellcheck source=perf-common.sh
source "$SCRIPT_DIR/perf-common.sh"

TEST_NAME="ps"
PS_FORMAT="${PS_FORMAT:-text}"
PS_FILTER="${PS_FILTER:-}"
PS_SORT="${PS_SORT:-samples}"
PS_LIMIT="${PS_LIMIT:-0}"
PS_WITH_SAMPLES="${PS_WITH_SAMPLES:-0}"

usage() {
    cat <<EOF
Usage: $(basename "$0") [options]

Measure non-interactive systop pmu ps --dump elapsed time, CPU time,
max RSS, output size, and exit status.

Options:
  --format text|json   dump format (default: $PS_FORMAT)
  --filter EXPR        ps dump filter predicate
  --sort KEY           samples,pid,comm,fork_time,ppid (default: $PS_SORT)
  --limit N            row limit, 0 means no limit (default: $PS_LIMIT)
  --samples            include expensive sample-count scan; confirmation is auto-answered
$(usage_common_options)

Required unless --config can resolve input: --pmu-input, --from, --to
EOF
}

while [[ $# -gt 0 ]]; do
    case "$1" in
        --format) require_arg_value "$1" "${2:-}"; PS_FORMAT="$2"; shift 2 ;;
        --filter) require_arg_value "$1" "${2:-}"; PS_FILTER="$2"; shift 2 ;;
        --sort) require_arg_value "$1" "${2:-}"; PS_SORT="$2"; shift 2 ;;
        --limit) require_arg_value "$1" "${2:-}"; PS_LIMIT="$2"; shift 2 ;;
        --samples) PS_WITH_SAMPLES=1; shift ;;
        *)
            consumed=0; parse_common_arg "$@" || consumed=$?
            if [[ "$consumed" == 64 ]]; then usage; exit 0; fi
            if [[ "$consumed" == 0 ]]; then usage; exit 1; fi
            shift "$consumed"
            ;;
    esac
done

[[ "$PS_FORMAT" == "text" || "$PS_FORMAT" == "json" ]] || fail "--format must be text or json"
validate_csv_list --sort "$PS_SORT" "samples,pid,comm,fork_time,ppid"
is_int "$PS_LIMIT" || fail "--limit must be a non-negative integer"
require_base_deps
require_systop
init_results "$TEST_NAME"
record_param ps_format "$PS_FORMAT"
record_param ps_filter "$PS_FILTER"
record_param ps_sort "$PS_SORT"
record_param ps_limit "$PS_LIMIT"
record_param ps_with_samples "$PS_WITH_SAMPLES"
install_cleanup_trap
check_conflicts 0

[[ -n "$FROM" ]] || fail "--from is required for pmu ps"
[[ -n "$TO" ]] || fail "--to is required for pmu ps"

find_pmu_inputs() {
    if [[ -n "$PMU_INPUT" ]]; then
        IFS=',' read -r -a inputs <<< "$PMU_INPUT"
        printf '%s\n' "${inputs[@]}"
        return
    fi
    find "$RESULT_ROOT" "$REPO_ROOT" -maxdepth 4 -name 'pmu-*.pmu' -type f 2>/dev/null | sort -r | head -n 10
}

run_ps_one() {
    local input="$1" run="$2"
    local base prefix status=pass output_size=0 args=()
    if [[ ! -f "$input" ]]; then
        log_warn "pmu input not found: $input"
        append_result "$TEST_NAME" "ps" "$run" skipped /dev/null input_missing 0 "$input"
        return
    fi
    base="$(basename "$input" .pmu)"
    prefix="$RESULT_DIR/logs/ps-${base}-${run}"
    args=(pmu ps --input "$input" --from "$FROM" --to "$TO" --dump --format "$PS_FORMAT" --sort "$PS_SORT" --limit "$PS_LIMIT")
    [[ -n "$PS_FILTER" ]] && args+=(--filter "$PS_FILTER")
    [[ -n "$CPU_FILTER" ]] && args+=(--cpus "$CPU_FILTER")
    [[ -n "$NUMA_FILTER" ]] && args+=(--numa "$NUMA_FILTER")
    [[ "$PS_WITH_SAMPLES" == "1" ]] && args+=(--samples)

    log_step "ps $(basename "$input") run $run/$RUNS"
    if [[ "$PS_WITH_SAMPLES" == "1" ]]; then
        printf 'y\n' | /usr/bin/time -f 'elapsed_sec %e\nuser_sec %U\nsys_sec %S\nmax_rss_kb %M' \
            -o "$prefix.time" "$SYSTOP_BIN" "${args[@]}" > "$prefix.log" 2>&1 || status=failed
    else
        run_timed "$prefix.time" "$prefix.log" "$SYSTOP_BIN" "${args[@]}" || status=failed
    fi
    [[ -f "$prefix.log" ]] && output_size=$(wc -c < "$prefix.log")
    append_result "$TEST_NAME" "ps" "$run" "$status" "$prefix.time" output_bytes "$output_size" "$prefix.log"
}

mapfile -t pmu_inputs < <(find_pmu_inputs)
if [[ "${#pmu_inputs[@]}" -eq 0 ]]; then
    append_result "$TEST_NAME" "ps" 0 skipped /dev/null input_missing 0 ""
    log_warn "no .pmu inputs found; pass --pmu-input"
    finish_results
    exit 0
fi

for input in "${pmu_inputs[@]}"; do
    for ((run = 1; run <= RUNS; run++)); do
        run_ps_one "$input" "$run"
    done
done

finish_results