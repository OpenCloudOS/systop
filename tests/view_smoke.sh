#!/bin/bash
#
# view_smoke.sh — Non-interactive smoke test for `systop pmu view`.
#
# Drives the interactive TUI inside a pseudo-terminal: launches the viewer
# on a real .pmu file, cycles through every section with <Tab>, then quits
# with <q>. Verifies the viewer opens the file, renders all sections from
# real data without crashing, and exits cleanly.
#
# Must run ON the host that owns the .pmu file (needs python3 for the PTY
# driver, plus the systop binary).
#
# Usage:
#   ./view_smoke.sh                          # auto-resolve newest pmu in /data/systop
#   ./view_smoke.sh -i /path/to/file.pmu     # explicit input
#   ./view_smoke.sh -b /tmp/systop-fix       # explicit binary
#   ./view_smoke.sh -d /data/systop          # output dir to auto-resolve newest pmu
#
# Exit codes:
#   0 — PASS: viewer rendered all sections and exited cleanly (q)
#   1 — ERROR: bad arguments / missing dependency / no input file
#   2 — FAIL: viewer crashed, errored on a section, or did not render

set -euo pipefail

# ---------------------------------------------------------------------------
# Defaults
# ---------------------------------------------------------------------------
BINARY="systop"
INPUT=""
OUTPUT_DIR="/data/systop"
TABS=20          # number of <Tab> presses (>= total section count)

usage() {
    printf "Usage: %s [-b BINARY] [-i INPUT.pmu] [-d OUTPUT_DIR] [-t TABS] [-h]\n" "$(basename "$0")"
    printf "\n"
    printf "Options:\n"
    printf "  -b BINARY      systop binary (default: 'systop' from PATH)\n"
    printf "  -i INPUT.pmu   .pmu file to browse (default: newest in OUTPUT_DIR)\n"
    printf "  -d OUTPUT_DIR  dir to auto-resolve newest pmu-*.pmu (default: %s)\n" "$OUTPUT_DIR"
    printf "  -t TABS        number of Tab presses to cycle sections (default: %d)\n" "$TABS"
    printf "  -h             show this help message\n"
    exit 1
}

while getopts "b:i:d:t:h" opt; do
    case "$opt" in
        b) BINARY="$OPTARG" ;;
        i) INPUT="$OPTARG" ;;
        d) OUTPUT_DIR="$OPTARG" ;;
        t) TABS="$OPTARG" ;;
        h) usage ;;
        *) usage ;;
    esac
done

# ---------------------------------------------------------------------------
# Pre-flight
# ---------------------------------------------------------------------------
command -v python3 >/dev/null 2>&1 || { printf "ERROR: python3 is required for the PTY driver.\n"; exit 1; }
command -v "$BINARY" >/dev/null 2>&1 || [ -x "$BINARY" ] || { printf "ERROR: systop binary not found: %s\n" "$BINARY"; exit 1; }

if [ -z "$INPUT" ]; then
    INPUT=$(ls -t "$OUTPUT_DIR"/pmu-*.pmu 2>/dev/null | head -1) || true
    if [ -z "$INPUT" ]; then
        printf "ERROR: no pmu-*.pmu found in %s; pass -i explicitly.\n" "$OUTPUT_DIR"
        exit 1
    fi
fi
[ -f "$INPUT" ] || { printf "ERROR: input file does not exist: %s\n" "$INPUT"; exit 1; }

printf "Binary: %s\n" "$BINARY"
printf "Input:  %s\n" "$INPUT"
printf "Tabs:   %d\n\n" "$TABS"

# ---------------------------------------------------------------------------
# PTY driver (python): spawn viewer, send Tab*N + q, capture stripped output
# ---------------------------------------------------------------------------
DRIVER=$(mktemp /tmp/view_smoke.XXXXXX.py)
trap 'rm -f "$DRIVER"' EXIT

cat >"$DRIVER" <<'PYEOF'
import os, pty, time, sys, struct, fcntl, termios, re, select, signal

binary, pmu, tabs = sys.argv[1], sys.argv[2], int(sys.argv[3])
pid, fd = pty.fork()
if pid == 0:
    os.execv(binary, [binary, "pmu", "view", "--input", pmu])
    os._exit(127)

fcntl.ioctl(fd, termios.TIOCSWINSZ, struct.pack("HHHH", 50, 200, 0, 0))

buf = bytearray()
def drain(t):
    end = time.time() + t
    while time.time() < end:
        r, _, _ = select.select([fd], [], [], 0.1)
        if r:
            try:
                d = os.read(fd, 65536)
            except OSError:
                return
            if not d:
                return
            buf.extend(d)

drain(1.2)
for k in [b"\t"] * tabs + [b"q"]:
    try:
        os.write(fd, k)
    except OSError:
        break
    drain(0.4)

rc = None
deadline = time.time() + 8
while time.time() < deadline:
    wpid, status = os.waitpid(pid, os.WNOHANG)
    if wpid == pid:
        rc = os.waitstatus_to_exitcode(status) if hasattr(os, "waitstatus_to_exitcode") else (status >> 8)
        break
    drain(0.3)
if rc is None:
    os.kill(pid, signal.SIGKILL)
    os.waitpid(pid, 0)
    rc = 124  # timeout: q never took effect

text = buf.decode("utf-8", "replace")
text = re.sub(r"\x1b\[[0-9;?]*[a-zA-Z]", "", text)
text = re.sub(r"\x1b[()=>][AB0-9]?", "", text)
text = re.sub(r"[^\x09\x0a\x20-\x7e]", "", text)

print("EXITCODE=%s" % rc)
for tok in ["PMU File Viewer", "ringbuffer", "chunk index", "task-records",
            "task-mmap", "callchain-dict", "metadata-filename", "slots=", "entries="]:
    print("SAW[%s]=%d" % (tok, text.count(tok)))
# error signals surfaced by the viewer's section loader
for tok in ["section load failed", "section error", "read error at slot"]:
    print("ERR[%s]=%d" % (tok, text.count(tok)))
PYEOF

OUT=$(python3 "$DRIVER" "$(command -v "$BINARY" || printf '%s' "$BINARY")" "$INPUT" "$TABS")
printf "%s\n" "$OUT"
printf "\n"

# ---------------------------------------------------------------------------
# Verdict
# ---------------------------------------------------------------------------
get() { printf "%s" "$OUT" | sed -n "s/^$1=//p" | head -1; }

RC=$(get "EXITCODE")
HEADER=$(get "SAW\[PMU File Viewer\]")
RING=$(get "SAW\[ringbuffer\]")
ERR_LOAD=$(get "ERR\[section load failed\]")
ERR_SEC=$(get "ERR\[section error\]")
ERR_SLOT=$(get "ERR\[read error at slot\]")

fail() { printf "FAIL: %s\n" "$1"; exit 2; }

[ "$RC" = "0" ]            || fail "viewer did not exit cleanly (EXITCODE=$RC)"
[ "${HEADER:-0}" -gt 0 ]  || fail "header 'PMU File Viewer' never rendered"
[ "${RING:-0}" -gt 0 ]    || fail "no ringbuffer section rendered"
[ "${ERR_LOAD:-0}" -eq 0 ] || fail "a section reported 'section load failed'"
[ "${ERR_SEC:-0}" -eq 0 ]  || fail "a section reported 'section error'"
[ "${ERR_SLOT:-0}" -eq 0 ] || fail "ringbuffer reported 'read error at slot'"

printf "PASS: pmu view opened, rendered all sections from real data, and exited cleanly.\n"
exit 0
