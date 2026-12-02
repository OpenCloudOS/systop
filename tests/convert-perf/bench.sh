#!/usr/bin/env bash
# tests/convert-perf/bench.sh — Remote benchmark for `systop pmu convert`.
#
# Goal: establish a wall-time baseline for converting 60 seconds of PMU
# data, under three workload regimes that exercise different parts of
# the convert pipeline:
#
#   A (idle)    — minimum task events, samples bounded by exclude_idle
#   B (stress)  — CPU-saturating stress-ng, sample-heavy, low fork rate
#   C (shell)   — UnixBench shell/spawn/execl, fork/exec storm → task event heavy
#
# For each scenario:
#   1. Clean output_dir, start daemon, sleep 5s warmup
#   2. Record T_FROM, start workload
#   3. Sleep 70s (gives the 60s convert window enough headroom)
#   4. Record T_TO = T_FROM + 60s
#   5. Keep daemon running (convert via Unix socket → daemon thread)
#   6. Run `systop pmu convert` 3 times, capture:
#        - /usr/bin/time -v (wall, max RSS, CPU%)
#        - stdout/stderr (convert log lines `[convert/stage] ...`)
#   7. Stop workload
#
# Output:
#   $REPORT_DIR/
#     summary.md
#     <scene>/
#       run{1,2,3}.log         convert stdout/stderr
#       run{1,2,3}.time        /usr/bin/time -v output
#       daemon.log             daemon log captured during the run
#       window.txt             T_FROM / T_TO / pmu file path / sizes
#
# Usage: bench.sh [systop-bin] [report-dir]
set -o pipefail

SYSTOP_BIN="${1:-/usr/local/bin/systop}"
REPORT_DIR="${2:-/tmp/systop-convert-perf-$(date +%Y%m%d-%H%M%S)}"
CONFIG="/etc/systop/config.toml"
OUTPUT_DIR="$(awk -F\" '/^output_dir/ {print $2}' "$CONFIG")"
WARMUP_SEC=5
WINDOW_SEC=60
TAIL_SEC=10
CONVERT_RUNS=3
UB_DIR="/root/UnixBench"

NPROC="$(nproc)"

log()  { printf '[%s] %s\n' "$(date +%H:%M:%S)" "$*"; }
fail() { printf '[FAIL] %s\n' "$*" >&2; exit 1; }

mkdir -p "$REPORT_DIR"

[[ -x "$SYSTOP_BIN" ]] || fail "systop not found: $SYSTOP_BIN"
[[ -f "$CONFIG"   ]] || fail "config not found: $CONFIG"
[[ -n "$OUTPUT_DIR" ]] || fail "could not parse output_dir from $CONFIG"
command -v stress-ng >/dev/null || fail "stress-ng missing"
command -v /usr/bin/time >/dev/null || fail "/usr/bin/time missing"
[[ -x "$UB_DIR/Run" ]] || fail "UnixBench Run missing: $UB_DIR/Run"

log "host=$(hostname) cpus=$NPROC output_dir=$OUTPUT_DIR report=$REPORT_DIR"

WORKLOAD_PIDS=()
DAEMON_PID=""

