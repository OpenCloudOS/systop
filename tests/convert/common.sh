# common.sh — shared helpers for systop daemon convert-validation scripts.
#
# Defines:
#   - logging helpers (RED/GREEN/YELLOW/BOLD)
#   - remote execution abstraction (run / run_pipe / put / fetch)
#   - perf-script parser — awk passes that count [unknown] / numeric-
#     comm / numeric-so / sample timestamps / callchain depth
#   - assertion helpers that emit PASS/WARN/FAIL and bump counters
#
# Design constraints:
#   - Pure bash + awk/grep. No Python / jq dependency.
#   - When `-H HOST` is provided, every side-effecting call routes
#     through `ssh`; file writes use `scp`. Set HOST="" for local.
#   - Parse helpers accept a LOCAL file path (post-fetch), so the
#     heavy `perf script` output is staged on the controller side.

# ---------------------------------------------------------------------------
# Colours (respect NO_COLOR + non-TTY)
# ---------------------------------------------------------------------------
if [[ -t 1 && -z "${NO_COLOR:-}" ]]; then
    RED='\033[0;31m'
    GREEN='\033[0;32m'
    YELLOW='\033[0;33m'
    CYAN='\033[0;36m'
    BOLD='\033[1m'
    NC='\033[0m'
else
    RED='' GREEN='' YELLOW='' CYAN='' BOLD='' NC=''
fi

log_info()  { printf "${CYAN}[INFO]${NC}  %s\n" "$*"; }
log_pass()  { printf "${GREEN}[PASS]${NC}  %s\n" "$*"; }
log_warn()  { printf "${YELLOW}[WARN]${NC}  %s\n" "$*"; }
log_fail()  { printf "${RED}[FAIL]${NC}  %s\n" "$*"; }
log_step()  { printf "\n${BOLD}==> %s${NC}\n" "$*"; }

# ---------------------------------------------------------------------------
# Remote execution abstraction
# ---------------------------------------------------------------------------
# All helpers honor the global HOST variable:
#   HOST=""              → execute locally
#   HOST="user@ip"       → execute via ssh / scp
#
# `SSH_OPTS` is the common flag set (BatchMode, no host-key prompt, keep-
# alive). Callers can append per-call flags in $2 if needed.

SSH_OPTS="${SSH_OPTS:--o StrictHostKeyChecking=no -o BatchMode=yes -o ServerAliveInterval=30 -o ControlMaster=auto -o ControlPath=/tmp/ssh_mux_%h_%p_%r -o ControlPersist=60}"

# remote_exec CMD
#   Run a shell command line on HOST (or locally). STDOUT/STDERR pass
#   through to the caller; exit status is preserved.
remote_exec() {
    local cmd="$1"
    if [[ -z "${HOST:-}" ]]; then
        bash -c "$cmd"
    else
        # shellcheck disable=SC2086
        ssh $SSH_OPTS "$HOST" "$cmd"
    fi
}

# remote_capture CMD  →  echoes stdout, suppresses stderr warnings from ssh
#   Useful when we want to pipe into awk locally.
remote_capture() {
    local cmd="$1"
    if [[ -z "${HOST:-}" ]]; then
        bash -c "$cmd" 2>/dev/null
    else
        # shellcheck disable=SC2086
        ssh $SSH_OPTS "$HOST" "$cmd" 2>/dev/null
    fi
}

# remote_put LOCAL REMOTE
#   Copy a file from controller to HOST, or cp locally.
remote_put() {
    local local_path="$1"
    local remote_path="$2"
    if [[ -z "${HOST:-}" ]]; then
        cp "$local_path" "$remote_path"
    else
        # shellcheck disable=SC2086
        scp $SSH_OPTS "$local_path" "$HOST:$remote_path" >/dev/null
    fi
}

# remote_fetch REMOTE LOCAL
#   Copy a file from HOST back to the controller, or cp locally.
remote_fetch() {
    local remote_path="$1"
    local local_path="$2"
    if [[ -z "${HOST:-}" ]]; then
        cp "$remote_path" "$local_path"
    else
        # shellcheck disable=SC2086
        scp $SSH_OPTS "$HOST:$remote_path" "$local_path" >/dev/null
    fi
}

