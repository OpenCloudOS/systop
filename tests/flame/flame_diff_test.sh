#!/usr/bin/env bash
# Regression test: `systop pmu flame` vs the upstream Perl pipeline.
#
#   perf script | stackcollapse-perf.pl | flamegraph.pl
#
# The two reference scripts are vendored in reference/ so this test is
# self-contained and keeps working as a regression gate even if the machine has
# no FlameGraph checkout. Override them via env vars to diff against a
# different upstream revision:
#
#   COLLAPSE_PL=/path/to/stackcollapse-perf.pl \
#   FLAME_PL=/path/to/flamegraph.pl \
#     bash tests/flame/flame_diff_test.sh
#
# Stage 1 (folded stacks) is compared byte-for-byte.
#
# Stage 2 (SVG) is compared as a sorted multiset of lines, because
# flamegraph.pl emits frame <g> elements in Perl hash order, which Perl
# randomizes per process (5.18+). Two flamegraph.pl runs on the same input do
# not match each other byte-for-byte either -- verify with:
#   perl flamegraph.pl in.folded | md5sum   (twice)
# Sorted-line equality is therefore the strongest available invariant, and it
# proves every frame's geometry, fill, title and label are identical.
#
# Exit code 0 means every case matched; 1 means a regression; 2 means the
# prerequisites are missing.
#
# Usage: tests/flame/flame_diff_test.sh [/path/to/systop]
set -uo pipefail

TEST_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "$TEST_DIR/../.." && pwd)"
SYSTOP_BIN="${1:-}"
if [[ -z "$SYSTOP_BIN" ]]; then
    for cand in \
        "$REPO_ROOT/target/x86_64-unknown-linux-musl/release/systop" \
        "$REPO_ROOT/target/release/systop"; do
        [[ -x "$cand" ]] && SYSTOP_BIN="$cand" && break
    done
fi
COLLAPSE_PL="${COLLAPSE_PL:-$TEST_DIR/reference/stackcollapse-perf.pl}"
FLAME_PL="${FLAME_PL:-$TEST_DIR/reference/flamegraph.pl}"

RED=$'\e[31m'; GRN=$'\e[32m'; YLW=$'\e[33m'; RST=$'\e[0m'
pass_n=0; fail_n=0; skip_n=0
ok()   { echo "  ${GRN}PASS${RST} $*"; ((pass_n++)); }
bad()  { echo "  ${RED}FAIL${RST} $*"; ((fail_n++)); }
skip() { echo "  ${YLW}SKIP${RST} $*"; ((skip_n++)); }

if [[ -z "$SYSTOP_BIN" || ! -x "$SYSTOP_BIN" ]]; then
    echo "${RED}systop binary not found${RST} — build it first:" >&2
    echo "  cargo build --release --target x86_64-unknown-linux-musl" >&2
    echo "or pass the path: $0 /path/to/systop" >&2
    exit 2
fi
for req in "$COLLAPSE_PL" "$FLAME_PL"; do
    if [[ ! -f "$req" ]]; then
        echo "${RED}missing reference script:${RST} $req" >&2
        exit 2
    fi
done
command -v perl >/dev/null || { echo "${RED}perl not found${RST}" >&2; exit 2; }

echo "systop:    $SYSTOP_BIN"
echo "reference: $COLLAPSE_PL"
echo "           $FLAME_PL"
echo "perl:      $(perl -e 'print $^V')"
echo

WORK="$(mktemp -d)"
trap 'rm -rf "$WORK"' EXIT
IN="$WORK/in"; mkdir -p "$IN"

# ---------------------------------------------------------------------------
# Test corpus: realistic `perf script` output exercising each code path.
# ---------------------------------------------------------------------------

cat > "$IN/basic.script" <<'EOF'
swapper     0 [000] 158665.570607: cpu-clock:
	ffffffff8103ce3b native_safe_halt ([kernel.kallsyms])
	ffffffff8101c6a3 default_idle ([kernel.kallsyms])
	ffffffff81013236 cpu_idle ([kernel.kallsyms])
	ffffffff815bf03e rest_init ([kernel.kallsyms])
	ffffffff81aebbfe start_kernel ([kernel.kallsyms].init.text)

