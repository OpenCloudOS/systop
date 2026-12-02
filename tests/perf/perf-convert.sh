#!/usr/bin/env bash
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
# shellcheck source=perf-common.sh
source "$SCRIPT_DIR/perf-common.sh"

TEST_NAME="convert"
OUTPUT_SUFFIX="${OUTPUT_SUFFIX:-perf.data}"

usage() {
    cat <<EOF
Usage: $(basename "$0") [options]

Measure systop pmu convert elapsed time, CPU time, max RSS, output size,
and exit status for one or more .pmu inputs.

Options:
  --output-suffix NAME  output suffix appended to each input stem (default: $OUTPUT_SUFFIX)
$(usage_common_options)

Required unless --config can resolve input: --pmu-input, --from, --to
EOF
}

while [[ $# -gt 0 ]]; do
    case "$1" in
        --output-suffix) require_arg_value "$1" "${2:-}"; OUTPUT_SUFFIX="$2"; shift 2 ;;
        *)
            consumed=0; parse_common_arg "$@" || consumed=$?
            if [[ "$consumed" == 64 ]]; then usage; exit 0; fi
            if [[ "$consumed" == 0 ]]; then usage; exit 1; fi
            shift "$consumed"
            ;;
    esac
done

require_base_deps
require_systop
init_results "$TEST_NAME"
record_param output_suffix "$OUTPUT_SUFFIX"
install_cleanup_trap
check_conflicts 0

[[ -n "$FROM" ]] || fail "--from is required for pmu convert"
[[ -n "$TO" ]] || fail "--to is required for pmu convert"

find_pmu_inputs() {
    if [[ -n "$PMU_INPUT" ]]; then
        IFS=',' read -r -a inputs <<< "$PMU_INPUT"
        printf '%s\n' "${inputs[@]}"
        return
    fi
    find "$RESULT_ROOT" "$REPO_ROOT" -maxdepth 4 -name 'pmu-*.pmu' -type f 2>/dev/null | sort -r | head -n 10
}

run_convert_one() {
    local input="$1" run="$2"
    local base output prefix status=pass rc=0 size=0 extra_args=()
    if [[ ! -f "$input" ]]; then
        log_warn "pmu input not found: $input"
        append_result "$TEST_NAME" "convert" "$run" skipped /dev/null input_missing 0 "$input"
        append_result "$TEST_NAME" "convert" "$run" skipped /dev/null exit_status 2 "$input"
        return
    fi
    base="$(basename "$input" .pmu)"
    output="$RESULT_DIR/${base}.${OUTPUT_SUFFIX}"
    prefix="$RESULT_DIR/logs/convert-${base}-${run}"
    [[ -n "$CPU_FILTER" ]] && extra_args+=(--cpus "$CPU_FILTER")
    [[ -n "$NUMA_FILTER" ]] && extra_args+=(--numa "$NUMA_FILTER")

    log_step "convert $(basename "$input") run $run/$RUNS"
    if run_timed "$prefix.time" "$prefix.log" "$SYSTOP_BIN" pmu convert \
        --input "$input" --output "$output" --from "$FROM" --to "$TO" "${extra_args[@]}"; then
        rc=0
    else
        rc=$?
        status=failed
    fi

    [[ -f "$output" ]] && size=$(du -k "$output" | awk '{print $1}')
    append_result "$TEST_NAME" "convert" "$run" "$status" "$prefix.time" output_kb "$size" "$prefix.log"
    append_result "$TEST_NAME" "convert" "$run" "$status" "$prefix.time" exit_status "$rc" "$prefix.log"
}

mapfile -t pmu_inputs < <(find_pmu_inputs)
if [[ "${#pmu_inputs[@]}" -eq 0 ]]; then
    append_result "$TEST_NAME" "convert" 0 skipped /dev/null input_missing 0 ""
    log_warn "no .pmu inputs found; pass --pmu-input"
    finish_results
    exit 0
fi

for input in "${pmu_inputs[@]}"; do
    for ((run = 1; run <= RUNS; run++)); do
        run_convert_one "$input" "$run"
    done
done

finish_results