# ---------------------------------------------------------------------------
# Daemon status / lifecycle (remote-aware wrappers)
# ---------------------------------------------------------------------------

snapshot_status_remote() {
    local systop_bin="$1"
    local local_out="$2"
    remote_capture "'$systop_bin' daemon status 2>&1 | sed 's/\\x1b\\[[0-9;]*m//g'" \
        > "$local_out" || true
}

# Parse an integer after `<key>:` in a status snapshot. Default 0.
#   parse_status_int FILE "dropped"        → dropped count
#   parse_status_int FILE "task_events_lost" (via special handling)
parse_dropped_local() {
    awk '/dropped=/ {
        if (match($0, /dropped=([0-9]+)/, m)) { print m[1]; exit }
    }' "$1" 2>/dev/null | head -n1
}

parse_samples_total_local() {
    # Match new format: "ring buffer [N0] ... 0 samples 0.00%"
    # Extract the number immediately before "samples"
    awk '/^[[:space:]]+ring buffer/ {
        for (i=1;i<=NF;i++) {
            if ($(i+1) == "samples" && $i ~ /^[0-9,]+$/)
                { gsub(/,/, "", $i); s+=$i }
        }
    } END { print s+0 }' "$1" 2>/dev/null | head -n1
}

# Per-thread avg slice (ns); 0 if not reported.
parse_avg_slice_ns_local() {
    local file="$1"
    local key="$2"
    awk -v key="$key" '
        $0 ~ "^[[:space:]]*" key ":" {
            if (match($0, /avg[[:space:]]+([0-9]+)ns\/slice/, m)) {
                print m[1]; exit
            }
        }
    ' "$file" 2>/dev/null | head -n1
}

ensure_daemon_stopped_remote() {
    local systop_bin="$1"
    remote_exec "'$systop_bin' daemon stop >/dev/null 2>&1 || true; sleep 2; \
                 pkill -x \$(basename '$systop_bin') 2>/dev/null || true; sleep 1"
}

# Start daemon with `--clean` and return its PID on stdout. Non-zero
# exit code means the daemon failed to come up within a short window.
start_daemon_remote() {
    local systop_bin="$1"
    local config="$2"
    local start_rc
    remote_exec "'$systop_bin' daemon start -c '$config' --clean >/dev/null 2>&1" || {
        log_fail "daemon start failed on ${HOST:-local}" >&2
        return 1
    }
    # Wait up to 10s for the daemon to answer `status`.
    local pid="" tries=0
    while (( tries < 10 )); do
        sleep 1
        pid=$(remote_capture "'$systop_bin' daemon status 2>&1 | sed 's/\\x1b\\[[0-9;]*m//g' \
              | awk '/^systop daemon is running/ {
                  if (match(\$0, /PID[[:space:]]+([0-9]+)/, m)) print m[1]; exit
              }'" | head -n1 | tr -d '[:space:]')
        if [[ "$pid" =~ ^[0-9]+$ ]]; then
            echo "$pid"
            return 0
        fi
        tries=$(( tries + 1 ))
    done
    log_fail "daemon started but PID not reported after 10s" >&2
    return 1
    # Kept for reference: in sample_stress.sh the wait is a flat sleep;
    # here we poll to tolerate slow remote daemons.
    : "$start_rc"
}

