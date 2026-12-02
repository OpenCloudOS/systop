#!/usr/bin/env bash
# tests/recover/run_remote.sh — drive recover_test.sh against a remote host.
#
# Steps:
#   1. ensure local musl release binary is built
#   2. scp binary + recover_test.sh to remote
#   3. ssh into remote and run recover_test.sh
#   4. mirror the remote output back to stdout, propagate exit code
#
# Usage:
#   run_remote.sh <user@host> [duration-sec=5]
set -euo pipefail

HOST="${1:?usage: run_remote.sh <user@host> [duration-sec]}"
DURATION="${2:-5}"

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "$SCRIPT_DIR/.." && cd .. && pwd)"
LOCAL_BIN="$REPO_ROOT/target/x86_64-unknown-linux-musl/release/systop"
TEST_SCRIPT="$SCRIPT_DIR/recover_test.sh"
REMOTE_DIR="/tmp/systop-recover"

if [[ ! -x "$LOCAL_BIN" ]]; then
    echo "[INFO] local binary missing at $LOCAL_BIN, running cargo build --release ..."
    (cd "$REPO_ROOT" && cargo build --release)
fi
if [[ ! -x "$LOCAL_BIN" ]]; then
    echo "[FAIL] still no binary after build: $LOCAL_BIN" >&2
    exit 2
fi
if [[ ! -f "$TEST_SCRIPT" ]]; then
    echo "[FAIL] missing test script: $TEST_SCRIPT" >&2
    exit 2
fi

echo "==> preparing remote dir on $HOST"
ssh "$HOST" "mkdir -p $REMOTE_DIR && rm -f $REMOTE_DIR/systop $REMOTE_DIR/recover_test.sh"

echo "==> uploading binary ($(stat -c%s "$LOCAL_BIN") bytes) and test script"
scp -q "$LOCAL_BIN" "$HOST:$REMOTE_DIR/systop"
scp -q "$TEST_SCRIPT" "$HOST:$REMOTE_DIR/recover_test.sh"
ssh "$HOST" "chmod +x $REMOTE_DIR/systop $REMOTE_DIR/recover_test.sh"

echo "==> running recover_test.sh on $HOST (duration=${DURATION}s)"
echo "----------------------------------------------------------------"
ssh -t "$HOST" "$REMOTE_DIR/recover_test.sh $REMOTE_DIR/systop $DURATION"
rc=$?
echo "----------------------------------------------------------------"
echo "==> remote exit code: $rc"
exit "$rc"