swapper     0 [001] 158665.570700: cpu-clock:
	ffffffff8101c6a3 default_idle ([kernel.kallsyms])
	ffffffff81013236 cpu_idle ([kernel.kallsyms])
	ffffffff815bf03e rest_init ([kernel.kallsyms])
	ffffffff81aebbfe start_kernel ([kernel.kallsyms].init.text)

stress-ng-cpu 4021 [002] 158666.100000: 1000000 cycles:
	000000000042f5a0 matrix_prod (/usr/bin/stress-ng)
	000000000040a1b0 stress_cpu (/usr/bin/stress-ng)
	00007f6d2148eb25 __libc_start_main+0xd5 (/lib64/libc-2.33.so)

stress-ng-cpu 4021 [002] 158666.200000: 1000000 cycles:
	000000000042f5c8 matrix_prod (/usr/bin/stress-ng)
	000000000040a1b0 stress_cpu (/usr/bin/stress-ng)
	00007f6d2148eb25 __libc_start_main+0xd5 (/lib64/libc-2.33.so)

EOF

cat > "$IN/offsets_unknown.script" <<'EOF'
a.out 35081 252436.005167: 667783 cycles:
	          408ebb some_method_name+0x8b (/full/path/to/a.out)
	          4069f5 main+0x935 (/full/path/to/a.out)
	    7f6d2148eb25 __libc_start_main+0xd5 (/lib64/libc-2.33.so)

a.out 35081 252435.738165: 306459 cycles:
	    7f6d213c2750 [unknown] (/usr/lib64/libkmod.so.2.3.6)
	    7ffc71ee9580 [unknown] ([unknown])

a.out 35081 252435.718940: 247984 cycles:
	ffffffff814f9302 up_write+0x32 ([kernel.kallsyms])
	    7f6d215ca51b __strlen_avx2+0x4b (/lib64/libc-2.33.so)

EOF

cat > "$IN/cpp_go_java.script" <<'EOF'
worker 1001 100.000001: 1 cycles:
	     7f0 std::vector<int>::push_back(int const&) (/bin/worker)
	     7f1 (anonymous namespace)::helper(int) (/bin/worker)
	     7f2 main (/bin/worker)

worker 1001 100.000002: 1 cycles:
	     7f3 net/http.(*Client).Do (/bin/worker)
	     7f2 main (/bin/worker)

java 12688/12764 6544038.708352: 10309278 cpu-clock:
	    7f722d142778 Ljava/io/PrintStream;::print (/tmp/perf-19982.map)
	    7f722d000000 Lorg/mozilla/javascript/ContextFactory;.call(Lorg/mozilla/javascript/ContextAction;)Ljava/lang/Object; (/tmp/perf-19982.map)
	    8c3453 tcp_sendmsg (/lib/modules/4.3.0-rc1-virtual/build/vmlinux)

