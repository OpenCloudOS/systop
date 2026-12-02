// Port of stackcollapse-perf.pl: fold `perf script` output into
// "semicolon;separated;stack count" lines.
//
// Upstream: https://github.com/brendangregg/FlameGraph (CDDL-1.0)
//
// The Perl original is driven by four regexes. They are hand-rolled here
// rather than pulled in via a regex crate for two reasons: one of them uses a
// negative lookahead (`\((?!anonymous namespace\)).*`) which Rust's `regex`
// does not support, and hand-rolling keeps the leftmost-first/greedy
// semantics explicit where they are load-bearing.

use std::collections::HashMap;

use super::ext::{SampleLog, parse_time_and_cpu};

/// Options mirroring the stackcollapse-perf.pl command line.
#[derive(Debug, Clone, Default)]
pub struct CollapseOptions {
    /// `--pid`: include the PID with the process name.
    pub include_pid: bool,
    /// `--tid`: include both PID and TID with the process name.
    pub include_tid: bool,
    /// `--kernel`: annotate kernel frames with `_[k]`.
    pub annotate_kernel: bool,
    /// `--jit`: annotate JIT frames with `_[j]`.
    pub annotate_jit: bool,
    /// `--addrs`: keep the raw address when a symbol is unresolved.
    pub include_addrs: bool,
    /// `--event-filter`: only fold this event. Empty means "default to the
    /// first event seen", which is what the Perl script does.
    pub event_filter: String,
    /// Collect a per-sample log (timestamp + CPU) for `--ext`.
    ///
    /// Purely additive: the folding logic and the folded output are identical
    /// whether or not this is set.
    pub collect_ext: bool,
}

/// Result of folding, including the diagnostics the Perl script writes to
/// stderr so the caller can decide whether to surface them.
#[derive(Debug, Default)]
pub struct CollapseOutput {
    /// Folded stacks, sorted by stack string (`sort { $a cmp $b }`).
    pub folded: Vec<(String, u64)>,
    /// The event that was folded, once one has been chosen.
    pub event: String,
    /// Set when input mixed event types and we defaulted to the first.
    pub multiple_events: bool,
    /// Lines that matched none of the recognized shapes.
    pub unrecognized: Vec<String>,
    /// Per-sample log, present only when `collect_ext` was requested.
    pub ext: Option<SampleLog>,
}

impl CollapseOutput {
    /// Render as the exact text stackcollapse-perf.pl prints on stdout.
    pub fn to_folded_text(&self) -> String {
        let mut out = String::new();
        for (stack, count) in &self.folded {
            out.push_str(stack);
            out.push(' ');
            out.push_str(&count.to_string());
            out.push('\n');
        }
        out
    }
}

/// Perl truthiness for the `$pname` guard (`next if not $pname`): `undef`,
/// the empty string and the string "0" are all false.
fn perl_true(s: &Option<String>) -> bool {
    match s {
        None => false,
        Some(v) => !v.is_empty() && v != "0",
    }
}

