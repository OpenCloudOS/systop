#!/usr/bin/env bash
set -euo pipefail

if [[ $# -ne 2 ]]; then
    echo "usage: $0 /absolute/path/to/systop-test-binary /absolute/path/to/workload" >&2
    exit 2
fi
if [[ $(id -u) -ne 0 ]]; then
    echo "requires explicit root execution; this script never invokes sudo or changes system configuration" >&2
    exit 2
fi
for input in "$1" "$2"; do
    if [[ $input != /* || ! -f $input || ! -x $input ]]; then
        echo "inputs must be absolute paths to existing executable files" >&2
        exit 2
    fi
done

workspace=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/../.." && pwd)
run=$(mktemp -d "$workspace/target/taskstate-validation.XXXXXX")
chmod 700 "$run"
echo "Retained isolated test output: $run"

for mode in longsleep runnable pingpong; do
    for capture in baseline pmu taskstate; do
        TIMELINE_WORKLOAD="$2" TASKSTATE_TEST_DIR="$run/$mode-$capture" \
            TASKSTATE_MODE="$mode" TASKSTATE_CAPTURE="$capture" \
            "$1" daemon::timeline::taskstate::tests::isolated_live_components_capture_long_sleep \
            --ignored --nocapture --test-threads=1 2>&1 | tee "$run/$mode-$capture.log"
        if [[ $capture == taskstate ]]; then
            if [[ ! -s "$run/$mode-$capture/live.svg" ]]; then
                echo "test did not produce a nonempty SVG" >&2
                exit 1
            fi
            stat -c '%s bytes %n' "$run/$mode-$capture/live.svg"
        fi
    done
done
echo "Single-pass 2s comparisons complete. CPU/RSS measurements exclude BPF kernel execution/map memory. Real D and browser interactions are not validated by this script."