V8 WorkerThread 24636/25607 [000] 94564.109216: 100 cycles:
	    13a80b608e0a RegExp:[&<>"'] (/tmp/perf-7539.map)
	    13a80b600000 outer->middle->inner (/tmp/perf-7539.map)

EOF

cat > "$IN/mixed_events.script" <<'EOF'
app 2001 [003] 200.000001: 1 cycles:
	     7f0 hot_path (/bin/app)
	     7f1 main (/bin/app)

app 2001 [003] 200.000002: 1 instructions:
	     7f0 other_path (/bin/app)
	     7f1 main (/bin/app)

app 2001 [003] 200.000003: 1 cycles:
	     7f0 hot_path (/bin/app)
	     7f1 main (/bin/app)

EOF

# Wide/deep graph: forces label truncation, comma grouping and pruning.
{
    for i in $(seq 1 60); do
        printf 'bigapp %d [000] 300.%06d: %d cycles:\n' \
            $((3000 + i % 7)) "$i" $((10000 * i))
        printf '\t%012x a_very_long_function_name_that_will_definitely_be_truncated_%d (/bin/bigapp)\n' \
            $((0x400000 + i)) $((i % 5))
        printf '\t%012x middle_layer_%d (/bin/bigapp)\n' $((0x410000 + i % 3)) $((i % 3))
        printf '\t%012x main (/bin/bigapp)\n' $((0x420000))
        printf '\n'
    done
} > "$IN/wide.script"

# Malformed / edge-case input.
cat > "$IN/edge.script" <<'EOF'
# cmdline : /usr/bin/perf record -a -g -F 997 sleep 60
# hostname : testhost
proc-one 100 [000] 1.000001: 1 cycles:
	     7f0 foo (bar) (/bin/proc-one)
	     7f1 has;semicolon (/bin/proc-one)

proc-one 100 [000] 1.000002: 1 cycles:
	     7f0 (comm-like-line)
	     7f1 real_frame (/bin/proc-one)

EOF

# ---------------------------------------------------------------------------
# Stage 1: folded stacks must match byte-for-byte
# ---------------------------------------------------------------------------
echo "== stage 1: stackcollapse-perf.pl equivalence (byte-exact) =="

collapse_cases=(
    "basic.script|"
    "basic.script|--kernel"
    "basic.script|--all"
    "basic.script|--pid"
    "basic.script|--tid"
    "offsets_unknown.script|"
    "offsets_unknown.script|--addrs"
    "offsets_unknown.script|--kernel"
    "cpp_go_java.script|"
    "cpp_go_java.script|--all"
    "cpp_go_java.script|--jit --tid"
    "mixed_events.script|"
    "mixed_events.script|--event-filter=instructions"
    "wide.script|"
    "wide.script|--all --pid"
    "edge.script|"
)

# Map Perl flags to the systop equivalents.
systop_collapse_flags() {
    local out=""
    for f in $1; do
        case "$f" in
            --event-filter=*) out+=" --event-filter ${f#--event-filter=}" ;;
            *) out+=" $f" ;;
        esac
    done
    echo "$out"
}

for case in "${collapse_cases[@]}"; do
    file="${case%%|*}"; flags="${case#*|}"
    tag="$file [${flags:-default}]"
    perl "$COLLAPSE_PL" $flags "$IN/$file" > "$WORK/perl.folded" 2>"$WORK/perl.err"
    # shellcheck disable=SC2046
    "$SYSTOP_BIN" pmu flame --input "$IN/$file" --collapse-only --output - \
        $(systop_collapse_flags "$flags") > "$WORK/rust.folded" 2>"$WORK/rust.err"
    n_stacks=$(wc -l < "$WORK/perl.folded")
    if [[ "$n_stacks" -eq 0 ]]; then
        # Guard against a vacuous pass: if the reference pipeline folded
        # nothing, the corpus is malformed rather than the comparison green.
        bad "collapse $tag (reference produced 0 stacks -- corpus bug)"
        head -2 "$WORK/perl.err" | sed 's/^/        /'
    elif cmp -s "$WORK/perl.folded" "$WORK/rust.folded"; then
        ok "collapse $tag ($n_stacks stacks)"
    else
        bad "collapse $tag"
        diff "$WORK/perl.folded" "$WORK/rust.folded" | head -8 | sed 's/^/        /'
    fi
done

# ---------------------------------------------------------------------------
# Stage 2: SVG must match as a sorted multiset of lines
# ---------------------------------------------------------------------------
echo "== stage 2: flamegraph.pl equivalence (sorted-line exact) =="

# Sanity: prove upstream itself is not byte-reproducible, so the reader knows
# why this stage does not use cmp.
perl "$COLLAPSE_PL" "$IN/basic.script" > "$WORK/basic.folded"
perl "$FLAME_PL" "$WORK/basic.folded" > "$WORK/up1.svg" 2>/dev/null
perl "$FLAME_PL" "$WORK/basic.folded" > "$WORK/up2.svg" 2>/dev/null
if cmp -s "$WORK/up1.svg" "$WORK/up2.svg"; then
    echo "  ${YLW}note${RST} this perl build appears to have stable hash order"
else
    echo "  ${YLW}note${RST} flamegraph.pl is not byte-reproducible across runs (expected)"
fi