pub fn collapse(input: &str, opts: &CollapseOptions) -> CollapseOutput {
    let mut collapsed: HashMap<String, u64> = HashMap::new();
    let mut out = CollapseOutput::default();

    let mut event_filter = opts.event_filter.clone();
    let mut event_defaulted = false;

    let mut stack: Vec<String> = Vec::new();
    let mut pname: Option<String> = None;
    let mut period: u64 = 1;

    // ext-only state: the timestamp/CPU of the record currently being read.
    let mut ext = opts.collect_ext.then(SampleLog::default);
    let mut cur_time: Option<u64> = None;
    let mut cur_cpu: Option<u32> = None;

    for raw_line in input.lines() {
        // `# cmdline` is parsed by the Perl script into $target_pname, which it
        // then never uses; all comments are simply skipped.
        if raw_line.starts_with('#') {
            continue;
        }

        // End of a stack: flush it.
        if raw_line.is_empty() {
            if !perl_true(&pname) {
                // Filtered sample: drop whatever partial state exists.
                stack.clear();
                pname = None;
                cur_time = None;
                cur_cpu = None;
                continue;
            }
            // $include_pname is hardcoded to 1 upstream.
            stack.insert(0, pname.clone().unwrap_or_default());
            if !stack.is_empty() {
                let joined = stack.join(";");
                // Log before the move into `collapsed`, using the very same
                // string the folded output is keyed on.
                if let Some(log) = ext.as_mut() {
                    log.push(&joined, period, cur_time, cur_cpu);
                }
                *collapsed.entry(joined).or_insert(0) += period;
            }
            stack.clear();
            pname = None;
            cur_time = None;
            cur_cpu = None;
            continue;
        }

        if let Some(rec) = parse_event_record(raw_line) {
            // Event type filtering. The first event seen wins unless the
            // caller pinned one explicitly.
            if let Some(event) = &rec.event {
                if event_filter.is_empty() {
                    event_filter = event.clone();
                    event_defaulted = true;
                } else if event != &event_filter {
                    if event_defaulted {
                        out.multiple_events = true;
                    }
                    // Note: `next` leaves $pname at its previous value, so the
                    // following stack lines are attributed to whatever record
                    // came before. Faithful to the original.
                    continue;
                }
            }

            period = rec.period.unwrap_or(1);
            let comm = rec.comm;
            let name = if opts.include_tid {
                format!("{}-{}/{}", comm, rec.pid, rec.tid)
            } else if opts.include_pid {
                format!("{}-{}", comm, rec.pid)
            } else {
                comm
            };
            // $pname =~ tr/ /_/
            pname = Some(name.replace(' ', "_"));

            // Re-derive time/CPU from the same line with an independent
            // parser, so ext extraction cannot perturb the folded result.
            if ext.is_some() {
                let (t, c) = parse_time_and_cpu(raw_line);
                cur_time = t;
                cur_cpu = c;
            }
        } else if let Some(frame) = parse_stack_line(raw_line) {
            if !perl_true(&pname) {
                continue;
            }
            let pname_ref = pname.as_deref().unwrap_or("");

            // Linux 4.8+ appends symbol offsets; strip them.
            let rawfunc = strip_symbol_offset(&frame.rawfunc);

            // Skip process-name lines like "(comm)".
            if rawfunc.starts_with('(') {
                continue;
            }

            let mut inline: Vec<String> = Vec::new();
            for part in split_inline(rawfunc) {
                let mut func = part.to_string();

                if func == "[unknown]" {
                    if frame.module != "[unknown]" {
                        // Fall back to the module's basename.
                        func = match frame.module.rfind('/') {
                            Some(i) => frame.module[i + 1..].to_string(),
                            None => frame.module.clone(),
                        };
                    } else {
                        func = "unknown".to_string();
                    }
                    func = if opts.include_addrs {
                        format!("[{} <{}>]", func, frame.pc)
                    } else {
                        format!("[{}]", func)
                    };
                }

                // $tidy_generic (always on upstream)
                func = func.replace(';', ":");
                if !looks_like_go_method(&func) {
                    func = truncate_at_paren(&func);
                }
                func.retain(|c| c != '"' && c != '\'');

                // $tidy_java (always on upstream), only for java processes
                if pname_ref.starts_with("java")
                    && func.contains('/')
                    && let Some(rest) = func.strip_prefix('L')
                {
                    func = rest.to_string();
                }

                // Annotations. Order matters: inlined wins over kernel/jit.
                if !inline.is_empty() {
                    if !func.contains("_[i]") {
                        func.push_str("_[i]");
                    }
                } else if opts.annotate_kernel
                    && (frame.module.starts_with('[') || frame.module.ends_with("vmlinux"))
                    && !frame.module.contains("unknown")
                {
                    func.push_str("_[k]");
                } else if opts.annotate_jit && is_jit_map(&frame.module) && !func.contains("_[j]") {
                    func.push_str("_[j]");
                }

                inline.push(func);
            }

            // unshift @stack, @inline — prepend preserving order.
            stack.splice(0..0, inline);
        } else {
            out.unrecognized.push(raw_line.to_string());
        }
    }

    // Note: a trailing stack that is not terminated by a blank line is
    // dropped, exactly as upstream does (`perf script` always emits one).

    let mut folded: Vec<(String, u64)> = collapsed.into_iter().collect();
    folded.sort_by(|a, b| a.0.cmp(&b.0));
    out.folded = folded;
    out.event = event_filter;
    out.ext = ext;
    out
}

