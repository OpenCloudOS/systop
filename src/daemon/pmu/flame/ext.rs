// `--ext`: time-range and per-CPU filtering embedded in the SVG.
//
// The folded format (`a;b;c 123`) is an aggregate count — the timestamp and
// CPU of each sample are discarded during collapsing, which is why the plain
// pipeline cannot filter by time. This module keeps a per-sample log during
// collapsing and turns it into a sparse 3-D matrix (stack x time bucket x CPU)
// that is embedded in the SVG, so a browser can recompute exact counts for any
// (time range, CPU set) combination with no server round-trip.
//
// Why sparse: measured on 447 863 real samples (5 398 unique stacks, 200
// buckets), a per-sample encoding is 3.6 MB while the sparse matrix is 123 KB
// for the time dimension alone — 1.7 % of the 1.08 M cells are non-zero,
// because sampling data is naturally sparse.

use std::collections::HashMap;

/// One collected sample: which stack, when, on which CPU, worth how much.
///
/// `stack_id` indexes [`SampleLog::stacks`]; interning keeps this struct at 24
/// bytes so a 450 k-sample capture costs ~11 MB instead of ~100 MB of
/// duplicated stack strings.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RawSample {
    /// Timestamp in nanoseconds, as parsed from the `perf script` header.
    /// `None` when the line carried no recognizable timestamp.
    pub time_ns: Option<u64>,
    /// CPU id from the `[NNN]` field, `None` when absent from the input.
    pub cpu: Option<u32>,
    pub stack_id: u32,
    /// The sample's period (its weight), mirroring the folded count.
    pub count: u64,
}

/// Per-sample log gathered while collapsing, plus the interning table.
#[derive(Debug, Default)]
pub struct SampleLog {
    pub samples: Vec<RawSample>,
    /// Interned stack strings, indexed by `RawSample::stack_id`.
    pub stacks: Vec<String>,
    ids: HashMap<String, u32>,
    /// Samples whose header carried no `[NNN]` CPU field.
    pub missing_cpu: u64,
    /// Samples whose header carried no parsable timestamp.
    pub missing_time: u64,
}

impl SampleLog {
    /// Record one sample. `stack` is the same semicolon-joined string that
    /// goes into the folded output, so ext data and frame geometry always
    /// agree on frame naming.
    pub fn push(&mut self, stack: &str, count: u64, time_ns: Option<u64>, cpu: Option<u32>) {
        let stack_id = match self.ids.get(stack) {
            Some(&id) => id,
            None => {
                let id = self.stacks.len() as u32;
                self.stacks.push(stack.to_string());
                self.ids.insert(stack.to_string(), id);
                id
            }
        };
        if cpu.is_none() {
            self.missing_cpu += 1;
        }
        if time_ns.is_none() {
            self.missing_time += 1;
        }
        self.samples.push(RawSample {
            time_ns,
            cpu,
            stack_id,
            count,
        });
    }

    /// Whether every collected sample carried a CPU id.
    ///
    /// `perf script` only emits the `[NNN]` field when asked (its default
    /// output omits it), so the CPU panel degrades to "absent" rather than
    /// failing the whole render.
    pub fn has_cpu_data(&self) -> bool {
        !self.samples.is_empty() && self.missing_cpu == 0
    }

    /// Whether the log has usable timestamps for the time axis.
    pub fn has_time_data(&self) -> bool {
        !self.samples.is_empty() && self.missing_time < self.samples.len() as u64
    }
}

// ---------------------------------------------------------------------------
// perf script header field extraction
// ---------------------------------------------------------------------------

/// Pull the timestamp and CPU id out of a `perf script` event-record header.
///
/// Deliberately independent of [`super::collapse::parse_event_record`]: that
/// function is a faithful port of the upstream Perl regex, backtracking quirks
/// included (a one-letter command name legitimately swallows the timestamp),
/// and it has unit tests pinning that behaviour. Re-deriving the fields here
/// means ext data can never perturb the folded output — if this parse fails,
/// only the ext panels degrade.
///
/// Recognized shapes (the fields are optional and order-stable in practice):
///
/// ```text
/// swapper     0 [000] 158665.570607: cpu-clock:
///                ^cpu  ^time
/// stress-ng-cpu 4021 [002] 158666.100000: 1000000 cycles:
/// bash 3950744 67724491.898996: 2004008 cpu-clock:pppH:     <- no CPU field
/// ```
pub fn parse_time_and_cpu(line: &str) -> (Option<u64>, Option<u32>) {
    (parse_header_time_ns(line), parse_header_cpu(line))
}

/// Find the `[NNN]` CPU field: an all-digit bracketed token.
///
/// Scans left to right and takes the first match. Frame lines are never passed
/// here, so bracketed module names like `[kernel.kallsyms]` are not a concern;
/// the all-digit requirement rejects them anyway.
fn parse_header_cpu(line: &str) -> Option<u32> {
    let bytes = line.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] != b'[' {
            i += 1;
            continue;
        }
        let start = i + 1;
        let mut end = start;
        while end < bytes.len() && bytes[end].is_ascii_digit() {
            end += 1;
        }
        if end > start
            && end < bytes.len()
            && bytes[end] == b']'
            && let Ok(cpu) = line[start..end].parse::<u32>()
        {
            return Some(cpu);
        }
        i += 1;
    }
    None
}