# ---------------------------------------------------------------------------
# perf script parser — awk-only, strict counting
# ---------------------------------------------------------------------------
# `perf script` default output layout (one header line per sample, one
# callchain frame per subsequent line, blank-line-separated):
#
#   <comm> <pid>/<tid> [<cpu>] <time>: <period> <event>:
#             <addr> <symbol>+<off> (<dso>)
#             <addr> <symbol>+<off> (<dso>)
#
# `comm` is always the first field; `pid/tid` is field 2 with the `/`
# separator. `time` is field 4 in the form `123456.789012:` (seconds
# with 6-digit ns, colon-terminated).
#
# We classify comm:
#   - `unknown_comm`   when comm == "[unknown]"   (rare — kernel sample
#                      with no task resolved)
#   - `numeric_comm`   when comm is all digits (= PID-as-comm, i.e.
#                      daemon never received an MMAP2/COMM for this
#                      pid; this is the exact failure mode command.md
#                      asks us to rule out)
#
# Callchain frames: each frame carries `(dso)` in parentheses. We
# classify dso as:
#   - `unknown_dso`    when dso == "[unknown]"
#   - `numeric_dso`    shouldn't happen in canonical output; included
#                      as a defensive signal in case dso resolution
#                      falls back to ip-as-string.
#
# A sample is counted as `has_callchain` if it has at least one frame
# line (non-blank, leading whitespace) before the next blank.

# Count unknown/numeric comm and total samples in a perf-script dump.
# Prints a space-separated tuple:
#     total_samples unknown_comm numeric_comm
count_comm_stats() {
    local script_file="$1"
    awk '
        # New sample header: starts a non-blank line whose second field
        # matches pid or pid/tid. We anchor on this tuple to avoid
        # misclassifying callchain frames that happen to start with
        # a decimal address (addresses are hex with `0x` prefix in
        # perf-script default).
        /^[^[:space:]]/ && $2 ~ /^[0-9]+(\/[0-9]+)?$/ {
            total++;
            comm = $1;
            if (comm == "[unknown]")        { unknown++ }
            else if (comm ~ /^:[0-9]+$/)    { unknown++ }   # perf 5.4 fallback for missing COMM: ":<pid>"
            else if (comm ~ /^[0-9]+$/)     { numeric++ }
        }
        END { printf "%d %d %d\n", total+0, unknown+0, numeric+0 }
    ' "$script_file"
}

# Count callchain frames + unknown/numeric dso across all samples.
# Also reports samples_with_callchain (at least one frame line).
#
# Output:  total_frames unknown_dso numeric_dso samples_with_cc
count_dso_stats() {
    local script_file="$1"
    awk '
        BEGIN { in_frames = 0; cc_flag = 0 }
        # Blank line — sample boundary.
        /^[[:space:]]*$/ { if (cc_flag) samples_with_cc++; in_frames = 0; cc_flag = 0; next }
        # Sample header line.
        /^[^[:space:]]/ && $2 ~ /^[0-9]+(\/[0-9]+)?$/ {
            in_frames = 1; cc_flag = 0; next
        }
        # Frame line — must be indented and come after a header.
        in_frames && /^[[:space:]]+/ {
            total_frames++;
            cc_flag = 1;
            # Extract dso from trailing `(...)`.
            if (match($0, /\(([^()]*)\)[[:space:]]*$/, m)) {
                dso = m[1]
                if (dso == "[unknown]")     { unknown++ }
                else if (dso ~ /^[0-9]+$/)  { numeric++ }
            }
        }
        END {
            # Flush final sample if the file did not end with a blank line.
            if (cc_flag) samples_with_cc++;
            printf "%d %d %d %d\n", total_frames+0, unknown+0, numeric+0, samples_with_cc+0
        }
    ' "$script_file"
}

# Extract min/max sample timestamp (nanoseconds since daemon start) from
# perf-script output. perf prints timestamps as "<secs>.<nsec>:"; we
# convert to pure ns. If no samples, prints `0 0`.
sample_time_range_ns() {
    local script_file="$1"
    awk '
        /^[^[:space:]]/ && $2 ~ /^[0-9]+(\/[0-9]+)?$/ {
            # time token is field 4 for default perf-script output,
            # field 3 when perf omits cpu. Handle both.
            for (i=3; i<=5; i++) {
                if ($i ~ /^[0-9]+\.[0-9]+:$/) {
                    t = $i; sub(/:$/, "", t);
                    # split secs.ns_frac
                    split(t, a, ".")
                    # perf default uses 6 decimal places (µs), but may
                    # emit 9 (ns). Normalize by padding/truncating to 9.
                    frac = a[2]
                    while (length(frac) < 9) frac = frac "0"
                    frac = substr(frac, 1, 9)
                    ns = a[1] * 1000000000 + frac + 0
                    if (seen == 0 || ns < mn) mn = ns
                    if (seen == 0 || ns > mx) mx = ns
                    seen = 1
                    break
                }
            }
        }
        END { if (seen) printf "%s %s\n", mn, mx; else print "0 0" }
    ' "$script_file"
}