/// A parsed `perf script` event header line.
struct EventRecord {
    comm: String,
    pid: String,
    tid: String,
    period: Option<u64>,
    event: Option<String>,
}

/// Port of `/^(\S.+?)\s+(\d+)\/*(\d+)*\s+/` plus `/:\s*(\d+)*\s+(\S+):\s*$/`.
///
/// The comm group is non-greedy, so the shortest prefix that still lets the
/// rest match wins — that is what lets "V8 WorkerThread 123/456 ..." keep its
/// space-containing command name while "swapper 0 [000] ..." does not swallow
/// the CPU field.
fn parse_event_record(line: &str) -> Option<EventRecord> {
    let bytes = line.as_bytes();
    // `^(\S.+?)` needs a non-space first char and at least two chars total.
    if bytes.is_empty() || (bytes[0] as char).is_whitespace() {
        return None;
    }

    // Try successively longer comm values (non-greedy `.+?`).
    let mut split = 2;
    while split <= bytes.len() {
        if !line.is_char_boundary(split) {
            split += 1;
            continue;
        }
        if let Some(rec) = try_event_record_at(line, split) {
            return Some(rec);
        }
        split += 1;
    }
    None
}

fn try_event_record_at(line: &str, split: usize) -> Option<EventRecord> {
    let comm = &line[..split];
    let rest = &line[split..];

    // `\s+`
    let after_ws = rest.trim_start_matches(|c: char| c.is_whitespace());
    if after_ws.len() == rest.len() {
        return None; // no whitespace consumed
    }

    // `(\d+)` — greedy.
    let pid_len = after_ws.bytes().take_while(|b| b.is_ascii_digit()).count();
    if pid_len == 0 {
        return None;
    }
    let pid = &after_ws[..pid_len];
    let mut cursor = &after_ws[pid_len..];

    // `\/*` — zero or more slashes.
    cursor = cursor.trim_start_matches('/');

    // `(\d+)*` — optional repeated digits; the capture holds the last run.
    let tid_len = cursor.bytes().take_while(|b| b.is_ascii_digit()).count();
    let tid_capture = if tid_len > 0 {
        let t = &cursor[..tid_len];
        cursor = &cursor[tid_len..];
        Some(t)
    } else {
        None
    };

    // Trailing `\s+` is required.
    if !cursor.starts_with(|c: char| char::is_whitespace(c)) {
        return None;
    }

    // Perl: if (not $tid) { $tid = $pid; $pid = "?" }
    // Note "0" is false in Perl, so a literal tid of 0 also takes this path.
    let (pid_out, tid_out) = match tid_capture {
        Some(t) if t != "0" => (pid.to_string(), t.to_string()),
        _ => ("?".to_string(), pid.to_string()),
    };

    let (period, event) = parse_period_event(line);
    Some(EventRecord {
        comm: comm.to_string(),
        pid: pid_out,
        tid: tid_out,
        period,
        event,
    })
}

/// Port of `/:\s*(\d+)*\s+(\S+):\s*$/` — the trailing "<period> <event>:" part.
///
/// Leftmost match: scan colons left to right and take the first one from which
/// the remainder matches through end of line.
fn parse_period_event(line: &str) -> (Option<u64>, Option<String>) {
    for (idx, _) in line.match_indices(':') {
        let rest = &line[idx + 1..];
        // `\s*` is greedy but backtracks, and `(\d+)*` may match zero times;
        // try "with period" first, then "without".
        let trimmed = rest.trim_start_matches(|c: char| c.is_whitespace());
        let digits = trimmed.bytes().take_while(|b| b.is_ascii_digit()).count();

        if digits > 0 {
            let period = &trimmed[..digits];
            if let Some(event) = match_event_tail(&trimmed[digits..]) {
                return (period.parse().ok(), Some(event));
            }
        }
        // `(\d+)*` matching zero times: `\s*` must give back its whitespace so
        // the mandatory `\s+` can consume it.
        if let Some(event) = match_event_tail(rest) {
            return (None, Some(event));
        }
    }
    (None, None)
}