# Each case is "file|arg␟arg␟...". The argument list is passed *verbatim* to
# both flamegraph.pl and systop: Perl's GetOptions accepts "--opt value" just
# like clap does, so there is no per-tool flag rewriting to get wrong.
US=$'\x1f'
graph_cases=(
    "basic.script|"
    "basic.script|--title${US}Custom Title"
    "basic.script|--subtitle${US}A subtitle"
    "basic.script|--inverted"
    "basic.script|--width${US}1600${US}--height${US}20"
    "basic.script|--minwidth${US}5%"
    "basic.script|--colors${US}mem"
    "basic.script|--colors${US}io"
    "basic.script|--colors${US}java"
    "basic.script|--colors${US}js"
    "basic.script|--colors${US}perl"
    "basic.script|--colors${US}wakeup"
    "basic.script|--colors${US}chain"
    "basic.script|--colors${US}blue"
    "basic.script|--colors${US}purple"
    "basic.script|--colors${US}orange"
    "basic.script|--bgcolors${US}grey"
    "basic.script|--bgcolors${US}#ffffff"
    "basic.script|--hash"
    "basic.script|--countname${US}bytes${US}--nametype${US}Method:"
    "basic.script|--fontsize${US}14${US}--fontwidth${US}0.6"
    "basic.script|--fonttype${US}Helvetica"
    "basic.script|--reverse"
    "basic.script|--flamechart"
    "basic.script|--factor${US}2"
    "basic.script|--total${US}4"
    "basic.script|--total${US}100000000"
    "basic.script|--notes${US}hello notes"
    "offsets_unknown.script|"
    "offsets_unknown.script|--colors${US}java"
    "cpp_go_java.script|"
    "cpp_go_java.script|--colors${US}java"
    "cpp_go_java.script|--colors${US}js"
    "wide.script|"
    "wide.script|--minwidth${US}0.5"
    "wide.script|--minwidth${US}2%"
    "wide.script|--width${US}800"
    "wide.script|--inverted${US}--colors${US}mem"
    "wide.script|--hash${US}--height${US}24"
    "edge.script|"
)

for case in "${graph_cases[@]}"; do
    file="${case%%|*}"; argstr="${case#*|}"
    args=()
    if [[ -n "$argstr" ]]; then
        while IFS= read -r -d "$US" a || [[ -n "$a" ]]; do
            [[ -n "$a" ]] && args+=("$a")
        done < <(printf '%s%s' "$argstr" "$US")
    fi
    tag="$file [${argstr//$US/ }]"
    tag="${tag/\[\]/[default]}"

    perl "$COLLAPSE_PL" "$IN/$file" > "$WORK/f.folded" 2>/dev/null
    perl "$FLAME_PL" "${args[@]}" "$WORK/f.folded" > "$WORK/perl.svg" 2>"$WORK/perl.err"
    "$SYSTOP_BIN" pmu flame --input "$WORK/f.folded" --folded --output - \
        "${args[@]}" > "$WORK/rust.svg" 2>"$WORK/rust.err"

    if [[ ! -s "$WORK/rust.svg" ]]; then
        bad "graph $tag (systop produced no output)"
        head -3 "$WORK/rust.err" | sed 's/^/        /'
        continue
    fi

    p_lines=$(wc -l < "$WORK/perl.svg"); r_lines=$(wc -l < "$WORK/rust.svg")
    p_frames=$(grep -c '<title>' "$WORK/perl.svg" || true)
    # Vacuous-pass guards. Note that drawing zero frames can be the *correct*
    # answer (e.g. a large --total pushes every frame below --minwidth), so the
    # frame-count floor only applies to the default-argument runs.
    if [[ ! -s "$WORK/f.folded" ]]; then
        bad "graph $tag (corpus folded to nothing -- corpus bug)"
        continue
    fi
    if [[ -z "$argstr" && "$p_frames" -lt 2 ]]; then
        bad "graph $tag (reference drew $p_frames frames on default args -- corpus bug)"
        head -2 "$WORK/perl.err" | sed 's/^/        /'
    elif diff -q <(sort "$WORK/perl.svg") <(sort "$WORK/rust.svg") >/dev/null 2>&1; then
        ok "graph $tag ($p_lines lines, $p_frames frames)"
    else
        bad "graph $tag (perl=$p_lines rust=$r_lines lines)"
        diff <(sort "$WORK/perl.svg") <(sort "$WORK/rust.svg") | head -8 | sed 's/^/        /'
    fi
done

