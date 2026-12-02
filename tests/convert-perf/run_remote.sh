#!/usr/bin/env bash
# tests/convert-perf/run_remote.sh — drive bench.sh on the remote test host.
#
# Subcommands:
#   start     upload + launch bench.sh in background, print PID & report dir
#   status    print pid alive? + tail of remote log
#   wait      block until done (use only inside long-running terminals)
#   fetch     scp the remote report dir back to ./test-reports/
#
# Default (no subcommand): start; caller is expected to poll status and
# eventually run `fetch` once status reports done.
# Set HOST=user@host to choose the remote test machine.
set -euo pipefail

HOST="${HOST:?set HOST to user@your-test-host}"
SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "$SCRIPT_DIR/.." && cd .. && pwd)"
BENCH="$SCRIPT_DIR/bench.sh"

REMOTE_DIR="/tmp/systop-convert-perf"
STATE_FILE="$SCRIPT_DIR/.last_run"
PID_FILE_REMOTE="$REMOTE_DIR/bench.pid"
DONE_FLAG_REMOTE="$REMOTE_DIR/bench.done"

cmd="${1:-start}"

case "$cmd" in
  start)
    TS="$(date +%Y%m%d-%H%M%S)"
    REMOTE_REPORT="$REMOTE_DIR/report-$TS"
    LOCAL_REPORT="$REPO_ROOT/test-reports/convert-perf-$TS"
    LOG_FILE="$REMOTE_REPORT/bench.stdout.log"

    [[ -f "$BENCH" ]] || { echo "[FAIL] missing $BENCH" >&2; exit 2; }
    mkdir -p "$LOCAL_REPORT"

    echo "==> uploading bench.sh to $HOST:$REMOTE_DIR"
    ssh "$HOST" "mkdir -p $REMOTE_DIR $REMOTE_REPORT && rm -f $REMOTE_DIR/bench.sh $PID_FILE_REMOTE $DONE_FLAG_REMOTE"
    scp -q "$BENCH" "$HOST:$REMOTE_DIR/bench.sh"
    ssh "$HOST" "chmod +x $REMOTE_DIR/bench.sh"

    echo "==> launching bench.sh in background"
    ssh "$HOST" "setsid nohup $REMOTE_DIR/bench.sh /usr/local/bin/systop $REMOTE_REPORT > $LOG_FILE 2>&1 < /dev/null & disown; sleep 1; echo launched"

    {
        echo "TS=$TS"
        echo "REMOTE_REPORT=$REMOTE_REPORT"
        echo "LOCAL_REPORT=$LOCAL_REPORT"
        echo "LOG_FILE=$LOG_FILE"
        echo "DONE_FLAG_REMOTE=$REMOTE_REPORT/.done"
    } > "$STATE_FILE"
    echo "==> state saved to $STATE_FILE"
    echo "==> remote report:  $REMOTE_REPORT"
    echo "==> local report:   $LOCAL_REPORT"
    ;;

  status)
    [[ -f "$STATE_FILE" ]] || { echo "no .last_run state — call start first" >&2; exit 2; }
    # shellcheck disable=SC1090
    source "$STATE_FILE"
    done_=$(ssh "$HOST" "test -f $DONE_FLAG_REMOTE && echo yes || echo no")
    echo "done=$done_"
    echo "----- last 15 lines of remote log -----"
    ssh "$HOST" "tail -15 $LOG_FILE 2>/dev/null" || true
    ;;

  wait)
    [[ -f "$STATE_FILE" ]] || { echo "no .last_run state" >&2; exit 2; }
    # shellcheck disable=SC1090
    source "$STATE_FILE"
    while ssh "$HOST" "test ! -f $DONE_FLAG_REMOTE"; do
        sleep 20
        printf '.'
    done
    echo
    echo "done"
    ;;

  fetch)
    [[ -f "$STATE_FILE" ]] || { echo "no .last_run state" >&2; exit 2; }
    # shellcheck disable=SC1090
    source "$STATE_FILE"
    mkdir -p "$LOCAL_REPORT"
    scp -q -r "$HOST:$REMOTE_REPORT/." "$LOCAL_REPORT/"
    echo "==> fetched to: $LOCAL_REPORT"
    if [[ -f "$LOCAL_REPORT/summary.md" ]]; then
        echo "==== summary.md ===="
        cat "$LOCAL_REPORT/summary.md"
    fi
    ;;

  *)
    echo "usage: $0 {start|status|wait|fetch}" >&2
    exit 2
    ;;
esac