/// Match the `\s+(\S+):\s*$` tail, returning the event name.
fn match_event_tail(s: &str) -> Option<String> {
    let after_ws = s.trim_start_matches(|c: char| c.is_whitespace());
    if after_ws.len() == s.len() {
        return None; // `\s+` needs at least one space
    }
    // `\s*$` at the end.
    let core = after_ws.trim_end_matches(|c: char| c.is_whitespace());
    // `(\S+):` — the event must be non-empty and contain no whitespace.
    let event = core.strip_suffix(':')?;
    if event.is_empty() || event.contains(char::is_whitespace) {
        return None;
    }
    Some(event.to_string())
}

/// A parsed stack frame line.
struct StackFrame {
    pc: String,
    rawfunc: String,
    module: String,
}

/// Port of `/^\s*(\w+)\s*(.+) \((.*)\)/`.
///
/// Three greedy quantifiers backtrack here, and the backtracking is
/// observable. For `\t7f0 (comm-like-line)` the maximal `(\w+)` = "7f0" leaves
/// no " (" for `(.+)` to sit in front of, so Perl gives a character back:
/// `(\w+)` = "7f", `(.+)` = "0", module = "comm-like-line". Taking only the
/// longest `\w+` would drop the frame entirely.
///
/// Preference order, matching a backtracking engine: longest `\w+` first, then
/// longest `\s*`, then the rightmost " (" for the greedy `(.+)`.
fn parse_stack_line(line: &str) -> Option<StackFrame> {
    // `^\s*` cannot usefully backtrack: `\w` never matches whitespace.
    let trimmed = line.trim_start_matches(|c: char| c.is_whitespace());

    let word_max: usize = trimmed
        .chars()
        .take_while(|c| c.is_alphanumeric() || *c == '_')
        .map(char::len_utf8)
        .sum();
    if word_max == 0 {
        return None;
    }

    let mut pc_len = word_max;
    while pc_len >= 1 {
        if !trimmed.is_char_boundary(pc_len) {
            pc_len -= 1;
            continue;
        }
        let pc = &trimmed[..pc_len];
        let after = &trimmed[pc_len..];

        // `\s*` — longest first, then give whitespace back one char at a time.
        let ws_max: usize = after
            .chars()
            .take_while(|c| c.is_whitespace())
            .map(char::len_utf8)
            .sum();
        let mut ws_len = ws_max;
        loop {
            if after.is_char_boundary(ws_len)
                && let Some((rawfunc, module)) = match_func_and_module(&after[ws_len..])
            {
                return Some(StackFrame {
                    pc: pc.to_string(),
                    rawfunc,
                    module,
                });
            }
            if ws_len == 0 {
                break;
            }
            ws_len -= 1;
        }
        pc_len -= 1;
    }
    None
}

/// Match the `(.+) \((.*)\)` tail.
///
/// Both groups are greedy: the split point is the *rightmost* " (" that still
/// leaves a ")" behind, and the module runs to the *last* ")".
fn match_func_and_module(s: &str) -> Option<(String, String)> {
    let mut search_end = s.len();
    loop {
        let pos = s[..search_end].rfind(" (")?;
        let tail = &s[pos + 2..];
        // `(.+)` must be non-empty.
        if pos > 0
            && let Some(close) = tail.rfind(')')
        {
            return Some((s[..pos].to_string(), tail[..close].to_string()));
        }
        if pos == 0 {
            return None;
        }
        search_end = pos;
    }
}

