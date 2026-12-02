#!/usr/bin/env bash
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"

usage() {
    cat <<EOF
Usage: $(basename "$0") <command> [options]

Commands:
  daemon      Measure systop daemon overhead under UnixBench and stress-ng
  benchmark   Compare benchmark scores for baseline, systop-daemon, and perf-record
  convert     Measure systop pmu convert cost
  ps          Measure systop pmu ps --dump cost
  all         Run daemon, benchmark, convert, and ps in sequence

Run "$(basename "$0") <command> --help" for command-specific options.
EOF
}

run_command() {
    local command="$1"
    shift
    case "$command" in
        daemon) exec "$SCRIPT_DIR/perf-daemon.sh" "$@" ;;
        benchmark) exec "$SCRIPT_DIR/perf-benchmark.sh" "$@" ;;
        convert) exec "$SCRIPT_DIR/perf-convert.sh" "$@" ;;
        ps) exec "$SCRIPT_DIR/perf-ps.sh" "$@" ;;
        *) return 1 ;;
    esac
}

if [[ $# -lt 1 ]]; then
    usage
    exit 1
fi

case "$1" in
    -h|--help)
        usage
        exit 0
        ;;
    all)
        shift
        rc=0
        for command in daemon benchmark convert ps; do
            echo
            echo "==> perf-run: $command"
            "$SCRIPT_DIR/perf-$command.sh" "$@" || rc=$?
        done
        exit "$rc"
        ;;
    daemon|benchmark|convert|ps)
        command="$1"
        shift
        run_command "$command" "$@"
        ;;
    *)
        usage
        exit 1
        ;;
esac
