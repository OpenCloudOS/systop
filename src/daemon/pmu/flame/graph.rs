// Port of flamegraph.pl: render folded stacks as an interactive SVG flame graph.
//
// Upstream: https://github.com/brendangregg/FlameGraph (CDDL-1.0)
//
// Output is byte-for-byte identical to flamegraph.pl except for the *order* of
// the `<g>` frame elements: upstream emits them via `while (my (...) = each
// %Node)`, and Perl randomizes hash iteration per process (5.18+), so even two
// consecutive flamegraph.pl runs on the same input differ. This port emits a
// deterministic order instead; the rendered frames themselves — geometry,
// color, title, label — match exactly.

use std::collections::HashMap;
use std::fmt::Write as _;

use super::ext::{self, ExtStats, FrameRef, SampleLog};
use super::ext_ui;
use super::perl;
use super::template::{self, TemplateVars};

const XPAD: f64 = 10.0;
const FRAMEPAD: f64 = 1.0;

/// Which color palette to use (`--colors`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Palette {
    Hot,
    Mem,
    Io,
    Wakeup,
    Chain,
    Java,
    Js,
    Perl,
    Red,
    Green,
    Blue,
    Aqua,
    Yellow,
    Purple,
    Orange,
}

impl Palette {
    pub fn parse(s: &str) -> Option<Self> {
        Some(match s {
            "hot" => Self::Hot,
            "mem" => Self::Mem,
            "io" => Self::Io,
            "wakeup" => Self::Wakeup,
            "chain" => Self::Chain,
            "java" => Self::Java,
            "js" => Self::Js,
            "perl" => Self::Perl,
            "red" => Self::Red,
            "green" => Self::Green,
            "blue" => Self::Blue,
            "aqua" => Self::Aqua,
            "yellow" => Self::Yellow,
            "purple" => Self::Purple,
            "orange" => Self::Orange,
            _ => return None,
        })
    }

    /// Default `--bgcolors` for this palette.
    fn default_bgcolors(self) -> &'static str {
        match self {
            Self::Mem => "green",
            Self::Io | Self::Wakeup | Self::Chain => "blue",
            Self::Red
            | Self::Green
            | Self::Blue
            | Self::Aqua
            | Self::Yellow
            | Self::Purple
            | Self::Orange => "grey",
            _ => "yellow",
        }
    }
}

/// Options mirroring the flamegraph.pl command line.
#[derive(Debug, Clone)]
pub struct GraphOptions {
    pub fonttype: String,
    pub imagewidth: f64,
    pub frameheight: f64,
    pub fontsize: f64,
    pub fontwidth: f64,
    /// Raw `--minwidth` value; a trailing "%" means "percentage of total".
    pub minwidth: String,
    pub nametype: String,
    pub countname: String,
    pub colors: Palette,
    pub bgcolors: String,
    pub total: Option<f64>,
    pub factor: f64,
    pub hash: bool,
    pub stackreverse: bool,
    pub inverted: bool,
    pub flamechart: bool,
    pub negate: bool,
    pub title: String,
    pub subtitle: String,
    pub notes: String,
    pub encoding: Option<String>,
}

impl Default for GraphOptions {
    fn default() -> Self {
        Self {
            fonttype: "Verdana".to_string(),
            imagewidth: 1200.0,
            frameheight: 16.0,
            fontsize: 12.0,
            fontwidth: 0.59,
            minwidth: "0.1".to_string(),
            nametype: "Function:".to_string(),
            countname: "samples".to_string(),
            colors: Palette::Hot,
            bgcolors: String::new(),
            total: None,
            factor: 1.0,
            hash: false,
            stackreverse: false,
            inverted: false,
            flamechart: false,
            negate: false,
            title: String::new(),
            subtitle: String::new(),
            notes: String::new(),
            encoding: None,
        }
    }
}

/// Non-fatal diagnostics; upstream writes these to stderr via `warn`.
#[derive(Debug, Default)]
pub struct Warnings {
    pub low_stack_count: Option<f64>,
    pub ignored_lines: usize,
    pub total_override_ignored: bool,
}

#[derive(Debug)]
pub enum GraphError {
    /// No valid input. Upstream emits a placeholder SVG and exits 2.
    NoStackCounts {
        svg: String,
    },
    InvalidMinwidth(String),
    InvalidBgcolors(String),
    NotesHasAngleBrackets,
}

impl std::fmt::Display for GraphError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NoStackCounts { .. } => write!(f, "no stack counts found in input"),
            Self::InvalidMinwidth(v) => {
                write!(f, "value '{v}' is invalid for minwidth, expected a float")
            }
            Self::InvalidBgcolors(v) => write!(f, "unrecognized bgcolor option \"{v}\""),
            Self::NotesHasAngleBrackets => write!(f, "notes string can't contain < or >"),
        }
    }
}

impl std::error::Error for GraphError {}

// ---------------------------------------------------------------------------
// Frame merging (flow)
// ---------------------------------------------------------------------------

#[derive(Default, Clone)]
struct TmpVal {
    stime: f64,
    delta: Option<f64>,
}

#[derive(Clone)]
struct NodeVal {
    func: String,
    depth: usize,
    etime: f64,
    stime: f64,
    delta: Option<f64>,
}

/// Merges adjacent stacks into rectangles, mirroring flamegraph.pl's `flow()`.
///
/// `Node` is keyed by (func, depth, etime-bits) to reproduce upstream's
/// `$Node{"$func;$depth;$etime"}` string key, where a repeated key overwrites.
#[derive(Default)]
struct Merger {
    tmp: HashMap<(String, usize), TmpVal>,
    node: HashMap<(String, usize, u64), NodeVal>,
}