/// `$rawfunc =~ s/\+0x[\da-f]+$//`
fn strip_symbol_offset(rawfunc: &str) -> &str {
    if let Some(pos) = rawfunc.rfind("+0x") {
        let hex = &rawfunc[pos + 3..];
        if !hex.is_empty()
            && hex
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        {
            return &rawfunc[..pos];
        }
    }
    rawfunc
}

/// `split /\->/, $rawfunc` — Perl drops trailing empty fields.
fn split_inline(rawfunc: &str) -> Vec<&str> {
    if rawfunc.is_empty() {
        return Vec::new();
    }
    let mut parts: Vec<&str> = rawfunc.split("->").collect();
    while parts.last().is_some_and(|p| p.is_empty()) {
        parts.pop();
    }
    parts
}

/// `$func =~ m/\.\(.*\)\./` — looks like a Go method, e.g.
/// "net/http.(*Client).Do", in which case parentheses are meaningful.
fn looks_like_go_method(func: &str) -> bool {
    match func.find(".(") {
        Some(open) => func[open + 2..].contains(")."),
        None => false,
    }
}

/// `$func =~ s/\((?!anonymous namespace\)).*//`
///
/// Truncate at the first "(" that does not introduce "(anonymous namespace)".
fn truncate_at_paren(func: &str) -> String {
    let mut search_from = 0;
    while let Some(rel) = func[search_from..].find('(') {
        let idx = search_from + rel;
        if func[idx + 1..].starts_with("anonymous namespace)") {
            search_from = idx + 1;
            continue;
        }
        return func[..idx].to_string();
    }
    func.to_string()
}

/// `$mod =~ m:/tmp/perf-\d+\.map:`
fn is_jit_map(module: &str) -> bool {
    let mut from = 0;
    while let Some(rel) = module[from..].find("/tmp/perf-") {
        let after = &module[from + rel + "/tmp/perf-".len()..];
        let digits = after.bytes().take_while(|b| b.is_ascii_digit()).count();
        if digits > 0 && after[digits..].starts_with(".map") {
            return true;
        }
        from += rel + 1;
    }
    false
}
#[cfg(test)]
mod tests {
    use super::*;

    fn fold(input: &str) -> String {
        collapse(input, &CollapseOptions::default()).to_folded_text()
    }

    fn fold_with(input: &str, opts: &CollapseOptions) -> String {
        collapse(input, opts).to_folded_text()
    }

    // NOTE: every expectation in this module was captured from the real
    // stackcollapse-perf.pl. `tests/flame/flame_diff_test.sh` re-verifies the
    // whole pipeline against it on a larger corpus.

    #[test]
    fn folds_the_upstream_doc_example() {
        let input = "\
swapper     0 [000] 158665.570607: cpu-clock:
\tffffffff8103ce3b native_safe_halt ([kernel.kallsyms])
\tffffffff8101c6a3 default_idle ([kernel.kallsyms])
\tffffffff81013236 cpu_idle ([kernel.kallsyms])
\tffffffff815bf03e rest_init ([kernel.kallsyms])
\tffffffff81aebbfe start_kernel ([kernel.kallsyms].init.text)

";
        assert_eq!(
            fold(input),
            "swapper;start_kernel;rest_init;cpu_idle;default_idle;native_safe_halt 1\n"
        );
    }

    #[test]
    fn uses_the_period_as_the_count() {
        let input = "\
app 1234 [002] 6544038.708352: 235 cpu-clock:
\t7f0 foo (/bin/java)

";
        assert_eq!(fold(input), "app;foo 235\n");
    }

    #[test]
    fn comm_may_contain_spaces_and_spaces_become_underscores() {
        let input = "\
V8 WorkerThread 24636/25607 [000] 94564.109216: 100 cycles:
\t7f0 foo (/bin/node)

";
        assert_eq!(fold(input), "V8_WorkerThread;foo 100\n");
    }

