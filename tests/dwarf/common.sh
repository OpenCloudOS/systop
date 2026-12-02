# common.sh — shared helpers for DWARF unwind validation tests.
#
# Pure bash + awk. No python / jq.
# Parses `perf script` output to extract per-sample callchains for the
# fixture process (dwarf_test), then computes depth & symbol coverage.

if [[ -t 1 && -z "${NO_COLOR:-}" ]]; then
    RED='\033[0;31m'; GREEN='\033[0;32m'; YELLOW='\033[0;33m'
    CYAN='\033[0;36m'; BOLD='\033[1m'; NC='\033[0m'
else
    RED='' GREEN='' YELLOW='' CYAN='' BOLD='' NC=''
fi

log_info()  { printf "${CYAN}[INFO]${NC}  %s\n" "$*"; }
log_pass()  { printf "${GREEN}[PASS]${NC}  %s\n" "$*"; PASS_COUNT=$((PASS_COUNT+1)); }
log_fail()  { printf "${RED}[FAIL]${NC}  %s\n" "$*";  FAIL_COUNT=$((FAIL_COUNT+1)); }
log_warn()  { printf "${YELLOW}[WARN]${NC}  %s\n" "$*"; }
log_step()  { printf "\n${BOLD}==> %s${NC}\n" "$*"; }

PASS_COUNT=0
FAIL_COUNT=0

assert_ge() {
    local name="$1" min="$2" actual="$3"
    if awk -v a="$actual" -v b="$min" 'BEGIN{exit !(a+0 >= b+0)}'; then
        log_pass "$name: $actual >= $min"
    else
        log_fail "$name: $actual < $min"
    fi
}

assert_le() {
    local name="$1" max="$2" actual="$3"
    if awk -v a="$actual" -v b="$max" 'BEGIN{exit !(a+0 <= b+0)}'; then
        log_pass "$name: $actual <= $max"
    else
        log_fail "$name: $actual > $max"
    fi
}

# assert_ge_ratio NAME MULTIPLIER BASELINE ACTUAL  — ACTUAL >= BASELINE * MULTIPLIER
assert_ge_ratio() {
    local name="$1" mult="$2" base="$3" actual="$4"
    if awk -v a="$actual" -v b="$base" -v m="$mult" 'BEGIN{exit !(a+0 >= b*m+0)}'; then
        log_pass "$name: $actual >= $base × $mult"
    else
        log_fail "$name: $actual < $base × $mult"
    fi
}

# ---------------------------------------------------------------------------
# perf script parsing
# ---------------------------------------------------------------------------
#
# `perf script -F comm,pid,tid,ip,sym,dso` output, one sample:
#
#   dwarf_test 12345/12345 [003] 1234.567890:  cycles:
#       ffffffff81000000 native_write_msr+0x10 ([kernel.kallsyms])
#       ffffffff80010000 ... ([kernel.kallsyms])
#       00007fabcdef     __libc_start_main+0x... (/usr/lib/...libc-...)
#       0000401234       main+0x23 (/path/to/dwarf_test)
#       0000401260       deep_call_a+0x0  (/path/to/dwarf_test)
#       ...
#
#   <blank line separates samples>
#
# We filter to samples whose HEADER starts with the fixture comm (passed in).

# perf_script_filter_comm INPUT_FILE OUT_FILE COMM_PREFIX
#   Write only samples whose header line's first token == COMM_PREFIX.
#   Preserves the blank-line separator between samples.
perf_script_filter_comm() {
    local in="$1" out="$2" comm="$3"
    awk -v target="$comm" '
    BEGIN { keep = 0 }
    # Header line looks like: "COMM pid/tid [cpu] time: event:"
    # Identify by matching: FIRST field is a printable token and SECOND
    # field matches pid/tid pattern OR "[cpu]".
    /^[^[:space:]]/ {
        if ($1 == target) { keep = 1; print; next }
        keep = 0
        next
    }
    /^[[:space:]]*$/ {
        if (keep) { print }
        keep = 0
        next
    }
    { if (keep) print }
    ' "$in" >"$out"
}

# callchain_stats INPUT_FILE → prints: "samples total_frames max_depth deep_a deep_b deep_c hot_loop main empty"
#   - samples:      count of sample headers (every non-indented non-blank line)
#   - total_frames: total frames across all samples
#   - deep_a..main: samples containing each symbol at least once
#   - empty:        samples with zero callchain frames (DWARF unwind failure signal)
callchain_stats() {
    local in="$1"
    awk '
    BEGIN {
        samples = 0; frames = 0; max_depth = 0; empty_samples = 0
        in_sample = 0
        cur_depth = 0
        has_a = 0; has_b = 0; has_c = 0; has_h = 0; has_m = 0
        total_a = 0; total_b = 0; total_c = 0; total_h = 0; total_m = 0
    }
    function flush_sample() {
        if (!in_sample) return
        samples++
        frames += cur_depth
        if (cur_depth == 0) empty_samples++
        if (cur_depth > max_depth) max_depth = cur_depth
        total_a += has_a
        total_b += has_b
        total_c += has_c
        total_h += has_h
        total_m += has_m
        in_sample = 0
        cur_depth = 0
        has_a = 0; has_b = 0; has_c = 0; has_h = 0; has_m = 0
    }
    # Header: non-indented line with content (start of new sample)
    /^[^[:space:]]/ { flush_sample(); in_sample = 1; next }
    # Blank line: end of current sample
    /^[[:space:]]*$/ { flush_sample(); next }
    # Frame line — hex IP + optional "sym+off (dso)"
    {
        if (!in_sample) next
        cur_depth++
        if ($0 ~ /deep_call_a/) has_a = 1
        if ($0 ~ /deep_call_b/) has_b = 1
        if ($0 ~ /deep_call_c/) has_c = 1
        if ($0 ~ /hot_loop/)    has_h = 1
        if ($0 ~ /[[:space:]]main\+/ || $0 ~ /[[:space:]]main[[:space:]]/) has_m = 1
    }
    END {
        flush_sample()
        printf "%d %d %d %d %d %d %d %d %d\n", samples, frames, max_depth, total_a, total_b, total_c, total_h, total_m, empty_samples
    }
    ' "$in"
}

# avg_depth SAMPLES FRAMES → floating point avg, or 0 if no samples
avg_depth() {
    local samples="$1" frames="$2"
    awk -v s="$samples" -v f="$frames" 'BEGIN{ if (s+0 == 0) print 0; else printf "%.2f\n", f/s }'
}

# pct NUMERATOR DENOMINATOR → integer percent 0-100
pct() {
    local n="$1" d="$2"
    awk -v n="$n" -v d="$d" 'BEGIN{ if (d+0 == 0) print 0; else printf "%d\n", (n*100)/d }'
}

summary_and_exit() {
    echo
    printf "${BOLD}=== Summary ===${NC}\n"
    printf "  ${GREEN}PASS${NC} = %d\n" "$PASS_COUNT"
    printf "  ${RED}FAIL${NC} = %d\n" "$FAIL_COUNT"
    if [[ "$FAIL_COUNT" -gt 0 ]]; then
        exit 1
    fi
    exit 0
}
