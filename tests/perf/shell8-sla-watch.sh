#!/usr/bin/env bash
set -euo pipefail

SYSTOP_BIN="${SYSTOP_BIN:-/tmp/systop}"
SYSTOP_CONFIG="${SYSTOP_CONFIG:-/root/config.toml}"
UB_DIR="${UB_DIR:-/root/UnixBench}"
JOBS="${JOBS:-$(nproc)}"
DURATION_SEC="${DURATION_SEC:-900}"
SAMPLE_INTERVAL_SEC="${SAMPLE_INTERVAL_SEC:-5}"
SLA_NS="${SLA_NS:-10000}"
OUT_DIR="${OUT_DIR:-/tmp/shell8-sla-$(date +%Y%m%d-%H%M%S)}"

usage() {
    cat <<EOF
Usage: $(basename "$0") [options]
Watch ring / task writer / dict writer per-slice SLA while UnixBench shell8 runs.

  -s SYSTOP_BIN      systop binary (default: $SYSTOP_BIN)
  -c SYSTOP_CONFIG   daemon config (default: $SYSTOP_CONFIG)
  -u UB_DIR          UnixBench dir (default: $UB_DIR)
  -j JOBS            shell8 -c concurrency (default: nproc=$JOBS)
  -d DURATION_SEC    total watch duration (default: $DURATION_SEC)
  -i INTERVAL_SEC    status sampling interval (default: $SAMPLE_INTERVAL_SEC)
  -t SLA_NS          per-slice threshold in ns (default: $SLA_NS)
  -o OUT_DIR         output dir (default: $OUT_DIR)
EOF
}

while getopts ':s:c:u:j:d:i:t:o:h' opt; do
    case "$opt" in
        s) SYSTOP_BIN="$OPTARG" ;;
        c) SYSTOP_CONFIG="$OPTARG" ;;
        u) UB_DIR="$OPTARG" ;;
        j) JOBS="$OPTARG" ;;
        d) DURATION_SEC="$OPTARG" ;;
        i) SAMPLE_INTERVAL_SEC="$OPTARG" ;;
        t) SLA_NS="$OPTARG" ;;
        o) OUT_DIR="$OPTARG" ;;
        h) usage; exit 0 ;;
        *) usage; exit 1 ;;
    esac
done

[[ -x "$SYSTOP_BIN" ]] || { echo "systop binary not executable: $SYSTOP_BIN" >&2; exit 1; }
[[ -x "$UB_DIR/Run" ]] || { echo "UnixBench Run not found: $UB_DIR/Run" >&2; exit 1; }
[[ -f "$SYSTOP_CONFIG" ]] || { echo "config not found: $SYSTOP_CONFIG" >&2; exit 1; }

mkdir -p "$OUT_DIR"
SAMPLES_TSV="$OUT_DIR/samples.tsv"
printf 'epoch\tring_ns\ttask_ns\tdict_ns\n' > "$SAMPLES_TSV"

cleanup() {
    [[ -n "${SHELL8_PID:-}" ]] && kill -TERM "$SHELL8_PID" 2>/dev/null || true
    pkill -f "$UB_DIR/pgms" 2>/dev/null || true
    pkill -f "$UB_DIR/Run"  2>/dev/null || true
    "$SYSTOP_BIN" daemon stop >/dev/null 2>&1 || true
}
trap cleanup EXIT INT TERM

echo "==> Starting daemon"
"$SYSTOP_BIN" daemon stop >/dev/null 2>&1 || true
sleep 2
"$SYSTOP_BIN" daemon start --config "$SYSTOP_CONFIG" --clean > "$OUT_DIR/daemon-start.log" 2>&1
sleep 5

echo "==> Snapshot status before workload"
"$SYSTOP_BIN" daemon status > "$OUT_DIR/status.before" 2>&1 || true

echo "==> Launching UnixBench shell8 in background (jobs=$JOBS, max ${DURATION_SEC}s)"
( cd "$UB_DIR" && timeout "${DURATION_SEC}s" ./Run -c "$JOBS" -i 3 shell8 ) \
    > "$OUT_DIR/shell8.log" 2>&1 &
SHELL8_PID=$!