# ---------------------------------------------------------------------------
# Stage 3: full pipeline in one shot (perf script -> SVG)
# ---------------------------------------------------------------------------
echo "== stage 3: one-shot pipeline equivalence =="
for file in basic.script offsets_unknown.script cpp_go_java.script wide.script edge.script; do
    perl "$COLLAPSE_PL" "$IN/$file" 2>/dev/null | perl "$FLAME_PL" > "$WORK/perl.svg" 2>/dev/null
    "$SYSTOP_BIN" pmu flame --input "$IN/$file" --output - > "$WORK/rust.svg" 2>/dev/null
    n_frames=$(grep -c '<title>' "$WORK/perl.svg" || true)
    if [[ "$n_frames" -lt 2 ]]; then
        bad "pipeline $file (reference drew $n_frames frames -- corpus bug)"
    elif diff -q <(sort "$WORK/perl.svg") <(sort "$WORK/rust.svg") >/dev/null 2>&1; then
        ok "pipeline $file ($n_frames frames)"
    else
        bad "pipeline $file"
        diff <(sort "$WORK/perl.svg") <(sort "$WORK/rust.svg") | head -8 | sed 's/^/        /'
    fi
done

# ---------------------------------------------------------------------------
# Stage 4: real `perf record` data, if perf is usable here
# ---------------------------------------------------------------------------
echo "== stage 4: real perf data =="
if ! command -v perf >/dev/null 2>&1; then
    skip "real perf data (perf not installed)"
elif ! perf record -F 499 -g -o "$WORK/real.data" -- \
        bash -c 'for i in $(seq 1 200000); do echo $i > /dev/null; done' \
        >/dev/null 2>&1; then
    skip "real perf data (perf record failed -- check perf_event_paranoid)"
else
    perf script -i "$WORK/real.data" > "$WORK/real.script" 2>/dev/null
    n_lines=$(wc -l < "$WORK/real.script")
    if [[ "$n_lines" -lt 100 ]]; then
        skip "real perf data (only $n_lines lines captured)"
    else
        perl "$COLLAPSE_PL" "$WORK/real.script" > "$WORK/real.perl.folded" 2>/dev/null
        "$SYSTOP_BIN" pmu flame --input "$WORK/real.script" --collapse-only \
            --output - > "$WORK/real.rust.folded" 2>/dev/null
        if cmp -s "$WORK/real.perl.folded" "$WORK/real.rust.folded"; then
            ok "real collapse ($n_lines script lines -> $(wc -l < "$WORK/real.perl.folded") stacks, byte-exact)"
        else
            bad "real collapse ($n_lines script lines)"
            diff "$WORK/real.perl.folded" "$WORK/real.rust.folded" | head -6 | sed 's/^/        /'
        fi

        perl "$FLAME_PL" "$WORK/real.perl.folded" > "$WORK/real.perl.svg" 2>/dev/null
        "$SYSTOP_BIN" pmu flame --input "$WORK/real.perl.folded" --folded \
            --output - > "$WORK/real.rust.svg" 2>/dev/null
        frames=$(grep -c '<title>' "$WORK/real.perl.svg" || true)
        if cmp -s <(sort "$WORK/real.perl.svg") <(sort "$WORK/real.rust.svg"); then
            ok "real graph ($frames frames, $(wc -c < "$WORK/real.perl.svg") bytes, sorted-line exact)"
        else
            bad "real graph ($frames frames)"
            diff <(sort "$WORK/real.perl.svg") <(sort "$WORK/real.rust.svg") \
                | head -6 | sed 's/^/        /'
        fi
    fi
fi

# ---------------------------------------------------------------------------
# Stage 5: --ext mode
#
# There is no upstream counterpart, so the invariants are internal:
#   * the `#frames` block must be byte-identical to the non-ext render
#     (--ext only appends; the panel height is absorbed by the bottom padding)
#   * the embedded matrix must reproduce the static layout exactly and stay
#     exact under time / CPU / combined filters -- checked by running the
#     SVG's own decode+layout logic under node (ext_viewer_check.js)
# ---------------------------------------------------------------------------
echo "== stage 5: --ext invariants =="

