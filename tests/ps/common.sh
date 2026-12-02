# common.sh — shared helpers for `systop pmu ps` CLI / dump tests.
#
# Pure bash + awk/grep. No jq / python dependency.
# JSON is fed to awk over stdin: `awk -v json=<1MB>` exceeds ARG_MAX.
# All assertions increment PASS/FAIL counters and print a colored line.

if [[ -t 1 && -z "${NO_COLOR:-}" ]]; then
    RED='\033[0;31m'; GREEN='\033[0;32m'; YELLOW='\033[0;33m'
    CYAN='\033[0;36m'; BOLD='\033[1m'; NC='\033[0m'
else
    RED='' GREEN='' YELLOW='' CYAN='' BOLD='' NC=''
fi

log_info()  { printf "${CYAN}[INFO]${NC}  %s\n" "$*"; }
log_pass()  { printf "${GREEN}[PASS]${NC}  %s\n" "$*"; PASS_COUNT=$((PASS_COUNT+1)); }
log_fail()  { printf "${RED}[FAIL]${NC}  %s\n" "$*";  FAIL_COUNT=$((FAIL_COUNT+1)); }
log_step()  { printf "\n${BOLD}==> %s${NC}\n" "$*"; }

PASS_COUNT=0
FAIL_COUNT=0

# assert_eq NAME EXPECTED ACTUAL
assert_eq() {
    local name="$1" expected="$2" actual="$3"
    if [[ "$expected" == "$actual" ]]; then
        log_pass "$name: $actual"
    else
        log_fail "$name: expected=[$expected] actual=[$actual]"
    fi
}

# assert_ge NAME MIN ACTUAL
assert_ge() {
    local name="$1" min="$2" actual="$3"
    if [[ "$actual" -ge "$min" ]]; then
        log_pass "$name: $actual >= $min"
    else
        log_fail "$name: $actual < $min"
    fi
}

# assert_le NAME MAX ACTUAL
assert_le() {
    local name="$1" max="$2" actual="$3"
    if [[ "$actual" -le "$max" ]]; then
        log_pass "$name: $actual <= $max"
    else
        log_fail "$name: $actual > $max"
    fi
}

# assert_match NAME PATTERN INPUT (grep -E)
assert_match() {
    local name="$1" pattern="$2" input="$3"
    if grep -qE -- "$pattern" <<<"$input"; then
        log_pass "$name: pattern matched"
    else
        log_fail "$name: pattern [$pattern] not found"
    fi
}

# assert_not_match NAME PATTERN INPUT
assert_not_match() {
    local name="$1" pattern="$2" input="$3"
    if grep -qE -- "$pattern" <<<"$input"; then
        log_fail "$name: unexpected pattern [$pattern] found"
    else
        log_pass "$name: pattern [$pattern] not present"
    fi
}

# assert_cmd_fails NAME COMMAND...  (invokes via "$@", asserts non-zero exit)
assert_cmd_fails() {
    local name="$1"; shift
    if "$@" >/dev/null 2>&1; then
        log_fail "$name: command unexpectedly succeeded"
    else
        log_pass "$name: command failed as expected"
    fi
}

# json_field JSON_TEXT JSONPATH (tiny extractor, only handles flat fields we emit)
#   usage: json_field "$JSON" '.summary.process_count'
# Supports .summary.<key> and .processes[N].<key>.
# No escaping / nested arrays except the flat tids[].
json_field() {
    local json="$1" path="$2"
    printf '%s\n' "$json" | awk -v path="$path" '
    { if (NR == 1) json = $0; else json = json $0 }
    END {
        # parse path like ".summary.process_count" or ".processes[0].pid"
        sub(/^\./, "", path)
        if (match(path, /^summary\.[a-z_]+$/)) {
            key = substr(path, 9)
            # find "summary":{ ... } block then "<key>":VALUE
            n = index(json, "\"summary\":{")
            if (n == 0) { exit 1 }
            blk = substr(json, n)
            if (match(blk, "\"" key "\":\"[^\"]*\"")) {
                v = substr(blk, RSTART, RLENGTH)
                sub("^\"" key "\":\"", "", v); sub(/"$/, "", v)
                print v; exit
            }
            if (match(blk, "\"" key "\":-?[0-9]+")) {
                v = substr(blk, RSTART, RLENGTH)
                sub("^\"" key "\":", "", v)
                print v; exit
            }
            exit 1
        }
        if (match(path, /^processes\[[0-9]+\]\.[a-z_]+$/)) {
            idx = path; sub(/^processes\[/, "", idx); sub(/\].*/, "", idx)
            key = path; sub(/^processes\[[0-9]+\]\./, "", key)
            # walk through processes array, return idx-th element
            n = index(json, "\"processes\":[")
            if (n == 0) { exit 1 }
            rest = substr(json, n + length("\"processes\":["))
            # split on "},{" — works because our writer has no nested objects
            count = 0
            while (length(rest) > 0) {
                end = index(rest, "},{")
                if (end == 0) {
                    elem = rest
                    rest = ""
                } else {
                    elem = substr(rest, 1, end - 1) "}"
                    rest = "{" substr(rest, end + 2)
                }
                if (count == idx + 0) {
                    if (match(elem, "\"" key "\":\"[^\"]*\"")) {
                        v = substr(elem, RSTART, RLENGTH)
                        sub("^\"" key "\":\"", "", v); sub(/"$/, "", v)
                        print v; exit
                    }
                    if (match(elem, "\"" key "\":-?[0-9]+")) {
                        v = substr(elem, RSTART, RLENGTH)
                        sub("^\"" key "\":", "", v)
                        print v; exit
                    }
                    exit 1
                }
                count++
            }
            exit 1
        }
        exit 1
    }'
}

# count_json_processes JSON — how many objects inside .processes[]
count_json_processes() {
    local json="$1"
    printf '%s\n' "$json" | awk '
    { if (NR == 1) json = $0; else json = json $0 }
    END {
        n = index(json, "\"processes\":[")
        if (n == 0) { print 0; exit }
        rest = substr(json, n + length("\"processes\":["))
        # trim trailing ]}
        sub(/\][[:space:]]*}[[:space:]]*$/, "", rest)
        if (length(rest) == 0) { print 0; exit }
        c = 1
        while (match(rest, /\},\{/)) {
            c++
            rest = substr(rest, RSTART + RLENGTH)
        }
        print c
    }'
}

# count_text_rows TEXT — number of data rows in text dump (excl. header lines)
count_text_rows() {
    local text="$1"
    grep -cE '^[[:space:]]*[0-9]+[[:space:]]+[0-9]+[[:space:]]+[0-9]+' <<<"$text" || true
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