# ---------------------------------------------------------------------------
# Assertion helpers — each emits PASS/WARN/FAIL and bumps the
# caller's FAIL_COUNT / WARN_COUNT variables.
# ---------------------------------------------------------------------------

# assert_eq VALUE EXPECTED "label"
assert_eq() {
    local value="$1" expected="$2" label="$3"
    if [[ "$value" == "$expected" ]]; then
        log_pass "$label = $expected"
    else
        log_fail "$label = $value (expected $expected)"
        FAIL_COUNT=$(( FAIL_COUNT + 1 ))
    fi
}

# assert_le_int VALUE BUDGET "label"
assert_le_int() {
    local value="$1" budget="$2" label="$3"
    if (( value <= budget )); then
        log_pass "$label = $value ≤ $budget"
    else
        log_fail "$label = $value > $budget"
        FAIL_COUNT=$(( FAIL_COUNT + 1 ))
    fi
}

# assert_gt_int VALUE THRESHOLD "label"
assert_gt_int() {
    local value="$1" thr="$2" label="$3"
    if (( value > thr )); then
        log_pass "$label = $value > $thr"
    else
        log_fail "$label = $value ≤ $thr (expected > $thr)"
        FAIL_COUNT=$(( FAIL_COUNT + 1 ))
    fi
}

# assert_ratio_le VAL TOTAL PCT_BUDGET "label"
#   PASS when VAL/TOTAL * 100 ≤ PCT_BUDGET, else FAIL.
#   TOTAL == 0 is reported as WARN (can't compute).
assert_ratio_le() {
    local val="$1" total="$2" pct="$3" label="$4"
    if (( total == 0 )); then
        log_warn "$label: total = 0, can't compute ratio"
        WARN_COUNT=$(( WARN_COUNT + 1 ))
        return
    fi
    local ok pct_actual
    pct_actual=$(awk -v v="$val" -v t="$total" 'BEGIN { printf "%.3f", v*100.0/t }')
    ok=$(awk -v p="$pct_actual" -v b="$pct" 'BEGIN { print (p <= b) ? "1" : "0" }')
    if [[ "$ok" == "1" ]]; then
        log_pass "$label = $val/$total (${pct_actual}%) ≤ ${pct}%"
    else
        log_fail "$label = $val/$total (${pct_actual}%) > ${pct}%"
        FAIL_COUNT=$(( FAIL_COUNT + 1 ))
    fi
}

# ---------------------------------------------------------------------------
# Config mirroring — parse the daemon's TOML and emit a perf record
# command-line that samples the same event / period / exclude-masks.
# ---------------------------------------------------------------------------
#
# We intentionally use plain awk on the TOML rather than a real parser:
#   1. the file is hand-written and we only care about a handful of scalar
#      keys inside `[pmu]`,
#   2. adding a python/toml dependency for a test harness is pointless.
#
# If the operator uses an exotic layout (inline tables, array-of-tables),
# the fallback is to pass the values explicitly via -e/-P/-F command-line
# flags in daemon_convert.sh.