    #[test]
    fn pid_and_tid_annotations() {
        let input = "\
java 24636/25607 [000] 4794564.109216: 1 cycles:
\t7f0 foo (/bin/java)

";
        assert_eq!(
            fold_with(
                input,
                &CollapseOptions {
                    include_tid: true,
                    ..Default::default()
                }
            ),
            "java-24636/25607;foo 1\n"
        );
        assert_eq!(
            fold_with(
                input,
                &CollapseOptions {
                    include_pid: true,
                    ..Default::default()
                }
            ),
            "java-24636;foo 1\n"
        );
    }

    #[test]
    fn strips_symbol_offsets_and_merges_identical_stacks() {
        let input = "\
app 100 1.0: 1 cycles:
\t7fffb84c9afc cpu_startup_entry+0x800047c022ec ([kernel.kallsyms])

app 100 2.0: 1 cycles:
\t7fffb84c9afc cpu_startup_entry+0xdead ([kernel.kallsyms])

";
        assert_eq!(fold(input), "app;cpu_startup_entry 2\n");
    }

    #[test]
    fn unknown_symbol_falls_back_to_the_module_basename() {
        let input = "\
app 100 1.0: 1 cycles:
\t7f6d213c2750 [unknown] (/usr/lib64/libkmod.so.2.3.6)
\t7ffc71ee9580 [unknown] ([unknown])

";
        assert_eq!(fold(input), "app;[unknown];[libkmod.so.2.3.6] 1\n");
    }

    #[test]
    fn addrs_option_keeps_the_raw_pc() {
        let input = "\
app 100 1.0: 1 cycles:
\t7ffc71ee9580 [unknown] ([unknown])

";
        assert_eq!(
            fold_with(
                input,
                &CollapseOptions {
                    include_addrs: true,
                    ..Default::default()
                }
            ),
            "app;[unknown <7ffc71ee9580>] 1\n"
        );
    }

    #[test]
    fn kernel_and_jit_annotations() {
        let input = "\
app 100 1.0: 1 cycles:
\tffffffff81013236 cpu_idle ([kernel.kallsyms])
\t8c3453 tcp_sendmsg (/lib/modules/4.3.0/build/vmlinux)
\t7f722d142778 Ljava/io/PrintStream;::print (/tmp/perf-19982.map)

";
        // tidy_generic rewrites the ";" to ":" before the _[j] tag is appended.
        assert_eq!(
            fold_with(
                input,
                &CollapseOptions {
                    annotate_kernel: true,
                    annotate_jit: true,
                    ..Default::default()
                }
            ),
            "app;Ljava/io/PrintStream:::print_[j];tcp_sendmsg_[k];cpu_idle_[k] 1\n"
        );
    }

    #[test]
    fn tidy_generic_truncates_at_the_first_paren() {
        // Three separate quirks, all verified against stackcollapse-perf.pl:
        //   1. "foo(int, char*)"                 -> "foo"
        //   2. a frame *starting* with "(" is treated as a process name and
        //      dropped entirely, so "(anonymous namespace)::bar(int)" leaves
        //      only the process frame behind.
        //   3. a Go method name keeps its parens.
        let input = "\
app 100 1.0: 1 cycles:
\t7f0 foo(int, char*) (/bin/a)

app 100 2.0: 1 cycles:
\t7f0 (anonymous namespace)::bar(int) (/bin/a)

app 100 3.0: 1 cycles:
\t7f0 net/http.(*Client).Do (/bin/a)

";
        assert_eq!(
            fold(input),
            "app 1\napp;foo 1\napp;net/http.(*Client).Do 1\n"
        );
    }

    #[test]
    fn inline_frames_are_annotated() {
        let input = "\
app 100 1.0: 1 cycles:
\t7f0 outer->middle->inner (/bin/a)

";
        assert_eq!(fold(input), "app;outer;middle_[i];inner_[i] 1\n");
    }

    #[test]
    fn event_filter_defaults_to_the_first_event() {
        let input = "\
app 100 1.0: 1 cycles:
\t7f0 foo (/bin/a)

app 100 2.0: 1 instructions:
\t7f0 bar (/bin/a)

";
        let out = collapse(input, &CollapseOptions::default());
        assert_eq!(out.to_folded_text(), "app;foo 1\n");
        assert_eq!(out.event, "cycles");
        assert!(out.multiple_events);
    }