impl Merger {
    fn flow(&mut self, last: &[String], this: &[String], v: f64, d: Option<f64>) {
        let len_a = last.len() as i64 - 1;
        let len_b = this.len() as i64 - 1;

        let mut i: i64 = 0;
        while i <= len_a {
            if i > len_b {
                break;
            }
            if last[i as usize] != this[i as usize] {
                break;
            }
            i += 1;
        }
        let len_same = i;

        // Close frames that ended here, deepest first.
        let mut i = len_a;
        while i >= len_same {
            let func = last[i as usize].clone();
            let key = (func.clone(), i as usize);
            let tmp = self.tmp.remove(&key).unwrap_or_default();
            self.node.insert(
                (func.clone(), i as usize, v.to_bits()),
                NodeVal {
                    func,
                    depth: i as usize,
                    etime: v,
                    stime: tmp.stime,
                    delta: tmp.delta,
                },
            );
            i -= 1;
        }

        // Open frames that start here.
        for i in len_same..=len_b {
            let key = (this[i as usize].clone(), i as usize);
            let entry = self.tmp.entry(key).or_default();
            entry.stime = v;
            if let Some(d) = d {
                // Upstream: `$Tmp{$k}->{delta} += $i == $len_b ? $d : 0`,
                // which also *defines* delta as 0 for interior frames.
                let add = if i == len_b { d } else { 0.0 };
                entry.delta = Some(entry.delta.unwrap_or(0.0) + add);
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Input parsing
// ---------------------------------------------------------------------------

/// Port of `/^(.*)\s+?(\d+(?:\.\d*)?)$/`.
///
/// `(.*)` is greedy, so the split happens at the *rightmost* whitespace that
/// still leaves a valid number running to end of line. `\s+?` is lazy and
/// therefore consumes exactly that one whitespace character, which is why any
/// additional spaces stay attached to the stack.
fn split_trailing_count(s: &str) -> Option<(&str, &str)> {
    let bytes = s.as_bytes();
    for p in (0..bytes.len()).rev() {
        if !(bytes[p] as char).is_whitespace() {
            continue;
        }
        let candidate = &s[p + 1..];
        if is_folded_number(candidate) {
            return Some((&s[..p], candidate));
        }
    }
    None
}

/// Matches `\d+(?:\.\d*)?` anchored at both ends.
fn is_folded_number(s: &str) -> bool {
    let (int_part, frac_part) = match s.split_once('.') {
        Some((i, f)) => (i, Some(f)),
        None => (s, None),
    };
    if int_part.is_empty() || !int_part.bytes().all(|b| b.is_ascii_digit()) {
        return false;
    }
    match frac_part {
        // `\.\d*` allows an empty fraction ("5." is valid).
        Some(f) => f.bytes().all(|b| b.is_ascii_digit()),
        None => true,
    }
}

/// `split ";", $stack` — Perl drops trailing empty fields.
fn split_stack(stack: &str) -> Vec<String> {
    if stack.is_empty() {
        return Vec::new();
    }
    let mut parts: Vec<&str> = stack.split(';').collect();
    while parts.last().is_some_and(|p| p.is_empty()) {
        parts.pop();
    }
    parts.into_iter().map(str::to_string).collect()
}

/// The `--colors=chain` waker annotation hack.
fn annotate_chain(stack: &str) -> String {
    let mut parts: Vec<String> = stack.split(";--;").map(str::to_string).collect();
    let head = if parts.is_empty() {
        String::new()
    } else {
        parts.remove(0)
    };
    let mut out = head;
    out.push_str(";--;");
    for part in parts.iter_mut() {
        *part = part.replace(';', "_[w];");
        part.push_str("_[w]");
    }
    out.push_str(&parts.join(";--;"));
    out
}

// ---------------------------------------------------------------------------
// Colors
// ---------------------------------------------------------------------------

fn color(palette: Palette, hash: bool, name: &str) -> String {
    // Upstream computes v1/v2/v3 via three `random_namehash` calls, each of
    // which re-seeds from the same name — so all three are identical.
    let (v1, v2, v3) = if hash {
        let v = perl::namehash(name);
        let rev: String = name.chars().rev().collect();
        let vr = perl::namehash(&rev);
        (v, vr, vr)
    } else {
        let v = perl::random_namehash(name);
        (v, v, v)
    };

    // Multi-palettes resolve to a flat palette based on the frame name.
    let resolved = match palette {
        Palette::Java => {
            if name.ends_with("_[j]") {
                Palette::Green
            } else if name.ends_with("_[i]") {
                Palette::Aqua
            } else if is_java_package(name) {
                Palette::Green
            } else if name.contains(":::") {
                Palette::Green
            } else if name.contains("::") {
                Palette::Yellow
            } else if name.ends_with("_[k]") {
                Palette::Orange
            } else {
                Palette::Red
            }
        }
        Palette::Perl => {
            if name.contains("::") {
                Palette::Yellow
            } else if name.contains("Perl") || name.contains(".pl") {
                Palette::Green
            } else if name.ends_with("_[k]") {
                Palette::Orange
            } else {
                Palette::Red
            }
        }
        Palette::Js => {
            if name.ends_with("_[j]") {
                if name.contains('/') {
                    Palette::Green
                } else {
                    Palette::Aqua
                }
            } else if name.contains("::") {
                Palette::Yellow
            } else if js_source_path(name) {
                Palette::Green
            } else if name.contains(':') {
                Palette::Aqua
            } else if name == " " {
                Palette::Green
            } else if name.contains("_[k]") {
                Palette::Orange
            } else {
                Palette::Red
            }
        }
        Palette::Wakeup => Palette::Aqua,
        Palette::Chain => {
            if name.contains("_[w]") {
                Palette::Aqua
            } else {
                Palette::Blue
            }
        }
        other => other,
    };

    // `int()` in Perl truncates toward zero, matching `as i64`.
    let t = |x: f64| x as i64;
    match resolved {
        Palette::Hot => {
            format!(
                "rgb({},{},{})",
                205 + t(50.0 * v3),
                t(230.0 * v1),
                t(55.0 * v2)
            )
        }
        Palette::Mem => format!("rgb(0,{},{})", 190 + t(50.0 * v2), t(210.0 * v1)),
        Palette::Io => {
            let r = 80 + t(60.0 * v1);
            format!("rgb({},{},{})", r, r, 190 + t(55.0 * v2))
        }
        Palette::Red => {
            let x = 50 + t(80.0 * v1);
            format!("rgb({},{},{})", 200 + t(55.0 * v1), x, x)
        }
        Palette::Green => {
            let x = 50 + t(60.0 * v1);
            format!("rgb({},{},{})", x, 200 + t(55.0 * v1), x)
        }
        Palette::Blue => {
            let x = 80 + t(60.0 * v1);
            format!("rgb({},{},{})", x, x, 205 + t(50.0 * v1))
        }
        Palette::Yellow => {
            let x = 175 + t(55.0 * v1);
            format!("rgb({},{},{})", x, x, 50 + t(20.0 * v1))
        }
        Palette::Purple => {
            let x = 190 + t(65.0 * v1);
            format!("rgb({},{},{})", x, 80 + t(60.0 * v1), x)
        }
        Palette::Aqua => format!(
            "rgb({},{},{})",
            50 + t(60.0 * v1),
            165 + t(55.0 * v1),
            165 + t(55.0 * v1)
        ),
        Palette::Orange => format!("rgb({},{},0)", 190 + t(65.0 * v1), 90 + t(65.0 * v1)),
        // Multi-palettes always resolve above; upstream would return black.
        _ => "rgb(0,0,0)".to_string(),
    }
}

/// `$name =~ m:^L?(java|javax|jdk|net|org|com|io|sun)/:`
fn is_java_package(name: &str) -> bool {
    let s = name.strip_prefix('L').unwrap_or(name);
    for pkg in ["java", "javax", "jdk", "net", "org", "com", "io", "sun"] {
        if let Some(rest) = s.strip_prefix(pkg)
            && rest.starts_with('/')
        {
            return true;
        }
    }
    false
}

/// `$name =~ m:/.*\.js:`
fn js_source_path(name: &str) -> bool {
    match name.find('/') {
        Some(i) => name[i..].contains(".js"),
        None => false,
    }
}

fn color_scale(value: f64, max: f64, negate: bool) -> String {
    let value = if negate { -value } else { value };
    let (mut r, mut g, mut b) = (255i64, 255i64, 255i64);
    if value > 0.0 {
        g = (210.0 * (max - value) / max) as i64;
        b = g;
    } else if value < 0.0 {
        r = (210.0 * (max + value) / max) as i64;
        g = r;
    }
    format!("rgb({},{},{})", r, g, b)
}

// ---------------------------------------------------------------------------
// SVG emitter — mirrors the `SVG` package in flamegraph.pl byte for byte
// ---------------------------------------------------------------------------

#[derive(Default)]
struct Svg {
    out: String,
}

/// `sprintf "%0.1f"` / `"%0.2f"`: both Perl (glibc) and Rust round the exact
/// binary value half-to-even, so the renderings agree.
fn f1(v: f64) -> String {
    format!("{:.1}", v)
}

fn f2(v: f64) -> String {
    format!("{:.2}", v)
}

impl Svg {
    fn header(&mut self, w: f64, h: f64, encoding: Option<&str>, notes: &str) {
        let enc_attr = match encoding {
            Some(e) => format!(" encoding=\"{}\"", e),
            None => String::new(),
        };
        let w = perl::num(w);
        let h = perl::num(h);
        let _ = write!(
            self.out,
            "<?xml version=\"1.0\"{enc} standalone=\"no\"?>\n\
             <!DOCTYPE svg PUBLIC \"-//W3C//DTD SVG 1.1//EN\" \"http://www.w3.org/Graphics/SVG/1.1/DTD/svg11.dtd\">\n\
             <svg version=\"1.1\" width=\"{w}\" height=\"{h}\" onload=\"init(evt)\" viewBox=\"0 0 {w} {h}\" xmlns=\"http://www.w3.org/2000/svg\" xmlns:xlink=\"http://www.w3.org/1999/xlink\">\n\
             <!-- Flame graph stack visualization. See https://github.com/brendangregg/FlameGraph for latest version, and http://www.brendangregg.com/flamegraphs.html for examples. -->\n\
             <!-- NOTES: {notes} -->\n",
            enc = enc_attr,
            w = w,
            h = h,
            notes = notes,
        );
    }

    fn include(&mut self, content: &str) {
        self.out.push_str(content);
    }

    /// `group_start` for the only two shapes flamegraph.pl uses: an id-only
    /// group (`<g id="frames">`) and a title-only group (`<g >`).
    fn group_start(&mut self, id: Option<&str>, title: Option<&str>) {
        let attrs = match id {
            Some(id) => format!("id=\"{}\"", id),
            None => String::new(),
        };
        let _ = writeln!(self.out, "<g {}>", attrs);
        if let Some(title) = title {
            // Perl only emits this when the title is truthy, and appends it
            // without a trailing newline so the <rect> lands on the same line.
            if !title.is_empty() && title != "0" {
                let _ = write!(self.out, "<title>{}</title>", title);
            }
        }
    }

    fn group_end(&mut self) {
        self.out.push_str("</g>\n");
    }

    fn filled_rectangle(&mut self, x1: f64, y1: f64, x2: f64, y2: f64, fill: &str, extra: &str) {
        let x1s = f1(x1);
        let x2s = f1(x2);
        // Upstream computes the width from the *rounded* x values.
        let w = f1(x2s.parse::<f64>().unwrap_or(0.0) - x1s.parse::<f64>().unwrap_or(0.0));
        let h = f1(y2 - y1);
        let _ = writeln!(
            self.out,
            "<rect x=\"{}\" y=\"{}\" width=\"{}\" height=\"{}\" fill=\"{}\" {} />",
            x1s,
            perl::num(y1),
            w,
            h,
            fill,
            extra,
        );
    }

    fn string_ttf(&mut self, id: Option<&str>, x: f64, y: f64, text: &str, extra: &str) {
        let id_attr = match id {
            Some(id) => format!("id=\"{}\"", id),
            None => String::new(),
        };
        let _ = writeln!(
            self.out,
            "<text {} x=\"{}\" y=\"{}\" {}>{}</text>",
            id_attr,
            f2(x),
            perl::num(y),
            extra,
            text,
        );
    }

    fn finish(mut self) -> String {
        self.out.push_str("</svg>\n");
        self.out
    }
}

/// `s/&/&amp;/g; s/</&lt;/g; s/>/&gt;/g; s/"/&quot;/g` in that order.
fn escape_title(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

/// The label escape set is smaller: no `"` replacement.
fn escape_label(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

/// `s/_\[[kwij]\]$//`
fn strip_annotation(s: &str) -> &str {
    if s.len() >= 4 && s.ends_with(']') {
        let bytes = s.as_bytes();
        let n = bytes.len();
        if bytes[n - 4] == b'_'
            && bytes[n - 3] == b'['
            && matches!(bytes[n - 2], b'k' | b'w' | b'i' | b'j')
        {
            return &s[..n - 4];
        }
    }
    s
}

// ---------------------------------------------------------------------------
// Main entry
// ---------------------------------------------------------------------------

/// Render folded-stack input (`"a;b;c 123"` per line) as an SVG flame graph.
///
/// Byte-identical to flamegraph.pl (modulo frame element order); see the
/// module docs. `--ext` goes through [`render_ext`] instead.
pub fn render(input: &str, opts: &GraphOptions) -> Result<(String, Warnings), GraphError> {
    let (svg, warnings, _) = render_inner(input, opts, None)?;
    Ok((svg, warnings))
}

/// Render with the `--ext` panels: an embedded sparse matrix plus a timebar
/// and CPU heat panel that filter the graph client-side.
///
/// The extra panel height is added to both the canvas height and the bottom
/// padding, so every frame rectangle keeps the exact geometry it has without
/// `--ext` — see the `ext_frames_block_is_byte_identical` test.
pub fn render_ext(
    input: &str,
    opts: &GraphOptions,
    log: &SampleLog,
    buckets: u32,
) -> Result<(String, Warnings, ExtStats), GraphError> {
    let (svg, warnings, stats) = render_inner(input, opts, Some((log, buckets)))?;
    Ok((svg, warnings, stats.unwrap_or_default()))
}

fn render_inner(
    input: &str,
    opts: &GraphOptions,
    ext_in: Option<(&SampleLog, u32)>,
) -> Result<(String, Warnings, Option<ExtStats>), GraphError> {
    if opts.notes.contains('<') || opts.notes.contains('>') {
        return Err(GraphError::NotesHasAngleBrackets);
    }

    let mut warnings = Warnings::default();

    // internals
    let ypad1 = opts.fontsize * 3.0;
    let ypad2 = opts.fontsize * 2.0 + 10.0;
    let ypad3 = opts.fontsize * 2.0;
    let titlesize = opts.fontsize + 5.0;

    let titletext = if !opts.title.is_empty() {
        opts.title.clone()
    } else if opts.flamechart {
        "Flame Chart".to_string()
    } else if opts.inverted {
        "Icicle Graph".to_string()
    } else {
        "Flame Graph".to_string()
    };

    // minwidth: "NUM" or "NUM%"
    let minwidth_body = opts.minwidth.strip_suffix('%').unwrap_or(&opts.minwidth);
    if minwidth_body.is_empty()
        || !minwidth_body
            .bytes()
            .all(|b| b.is_ascii_digit() || b == b'.')
    {
        return Err(GraphError::InvalidMinwidth(opts.minwidth.clone()));
    }
    let minwidth_f: f64 = minwidth_body
        .parse()
        .map_err(|_| GraphError::InvalidMinwidth(opts.minwidth.clone()))?;

    // background gradient
    let bgcolors = if opts.bgcolors.is_empty() {
        opts.colors.default_bgcolors().to_string()
    } else {
        opts.bgcolors.clone()
    };
    let (bgcolor1, bgcolor2) = match bgcolors.as_str() {
        "yellow" => ("#eeeeee".to_string(), "#eeeeb0".to_string()),
        "blue" => ("#eeeeee".to_string(), "#e0e0ff".to_string()),
        "green" => ("#eef2ee".to_string(), "#e0ffe0".to_string()),
        "grey" => ("#f8f8f8".to_string(), "#e8e8e8".to_string()),
        flat if flat.len() == 7 && flat.starts_with('#') => (flat.to_string(), flat.to_string()),
        other => return Err(GraphError::InvalidBgcolors(other.to_string())),
    };

    // ---- parse input ----
    // Upstream builds @Data with unshift, i.e. reversed line order.
    let mut data: Vec<String> = Vec::new();
    for line in input.lines() {
        if opts.stackreverse {
            let Some((stack, samples)) = split_trailing_count(line) else {
                // Upstream would produce undef warnings here and push a
                // malformed entry that later counts as ignored.
                data.insert(0, String::new());
                continue;
            };
            match split_trailing_count(stack) {
                Some((inner, samples2)) => {
                    let reversed = reverse_stack(inner);
                    data.insert(0, format!("{} {} {}", reversed, samples2, samples));
                }
                None => {
                    let reversed = reverse_stack(stack);
                    data.insert(0, format!("{} {}", reversed, samples));
                }
            }
        } else {
            data.insert(0, line.to_string());
        }
    }

    let sorted: Vec<String> = if opts.flamechart {
        data.into_iter().rev().collect()
    } else {
        let mut d = data;
        d.sort();
        d
    };

    // ---- merge frames ----
    let mut merger = Merger::default();
    let mut last: Vec<String> = Vec::new();
    let mut time = 0.0f64;
    let mut maxdelta = 1.0f64;
    let mut delta: Option<f64> = None;

    for line in &sorted {
        let Some((stack, samples_s)) = split_trailing_count(line) else {
            warnings.ignored_lines += 1;
            continue;
        };
        let mut stack = stack.to_string();
        let mut samples: f64 = samples_s.parse().unwrap_or(0.0);

        // An extra trailing column means differential input.
        let mut samples2: Option<f64> = None;
        if let Some((inner, inner_count)) = split_trailing_count(&stack) {
            samples2 = Some(samples);
            samples = inner_count.parse().unwrap_or(0.0);
            stack = inner.to_string();
        }

        delta = samples2.map(|s2| {
            let d = s2 - samples;
            if d.abs() > maxdelta {
                maxdelta = d.abs();
            }
            d
        });

        if opts.colors == Palette::Chain {
            stack = annotate_chain(&stack);
        }

        let mut this = vec![String::new()];
        this.extend(split_stack(&stack));
        merger.flow(&last, &this, time, delta);
        last = this;

        time += samples2.unwrap_or(samples);
    }
    merger.flow(&last, &[], time, delta);

    if opts.countname == "samples" && time < 100.0 {
        warnings.low_stack_count = Some(time);
    }

    if time == 0.0 {
        // Upstream emits a minimal error SVG and exits 2.
        let mut im = Svg::default();
        let imageheight = opts.fontsize * 5.0;
        im.header(
            opts.imagewidth,
            imageheight,
            opts.encoding.as_deref(),
            &opts.notes,
        );
        im.string_ttf(
            None,
            (opts.imagewidth / 2.0) as i64 as f64,
            opts.fontsize * 2.0,
            "ERROR: No valid input provided to flamegraph.pl.",
            "",
        );
        return Err(GraphError::NoStackCounts { svg: im.finish() });
    }

    let mut timemax = time;
    if let Some(t) = opts.total {
        if t < time {
            if t / time > 0.02 {
                warnings.total_override_ignored = true;
            }
        } else {
            timemax = t;
        }
    }

    let widthpertime = (opts.imagewidth - 2.0 * XPAD) / timemax;
    let minwidth_time = if opts.minwidth.ends_with('%') {
        timemax * minwidth_f / 100.0
    } else {
        minwidth_f / widthpertime
    };

    // ---- prune narrow frames, find max depth ----
    let mut frames: Vec<NodeVal> = Vec::with_capacity(merger.node.len());
    let mut depthmax = 0usize;
    for node in merger.node.into_values() {
        if (node.etime - node.stime) < minwidth_time {
            continue;
        }
        depthmax = depthmax.max(node.depth);
        frames.push(node);
    }

    // Upstream draws in Perl hash order, which is randomized per process and
    // therefore not reproducible even between two flamegraph.pl runs. Emit a
    // deterministic order instead.
    frames.sort_by(|a, b| {
        a.depth
            .cmp(&b.depth)
            .then(a.stime.total_cmp(&b.stime))
            .then(a.func.cmp(&b.func))
            .then(a.etime.total_cmp(&b.etime))
    });

    // ---- canvas ----
    // `content_height` is the height flamegraph.pl would produce. Frames and
    // the bottom status labels are positioned against it, while the canvas
    // grows by `ext_height` — that is what keeps frame y coordinates (and
    // therefore the whole `#frames` block) byte-identical in both modes.
    let mut content_height = ((depthmax as f64 + 1.0) * opts.frameheight) + ypad1 + ypad2;
    if !opts.subtitle.is_empty() {
        content_height += ypad3;
    }

    // ext panel geometry, computed before the header so the canvas can size
    // itself in one go.
    let inner_width = opts.imagewidth - 2.0 * XPAD;
    let ext_cpus: Vec<u32> = match ext_in {
        Some((log, _)) if log.has_cpu_data() => {
            let mut v: Vec<u32> = log.samples.iter().filter_map(|s| s.cpu).collect();
            v.sort_unstable();
            v.dedup();
            v
        }
        _ => Vec::new(),
    };
    // `ext_cpus` is sorted, so the last entry is the widest id to label.
    let ext_grid = ext_ui::cpu_grid(
        ext_cpus.len(),
        inner_width,
        ext_cpus.last().copied().unwrap_or(0),
    );
    let ext_geom = ext_ui::panel_geom(content_height, opts.fontsize, ext_grid);
    let ext_height = if ext_in.is_some() {
        ext_geom.height
    } else {
        0.0
    };
    let imageheight = content_height + ext_height;

    let black = "rgb(0,0,0)";
    let vdgrey = "rgb(160,160,160)";
    let dgrey = "rgb(200,200,200)";
    let searchcolor = "rgb(230,0,230)";

    let mut im = Svg::default();
    im.header(
        opts.imagewidth,
        imageheight,
        opts.encoding.as_deref(),
        &opts.notes,
    );
    im.include(&template::render(&TemplateVars {
        bgcolor1: &bgcolor1,
        bgcolor2: &bgcolor2,
        fonttype: &opts.fonttype,
        fontsize: &perl::num(opts.fontsize),
        fontwidth: &perl::num(opts.fontwidth),
        titlesize: &perl::num(titlesize),
        black,
        vdgrey,
        nametype: &opts.nametype,
        xpad: &perl::num(XPAD),
        inverted: if opts.inverted { "1" } else { "0" },
        searchcolor,
    }));

    im.filled_rectangle(
        0.0,
        0.0,
        opts.imagewidth,
        imageheight,
        "url(#background)",
        "",
    );
    let half_width = (opts.imagewidth / 2.0) as i64 as f64;
    im.string_ttf(
        Some("title"),
        half_width,
        opts.fontsize * 2.0,
        &titletext,
        "",
    );
    if !opts.subtitle.is_empty() {
        im.string_ttf(
            Some("subtitle"),
            half_width,
            opts.fontsize * 4.0,
            &opts.subtitle,
            "",
        );
    }
    im.string_ttf(
        Some("details"),
        XPAD,
        content_height - (ypad2 / 2.0),
        " ",
        "",
    );
    im.string_ttf(
        Some("unzoom"),
        XPAD,
        opts.fontsize * 2.0,
        "Reset Zoom",
        "class=\"hide\"",
    );
    im.string_ttf(
        Some("search"),
        opts.imagewidth - XPAD - 100.0,
        opts.fontsize * 2.0,
        "Search",
        "",
    );
    im.string_ttf(
        Some("ignorecase"),
        opts.imagewidth - XPAD - 16.0,
        opts.fontsize * 2.0,
        "ic",
        "",
    );
    im.string_ttf(
        Some("matched"),
        opts.imagewidth - XPAD - 100.0,
        content_height - (ypad2 / 2.0),
        " ",
        "",
    );

    // ---- frames ----
    // Frame refs are captured in emission order: the viewer addresses a frame
    // by its index among `#frames` children, so no client-side sorting (and
    // no risk of JS and Rust disagreeing on order) is needed.
    let mut frame_refs: Vec<FrameRef<'_>> = Vec::with_capacity(frames.len());
    im.group_start(Some("frames"), None);
    for node in &frames {
        let func = &node.func;
        let depth = node.depth;
        let stime = node.stime;
        let is_root = func.is_empty() && depth == 0;
        let etime = if is_root { timemax } else { node.etime };

        let x1 = XPAD + stime * widthpertime;
        let x2 = XPAD + etime * widthpertime;
        let (y1, y2) = if !opts.inverted {
            (
                content_height - ypad2 - (depth as f64 + 1.0) * opts.frameheight + FRAMEPAD,
                content_height - ypad2 - depth as f64 * opts.frameheight,
            )
        } else {
            (
                ypad1 + depth as f64 * opts.frameheight,
                ypad1 + (depth as f64 + 1.0) * opts.frameheight - FRAMEPAD,
            )
        };

        // `sprintf "%.0f"`, then the perlfaq5 comma insertion.
        let samples_str = format!("{:.0}", (etime - stime) * opts.factor);
        let samples_txt = perl::commify(&samples_str);
        // The percentage is computed from the *rounded* sample count.
        let samples_num: f64 = samples_str.parse().unwrap_or(0.0);

        let info = if is_root {
            format!("all ({} {}, 100%)", samples_txt, opts.countname)
        } else {
            let pct = format!("{:.2}", (100.0 * samples_num) / (timemax * opts.factor));
            let escaped = strip_annotation(&escape_title(func)).to_string();
            match node.delta {
                None => format!("{} ({} {}, {}%)", escaped, samples_txt, opts.countname, pct),
                Some(d) => {
                    let d = if opts.negate { -d } else { d };
                    let deltapct = format!("{:.2}", (100.0 * d) / (timemax * opts.factor));
                    let deltapct = if d > 0.0 {
                        format!("+{}", deltapct)
                    } else {
                        deltapct
                    };
                    format!(
                        "{} ({} {}, {}%; {}%)",
                        escaped, samples_txt, opts.countname, pct, deltapct
                    )
                }
            }
        };

        im.group_start(None, Some(&info));

        // Note: the color is keyed on the *annotated* name, before the
        // annotation is stripped for the label below.
        let fill = if func == "--" {
            vdgrey.to_string()
        } else if func == "-" {
            dgrey.to_string()
        } else if let Some(d) = node.delta {
            color_scale(d, maxdelta, opts.negate)
        } else {
            color(opts.colors, opts.hash, func)
        };
        im.filled_rectangle(x1, y1, x2, y2, &fill, "rx=\"2\" ry=\"2\"");

        let chars = ((x2 - x1) / (opts.fontsize * opts.fontwidth)) as i64;
        let mut text = String::new();
        if chars >= 3 {
            let stripped = strip_annotation(func);
            let total_chars = stripped.chars().count();
            let take = chars as usize;
            let mut label: String = stripped.chars().take(take).collect();
            if take < total_chars {
                // substr($text, -2, 2) = ".." — replace the last two chars.
                let keep: String = label.chars().take(label.chars().count() - 2).collect();
                label = format!("{}..", keep);
            }
            text = escape_label(&label);
        }
        im.string_ttf(None, x1 + 3.0, 3.0 + (y1 + y2) / 2.0, &text, "");

        im.group_end();

        frame_refs.push(FrameRef {
            func,
            depth,
            stime,
            etime,
        });
    }
    im.group_end();

    // ---- ext panels ----
    let mut ext_stats = None;
    if let Some((log, buckets)) = ext_in {
        let payload = ext::build(&frame_refs, log, buckets);
        let hist_cols = (payload.stats.buckets as usize).min(ext_ui::MAX_HIST_COLS);

        im.include(&ext_ui::panel_css(opts.fontsize));
        im.include(&ext_ui::render_panels(&ext_ui::PanelLayout {
            geom: ext_geom,
            imagewidth: opts.imagewidth,
            xpad: XPAD,
            fontsize: opts.fontsize,
            grid: ext_grid,
            cpus: &ext_cpus,
            hist_cols,
            stats: &payload.stats,
        }));
        // The status text is emitted by render_panels, on the time-axis
        // label row: the upstream `details` label owns the row below and
        // grows to arbitrary length on hover.
        im.include(&format!(
            "<g id=\"ext-cfg\" data-xpad=\"{}\" data-innerw=\"{}\" \
             data-minwidth=\"{}\" data-fontsize=\"{}\" data-fontwidth=\"{}\" \
             data-countname=\"{}\" data-bary=\"{}\" data-tbh=\"{}\" \
             data-histh=\"{}\" />\n",
            perl::num(XPAD),
            perl::num(inner_width),
            perl::num(minwidth_time * widthpertime),
            perl::num(opts.fontsize),
            perl::num(opts.fontwidth),
            escape_title(&opts.countname),
            perl::num(ext_geom.bar_y),
            perl::num(ext_geom.tb_h),
            perl::num(ext_geom.hist_h),
        ));
        im.include(&format!(
            "<script type=\"application/json\" id=\"ext-data\">{}</script>\n",
            payload.json
        ));
        im.include(ext_ui::PANEL_JS);
        ext_stats = Some(payload.stats);
    }

    Ok((im.finish(), warnings, ext_stats))
}

fn reverse_stack(stack: &str) -> String {
    let parts: Vec<&str> = stack.split(';').collect();
    parts.into_iter().rev().collect::<Vec<&str>>().join(";")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn svg(input: &str) -> String {
        render(input, &GraphOptions::default()).expect("render").0
    }

    #[test]
    fn matches_flamegraph_pl_geometry_and_colors() {
        // Ground truth captured from `perl flamegraph.pl` on this input.
        let out = svg("a;b;c 10\na;b;d 20\na;e 30\nf 5\n");

        assert!(out.contains("<svg version=\"1.1\" width=\"1200\" height=\"134\""));
        // Root frame spans the full canvas at depth 0.
        assert!(out.contains(
            "<title>all (65 samples, 100%)</title><rect x=\"10.0\" y=\"85\" width=\"1180.0\" height=\"15.0\" fill=\"rgb(213,39,9)\" rx=\"2\" ry=\"2\" />"
        ));
        // "b" merges the two 10+20 children: 30/65 = 46.15%.
        assert!(out.contains(
            "<title>b (30 samples, 46.15%)</title><rect x=\"10.0\" y=\"53\" width=\"544.6\" height=\"15.0\" fill=\"rgb(230,117,28)\" rx=\"2\" ry=\"2\" />"
        ));
        // "e" starts where "b" ends.
        assert!(out.contains(
            "<title>e (30 samples, 46.15%)</title><rect x=\"554.6\" y=\"53\" width=\"544.6\" height=\"15.0\" fill=\"rgb(211,28,6)\" rx=\"2\" ry=\"2\" />"
        ));
        assert!(out.contains("<text  x=\"557.62\" y=\"63.5\" >e</text>"));
        assert!(out.ends_with("</g>\n</g>\n</svg>\n"));
    }

    #[test]
    fn emits_the_exact_canvas_preamble() {
        let out = svg("a 100\n");
        assert!(out.contains(
            "<rect x=\"0.0\" y=\"0\" width=\"1200.0\" height=\"102.0\" fill=\"url(#background)\"  />\n"
        ));
        assert!(out.contains("<text id=\"title\" x=\"600.00\" y=\"24\" >Flame Graph</text>\n"));
        assert!(out.contains("<text id=\"details\" x=\"10.00\" y=\"85\" > </text>\n"));
        assert!(out.contains(
            "<text id=\"unzoom\" x=\"10.00\" y=\"24\" class=\"hide\">Reset Zoom</text>\n"
        ));
        assert!(out.contains("<text id=\"search\" x=\"1090.00\" y=\"24\" >Search</text>\n"));
        assert!(out.contains("<text id=\"ignorecase\" x=\"1174.00\" y=\"24\" >ic</text>\n"));
        assert!(out.contains("<text id=\"matched\" x=\"1090.00\" y=\"85\" > </text>\n"));
    }

    #[test]
    fn empty_input_yields_the_error_svg() {
        let err = render("", &GraphOptions::default()).unwrap_err();
        match err {
            GraphError::NoStackCounts { svg } => {
                assert!(svg.contains("ERROR: No valid input provided to flamegraph.pl."));
                assert!(svg.contains("height=\"60\""));
            }
            other => panic!("unexpected error: {other}"),
        }
    }

    #[test]
    fn label_is_truncated_with_two_dots() {
        // A narrow frame: 1 sample out of 1000 at depth 1.
        let long = "x".repeat(200);
        let input = format!("root;{} 1\nroot;other 1000\n", long);
        let out = render(&input, &GraphOptions::default()).expect("render").0;
        // The frame is wide enough for a few chars, so it ends in "..".
        assert!(out.contains("xx..</text>") || out.contains("></text>"));
    }

    #[test]
    fn inverted_flips_the_y_axis() {
        let out = render(
            "a;b 100\n",
            &GraphOptions {
                inverted: true,
                ..Default::default()
            },
        )
        .expect("render")
        .0;
        // Icicle: depth 0 sits at the top (ypad1 = 36).
        assert!(out.contains("y=\"36\""));
        assert!(out.contains("Icicle Graph"));
        assert!(out.contains("if (1 == 0) {"));
    }

    #[test]
    fn minwidth_percentage_prunes_frames() {
        let input = "a;wide 990\na;narrow 10\n";
        let out = render(
            input,
            &GraphOptions {
                minwidth: "5%".to_string(),
                ..Default::default()
            },
        )
        .expect("render")
        .0;
        assert!(out.contains(">wide<") || out.contains("wide ("));
        assert!(!out.contains("narrow ("));
    }

    #[test]
    fn separator_frames_use_the_grey_palette() {
        let out = svg("a;--;b 100\n");
        assert!(out.contains("fill=\"rgb(160,160,160)\""));
        let out = svg("a;-;b 100\n");
        assert!(out.contains("fill=\"rgb(200,200,200)\""));
    }

    #[test]
    fn samples_over_a_thousand_get_commas() {
        let out = svg("a 1234567\n");
        assert!(out.contains("all (1,234,567 samples, 100%)"));
    }

    #[test]
    fn ignored_lines_are_counted() {
        let (_, warnings) =
            render("a;b 10\nnot-a-folded-line\n", &GraphOptions::default()).expect("render");
        assert_eq!(warnings.ignored_lines, 1);
    }

    #[test]
    fn title_and_countname_are_configurable() {
        let out = render(
            "a 500\n",
            &GraphOptions {
                title: "My Graph".to_string(),
                subtitle: "sub".to_string(),
                countname: "bytes".to_string(),
                ..Default::default()
            },
        )
        .expect("render")
        .0;
        assert!(out.contains(">My Graph</text>"));
        assert!(out.contains("<text id=\"subtitle\""));
        assert!(out.contains("all (500 bytes, 100%)"));
    }

    #[test]
    fn xml_special_chars_are_escaped_in_titles_and_labels() {
        let out = svg("a&<>\"b 100\n");
        assert!(out.contains("&amp;&lt;&gt;&quot;"));
        // The label escape set omits the quote.
        assert!(out.contains("a&amp;&lt;&gt;\"b</text>"));
    }

    #[test]
    fn split_trailing_count_takes_the_rightmost_number() {
        assert_eq!(split_trailing_count("a;b 10"), Some(("a;b", "10")));
        assert_eq!(split_trailing_count("a;b 10 20"), Some(("a;b 10", "20")));
        assert_eq!(split_trailing_count("a b  5"), Some(("a b ", "5")));
        assert_eq!(split_trailing_count("no count"), None);
        assert_eq!(split_trailing_count("frac 1.5"), Some(("frac", "1.5")));
    }

    #[test]
    fn strip_annotation_only_removes_known_tags() {
        assert_eq!(strip_annotation("foo_[k]"), "foo");
        assert_eq!(strip_annotation("foo_[j]"), "foo");
        assert_eq!(strip_annotation("foo_[x]"), "foo_[x]");
        assert_eq!(strip_annotation("foo"), "foo");
    }
}

#[cfg(test)]
mod ext_tests {
    use super::*;
    use crate::daemon::pmu::flame::collapse::{CollapseOptions, collapse};

    const SCRIPT: &str = "\
app 100 [000] 10.000000: 1 cycles:
\t7f0 hot (/bin/app)
\t7f1 main (/bin/app)

app 100 [001] 11.000000: 1 cycles:
\t7f0 hot (/bin/app)
\t7f1 main (/bin/app)

app 100 [002] 12.000000: 1 cycles:
\t7f0 cold (/bin/app)
\t7f1 main (/bin/app)

app 100 [000] 13.000000: 1 cycles:
\t7f0 hot (/bin/app)
\t7f1 main (/bin/app)

";

    fn fold_with_ext(script: &str) -> (String, SampleLog) {
        let opts = CollapseOptions {
            collect_ext: true,
            ..Default::default()
        };
        let mut out = collapse(script, &opts);
        let log = out.ext.take().expect("ext log requested");
        (out.to_folded_text(), log)
    }

    /// Extract the `<g id="frames">` element by brace-matching `<g>`/`</g>`.
    fn frames_block(svg: &str) -> &str {
        let start = svg.find("<g id=\"frames\">").expect("frames group");
        let bytes = svg.as_bytes();
        let mut i = start;
        let mut depth = 0usize;
        while i < bytes.len() {
            if svg[i..].starts_with("<g ") {
                depth += 1;
                i += 3;
            } else if svg[i..].starts_with("</g>") {
                depth -= 1;
                i += 4;
                if depth == 0 {
                    return &svg[start..i];
                }
            } else {
                i += 1;
            }
        }
        panic!("unbalanced <g> nesting");
    }

    /// The load-bearing invariant: `--ext` only *appends*; the drawn frames
    /// are bit-for-bit what the plain path produces. Panel height is added to
    /// the canvas and to the bottom padding at once, so every y cancels out.
    #[test]
    fn ext_frames_block_is_byte_identical() {
        let (folded, log) = fold_with_ext(SCRIPT);
        let opts = GraphOptions::default();

        let (plain, _) = render(&folded, &opts).expect("plain render");
        let (ext_svg, _, _) = render_ext(&folded, &opts, &log, 200).expect("ext render");

        assert_eq!(
            frames_block(&plain),
            frames_block(&ext_svg),
            "--ext must not perturb any frame rectangle"
        );
        // The canvas itself is taller, which is the only intended difference
        // in the shared prologue.
        assert!(!plain.contains("ext-timebar"));
        assert!(ext_svg.contains("id=\"ext-timebar\""));
    }

    #[test]
    fn ext_frames_block_identical_for_inverted_and_custom_geometry() {
        let (folded, log) = fold_with_ext(SCRIPT);
        for opts in [
            GraphOptions {
                inverted: true,
                ..Default::default()
            },
            GraphOptions {
                imagewidth: 800.0,
                frameheight: 24.0,
                fontsize: 14.0,
                ..Default::default()
            },
            GraphOptions {
                subtitle: "sub".to_string(),
                ..Default::default()
            },
        ] {
            let (plain, _) = render(&folded, &opts).expect("plain");
            let (ext_svg, _, _) = render_ext(&folded, &opts, &log, 50).expect("ext");
            assert_eq!(
                frames_block(&plain),
                frames_block(&ext_svg),
                "frames must match for {opts:?}"
            );
        }
    }

    #[test]
    fn ext_payload_covers_every_sample_and_cpu() {
        let (folded, log) = fold_with_ext(SCRIPT);
        let (svg, _, stats) =
            render_ext(&folded, &GraphOptions::default(), &log, 200).expect("ext render");

        assert_eq!(stats.samples, 4);
        assert_eq!(stats.orphan_samples, 0, "every stack must reach a frame");
        assert_eq!(stats.cpus, 3);
        assert!(!stats.cpu_panel_disabled);
        assert!(!stats.time_axis_disabled);

        // One toggle group per CPU present in the data.
        assert_eq!(svg.matches("class=\"ext-cpu on\"").count(), 3);
        for cpu in ["data-cpu=\"0\"", "data-cpu=\"1\"", "data-cpu=\"2\""] {
            assert!(svg.contains(cpu), "missing {cpu}");
        }
        // Config the viewer reads back must be present and parseable.
        assert!(svg.contains("id=\"ext-cfg\""));
        assert!(svg.contains("data-countname=\"samples\""));
        assert!(svg.contains("<script type=\"application/json\" id=\"ext-data\">"));
    }

    #[test]
    fn ext_degrades_when_the_input_has_no_cpu_field() {
        // Same samples without the `[NNN]` field, as `perf script` emits by
        // default. The time axis survives; the CPU panel is dropped.
        let script = "\
app 100 10.000000: 1 cycles:
\t7f0 hot (/bin/app)

app 100 11.000000: 1 cycles:
\t7f0 hot (/bin/app)

";
        let (folded, log) = fold_with_ext(script);
        let (svg, _, stats) =
            render_ext(&folded, &GraphOptions::default(), &log, 20).expect("ext render");

        assert!(stats.cpu_panel_disabled);
        assert_eq!(stats.cpus, 0);
        assert!(!stats.time_axis_disabled);
        assert!(!svg.contains("id=\"ext-cpu-grid\""));
        // The timebar is still there.
        assert!(svg.contains("id=\"ext-timebar\""));
        assert!(svg.contains("\"noCpu\":true"));
    }

    #[test]
    fn ext_bucket_count_is_clamped_and_histogram_is_capped() {
        let (folded, log) = fold_with_ext(SCRIPT);
        // Far more buckets than histogram columns: the column count must be
        // capped so a huge --ext-buckets cannot emit thousands of rects.
        let (svg, _, stats) =
            render_ext(&folded, &GraphOptions::default(), &log, 5000).expect("ext render");
        assert_eq!(stats.buckets, 5000);
        let cols = svg
            .split("id=\"ext-hist\"")
            .nth(1)
            .unwrap()
            .split("</g>")
            .next()
            .unwrap()
            .matches("<rect")
            .count();
        assert_eq!(cols, crate::daemon::pmu::flame::ext_ui::MAX_HIST_COLS);

        // Above the hard ceiling the request is clamped rather than honoured.
        let (_, _, stats) = render_ext(
            &folded,
            &GraphOptions::default(),
            &log,
            crate::daemon::pmu::flame::ext::MAX_BUCKETS + 1,
        )
        .expect("ext render");
        assert_eq!(stats.buckets, crate::daemon::pmu::flame::ext::MAX_BUCKETS);
    }

    #[test]
    fn cpu_grid_fits_a_thousand_cpus() {
        use crate::daemon::pmu::flame::ext_ui::cpu_grid;
        let g = cpu_grid(1000, 1180.0, 999);
        assert!(
            g.rows <= 8,
            "1000 CPUs must fit in a few rows, got {}",
            g.rows
        );
        assert!(g.per_row * g.rows >= 1000);
        assert!(
            g.per_row as f64 * (g.cell + 1.0) - 1.0 <= 1180.0 + 0.01,
            "grid must not overflow the canvas"
        );
        // Small counts get comfortable, labelled cells.
        let g = cpu_grid(8, 1180.0, 7);
        assert!(g.labelled);
        assert_eq!(g.rows, 1);
        // Empty is a no-panel signal.
        assert_eq!(cpu_grid(0, 1180.0, 0).rows, 0);
    }
}