/// Find the `SSSS.UUUUUU:` timestamp and convert it to nanoseconds.
///
/// The timestamp is the decimal number immediately followed by `:`. Requiring
/// the colon is what distinguishes it from the sample period (which is a bare
/// integer) and from a PID.
fn parse_header_time_ns(line: &str) -> Option<u64> {
    let bytes = line.as_bytes();
    for (idx, _) in line.match_indices(':') {
        // Walk back over the candidate number.
        let mut start = idx;
        let mut seen_dot = false;
        let mut seen_digit = false;
        while start > 0 {
            let b = bytes[start - 1];
            if b.is_ascii_digit() {
                seen_digit = true;
                start -= 1;
            } else if b == b'.' && !seen_dot {
                seen_dot = true;
                start -= 1;
            } else {
                break;
            }
        }
        if !seen_digit || !seen_dot {
            continue;
        }
        if let Some(ns) = parse_decimal_seconds_to_ns(&line[start..idx]) {
            return Some(ns);
        }
    }
    None
}

/// `"158665.570607"` -> 158 665 570 607 000 ns.
///
/// The fraction is padded or truncated to 9 digits, so both microsecond
/// (`perf script` default) and nanosecond inputs land on the same scale.
fn parse_decimal_seconds_to_ns(s: &str) -> Option<u64> {
    let (secs, frac) = s.split_once('.')?;
    if secs.is_empty() || frac.is_empty() {
        return None;
    }
    let secs: u64 = secs.parse().ok()?;
    let mut nanos: u64 = 0;
    for i in 0..9 {
        nanos = nanos * 10
            + frac.as_bytes().get(i).map_or(0, |b| {
                if b.is_ascii_digit() {
                    u64::from(b - b'0')
                } else {
                    0
                }
            });
    }
    secs.checked_mul(1_000_000_000)?.checked_add(nanos)
}

// ---------------------------------------------------------------------------
// Sparse 3-D matrix construction
// ---------------------------------------------------------------------------

/// Lower bound for treating a timestamp as CLOCK_REALTIME: 2001-09-09.
///
/// perf's default clock is CLOCK_MONOTONIC, i.e. seconds since boot, which
/// stays below 1e9 unless a machine has been up for 31 years. CLOCK_REALTIME
/// in nanoseconds has been above 1e18 since 2001. The two ranges cannot
/// realistically overlap, which is what makes the guess safe.
const WALL_CLOCK_FLOOR_NS: u64 = 1_000_000_000_000_000_000;
/// Upper bound: 2096-10-02. Past this, assume a corrupt or synthetic value
/// rather than rendering a nonsense date.
const WALL_CLOCK_CEILING_NS: u64 = 4_000_000_000_000_000_000;

/// Whether `t_ns` is a wall-clock (CLOCK_REALTIME) timestamp rather than a
/// boot-relative one.
///
/// `systop pmu convert` writes CLOCK_REALTIME (the .pmu stores CLOCK_MONOTONIC
/// samples plus a `realtime_offset_ns` and convert applies it), as does
/// `perf record -k CLOCK_REALTIME`. A plain `perf record` does not.
pub fn is_wall_clock_ns(t_ns: u64) -> bool {
    (WALL_CLOCK_FLOOR_NS..=WALL_CLOCK_CEILING_NS).contains(&t_ns)
}

/// Default number of time buckets. 200 buckets over a 20 s capture is a 100 ms
/// resolution, which measured out at 123 KB for the time dimension alone.
pub const DEFAULT_BUCKETS: u32 = 200;
/// Guard rails for `--ext-buckets`.
pub const MIN_BUCKETS: u32 = 1;
pub const MAX_BUCKETS: u32 = 10_000;

/// A frame rectangle as emitted into the SVG, in emission order.
///
/// `stime`/`etime` are cumulative *sample counts* (flamegraph.pl's x-axis
/// unit), not wall-clock times.
#[derive(Debug, Clone, Copy)]
pub struct FrameRef<'a> {
    pub func: &'a str,
    pub depth: usize,
    pub stime: f64,
    pub etime: f64,
}

/// One non-zero cell: this many samples of slot `frame` landed in `bucket`
/// on `cpu`.
///
/// `frame` is a *slot* id, not a frame index, because `--minwidth` pruning
/// leaves horizontal holes that the viewer has to reproduce. With `N` frames:
///
/// * `0 .. N`      — "mass sitting immediately before frame i among its
///                    parent's children" (`before[i]`)
/// * `N .. 2N`     — "mass of frame i sorting after all of its children"
///                    (`tail[i - N]`)
///
/// A sample never lands on a bare frame id: whatever cannot be pushed into a
/// surviving child becomes either a leading gap of the next child or the
/// owning frame's tail. Frame counts are then reconstructed as
/// `cnt[i] = tail[i] + sum over children c of (before[c] + cnt[c])`, which
/// both keeps totals exact and puts every hole back where the static render
/// had it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Cell {
    frame: u32,
    cpu: u32,
    bucket: u32,
    count: u64,
}

/// The payload embedded into an `--ext` SVG.
#[derive(Debug)]
pub struct ExtPayload {
    /// JSON document handed to the browser.
    pub json: String,
    /// Diagnostics for stderr.
    pub stats: ExtStats,
}

#[derive(Debug, Default, Clone)]
pub struct ExtStats {
    pub samples: u64,
    pub cells: usize,
    pub frames: usize,
    pub buckets: u32,
    pub cpus: usize,
    /// Set when the CPU panel had to be dropped (input lacked `[NNN]`).
    pub cpu_panel_disabled: bool,
    /// Set when the time axis had to be dropped (no parsable timestamps).
    pub time_axis_disabled: bool,
    /// Samples with no timestamp; they occupy the always-selected spill bucket.
    pub untimed_samples: u64,
    /// Samples whose stack matched no surviving frame (should be 0).
    pub orphan_samples: u64,
    pub payload_bytes: usize,
    /// First sample timestamp, in whatever domain the input used.
    pub t0_ns: u64,
    /// Capture duration in nanoseconds.
    pub span_ns: u64,
    /// Set when `t0_ns` is CLOCK_REALTIME and can be shown as a date.
    pub wall_clock: bool,
    /// Seconds east of UTC used to render wall-clock times. Baked in at
    /// render time so the SVG shows the profiled host's local time wherever
    /// it is later opened.
    pub tz_offset_sec: i32,
}