    #[test]
    fn explicit_event_filter_selects_that_event() {
        let input = "\
app 100 1.0: 1 cycles:
\t7f0 foo (/bin/a)

app 100 2.0: 1 instructions:
\t7f0 bar (/bin/a)

";
        assert_eq!(
            fold_with(
                input,
                &CollapseOptions {
                    event_filter: "instructions".to_string(),
                    ..Default::default()
                }
            ),
            "app;bar 1\n"
        );
    }

    #[test]
    fn comments_are_skipped_and_an_unterminated_stack_is_dropped() {
        let input = "\
# cmdline : /usr/bin/perf record -a
app 100 1.0: 1 cycles:
\t7f0 foo (/bin/a)
";
        // Upstream only flushes on a blank line, so a file that does not end
        // with one loses its last sample. `perf script` always emits it.
        assert_eq!(fold(input), "");
    }

    #[test]
    fn module_uses_the_last_paren_group_leaving_a_trailing_space() {
        // rawfunc is "foo (bar)"; tidy_generic then truncates at the first
        // paren, which leaves the frame name as "foo " -- hence two spaces
        // before the count.
        let input = "\
app 100 1.0: 1 cycles:
\t7f0 foo (bar) (/bin/a)

";
        assert_eq!(fold(input), "app;foo  1\n");
    }

    #[test]
    fn quotes_are_deleted_by_tidy_generic() {
        let input = "\
app 100 1.0: 1 cycles:
\t13a80b608e0a RegExp:[&<>\"'] (/tmp/perf-7539.map)

";
        assert_eq!(fold(input), "app;RegExp:[&<>] 1\n");
    }

    #[test]
    fn word_boundary_backtracks_to_salvage_a_frame() {
        // "7f0 (comm-like-line)" has no " (" after a non-empty function, so
        // the regex gives a character back from (\w+): pc="7f", func="0".
        // Without backtracking the frame would vanish.
        let input = "\
app 100 1.0: 1 cycles:
\t7f0 (comm-like-line)
\t7f1 real_frame (/bin/a)

";
        assert_eq!(fold(input), "app;real_frame;0 1\n");
    }

    #[test]
    fn a_short_comm_swallows_the_timestamp() {
        // The comm group is `\S.+?`, needing two characters, so a one-letter
        // command forces the match to expand across the timestamp. Faithful to
        // upstream, quirk included.
        let input = "\
a 1 1.0: 1 cycles:
\t7f0 foo (/bin/a)

";
        assert_eq!(fold(input), "a_1_1.0:;foo 1\n");
    }

    #[test]
    fn unrecognized_lines_are_reported() {
        let out = collapse("!!! not a stack line\n", &CollapseOptions::default());
        assert_eq!(out.unrecognized.len(), 1);
    }

    #[test]
    fn helper_units() {
        assert_eq!(strip_symbol_offset("foo+0xdead"), "foo");
        assert_eq!(strip_symbol_offset("foo+0xZZ"), "foo+0xZZ");
        assert_eq!(strip_symbol_offset("foo"), "foo");

        assert_eq!(truncate_at_paren("foo(int)"), "foo");
        assert_eq!(truncate_at_paren("foo (bar)"), "foo ");
        assert_eq!(
            truncate_at_paren("x(anonymous namespace)::y(int)"),
            "x(anonymous namespace)::y"
        );

        assert!(looks_like_go_method("net/http.(*Client).Do"));
        assert!(!looks_like_go_method("foo(int)"));

        assert!(is_jit_map("/tmp/perf-19982.map"));
        assert!(!is_jit_map("/tmp/perf-.map"));
        assert!(!is_jit_map("/bin/app"));

        assert_eq!(split_inline("a->b->c"), vec!["a", "b", "c"]);
        assert_eq!(split_inline(""), Vec::<&str>::new());
    }
}