cleanup() {
    if (( ${#WORKLOAD_PIDS[@]} )); then
        kill -TERM "${WORKLOAD_PIDS[@]}" 2>/dev/null || true
    fi
    pkill -9 -f 'UnixBench/pgms' 2>/dev/null || true
    pkill -9 -f 'UnixBench/Run'  2>/dev/null || true
    for _ in 1 2 3; do
        pkill -9 -f stress-ng    2>/dev/null || true
        sleep 1
    done
    "$SYSTOP_BIN" daemon stop >/dev/null 2>&1 || true
    touch "$REPORT_DIR/.done"
}
trap cleanup EXIT INT TERM

start_daemon_clean() {
    "$SYSTOP_BIN" daemon stop >/dev/null 2>&1 || true
    sleep 1
    rm -f "$OUTPUT_DIR"/pmu-*.pmu "$OUTPUT_DIR"/pmu-*.dict \
          "$OUTPUT_DIR"/systop-*.dat "$OUTPUT_DIR"/systop.log 2>/dev/null || true
    "$SYSTOP_BIN" daemon start --config "$CONFIG" --clean >/dev/null 2>&1 \
        || fail "daemon start failed"
    sleep 2
    DAEMON_PID="$(pgrep -f 'systop daemon start' | head -1)"
    [[ -n "$DAEMON_PID" ]] || fail "daemon PID not found"
    log "daemon started PID=$DAEMON_PID"
}

start_workload_idle()  { :; }

start_workload_stress() {
    stress-ng --cpu "$NPROC" --cpu-method matrixprod -t 600s \
        > /dev/null 2>&1 &
    WORKLOAD_PIDS+=($!)
    log "stress-ng started (cpu=$NPROC) PID=${WORKLOAD_PIDS[-1]}"
}

start_workload_shell() {
    (
        cd "$UB_DIR"
        end=$(( $(date +%s) + 600 ))
        while (( $(date +%s) < end )); do
            ./Run -i 1 -c "$NPROC" shell1 shell8 spawn execl \
                >/dev/null 2>&1 || true
        done
    ) &
    WORKLOAD_PIDS+=($!)
    log "UnixBench shell loop started PID=${WORKLOAD_PIDS[-1]}"
}

stop_workload() {
    if (( ${#WORKLOAD_PIDS[@]} )); then
        kill -TERM "${WORKLOAD_PIDS[@]}" 2>/dev/null || true
    fi
    pkill -9 -f 'UnixBench/pgms' 2>/dev/null || true
    pkill -9 -f 'UnixBench/Run'  2>/dev/null || true
    for _ in 1 2 3; do
        pkill -9 -f stress-ng 2>/dev/null || true
        sleep 1
    done
    WORKLOAD_PIDS=()
}

current_pmu_file() {
    ls -t "$OUTPUT_DIR"/pmu-*.pmu 2>/dev/null | head -1
}

run_scenario() {
    local name="$1" start_workload_fn="$2"
    local sdir="$REPORT_DIR/$name"
    mkdir -p "$sdir"
    log "=========== scenario: $name ==========="

    start_daemon_clean
    sleep "$WARMUP_SEC"

    local t_from t_to
    t_from="$(date +'%Y-%m-%d %H:%M:%S')"
    "$start_workload_fn"

    sleep "$WINDOW_SEC"
    t_to="$(date +'%Y-%m-%d %H:%M:%S')"
    sleep "$TAIL_SEC"

    local pmu="$(current_pmu_file)"
    [[ -n "$pmu" && -s "$pmu" ]] || { stop_workload; fail "no pmu file produced for $name"; }
    local dict="${pmu%.pmu}.dict"
    local pmu_sz dict_sz
    pmu_sz=$(stat -c%s "$pmu")
    dict_sz=$(stat -c%s "$dict" 2>/dev/null || echo 0)

    {
        echo "scene=$name"
        echo "t_from=$t_from"
        echo "t_to=$t_to"
        echo "pmu=$pmu  ($pmu_sz bytes)"
        echo "dict=$dict ($dict_sz bytes)"
    } > "$sdir/window.txt"

    cp -f "$OUTPUT_DIR/systop.log" "$sdir/daemon.log" 2>/dev/null || true

    log "$name pmu=$pmu size=$pmu_sz from='$t_from' to='$t_to'"

    local i
    for i in $(seq 1 "$CONVERT_RUNS"); do
        local out="$sdir/run${i}.perf.data"
        local logf="$sdir/run${i}.log"
        local timef="$sdir/run${i}.time"
        sync; echo 3 > /proc/sys/vm/drop_caches 2>/dev/null || true
        log "$name convert run #$i ..."
        RUST_LOG=info /usr/bin/time -v -o "$timef" \
            "$SYSTOP_BIN" pmu convert -i "$pmu" -o "$out" \
            --from "$t_from" --to "$t_to" \
            > "$logf" 2>&1 || log "  convert run #$i exited non-zero (see $logf)"
        rm -f "$out"
    done

    "$SYSTOP_BIN" daemon stop >/dev/null 2>&1 || true
    sleep 2
    stop_workload
    log "$name done"
}

run_scenario idle    start_workload_idle
run_scenario stress  start_workload_stress
run_scenario shell   start_workload_shell

# ---------------------------------------------------------------------------
# Summary
# ---------------------------------------------------------------------------
SUMMARY="$REPORT_DIR/summary.md"

extract_wall() { awk -F': ' '/Elapsed \(wall clock\)/ {print $NF}' "$1"; }
extract_rss()  { awk -F': ' '/Maximum resident set size/ {print $NF}' "$1"; }
extract_cpu()  { awk -F': ' '/Percent of CPU/ {print $NF}' "$1"; }

walltime_to_sec() {
    awk -F: '{ if (NF==3) print $1*3600+$2*60+$3; else if (NF==2) print $1*60+$2; else print $1 }' <<< "$1"
}

median3() {
    printf '%s\n' "$@" | sort -g | awk 'NR==2'
}

{
    printf "# systop pmu convert — performance baseline\n\n"
    printf "- date: %s\n" "$(date -Iseconds)"
    printf "- host: %s (%s CPUs)\n" "$(hostname)" "$NPROC"
    printf "- systop: %s\n" "$SYSTOP_BIN"
        printf "- config: %s (period=%s, ring_buffer_total_mb=%s)\n" \
        "$CONFIG" \
        "$(awk -F'[ =#]+' '/^period/{print $2; exit}' "$CONFIG")" \
        "$(awk -F'[ =#]+' '/^ring_buffer_total_mb/{print $2; exit}' "$CONFIG")"
    printf "- window: %ss   warmup: %ss   tail: %ss   runs/scene: %s\n" \
        "$WINDOW_SEC" "$WARMUP_SEC" "$TAIL_SEC" "$CONVERT_RUNS"
    printf "- target: convert 60s of data in <= 1.0s\n\n"

    printf "## Per-scenario summary (median of %s runs)\n\n" "$CONVERT_RUNS"
    printf "| scene | pmu MB | dict MB | wall (s) | max RSS (MB) | CPU%% |\n"
    printf "|---|---:|---:|---:|---:|---:|\n"

    for scene in idle stress shell; do
        sdir="$REPORT_DIR/$scene"
        pmu_sz=$(awk -F'[() ]+' '/^pmu=/{for(i=1;i<=NF;i++) if($i ~ /^[0-9]+$/){print $i; exit}}' "$sdir/window.txt")
        dict_sz=$(awk -F'[() ]+' '/^dict=/{for(i=1;i<=NF;i++) if($i ~ /^[0-9]+$/){print $i; exit}}' "$sdir/window.txt")
        pmu_mb=$(awk -v b="$pmu_sz" 'BEGIN{printf "%.1f", b/1048576}')
        dict_mb=$(awk -v b="$dict_sz" 'BEGIN{printf "%.1f", b/1048576}')

        secs=()
        rsss=()
        cpus=()
        for i in 1 2 3; do
            t="$(extract_wall "$sdir/run${i}.time")"
            secs+=("$(walltime_to_sec "$t")")
            rsss+=("$(extract_rss  "$sdir/run${i}.time")")
            cpus+=("$(extract_cpu  "$sdir/run${i}.time" | tr -d '%')")
        done
        wall_med=$(median3 "${secs[@]}")
        rss_med=$(median3 "${rsss[@]}")
        cpu_med=$(median3 "${cpus[@]}")
        rss_mb=$(awk -v k="$rss_med" 'BEGIN{printf "%.0f", k/1024}')

        printf "| %s | %s | %s | %s | %s | %s |\n" \
            "$scene" "$pmu_mb" "$dict_mb" "$wall_med" "$rss_mb" "$cpu_med"
    done

    printf "\n## Stage breakdown (median run, seconds)\n\n"
    printf "Stage labels are emitted by \`[convert/stage]\` log lines in convert/core.rs.\n\n"
    printf "| stage | idle | stress | shell |\n|---|---:|---:|---:|\n"

    declare -A IDLE_STAGE STRESS_STAGE SHELL_STAGE
    parse_stages_into() {
        local logf="$1" arr_name="$2"
        # shellcheck disable=SC2016
        awk '
            /\[convert\/stage\]/ {
                line=$0
                t=0
                if (match(line, /in [0-9.]+s/)) {
                    t=substr(line, RSTART+3, RLENGTH-4)
                }
                key=""
                if (line ~ /ring scan returned/)             key="ring_scan"
                else if (line ~ /dict single-pass loaded/)   key="dict_loaded"
                else if (line ~ /slot scan for survivor/)    key="slot_scan"
                else if (line ~ /snapshot-accelerated/)      key="snapshot_metadata"
                else if (line ~ /phase1 metadata scan/)      key="phase1_metadata"
                else if (line ~ /phase1 COMM synth/)         key="comm_synth"
                else if (line ~ /projection precompute/)     key="projection"
                else if (line ~ /snapshot records written/)  key="snapshot_written"
                else if (line ~ /phase2 complete/)           key="phase2"
                else if (line ~ /sample stream emit/)        key="samples_written"
                else if (line ~ /perf.data finalize done/)   key="finalize"
                if (key != "") printf "%s\t%s\n", key, t
            }
        ' "$logf"
    }

    declare -A KEYS
    for scene in idle stress shell; do
        sdir="$REPORT_DIR/$scene"
        secs=()
        for i in 1 2 3; do
            secs+=("$(walltime_to_sec "$(extract_wall "$sdir/run${i}.time")")")
        done
        # pick run with median wall as canonical run for stage breakdown
        idx_med=$(awk -v a="${secs[0]}" -v b="${secs[1]}" -v c="${secs[2]}" \
            'BEGIN{
                if ((a<=b&&b<=c)||(c<=b&&b<=a)) print 2;
                else if ((b<=a&&a<=c)||(c<=a&&a<=b)) print 1;
                else print 3;
            }')
        canonical_log="$sdir/run${idx_med}.log"
        echo "$scene canonical run = run${idx_med} ($canonical_log)" >&2
        while IFS=$'\t' read -r k v; do
            [[ -n "$k" ]] || continue
            KEYS[$k]=1
            case "$scene" in
                idle)   IDLE_STAGE[$k]="$v" ;;
                stress) STRESS_STAGE[$k]="$v" ;;
                shell)  SHELL_STAGE[$k]="$v" ;;
            esac
        done < <(parse_stages_into "$canonical_log" stage)
    done

    for k in ring_scan dict_loaded slot_scan snapshot_metadata \
             phase1_metadata comm_synth projection snapshot_written \
             phase2 samples_written finalize; do
        [[ -n "${KEYS[$k]:-}" ]] || continue
        printf "| %s | %s | %s | %s |\n" "$k" \
            "${IDLE_STAGE[$k]:--}" "${STRESS_STAGE[$k]:--}" "${SHELL_STAGE[$k]:--}"
    done

    printf "\n## Notes\n\n"
    printf "- Each scenario keeps the workload running while convert executes.\n"
    printf "- Runs are sequential; convert binary is the same across runs.\n"
    printf "- File caches are dropped (\`echo 3 > /proc/sys/vm/drop_caches\`) before each run to keep numbers worst-case-comparable.\n"
} > "$SUMMARY"

log "summary written: $SUMMARY"
echo "==== summary.md ===="
cat "$SUMMARY"