/// Build the ext payload from the collected samples and the emitted frames.
///
/// `frames` must be in SVG emission order, which is what lets the browser
/// address a frame by its index among `#frames` children — no client-side
/// sorting, and therefore no risk of JS and Rust disagreeing on ordering.
pub fn build(frames: &[FrameRef<'_>], log: &SampleLog, buckets: u32) -> ExtPayload {
    let mut stats = ExtStats {
        samples: log.samples.iter().map(|s| s.count).sum(),
        frames: frames.len(),
        untimed_samples: log.missing_time,
        cpu_panel_disabled: !log.has_cpu_data(),
        time_axis_disabled: !log.has_time_data(),
        ..Default::default()
    };

    let parents = frame_parents(frames);
    let prefix_to_frame = frame_prefix_index(frames, &parents);
    // Children per frame, in emission order. Emission is sorted by stime, and
    // within a parent the folded strings are sorted, so a parent's children
    // are already in ascending `func` order — which lets the gap lookup be a
    // binary search.
    let mut children: Vec<Vec<u32>> = vec![Vec::new(); frames.len()];
    for (i, p) in parents.iter().enumerate() {
        if let Some(p) = p {
            children[*p as usize].push(i as u32);
        }
    }
    let nframes = frames.len() as u32;

    // Time bucketing. `t0`/`span` come from the observed sample range; a
    // zero-width span (single instant) collapses to one bucket.
    let times: Vec<u64> = log.samples.iter().filter_map(|s| s.time_ns).collect();
    let t0 = times.iter().copied().min().unwrap_or(0);
    let t1 = times.iter().copied().max().unwrap_or(0);
    let span = t1.saturating_sub(t0);
    let nb = if stats.time_axis_disabled || span == 0 {
        1
    } else {
        buckets.clamp(MIN_BUCKETS, MAX_BUCKETS)
    };
    // Samples without a timestamp go into a spill bucket one past the end,
    // which the viewer always includes. This keeps the ext totals identical
    // to the frame totals even on mixed input.
    let spill_bucket = nb;

    // Resolve each stack once rather than once per sample: which slot does
    // it belong to?
    let slot_of_stack: Vec<Option<u32>> = log
        .stacks
        .iter()
        .map(|stack| {
            let (frame, next) = deepest_frame(stack, &prefix_to_frame)?;
            Some(gap_slot(frame, next, frames, &children, nframes))
        })
        .collect();

    let mut cells: HashMap<(u32, u32, u32), u64> = HashMap::new();
    let mut cpu_set: std::collections::BTreeSet<u32> = std::collections::BTreeSet::new();

    for s in &log.samples {
        let Some(frame) = slot_of_stack[s.stack_id as usize] else {
            stats.orphan_samples += s.count;
            continue;
        };
        let bucket = match s.time_ns {
            Some(t) if !stats.time_axis_disabled && span > 0 => {
                let rel = t.saturating_sub(t0) as u128 * u128::from(nb);
                ((rel / u128::from(span)) as u32).min(nb - 1)
            }
            Some(_) => 0,
            None => spill_bucket,
        };
        // With the panel disabled every sample shares one pseudo-CPU, so the
        // cell count does not blow up for nothing.
        let cpu = if stats.cpu_panel_disabled {
            0
        } else {
            s.cpu.unwrap_or(0)
        };
        if !stats.cpu_panel_disabled {
            cpu_set.insert(cpu);
        }
        *cells.entry((frame, cpu, bucket)).or_insert(0) += s.count;
    }

    let mut cells: Vec<Cell> = cells
        .into_iter()
        .map(|((frame, cpu, bucket), count)| Cell {
            frame,
            cpu,
            bucket,
            count,
        })
        .collect();
    // Sort so the encoder can delta-compress: frame, then CPU, then bucket.
    cells.sort_unstable_by_key(|c| (c.frame, c.cpu, c.bucket));

    stats.cells = cells.len();
    stats.buckets = nb;
    stats.cpus = cpu_set.len();
    stats.t0_ns = t0;
    stats.span_ns = span;
    stats.wall_clock = !stats.time_axis_disabled && is_wall_clock_ns(t0);
    stats.tz_offset_sec = local_utc_offset_sec();

    let json = encode_json(
        &cells,
        &parents,
        &cpu_set.iter().copied().collect::<Vec<u32>>(),
        t0,
        span,
        nb,
        &stats,
    );
    stats.payload_bytes = json.len();

    ExtPayload { json, stats }
}

/// Parent index per frame.
///
/// Frames are emitted sorted by `(depth, stime, func, etime)`, so a parent
/// always precedes its children and `parent[i] < i`. The root (depth 0) has
/// no parent and is reported as `None`.
fn frame_parents(frames: &[FrameRef<'_>]) -> Vec<Option<u32>> {
    // Index frames by depth to limit the containment search.
    let mut by_depth: HashMap<usize, Vec<u32>> = HashMap::new();
    for (i, f) in frames.iter().enumerate() {
        by_depth.entry(f.depth).or_default().push(i as u32);
    }

    frames
        .iter()
        .map(|f| {
            if f.depth == 0 {
                return None;
            }
            let candidates = by_depth.get(&(f.depth - 1))?;
            // Ranges nest, so the parent is the unique depth-1 frame whose
            // span contains this frame's start.
            candidates.iter().copied().find(|&p| {
                let p = &frames[p as usize];
                p.stime <= f.stime && f.etime <= p.etime
            })
        })
        .collect()
}

/// Map every frame's full stack prefix to its index.
///
/// The prefix is the `;`-joined function names from depth 1 down to the frame,
/// i.e. exactly the prefix of the folded stack strings, which is what makes
/// sample attribution a plain string lookup.
fn frame_prefix_index(frames: &[FrameRef<'_>], parents: &[Option<u32>]) -> HashMap<String, u32> {
    let mut prefixes: Vec<String> = vec![String::new(); frames.len()];
    let mut index = HashMap::with_capacity(frames.len());

    // `parent[i] < i` lets a single forward pass build every prefix.
    for (i, f) in frames.iter().enumerate() {
        if f.depth == 0 {
            continue;
        }
        let prefix = match parents[i] {
            Some(p) => {
                let base = &prefixes[p as usize];
                if base.is_empty() {
                    f.func.to_string()
                } else {
                    format!("{};{}", base, f.func)
                }
            }
            None => f.func.to_string(),
        };
        prefixes[i] = prefix.clone();
        index.insert(prefix, i as u32);
    }
    index
}

/// Find the deepest frame whose prefix matches this stack, plus the stack
/// component that follows it (if any).
///
/// Frames form a chain from depth 1 downwards, so scanning forward and
/// stopping at the first missing prefix yields the deepest survivor. A stack
/// whose very first frame was pruned by `--minwidth` falls back to the root
/// frame (index 0), whose count therefore still includes it — which is why
/// counts stay exact under any filter even though pruned rectangles are
/// absent from the SVG.
///
/// The trailing component is what decides *where* the sample sits among the
/// frame's children; see [`gap_slot`].
fn deepest_frame<'a>(
    stack: &'a str,
    index: &HashMap<String, u32>,
) -> Option<(u32, Option<&'a str>)> {
    let mut prefix = String::with_capacity(stack.len());
    let mut leaf = 0u32; // the root frame is never pruned
    let mut next = None;
    for part in stack.split(';') {
        if !prefix.is_empty() {
            prefix.push(';');
        }
        prefix.push_str(part);
        match index.get(&prefix) {
            Some(&idx) => {
                leaf = idx;
                next = None;
            }
            None => {
                next = Some(part);
                break;
            }
        }
    }
    Some((leaf, next))
}

/// Pick the slot a sample occupies within `frame`.
///
/// Folded lines are string-sorted, so a sample that cannot descend into a
/// surviving child sits immediately before the first child that sorts after
/// it, or after every child when there is none. A stack that ends exactly at
/// `frame` is shorter than any `frame;child` line and therefore sorts first.
fn gap_slot(
    frame: u32,
    next: Option<&str>,
    frames: &[FrameRef<'_>],
    children: &[Vec<u32>],
    nframes: u32,
) -> u32 {
    let kids = &children[frame as usize];
    let pick = match next {
        // Ends at `frame`: sorts before all of its children.
        None => kids.first().copied(),
        Some(f) => {
            // First child whose func sorts after `f`. Equality cannot happen:
            // such a child would have matched during the prefix walk.
            let idx = kids.partition_point(|&c| frames[c as usize].func <= f);
            kids.get(idx).copied()
        }
    };
    match pick {
        Some(child) => child,    // before[child]
        None => nframes + frame, // tail[frame]
    }
}

// ---------------------------------------------------------------------------
// Encoding
// ---------------------------------------------------------------------------

/// Append `v` in base36. Compact and cheap to decode with `parseInt(s, 36)`.
fn push_b36(out: &mut String, mut v: u64) {
    if v == 0 {
        out.push('0');
        return;
    }
    let mut buf = [0u8; 13];
    let mut n = 0;
    while v > 0 {
        let d = (v % 36) as u8;
        buf[n] = if d < 10 { b'0' + d } else { b'a' + (d - 10) };
        v /= 36;
        n += 1;
    }
    for i in (0..n).rev() {
        out.push(buf[i] as char);
    }
}

/// Encode the cell list.
///
/// Layout (all numbers base36):
///
/// ```text
///   groups   := frame_group (';' frame_group)*
///   frame_group := frame_delta '|' cpu_group ('!' cpu_group)*
///   cpu_group   := cpu ':' entry (',' entry)*
///   entry       := bucket_delta ['*' count]
/// ```
///
/// `frame_delta` is the gap from the previous group's frame, `bucket_delta`
/// the gap from the previous entry in the same CPU group, and `count` is
/// omitted when it is 1 — which is the common case for high-frequency
/// sampling, where most (frame, cpu, bucket) triples hold a single sample.
fn encode_cells(cells: &[Cell]) -> String {
    let mut out = String::new();
    let mut prev_frame: Option<u32> = None;
    let mut prev_cpu: Option<u32> = None;
    let mut prev_bucket = 0u32;

    for c in cells {
        let new_frame = prev_frame != Some(c.frame);
        if new_frame {
            if prev_frame.is_some() {
                out.push(';');
            }
            let delta = c.frame - prev_frame.unwrap_or(0) - u32::from(prev_frame.is_some());
            push_b36(&mut out, u64::from(delta));
            out.push('|');
            prev_frame = Some(c.frame);
            prev_cpu = None;
        }
        if new_frame || prev_cpu != Some(c.cpu) {
            if !new_frame {
                out.push('!');
            }
            push_b36(&mut out, u64::from(c.cpu));
            out.push(':');
            prev_cpu = Some(c.cpu);
            prev_bucket = 0;
        } else {
            out.push(',');
        }
        push_b36(&mut out, u64::from(c.bucket - prev_bucket));
        prev_bucket = c.bucket;
        if c.count != 1 {
            out.push('*');
            push_b36(&mut out, c.count);
        }
    }
    out
}

/// Encode parent links as `(index - parent)` gaps, `0` marking the root.
fn encode_parents(parents: &[Option<u32>]) -> String {
    let mut out = String::new();
    for (i, p) in parents.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        match p {
            Some(p) => push_b36(&mut out, (i as u64) - u64::from(*p)),
            None => out.push('0'),
        }
    }
    out
}

/// Seconds east of UTC for the machine rendering the SVG.
fn local_utc_offset_sec() -> i32 {
    use chrono::Offset as _;
    chrono::Local::now().offset().fix().local_minus_utc()
}

/// `"2026-08-25 23:15:07"` in the offset baked into the payload.
///
/// Kept next to the detection logic so the static label the SVG carries and
/// the tick labels the viewer computes cannot drift apart in format.
pub fn format_wall_clock(t_ns: u64, tz_offset_sec: i32, with_date: bool) -> Option<String> {
    let secs = (t_ns / 1_000_000_000) as i64;
    let nanos = (t_ns % 1_000_000_000) as u32;
    let utc = chrono::DateTime::from_timestamp(secs, nanos)?;
    let tz = chrono::FixedOffset::east_opt(tz_offset_sec)?;
    let local = utc.with_timezone(&tz);
    Some(
        local
            .format(if with_date {
                "%Y-%m-%d %H:%M:%S"
            } else {
                "%H:%M:%S"
            })
            .to_string(),
    )
}

/// `"UTC+08:00"`, so a graph mailed across timezones stays unambiguous.
pub fn format_tz_offset(tz_offset_sec: i32) -> String {
    let sign = if tz_offset_sec < 0 { '-' } else { '+' };
    let abs = tz_offset_sec.abs();
    format!("UTC{}{:02}:{:02}", sign, abs / 3600, (abs % 3600) / 60)
}

fn encode_json(
    cells: &[Cell],
    parents: &[Option<u32>],
    cpus: &[u32],
    t0: u64,
    span: u64,
    nb: u32,
    stats: &ExtStats,
) -> String {
    let mut out = String::with_capacity(cells.len() * 4 + 512);
    out.push('{');
    out.push_str("\"v\":1");
    let _ = std::fmt::Write::write_fmt(
        &mut out,
        format_args!(
            ",\"t0\":{},\"span\":{},\"nb\":{},\"total\":{},\"untimed\":{}",
            t0, span, nb, stats.samples, stats.untimed_samples
        ),
    );
    let _ = std::fmt::Write::write_fmt(
        &mut out,
        format_args!(
            ",\"noCpu\":{},\"noTime\":{}",
            stats.cpu_panel_disabled, stats.time_axis_disabled
        ),
    );
    // `wall` gates every absolute time in the viewer: false means the input
    // was boot-relative, so the axis stays as offsets instead of inventing
    // a date.
    let _ = std::fmt::Write::write_fmt(
        &mut out,
        format_args!(
            ",\"wall\":{},\"tzoff\":{}",
            stats.wall_clock, stats.tz_offset_sec
        ),
    );
    out.push_str(",\"cpus\":[");
    for (i, c) in cpus.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        let _ = std::fmt::Write::write_fmt(&mut out, format_args!("{}", c));
    }
    out.push(']');
    out.push_str(",\"parent\":\"");
    out.push_str(&encode_parents(parents));
    out.push_str("\",\"cells\":\"");
    out.push_str(&encode_cells(cells));
    out.push_str("\"}");
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Mirror of the JS decoder, used to prove the encoding round-trips.
    fn decode_cells(s: &str) -> Vec<Cell> {
        let mut out = Vec::new();
        if s.is_empty() {
            return out;
        }
        let mut frame = 0u32;
        let mut first_group = true;
        for group in s.split(';') {
            let (fd, rest) = group.split_once('|').expect("frame group");
            let fd: u32 = u32::from_str_radix(fd, 36).unwrap();
            frame = if first_group { fd } else { frame + fd + 1 };
            first_group = false;
            for cpu_group in rest.split('!') {
                let (cpu, entries) = cpu_group.split_once(':').expect("cpu group");
                let cpu: u32 = u32::from_str_radix(cpu, 36).unwrap();
                let mut bucket = 0u32;
                for entry in entries.split(',') {
                    let (bd, count) = match entry.split_once('*') {
                        Some((b, c)) => (b, u64::from_str_radix(c, 36).unwrap()),
                        None => (entry, 1u64),
                    };
                    bucket += u32::from_str_radix(bd, 36).unwrap();
                    out.push(Cell {
                        frame,
                        cpu,
                        bucket,
                        count,
                    });
                }
            }
        }
        out
    }

    // 2026-08-25 23:15:07 UTC+08:00 -- the timestamp shape `systop pmu
    // convert` produces, and the one that motivated this feature.
    const EPOCH_T0: u64 = 1_787_670_907_000_000_000;

    #[test]
    fn wall_clock_detection_separates_the_two_perf_clocks() {
        // CLOCK_REALTIME ns: renderable as a date.
        assert!(is_wall_clock_ns(EPOCH_T0));

        // CLOCK_MONOTONIC ns from real captures on this box: 785 days and
        // 1.8 days of uptime. Rendering these as dates would claim the
        // profile was taken in 1972.
        assert!(!is_wall_clock_ns(67_827_311_682_492_000));
        assert!(!is_wall_clock_ns(158_665_570_607_000));

        // A machine would need 31 years of uptime to reach the floor, and
        // the ceiling rejects garbage rather than printing the year 5000.
        assert!(!is_wall_clock_ns(0));
        assert!(!is_wall_clock_ns(WALL_CLOCK_FLOOR_NS - 1));
        assert!(is_wall_clock_ns(WALL_CLOCK_FLOOR_NS));
        assert!(is_wall_clock_ns(WALL_CLOCK_CEILING_NS));
        assert!(!is_wall_clock_ns(WALL_CLOCK_CEILING_NS + 1));
        assert!(!is_wall_clock_ns(u64::MAX));
    }

    #[test]
    fn wall_clock_is_rendered_in_the_baked_in_offset() {
        // The offset travels with the SVG so a graph mailed abroad still
        // reads as the profiled host's local time.
        assert_eq!(
            format_wall_clock(EPOCH_T0, 8 * 3600, true).as_deref(),
            Some("2026-08-25 23:15:07")
        );
        assert_eq!(
            format_wall_clock(EPOCH_T0, 0, true).as_deref(),
            Some("2026-08-25 15:15:07")
        );
        // Half-hour and negative zones are not hypothetical (IST, PST).
        assert_eq!(
            format_wall_clock(EPOCH_T0, 5 * 3600 + 1800, true).as_deref(),
            Some("2026-08-25 20:45:07")
        );
        assert_eq!(
            format_wall_clock(EPOCH_T0, -8 * 3600, true).as_deref(),
            Some("2026-08-25 07:15:07")
        );
        // Time-only form, used for the axis ends.
        assert_eq!(
            format_wall_clock(EPOCH_T0, 8 * 3600, false).as_deref(),
            Some("23:15:07")
        );
    }

    #[test]
    fn tz_offset_is_labelled_unambiguously() {
        assert_eq!(format_tz_offset(8 * 3600), "UTC+08:00");
        assert_eq!(format_tz_offset(0), "UTC+00:00");
        assert_eq!(format_tz_offset(-8 * 3600), "UTC-08:00");
        assert_eq!(format_tz_offset(5 * 3600 + 1800), "UTC+05:30");
        assert_eq!(format_tz_offset(-(3 * 3600 + 1800)), "UTC-03:30");
    }

    #[test]
    fn stats_expose_the_window_only_for_wall_clock_input() {
        let frames = vec![frame("", 0, 0.0, 2.0), frame("app", 1, 0.0, 2.0)];

        let mut log = SampleLog::default();
        log.push("app", 1, Some(EPOCH_T0), Some(0));
        log.push("app", 1, Some(EPOCH_T0 + 5_000_000_000), Some(0));
        let p = build(&frames, &log, 10);
        assert!(p.stats.wall_clock);
        assert_eq!(p.stats.t0_ns, EPOCH_T0);
        assert_eq!(p.stats.span_ns, 5_000_000_000);
        assert!(p.json.contains("\"wall\":true"));

        // Boot-relative input must not be dressed up as a date.
        let mut log = SampleLog::default();
        log.push("app", 1, Some(158_665_570_607_000), Some(0));
        log.push("app", 1, Some(158_670_570_607_000), Some(0));
        let p = build(&frames, &log, 10);
        assert!(!p.stats.wall_clock);
        assert!(p.json.contains("\"wall\":false"));
    }

    #[test]
    fn untimed_input_is_never_wall_clock() {
        // No timestamps at all: t0 defaults to 0, and claiming 1970 would
        // be worse than showing nothing.
        let frames = vec![frame("", 0, 0.0, 1.0), frame("app", 1, 0.0, 1.0)];
        let mut log = SampleLog::default();
        log.push("app", 1, None, Some(0));
        let p = build(&frames, &log, 10);
        assert!(p.stats.time_axis_disabled);
        assert!(!p.stats.wall_clock, "no timestamps must not yield a date");
    }

    #[test]
    fn base36_matches_parse_int() {
        let mut s = String::new();
        push_b36(&mut s, 0);
        assert_eq!(s, "0");
        s.clear();
        push_b36(&mut s, 35);
        assert_eq!(s, "z");
        s.clear();
        push_b36(&mut s, 36);
        assert_eq!(s, "10");
        s.clear();
        push_b36(&mut s, 1_000_000);
        assert_eq!(s, "lfls");
        assert_eq!(u64::from_str_radix("lfls", 36).unwrap(), 1_000_000);
    }

    #[test]
    fn cell_encoding_round_trips() {
        let cells = vec![
            Cell {
                frame: 0,
                cpu: 0,
                bucket: 0,
                count: 5,
            },
            Cell {
                frame: 0,
                cpu: 0,
                bucket: 3,
                count: 1,
            },
            Cell {
                frame: 0,
                cpu: 7,
                bucket: 1,
                count: 2,
            },
            Cell {
                frame: 4,
                cpu: 0,
                bucket: 199,
                count: 1,
            },
            Cell {
                frame: 4,
                cpu: 768,
                bucket: 199,
                count: 40,
            },
        ];
        let encoded = encode_cells(&cells);
        assert_eq!(decode_cells(&encoded), cells);
        // 199 = 5*36 + 19 -> "5j"; emitted as a delta from bucket 0.
        assert!(
            encoded.contains("5j"),
            "bucket 199 should be base36 '5j': {encoded}"
        );
    }

    #[test]
    fn cell_encoding_handles_empty_and_single() {
        assert_eq!(encode_cells(&[]), "");
        assert!(decode_cells("").is_empty());
        let one = vec![Cell {
            frame: 9,
            cpu: 3,
            bucket: 2,
            count: 1,
        }];
        assert_eq!(decode_cells(&encode_cells(&one)), one);
    }

    #[test]
    fn parent_encoding_round_trips() {
        let parents = vec![None, Some(0), Some(1), Some(0)];
        assert_eq!(encode_parents(&parents), "0,1,1,3");
    }

    fn frame(func: &str, depth: usize, stime: f64, etime: f64) -> FrameRef<'_> {
        FrameRef {
            func,
            depth,
            stime,
            etime,
        }
    }

    #[test]
    fn parents_follow_range_containment() {
        // root[0,10) > a[0,6) > b[0,4) ; root > c[6,10)
        let frames = vec![
            frame("", 0, 0.0, 10.0),
            frame("a", 1, 0.0, 6.0),
            frame("c", 1, 6.0, 10.0),
            frame("b", 2, 0.0, 4.0),
        ];
        let parents = frame_parents(&frames);
        assert_eq!(parents, vec![None, Some(0), Some(0), Some(1)]);

        let index = frame_prefix_index(&frames, &parents);
        assert_eq!(index.get("a"), Some(&1));
        assert_eq!(index.get("c"), Some(&2));
        assert_eq!(index.get("a;b"), Some(&3));
        assert_eq!(index.get("b"), None, "b is only reachable under a");
    }

    #[test]
    fn deepest_frame_walks_to_the_last_surviving_prefix() {
        // A hand-built index: only `a` and `a;b` have surviving frames.
        let mut index = HashMap::new();
        index.insert("a".to_string(), 1u32);
        index.insert("a;b".to_string(), 2u32);

        assert_eq!(deepest_frame("a", &index), Some((1, None)));
        assert_eq!(deepest_frame("a;b", &index), Some((2, None)));
        // Deeper than any surviving frame: the trailing component is what
        // decides which gap the sample falls into.
        assert_eq!(deepest_frame("a;b;c", &index), Some((2, Some("c"))));
        // Entirely unknown first frame -> the root absorbs it.
        assert_eq!(deepest_frame("zzz", &index), Some((0, Some("zzz"))));
    }

    #[test]
    fn gap_slot_places_pruned_mass_in_sort_order() {
        // Root with three surviving children: b, d, f (ascending, as the
        // folded sort guarantees).
        let frames = vec![
            frame("", 0, 0.0, 10.0),
            frame("b", 1, 0.0, 3.0),
            frame("d", 1, 3.0, 6.0),
            frame("f", 1, 6.0, 10.0),
        ];
        let children = vec![vec![1u32, 2, 3], vec![], vec![], vec![]];
        let nf = frames.len() as u32;

        // Sorts before every child -> gap of the first child.
        assert_eq!(gap_slot(0, Some("a"), &frames, &children, nf), 1);
        // Between b and d -> gap of d.
        assert_eq!(gap_slot(0, Some("c"), &frames, &children, nf), 2);
        // Between d and f -> gap of f.
        assert_eq!(gap_slot(0, Some("e"), &frames, &children, nf), 3);
        // After every child -> the root's tail slot.
        assert_eq!(gap_slot(0, Some("z"), &frames, &children, nf), nf);
        // A stack ending exactly at the frame sorts before all children.
        assert_eq!(gap_slot(0, None, &frames, &children, nf), 1);
        // A leaf frame has no children, so everything is its tail.
        assert_eq!(gap_slot(1, Some("x"), &frames, &children, nf), nf + 1);
        assert_eq!(gap_slot(1, None, &frames, &children, nf), nf + 1);
    }

    #[test]
    fn build_produces_exact_totals() {
        // `func` is the leaf name only; prefixes are derived from parent links.
        let frames = vec![
            frame("", 0, 0.0, 3.0),
            frame("app", 1, 0.0, 3.0),
            frame("work", 2, 0.0, 2.0),
        ];
        let mut log = SampleLog::default();
        log.push("app;work", 1, Some(1_000_000_000), Some(0));
        log.push("app;work", 1, Some(2_000_000_000), Some(1));
        log.push("app;idle", 1, Some(3_000_000_000), Some(0));

        let payload = build(&frames, &log, 10);
        assert_eq!(payload.stats.samples, 3);
        assert_eq!(payload.stats.orphan_samples, 0);
        assert_eq!(payload.stats.cpus, 2);
        assert!(!payload.stats.cpu_panel_disabled);
        assert!(!payload.stats.time_axis_disabled);

        // Every sample must be attributed to some slot.
        let cells = decode_cells(
            payload
                .json
                .split("\"cells\":\"")
                .nth(1)
                .unwrap()
                .trim_end_matches("\"}"),
        );
        assert_eq!(cells.iter().map(|c| c.count).sum::<u64>(), 3);

        // Rolling the slots up the parent chain must reproduce the totals:
        // cnt[i] = tail[i] + sum over children (before[c] + cnt[c]).
        let nf = frames.len();
        let mut before = vec![0u64; nf];
        let mut tail = vec![0u64; nf];
        for c in &cells {
            let slot = c.frame as usize;
            if slot < nf {
                before[slot] += c.count;
            } else {
                tail[slot - nf] += c.count;
            }
        }
        let parents = frame_parents(&frames);
        let mut cnt = tail.clone();
        for i in (1..nf).rev() {
            if let Some(p) = parents[i] {
                cnt[p as usize] += before[i] + cnt[i];
            }
        }
        assert_eq!(cnt[0], 3, "root must see every sample");
        assert_eq!(cnt[1], 3, "all three samples are under `app`");
        assert_eq!(cnt[2], 2, "two land on `app;work`");
    }

    #[test]
    fn build_disables_cpu_panel_when_any_sample_lacks_cpu() {
        let frames = vec![frame("", 0, 0.0, 2.0), frame("app", 1, 0.0, 2.0)];
        let mut log = SampleLog::default();
        log.push("app", 1, Some(1), Some(0));
        log.push("app", 1, Some(2), None);

        let payload = build(&frames, &log, 10);
        assert!(payload.stats.cpu_panel_disabled);
        assert_eq!(payload.stats.cpus, 0);
        assert!(payload.json.contains("\"noCpu\":true"));
    }

    #[test]
    fn build_uses_the_spill_bucket_for_untimed_samples() {
        let frames = vec![frame("", 0, 0.0, 2.0), frame("app", 1, 0.0, 2.0)];
        let mut log = SampleLog::default();
        log.push("app", 1, Some(1_000_000_000), Some(0));
        log.push("app", 1, None, Some(0));

        let payload = build(&frames, &log, 4);
        assert_eq!(payload.stats.untimed_samples, 1);
        let cells = decode_cells(
            payload
                .json
                .split("\"cells\":\"")
                .nth(1)
                .unwrap()
                .trim_end_matches("\"}"),
        );
        // Totals stay exact: the untimed sample occupies bucket == nb.
        assert_eq!(cells.iter().map(|c| c.count).sum::<u64>(), 2);
        assert!(cells.iter().any(|c| c.bucket == payload.stats.buckets));
    }

    #[test]
    fn build_collapses_to_one_bucket_for_a_single_instant() {
        let frames = vec![frame("", 0, 0.0, 2.0), frame("app", 1, 0.0, 2.0)];
        let mut log = SampleLog::default();
        log.push("app", 1, Some(500), Some(0));
        log.push("app", 1, Some(500), Some(0));

        let payload = build(&frames, &log, 200);
        assert_eq!(
            payload.stats.buckets, 1,
            "zero span must not divide by zero"
        );
    }

    #[test]
    fn extracts_cpu_and_time_from_real_headers() {
        // With CPU field.
        let (t, c) = parse_time_and_cpu("swapper     0 [000] 158665.570607: cpu-clock:");
        assert_eq!(c, Some(0));
        assert_eq!(t, Some(158_665_570_607_000));

        let (t, c) = parse_time_and_cpu("stress-ng-cpu 4021 [002] 158666.100000: 1000000 cycles:");
        assert_eq!(c, Some(2));
        assert_eq!(t, Some(158_666_100_000_000));

        // Real capture from this box: no CPU field at all.
        let (t, c) = parse_time_and_cpu("bash 3950744 67724491.898996: 2004008 cpu-clock:pppH:");
        assert_eq!(c, None);
        assert_eq!(t, Some(67_724_491_898_996_000));

        // Three-digit CPU (the 1000-CPU case this feature targets).
        let (_, c) = parse_time_and_cpu("app 1 [768] 100.000001: 1 cycles:");
        assert_eq!(c, Some(768));
    }

    #[test]
    fn comm_with_spaces_and_pid_slash_tid() {
        let (t, c) =
            parse_time_and_cpu("V8 WorkerThread 24636/25607 [000] 94564.109216: 100 cycles:");
        assert_eq!(c, Some(0));
        assert_eq!(t, Some(94_564_109_216_000));
    }

    #[test]
    fn rejects_non_timestamp_colons_and_bad_brackets() {
        // No fractional part -> not a timestamp.
        let (t, _) = parse_time_and_cpu("app 100 1: 1 cycles:");
        assert_eq!(t, None);
        // Bracketed non-digits are not a CPU id.
        let (_, c) = parse_time_and_cpu("app 100 [abc] 1.5: 1 cycles:");
        assert_eq!(c, None);
        // Unterminated bracket.
        let (_, c) = parse_time_and_cpu("app 100 [12 1.5: 1 cycles:");
        assert_eq!(c, None);
    }

    #[test]
    fn fraction_is_normalized_to_nanoseconds() {
        assert_eq!(parse_decimal_seconds_to_ns("1.5"), Some(1_500_000_000));
        assert_eq!(parse_decimal_seconds_to_ns("0.000000001"), Some(1));
        // More than 9 fractional digits: extra precision is dropped.
        assert_eq!(
            parse_decimal_seconds_to_ns("2.1234567891"),
            Some(2_123_456_789)
        );
        assert_eq!(parse_decimal_seconds_to_ns("5"), None);
        assert_eq!(parse_decimal_seconds_to_ns("5."), None);
        assert_eq!(parse_decimal_seconds_to_ns(".5"), None);
    }

    #[test]
    fn sample_log_interns_stacks() {
        let mut log = SampleLog::default();
        log.push("a;b", 1, Some(100), Some(0));
        log.push("a;b", 2, Some(200), Some(1));
        log.push("a;c", 1, Some(300), Some(0));

        assert_eq!(log.samples.len(), 3);
        assert_eq!(log.stacks, vec!["a;b", "a;c"]);
        assert_eq!(log.samples[0].stack_id, 0);
        assert_eq!(log.samples[1].stack_id, 0);
        assert_eq!(log.samples[2].stack_id, 1);
        assert_eq!(log.samples[1].count, 2);
        assert!(log.has_cpu_data());
        assert!(log.has_time_data());
    }

    #[test]
    fn sample_log_tracks_missing_fields() {
        let mut log = SampleLog::default();
        log.push("a", 1, Some(1), None);
        assert_eq!(log.missing_cpu, 1);
        assert!(!log.has_cpu_data());
        assert!(log.has_time_data());

        let mut log = SampleLog::default();
        log.push("a", 1, None, Some(0));
        assert_eq!(log.missing_time, 1);
        assert!(!log.has_time_data());
        assert!(log.has_cpu_data());
    }
}