echo "==> Sampling daemon status every ${SAMPLE_INTERVAL_SEC}s for ${DURATION_SEC}s"
START_EPOCH=$(date +%s)
END_EPOCH=$(( START_EPOCH + DURATION_SEC ))
SAMPLE_IDX=0
while :; do
    NOW=$(date +%s)
    [[ $NOW -ge $END_EPOCH ]] && break
    if ! kill -0 "$SHELL8_PID" 2>/dev/null; then
        echo "shell8 finished early at +$((NOW - START_EPOCH))s; stopping sampling"
        break
    fi

    STATUS_FILE="$OUT_DIR/status.$(printf '%04d' "$SAMPLE_IDX")"
    "$SYSTOP_BIN" daemon status > "$STATUS_FILE" 2>&1 || true

    awk -v epoch="$NOW" '
        /^    ring:/        { sec="ring";  next }
        /^    task writer:/ { sec="task";  next }
        /^    dict writer:/ { sec="dict";  next }
        /^      SLA:/ && sec != "" {
            if (match($0, /avg ([0-9]+)ns\/slice/, m)) vals[sec] = m[1]
            sec = ""
        }
        END {
            r = (vals["ring"] == "") ? "NA" : vals["ring"]
            t = (vals["task"] == "") ? "NA" : vals["task"]
            d = (vals["dict"] == "") ? "NA" : vals["dict"]
            printf "%s\t%s\t%s\t%s\n", epoch, r, t, d
        }
    ' "$STATUS_FILE" >> "$SAMPLES_TSV"

    SAMPLE_IDX=$(( SAMPLE_IDX + 1 ))
    sleep "$SAMPLE_INTERVAL_SEC"
done

echo "==> Snapshot status after workload"
"$SYSTOP_BIN" daemon status > "$OUT_DIR/status.after" 2>&1 || true

echo "==> Stopping daemon and shell8"
kill -TERM "$SHELL8_PID" 2>/dev/null || true
wait "$SHELL8_PID" 2>/dev/null || true
"$SYSTOP_BIN" daemon stop >/dev/null 2>&1 || true

echo "==> Computing per-thread stats"
REPORT="$OUT_DIR/report.md"
{
    echo "# UnixBench shell8 — PMU writer per-slice SLA report"
    echo
    echo "- Host: $(hostname)"
    echo "- Date: $(date -Iseconds)"
    echo "- Config: $SYSTOP_CONFIG"
    echo "- Jobs: $JOBS"
    echo "- Duration: ${DURATION_SEC}s"
    echo "- Sample interval: ${SAMPLE_INTERVAL_SEC}s"
    echo "- Total samples: $SAMPLE_IDX"
    echo "- SLA threshold: ${SLA_NS} ns/slice"
    echo
    echo "Note: \`avg ns/slice\` from \`daemon status\` is the cumulative average since daemon start."
    echo
    echo "## Per-thread cumulative-avg distribution across snapshots"
    echo
    echo "| thread       | samples | mean | p50 | max | min | over-${SLA_NS}ns count |"
    echo "|--------------|--------:|-----:|----:|----:|----:|----------------------:|"
    for col_name in ring task dict; do
        case "$col_name" in
            ring) col=2; label="ring        " ;;
            task) col=3; label="task writer " ;;
            dict) col=4; label="dict writer " ;;
        esac
        awk -F '\t' -v col="$col" -v sla="$SLA_NS" -v label="$label" '
            NR > 1 && $col != "NA" && $col != "" {
                v[++n] = $col + 0
                sum += $col + 0
                if (max == "" || $col + 0 > max) max = $col + 0
                if (min == "" || $col + 0 < min) min = $col + 0
                if ($col + 0 > sla) over++
            }
            END {
                if (n == 0) { printf "| %s | 0 | NA | NA | NA | NA | NA |\n", label; exit }
                asort(v)
                p50 = v[int((n + 1) / 2)]
                printf "| %s | %d | %d | %d | %d | %d | %d |\n",
                    label, n, sum / n, p50, max, min, (over ? over : 0)
            }
        ' "$SAMPLES_TSV"
    done
    echo
    echo "## Verdict"
    echo
    awk -F '\t' -v sla="$SLA_NS" '
        NR > 1 {
            for (c = 2; c <= 4; c++) if ($c != "NA" && $c + 0 > sla) over[c]++
        }
        END {
            label[2] = "ring"; label[3] = "task writer"; label[4] = "dict writer"
            failed = 0
            for (c = 2; c <= 4; c++) {
                if (over[c] > 0) {
                    printf "- FAIL **%s** breached SLA in %d sample(s)\n", label[c], over[c]
                    failed = 1
                } else {
                    printf "- PASS %s within SLA\n", label[c]
                }
            }
            if (!failed) print "\n**All three writers stayed within the per-slice SLA throughout shell8.**"
            else         print "\n**One or more writers breached the per-slice SLA - see samples.tsv.**"
        }
    ' "$SAMPLES_TSV"
    echo
    echo "Raw per-snapshot data: samples.tsv"
} > "$REPORT"

echo
echo "Report: $REPORT"
cat "$REPORT"