# parse_pmu_field_remote CONFIG_PATH KEY → value (string, may be empty)
#
# Returns the raw RHS of `<KEY> = <value>` inside `[pmu]`, stripped of
# leading/trailing whitespace, surrounding quotes, and inline comments.
# Prints nothing if the key is absent.
parse_pmu_field_remote() {
    local config_path="$1"
    local key="$2"
    remote_capture "awk -v key='$key' '
        /^\[[^]]+\][[:space:]]*$/ {
            section = \$0
            sub(/^\[/, \"\", section); sub(/\][[:space:]]*$/, \"\", section)
            next
        }
        section == \"pmu\" && \$0 ~ \"^[[:space:]]*\" key \"[[:space:]]*=\" {
            v = \$0
            sub(/^[^=]*=[[:space:]]*/, \"\", v)
            sub(/[[:space:]]*#.*$/, \"\", v)
            gsub(/\"/, \"\", v)
            sub(/[[:space:]]+$/, \"\", v)
            print v
            exit
        }
    ' '$config_path'"
}

# build_perf_record_args CONFIG_PATH → stdout: perf record CLI flags
#
# Reads `[pmu].mode / period / freq / event / exclude_idle / exclude_guest`
# from the remote config.toml and composes the matching `perf record`
# flag string. `-k CLOCK_REALTIME` is always set so timestamps align
# with systop's `realtime_offset_ns`. `-g` enables frame-pointer
# callchain so we can compare `samples_with_callchain` fairly.
build_perf_record_args() {
    local config_path="$1"
    local mode event period freq excl_idle excl_guest
    mode=$(parse_pmu_field_remote "$config_path" "mode")
    event=$(parse_pmu_field_remote "$config_path" "event")
    period=$(parse_pmu_field_remote "$config_path" "period")
    freq=$(parse_pmu_field_remote "$config_path" "freq")
    excl_idle=$(parse_pmu_field_remote "$config_path" "exclude_idle")
    excl_guest=$(parse_pmu_field_remote "$config_path" "exclude_guest")

    mode="${mode:-freq}"
    event="${event:-cycles}"
    period="${period:-10000000}"
    freq="${freq:-99}"
    excl_idle="${excl_idle:-false}"
    excl_guest="${excl_guest:-false}"

    local -a args=()
    args+=("-a")                      # system-wide
    args+=("-g")                      # callchain (fp)
    # NOTE: Do NOT pass `-k`. `perf_event_open(use_clockid)` only accepts
    # a subset of clockids and the exact subset depends on the kernel
    # version. On CI hosts with perf 5.4 + distro kernels, both
    # `-k realtime` and `-k tai` fail with `wrong clockid`. `pmu convert`
    # sets `attr.clockid = CLOCK_REALTIME` internally but `perf record`
    # defaults to CLOCK_MONOTONIC. This only affects the absolute
    # timestamp *display* in `perf script`, not sample counts / comm
    # resolution / callchain depth, which are what this script
    # actually compares.

    # Event + sampling rate. `systop` uses `event:` mnemonics that align
    # with perf's `cycles`/`instructions`/`cache-misses`/`branch-misses`.
    local ev_expr="$event"

    # exclude modifiers (applied to the event).
    # TOML booleans come through as the literal string "true" / "false".
    #
    # PERF MODIFIER SEMANTICS (counter-intuitive):
    #   :G  →  guest-only  (sets kernel's `exclude_host = 1`)
    #   :H  →  host-only   (sets kernel's `exclude_guest = 1`)
    # So to mirror daemon's `exclude_guest = true` (i.e. skip
    # samples taken inside VM guests while the host is running
    # them), we append `:H` to the event.
    if [[ "$excl_guest" == "true" ]]; then
        ev_expr="${ev_expr}:H"   # host-only (skip guest samples)
    fi
    # exclude_idle is a no-op in perf_events uapi (we rely on the kernel
    # idle-task being filtered via attr.exclude_idle, but `perf record`
    # has no CLI surface for it beyond `:I`, which flips the opposite
    # bit in some kernels). Capture it in the metadata log so the report
    # can flag disagreement; do NOT inject `:I` into the expression.

    if [[ "$mode" == "period" ]]; then
        args+=("-e" "$ev_expr" "-c" "$period")
    else
        args+=("-e" "$ev_expr" "-F" "$freq")
    fi

    printf '%s\n' "${args[@]}"
}

# ---------------------------------------------------------------------------
# perf.data dual-analysis — extract per-comm sample counts and
# callchain-coverage so the two files can be compared side-by-side.
# ---------------------------------------------------------------------------

# perf_script_per_comm SCRIPT_FILE → lines "<count> <comm>" sorted desc
#
# Counts samples grouped by comm. One line per distinct comm. This is
# the same header-line grammar as count_comm_stats, just with a
# different aggregation.
perf_script_per_comm() {
    local script_file="$1"
    awk '
        /^[^[:space:]]/ && $2 ~ /^[0-9]+(\/[0-9]+)?$/ {
            n[$1]++
        }
        END { for (c in n) printf "%d %s\n", n[c], c }
    ' "$script_file" | sort -k1,1 -rn
}

# callchain_coverage_pct SCRIPT_FILE → "NN.NN" (percent, 2dp)
#
# A sample has a callchain if at least one indented frame line follows
# its header before the blank-line separator. Returns "0.00" on empty.
callchain_coverage_pct() {
    local script_file="$1"
    awk '
        BEGIN { in_frames = 0; cc_flag = 0 }
        /^[[:space:]]*$/ { if (cc_flag) with_cc++; in_frames = 0; cc_flag = 0; next }
        /^[^[:space:]]/ && $2 ~ /^[0-9]+(\/[0-9]+)?$/ {
            total++; in_frames = 1; cc_flag = 0; next
        }
        in_frames && /^[[:space:]]+/ { cc_flag = 1 }
        END {
            if (cc_flag) with_cc++
            if (total == 0) { print "0.00"; exit }
            printf "%.2f\n", with_cc * 100.0 / total
        }
    ' "$script_file"
}

# top_n_comms_set COMM_FILE N → space-separated comm names (no counts)
#
# Input: `perf_script_per_comm` output. Takes first N lines' comm field.
top_n_comms_set() {
    local comm_file="$1"
    local n="$2"
    head -n "$n" "$comm_file" | awk '{ print $2 }' | sort
}

# set_equal SET_A SET_B → 0 if line-equal (already sorted), 1 otherwise.
set_equal() {
    diff -q <(printf '%s\n' "$1") <(printf '%s\n' "$2") >/dev/null 2>&1
}

# assert_ratio_within LHS RHS LO HI "label"
#   PASS when LHS/RHS is in [LO, HI] (float). RHS == 0 → FAIL.
assert_ratio_within() {
    local lhs="$1" rhs="$2" lo="$3" hi="$4" label="$5"
    if (( rhs == 0 )); then
        log_fail "$label: denominator = 0 (got lhs=$lhs)"
        FAIL_COUNT=$(( FAIL_COUNT + 1 ))
        return
    fi
    local ratio ok
    ratio=$(awk -v l="$lhs" -v r="$rhs" 'BEGIN { printf "%.4f", l/r }')
    ok=$(awk -v x="$ratio" -v lo="$lo" -v hi="$hi" \
            'BEGIN { print (x >= lo && x <= hi) ? "1" : "0" }')
    if [[ "$ok" == "1" ]]; then
        log_pass "$label: $lhs / $rhs = $ratio ∈ [$lo, $hi]"
    else
        log_fail "$label: $lhs / $rhs = $ratio ∉ [$lo, $hi]"
        FAIL_COUNT=$(( FAIL_COUNT + 1 ))
    fi
}

# assert_abs_diff_le LHS_PCT RHS_PCT MAX_PP "label"
#   PASS when |LHS - RHS| ≤ MAX_PP (all in percent).
assert_abs_diff_le() {
    local lhs="$1" rhs="$2" max_pp="$3" label="$4"
    local diff ok
    diff=$(awk -v l="$lhs" -v r="$rhs" 'BEGIN { d = l - r; if (d < 0) d = -d; printf "%.2f", d }')
    ok=$(awk -v d="$diff" -v m="$max_pp" 'BEGIN { print (d <= m) ? "1" : "0" }')
    if [[ "$ok" == "1" ]]; then
        log_pass "$label: |$lhs - $rhs| = ${diff}pp ≤ ${max_pp}pp"
    else
        log_fail "$label: |$lhs - $rhs| = ${diff}pp > ${max_pp}pp"
        FAIL_COUNT=$(( FAIL_COUNT + 1 ))
    fi
}