ext_corpus="$IN/ext.script"
{
    for i in $(seq 1 400); do
        cpu=$(( i % 24 ))
        printf 'worker %d [%03d] 100.%06d: 1 cycles:\n' $(( 2000 + i % 5 )) "$cpu" $(( i * 2000 ))
        printf '\t%012x leaf_%d (/bin/worker)\n' $(( 0x400000 + i % 17 )) $(( i % 17 ))
        printf '\t%012x mid_%d (/bin/worker)\n' $(( 0x410000 + i % 3 )) $(( i % 3 ))
        printf '\t%012x main (/bin/worker)\n' $(( 0x420000 ))
        printf '\n'
    done
} > "$ext_corpus"

for extra in "" "--minwidth 2%" "--inverted" "--ext-buckets 37" "--width 900"; do
    tag="[${extra:-default}]"
    # shellcheck disable=SC2086
    "$SYSTOP_BIN" pmu flame --input "$ext_corpus" --output "$WORK/plain.svg" \
        $extra >/dev/null 2>&1
    # shellcheck disable=SC2086
    "$SYSTOP_BIN" pmu flame --input "$ext_corpus" --ext --output "$WORK/ext.svg" \
        $extra >"$WORK/ext.log" 2>&1
    if [[ ! -s "$WORK/ext.svg" ]]; then
        bad "ext $tag (no output)"
        head -3 "$WORK/ext.log" | sed 's/^/        /'
        continue
    fi
    if python3 "$TEST_DIR/frames_block.py" "$WORK/plain.svg" > "$WORK/fb-plain" &&
       python3 "$TEST_DIR/frames_block.py" "$WORK/ext.svg" > "$WORK/fb-ext" &&
       cmp -s "$WORK/fb-plain" "$WORK/fb-ext"; then
        ok "ext $tag frames byte-identical ($(wc -c < "$WORK/fb-plain") bytes)"
    else
        bad "ext $tag frames block differs"
        diff "$WORK/fb-plain" "$WORK/fb-ext" | head -6 | sed 's/^/        /'
    fi

    # Panel geometry: the status text must not collide with the upstream
    # `details` label, and histogram bars must stay inside their own box.
    # Both were real defects caused by coordinates derived in two places.
    if python3 "$TEST_DIR/ext_geom_check.py" "$WORK/ext.svg" >"$WORK/gc.log" 2>&1; then
        ok "ext $tag panel geometry ($(grep -c PASS "$WORK/gc.log") assertions)"
    else
        bad "ext $tag panel geometry"
        grep -E "FAIL" "$WORK/gc.log" | head -5 | sed 's/^/        /'
    fi

    if command -v node >/dev/null 2>&1; then
        if node "$TEST_DIR/ext_viewer_check.js" "$WORK/ext.svg" >"$WORK/vc.log" 2>&1; then
            ok "ext $tag viewer checks ($(grep -c PASS "$WORK/vc.log") assertions)"
        else
            bad "ext $tag viewer checks"
            grep -E "FAIL|Error" "$WORK/vc.log" | head -5 | sed 's/^/        /'
        fi
        # Brush gestures: resizing via a handle must move only that edge.
        if node "$TEST_DIR/ext_drag_check.js" "$WORK/ext.svg" >"$WORK/dc.log" 2>&1; then
            ok "ext $tag brush gestures ($(grep -c PASS "$WORK/dc.log") assertions)"
        else
            bad "ext $tag brush gestures"
            grep -E "FAIL" "$WORK/dc.log" | head -5 | sed 's/^/        /'
        fi
    else
        skip "ext $tag viewer + brush checks (node not installed)"
    fi
done

# Mutually exclusive combinations must be refused, not silently ignored.
for combo in "--folded" "--collapse-only" "--flamechart"; do
    # shellcheck disable=SC2086
    if "$SYSTOP_BIN" pmu flame --input "$ext_corpus" --ext $combo --output - \
            >/dev/null 2>"$WORK/err.log"; then
        bad "ext + $combo should have been rejected"
    elif grep -q -- "--ext cannot be combined" "$WORK/err.log"; then
        ok "ext + $combo rejected with a clear message"
    else
        bad "ext + $combo failed for the wrong reason"
        head -2 "$WORK/err.log" | sed 's/^/        /'
    fi
done

echo
echo "total: ${GRN}$pass_n passed${RST}, ${RED}$fail_n failed${RST}, ${YLW}$skip_n skipped${RST}"
[[ $fail_n -eq 0 ]]
