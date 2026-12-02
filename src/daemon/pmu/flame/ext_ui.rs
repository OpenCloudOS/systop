// SVG panels and client-side viewer for `--ext`.
//
// Kept separate from `ext.rs` (data) and `template.rs` (the vendored upstream
// block) because this is the only part of the output that has no counterpart
// in flamegraph.pl.

use std::fmt::Write as _;

use super::ext::ExtStats;

/// Every y coordinate the panels use, derived once.
///
/// This exists because the same coordinates are needed in three places — the
/// canvas height, the emitted markup, and the `data-*` attributes the viewer
/// reads back — and deriving them independently is exactly how the histogram
/// ended up drawn 8px outside its own box.
#[derive(Debug, Clone, Copy, Default)]
pub struct PanelGeom {
    /// Baseline of the time-axis label row (also carries the status text).
    pub label_y: f64,
    /// Top of the time-axis box.
    pub bar_y: f64,
    /// Height of the time-axis box.
    pub tb_h: f64,
    /// Height of the histogram area inside the box. The remaining
    /// `tb_h - hist_h` is a gutter for the start/end tick labels, so bars
    /// never overprint them.
    pub hist_h: f64,
    pub cpu_label_y: f64,
    pub grid_y: f64,
    /// Total space to reserve below the flame graph.
    pub height: f64,
}

/// Derive the panel geometry for a graph whose content ends at `y_base`.
///
/// `height` is independent of `y_base`, so the caller can size the canvas
/// before it knows where the panels start.
pub fn panel_geom(y_base: f64, fontsize: f64, grid: CpuGrid) -> PanelGeom {
    let label_y = y_base + GAP + fontsize;
    let bar_y = label_y + 4.0;
    let tick_room = fontsize + 3.0;
    let mut g = PanelGeom {
        label_y,
        bar_y,
        tb_h: TIMEBAR_H,
        hist_h: TIMEBAR_H - tick_room,
        cpu_label_y: 0.0,
        grid_y: 0.0,
        height: 0.0,
    };
    let mut bottom = bar_y + TIMEBAR_H + GAP;
    if grid.rows > 0 {
        g.cpu_label_y = bottom + fontsize;
        g.grid_y = g.cpu_label_y + 4.0;
        bottom = g.grid_y + grid.rows as f64 * (grid.cell + CELL_GAP) + GAP;
    }
    g.height = bottom - y_base;
    g
}

const GAP: f64 = 8.0;
const TIMEBAR_H: f64 = 48.0;
const CELL_GAP: f64 = 1.0;
/// Histogram columns are capped so a large `--ext-buckets` cannot emit
/// thousands of sub-pixel rectangles.
pub const MAX_HIST_COLS: usize = 400;

/// Chosen cell size and grid shape for the CPU panel.
#[derive(Debug, Clone, Copy)]
pub struct CpuGrid {
    pub cell: f64,
    pub per_row: usize,
    pub rows: usize,
    /// Whether cells are large enough to carry a visible number.
    pub labelled: bool,
}

/// Lay out `n` CPU cells within `inner_width`, preferring larger cells.
///
/// `max_cpu` decides how much room a label needs: a 3-digit id in a 18px cell
/// renders as "104105106" run together, so cells are only labelled once the
/// widest id actually fits.
///
/// A 1000-CPU host is the design target: at 1180 px of usable width the grid
/// settles on 8px cells, 131 per row, 8 rows (unlabelled, ids via tooltip).
pub fn cpu_grid(n: usize, inner_width: f64, max_cpu: u32) -> CpuGrid {
    if n == 0 {
        return CpuGrid {
            cell: 0.0,
            per_row: 0,
            rows: 0,
            labelled: false,
        };
    }
    let digits = if max_cpu >= 100 {
        3
    } else if max_cpu >= 10 {
        2
    } else {
        1
    };
    // Label glyphs are `fontsize - 3` px wide-ish; 6px per digit plus padding
    // is the empirical fit at the default font size.
    let label_needs = digits as f64 * 6.0 + 4.0;

    for &cell in &[
        24.0f64, 22.0, 20.0, 18.0, 16.0, 14.0, 12.0, 10.0, 8.0, 6.0, 4.0,
    ] {
        let per_row = ((inner_width + CELL_GAP) / (cell + CELL_GAP)).floor() as usize;
        if per_row == 0 {
            continue;
        }
        let rows = n.div_ceil(per_row);
        if rows <= MAX_CPU_ROWS {
            return CpuGrid {
                cell,
                per_row,
                rows,
                labelled: cell >= label_needs,
            };
        }
    }
    // Degenerate fallback: squeeze everything into MAX_CPU_ROWS rows.
    let per_row = n.div_ceil(MAX_CPU_ROWS).max(1);
    let cell = ((inner_width + CELL_GAP) / per_row as f64 - CELL_GAP).max(1.0);
    CpuGrid {
        cell,
        per_row,
        rows: n.div_ceil(per_row),
        labelled: false,
    }
}

const MAX_CPU_ROWS: usize = 8;

/// Geometry the panel renderer needs from the caller.
pub struct PanelLayout<'a> {
    pub geom: PanelGeom,
    pub imagewidth: f64,
    pub xpad: f64,
    pub fontsize: f64,
    pub grid: CpuGrid,
    pub cpus: &'a [u32],
    pub hist_cols: usize,
    pub stats: &'a ExtStats,
}

/// Emit the timebar and CPU panel markup.
///
/// Everything the viewer mutates carries an id or a data attribute; nothing
/// here depends on external resources, so the SVG stays a single portable
/// file.
pub fn render_panels(l: &PanelLayout<'_>) -> String {
    let inner = l.imagewidth - 2.0 * l.xpad;
    let mut s = String::with_capacity(4096 + l.cpus.len() * 96);

    // ---- time axis ----
    let label_y = l.geom.label_y;
    let bar_y = l.geom.bar_y;
    // With CLOCK_REALTIME input the label states the absolute window the
    // graph covers; otherwise it stays generic, because boot-relative
    // timestamps carry no date.
    let label = capture_window_label(l.stats);
    let _ = write!(
        s,
        "<g id=\"ext-timebar\">\n\
         <text id=\"ext-tb-label\" class=\"ext-label\" x=\"{:.2}\" y=\"{:.0}\">{}</text>\n",
        l.xpad,
        label_y,
        escape_text(&label)
    );
    // Filter status lives here, right-aligned: the upstream `details` label
    // owns the row below and grows to arbitrary length on hover.
    let _ = writeln!(
        s,
        "<text id=\"ext-status\" class=\"ext-right\" x=\"{:.2}\" y=\"{:.0}\"> </text>",
        l.imagewidth - l.xpad,
        label_y
    );
    let _ = writeln!(
        s,
        "<rect id=\"ext-tb-bg\" x=\"{:.1}\" y=\"{:.1}\" width=\"{:.1}\" height=\"{:.1}\" class=\"ext-tb-bg\" />",
        l.xpad, bar_y, inner, l.geom.tb_h
    );

    // Histogram columns; heights are filled in by the viewer. They sit on
    // `hist_h`, above the tick-label gutter.
    let cols = l.hist_cols.max(1);
    let colw = inner / cols as f64;
    let _ = writeln!(s, "<g id=\"ext-hist\">");
    for i in 0..cols {
        let _ = writeln!(
            s,
            "<rect x=\"{:.2}\" y=\"{:.1}\" width=\"{:.2}\" height=\"0\" class=\"ext-hist-bar\" />",
            l.xpad + i as f64 * colw,
            bar_y + l.geom.hist_h,
            (colw - 0.3).max(0.3)
        );
    }
    let _ = writeln!(s, "</g>");

    // Selection overlay: two dim shades outside the window plus edge handles.
    let _ = write!(
        s,
        "<rect id=\"ext-sel-left\" x=\"{x:.1}\" y=\"{y:.1}\" width=\"0\" height=\"{h:.1}\" class=\"ext-shade\" />\n\
         <rect id=\"ext-sel-right\" x=\"{x:.1}\" y=\"{y:.1}\" width=\"0\" height=\"{h:.1}\" class=\"ext-shade\" />\n\
         <rect id=\"ext-sel-edge-l\" x=\"{x:.1}\" y=\"{y:.1}\" width=\"3\" height=\"{h:.1}\" class=\"ext-edge hide\" />\n\
         <rect id=\"ext-sel-edge-r\" x=\"{x:.1}\" y=\"{y:.1}\" width=\"3\" height=\"{h:.1}\" class=\"ext-edge hide\" />\n",
        x = l.xpad,
        y = bar_y,
        h = l.geom.tb_h
    );
    // Transparent hit area on top, so drags land here rather than on a bar.
    let _ = writeln!(
        s,
        "<rect id=\"ext-tb-hit\" x=\"{:.1}\" y=\"{:.1}\" width=\"{:.1}\" height=\"{:.1}\" class=\"ext-hit\" />",
        l.xpad, bar_y, inner, l.geom.tb_h
    );
    let _ = writeln!(
        s,
        "<text id=\"ext-tb-t0\" class=\"ext-tick\" x=\"{:.2}\" y=\"{:.0}\">+0.000s</text>",
        l.xpad,
        bar_y + l.geom.tb_h - 4.0
    );
    let _ = writeln!(
        s,
        "<text id=\"ext-tb-t1\" class=\"ext-tick ext-right\" x=\"{:.2}\" y=\"{:.0}\"> </text>",
        l.xpad + inner,
        bar_y + l.geom.tb_h - 4.0
    );
    let _ = writeln!(s, "</g>");

    // ---- CPU panel ----
    if l.grid.rows == 0 {
        return s;
    }
    let cpu_label_y = l.geom.cpu_label_y;
    let grid_y = l.geom.grid_y;
    let _ = write!(
        s,
        "<g id=\"ext-cpus\">\n\
         <text id=\"ext-cpu-label\" class=\"ext-label\" x=\"{:.2}\" y=\"{:.0}\">CPUs ({}): click to toggle, drag to sweep, double-click to isolate</text>\n",
        l.xpad,
        cpu_label_y,
        l.cpus.len()
    );
    // All/None/Invert live at the right edge of the label row.
    let mut bx = l.imagewidth - l.xpad;
    for (id, text) in [
        ("ext-cpu-invert", "invert"),
        ("ext-cpu-none", "none"),
        ("ext-cpu-all", "all"),
    ] {
        let w = text.len() as f64 * l.fontsize * 0.62 + 8.0;
        bx -= w + 4.0;
        let _ = writeln!(
            s,
            "<g id=\"{id}\" class=\"ext-btn\"><rect x=\"{:.1}\" y=\"{:.1}\" width=\"{:.1}\" height=\"{:.1}\" rx=\"2\" ry=\"2\" /><text x=\"{:.2}\" y=\"{:.0}\">{text}</text></g>",
            bx,
            cpu_label_y - l.fontsize + 1.0,
            w,
            l.fontsize + 3.0,
            bx + w / 2.0,
            cpu_label_y
        );
    }

    let cell = l.grid.cell;
    let _ = writeln!(s, "<g id=\"ext-cpu-grid\">");
    for (i, cpu) in l.cpus.iter().enumerate() {
        let row = i / l.grid.per_row;
        let col = i % l.grid.per_row;
        let x = l.xpad + col as f64 * (cell + CELL_GAP);
        let y = grid_y + row as f64 * (cell + CELL_GAP);
        let _ = write!(
            s,
            "<g class=\"ext-cpu on\" data-cpu=\"{cpu}\"><title>CPU {cpu}</title>\
             <rect x=\"{x:.1}\" y=\"{y:.1}\" width=\"{cell:.1}\" height=\"{cell:.1}\" />"
        );
        if l.grid.labelled {
            let _ = write!(
                s,
                "<text x=\"{:.2}\" y=\"{:.2}\">{cpu}</text>",
                x + cell / 2.0,
                y + cell - cell * 0.28
            );
        }
        let _ = writeln!(s, "</g>");
    }
    let _ = write!(s, "</g>\n</g>\n");
    s
}

/// Text for the time-axis label row.
///
/// `2026-08-25 23:15:07 → 23:16:07 UTC+08:00 · drag to select · …` when the
/// capture carries wall-clock timestamps, and the bare gesture hints
/// otherwise. The end date is repeated only when the capture crosses
/// midnight, which is the one case where the short form would be ambiguous.
fn capture_window_label(stats: &ExtStats) -> String {
    const HINTS: &str = "drag to select · drag edges to resize · dbl-click resets";
    if !stats.wall_clock {
        return format!("Time: {HINTS}");
    }
    let tz = stats.tz_offset_sec;
    let end_ns = stats.t0_ns.saturating_add(stats.span_ns);
    let (Some(start), Some(end_full)) = (
        super::ext::format_wall_clock(stats.t0_ns, tz, true),
        super::ext::format_wall_clock(end_ns, tz, true),
    ) else {
        return format!("Time: {HINTS}");
    };
    // Same calendar day -> drop the repeated date from the end.
    let end = if start[..10] == end_full[..10] {
        end_full[11..].to_string()
    } else {
        end_full
    };
    format!(
        "{} → {} {} · {}",
        start,
        end,
        super::ext::format_tz_offset(tz),
        HINTS
    )
}

/// Minimal XML escaping for label text.
///
/// The label is assembled from formatted dates, so this only guards against
/// a pathological timezone database entry; doing it anyway keeps the SVG
/// well-formed by construction rather than by assumption.
fn escape_text(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            _ => out.push(c),
        }
    }
    out
}

/// CSS for the panels, appended to the upstream `<style>` content.
pub fn panel_css(fontsize: f64) -> String {
    format!(
        "\n<style type=\"text/css\">\n\
         \t.ext-label {{ font-size:{small}px; fill:rgb(90,90,90); }}\n\
         \t.ext-tick {{ font-size:{tiny}px; fill:rgb(120,120,120); }}\n\
         \t.ext-right {{ text-anchor:end; }}\n\
         \t.ext-tb-bg {{ fill:rgb(250,250,250); stroke:rgb(200,200,200); stroke-width:0.5; }}\n\
         \t.ext-hist-bar {{ fill:rgb(160,175,200); }}\n\
         \t.ext-shade {{ fill:rgb(120,120,120); opacity:0.28; pointer-events:none; }}\n\
         \t.ext-edge {{ fill:rgb(40,90,200); pointer-events:none; }}\n\
         \t.ext-hit {{ fill:transparent; cursor:crosshair; }}\n\
         \t#ext-cpu-grid .ext-cpu rect {{ stroke:rgb(255,255,255); stroke-width:0.5; cursor:pointer; }}\n\
         \t#ext-cpu-grid .ext-cpu text {{ font-size:{tiny}px; fill:rgb(255,255,255); text-anchor:middle; pointer-events:none; }}\n\
         \t#ext-cpu-grid .ext-cpu.off rect {{ fill:rgb(235,235,235) !important; stroke:rgb(205,205,205); }}\n\
         \t#ext-cpu-grid .ext-cpu.off text {{ fill:rgb(170,170,170); }}\n\
         \t.ext-btn rect {{ fill:rgb(240,240,240); stroke:rgb(190,190,190); stroke-width:0.5; cursor:pointer; }}\n\
         \t.ext-btn text {{ font-size:{tiny}px; fill:rgb(70,70,70); text-anchor:middle; pointer-events:none; }}\n\
         \t.ext-btn:hover rect {{ fill:rgb(225,225,225); }}\n\
         \t#ext-status {{ font-size:{small}px; fill:rgb(70,70,70); text-anchor:end; }}\n\
         </style>\n",
        small = fontsize - 1.0,
        tiny = fontsize - 3.0,
    )
}

/// The viewer. Filtering recomputes counts from the sparse matrix, rolls them
/// up the frame tree and rewrites each rectangle's geometry in place — the
/// rectangle set never changes, which is what keeps a drag interactive.
pub const PANEL_JS: &str = r##"
<script type="text/ecmascript">
<![CDATA[
"use strict";
(function () {
	var D = null, frames = [], parent32 = null, cellF = null, cellC = null,
	    cellB = null, cellN = null, cpuIdx = {}, cpuOn = null, cpuList = [],
	    nb = 1, selLo = 0, selHi = 0, total = 0, innerW = 0, xpad = 10,
	    minwidthPx = 0.1, fontsize = 12, fontwidth = 0.59, countname = "samples",
	    hist = [], histCols = 0, statusEl = null, dragging = null, pending = 0;

	function b36(s, i, end) { // parse one base36 int starting at i
		var v = 0, c;
		for (; i < end; i++) {
			c = s.charCodeAt(i);
			if (c >= 48 && c <= 57) v = v * 36 + (c - 48);
			else if (c >= 97 && c <= 122) v = v * 36 + (c - 87);
			else break;
		}
		return [v, i];
	}

	// Decode "frameDelta|cpu:bDelta[*count],...!cpu:...;..." into flat arrays.
	function decodeCells(s) {
		var n = 0, i;
		for (i = 0; i < s.length; i++) {
			var c = s.charCodeAt(i);
			if (c === 44 /*,*/ || c === 58 /*:*/) n++;
		}
		cellF = new Int32Array(n); cellC = new Int32Array(n);
		cellB = new Int32Array(n); cellN = new Float64Array(n);
		var k = 0, frame = 0, firstGroup = true, len = s.length;
		i = 0;
		while (i < len) {
			var r = b36(s, i, len); var fd = r[0]; i = r[1];
			frame = firstGroup ? fd : frame + fd + 1;
			firstGroup = false;
			i++; // '|'
			while (i < len) {
				r = b36(s, i, len); var cpu = r[0]; i = r[1];
				i++; // ':'
				var bucket = 0;
				while (i < len) {
					r = b36(s, i, len); bucket += r[0]; i = r[1];
					var cnt = 1;
					if (i < len && s.charCodeAt(i) === 42 /*'*'*/) {
						r = b36(s, i + 1, len); cnt = r[0]; i = r[1];
					}
					cellF[k] = frame; cellC[k] = cpu; cellB[k] = bucket; cellN[k] = cnt; k++;
					if (i < len && s.charCodeAt(i) === 44 /*','*/) { i++; continue; }
					break;
				}
				if (i < len && s.charCodeAt(i) === 33 /*'!'*/) { i++; continue; }
				break;
			}
			if (i < len && s.charCodeAt(i) === 59 /*';'*/) { i++; continue; }
			break;
		}
		return k;
	}

	function decodeParents(s, n) {
		parent32 = new Int32Array(n);
		var parts = s.split(","), i;
		for (i = 0; i < n; i++) {
			var gap = parseInt(parts[i], 36);
			parent32[i] = gap === 0 ? -1 : i - gap;
		}
	}

	function commify(x) {
		var s = String(x), out = "", i, j = 0;
		for (i = s.length - 1; i >= 0; i--) {
			out = s.charAt(i) + out;
			if (++j % 3 === 0 && i > 0) out = "," + out;
		}
		return out;
	}

	function fmtTime(ns) {
		var s = ns / 1e9;
		return "+" + s.toFixed(3) + "s";
	}

	// Absolute clock time for an offset into the capture.
	//
	// Only meaningful when the input carried CLOCK_REALTIME timestamps; `wall`
	// is false for a plain `perf record`, whose timestamps are seconds since
	// boot. The UTC getters are used against a pre-shifted instant so the
	// result is the profiled host's local time, not the reader's — the graph
	// is meant to survive being mailed to another timezone.
	function fmtClock(offsetNs, withMillis) {
		var ms = (D.t0 + offsetNs) / 1e6 + D.tzoff * 1000;
		var d = new Date(ms);
		var p2 = function (n) { return (n < 10 ? "0" : "") + n; };
		var s = p2(d.getUTCHours()) + ":" + p2(d.getUTCMinutes()) + ":" +
			p2(d.getUTCSeconds());
		if (withMillis) {
			var msec = d.getUTCMilliseconds();
			s += "." + (msec < 100 ? (msec < 10 ? "00" : "0") : "") + msec;
		}
		return s;
	}

	// Axis labels and the status line both go through here, so a capture
	// without wall-clock timestamps degrades in exactly one place.
	function fmtAxis(offsetNs, withMillis) {
		return D.wall ? fmtClock(offsetNs, withMillis) : fmtTime(offsetNs);
	}

	var nCells = 0, nf = 0;

	// Cells address *slots*, not frames: 0..nf is "gap before frame i", and
	// nf..2nf is "frame i's own mass, after all of its children". Pruned
	// (--minwidth) frames are absent from the SVG but still occupy horizontal
	// space, and the gap slots are what let that space be reproduced — and
	// shrink correctly when filtered.
	function recompute() {
		var i;
		var before = new Float64Array(nf), tail = new Float64Array(nf);
		for (i = 0; i < nCells; i++) {
			var b = cellB[i];
			// The spill bucket (== nb) holds samples with no timestamp and is
			// always in range, so totals stay exact on mixed input.
			if (b !== nb && (b < selLo || b > selHi)) continue;
			if (cpuOn && !cpuOn[cellC[i]]) continue;
			var slot = cellF[i];
			if (slot < nf) before[slot] += cellN[i];
			else tail[slot - nf] += cellN[i];
		}
		// Roll up: parent[i] < i, so one reverse pass suffices.
		var cnt = new Float64Array(nf);
		for (i = 0; i < nf; i++) cnt[i] = tail[i];
		for (i = nf - 1; i > 0; i--) {
			var p = parent32[i];
			if (p >= 0) cnt[p] += before[i] + cnt[i];
		}
		return { cnt: cnt, before: before };
	}

	function relayout(r) {
		var cnt = r.cnt, before = r.before, i;
		var xs = new Float64Array(nf), cursor = new Float64Array(nf);
		var grand = cnt[0];
		xs[0] = 0; cursor[0] = 0;
		for (i = 1; i < nf; i++) {
			var p = parent32[i];
			if (p < 0) { xs[i] = 0; cursor[i] = 0; continue; }
			// Leading gap first: that is the pruned mass sorting before us.
			cursor[p] += before[i];
			xs[i] = cursor[p];
			cursor[p] += cnt[i];
			cursor[i] = xs[i];
		}
		var scale = grand > 0 ? innerW / grand : 0;
		for (i = 0; i < nf; i++) {
			var g = frames[i], c = cnt[i];
			var rect = g.querySelector("rect");
			if (!rect) continue;
			if (c <= 0 || grand <= 0) { g.classList.add("hide"); continue; }
			var w = c * scale;
			if (w < minwidthPx) { g.classList.add("hide"); continue; }
			g.classList.remove("hide");
			var x = xpad + xs[i] * scale;
			rect.setAttribute("x", x.toFixed(1));
			rect.setAttribute("width", w.toFixed(1));
			// Percentages follow the filtered total, matching what is drawn.
			var pct = (100 * c / grand).toFixed(2);
			var t = g.querySelector("title");
			var name = g.getAttribute("data-func") || "";
			if (t) {
				t.textContent = i === 0
					? "all (" + commify(c) + " " + countname + ", 100%)"
					: name + " (" + commify(c) + " " + countname + ", " + pct + "%)";
			}
			if (typeof update_text === "function") update_text(g);
		}
		return grand;
	}

	function drawHist() {
		// Per-bucket totals under the current CPU selection.
		var perBucket = new Float64Array(nb + 1), i;
		for (i = 0; i < nCells; i++) {
			if (cpuOn && !cpuOn[cellC[i]]) continue;
			perBucket[cellB[i]] += cellN[i];
		}
		var cols = histCols, peak = 0, colVals = new Float64Array(cols);
		for (i = 0; i < nb; i++) {
			var col = Math.min(cols - 1, Math.floor(i * cols / nb));
			colVals[col] += perBucket[i];
		}
		for (i = 0; i < cols; i++) if (colVals[i] > peak) peak = colVals[i];
		// Bars grow up from the histogram baseline, which is above the tick
		// gutter -- never past the top or bottom of the box.
		var h = D.histH, base = D.barY + h;
		for (i = 0; i < cols; i++) {
			var bh = peak > 0 ? (colVals[i] / peak) * (h - 1) : 0;
			hist[i].setAttribute("y", (base - bh).toFixed(1));
			hist[i].setAttribute("height", bh.toFixed(1));
		}
	}

	function paintCpus() {
		if (!cpuList.length) return;
		var per = {}, i, peak = 0;
		for (i = 0; i < nCells; i++) {
			var b = cellB[i];
			if (b !== nb && (b < selLo || b > selHi)) continue;
			var c = cellC[i];
			per[c] = (per[c] || 0) + cellN[i];
			if (per[c] > peak) peak = per[c];
		}
		var sum = 0;
		for (i = 0; i < cpuList.length; i++) sum += per[cpuList[i].cpu] || 0;
		for (i = 0; i < cpuList.length; i++) {
			var e = cpuList[i], v = per[e.cpu] || 0;
			// Heat scale: white -> deep orange, on a sqrt ramp so mid-load
			// CPUs stay distinguishable.
			var f = peak > 0 ? Math.sqrt(v / peak) : 0;
			var r = Math.round(255 - 30 * f), gg = Math.round(245 - 160 * f),
			    bb = Math.round(235 - 220 * f);
			e.rect.setAttribute("fill", "rgb(" + r + "," + gg + "," + bb + ")");
			var pct = sum > 0 ? (100 * v / sum).toFixed(1) : "0.0";
			e.title.textContent = "CPU " + e.cpu + ": " + commify(v) + " " +
				countname + " (" + pct + "%)";
		}
	}

	function bucketTime(b) { return D.t0off + (D.span * b) / nb; }

	function setStatus(grand) {
		if (!statusEl) return;
		var parts = [];
		if (!D.noTime) {
			// Millisecond precision here but not on the axis ends: a
			// selection is something the reader wants to quote in a bug
			// report or feed back to `--from/--to`.
			var dur = (D.span * (selHi - selLo + 1)) / nb / 1e9;
			if (selLo === 0 && selHi === nb - 1) {
				parts.push("window full (" + dur.toFixed(2) + "s)");
			} else {
				parts.push("window " + fmtAxis(bucketTime(selLo), true) + ".." +
					fmtAxis(bucketTime(selHi + 1), true) +
					" (" + dur.toFixed(2) + "s)");
			}
		}
		if (cpuList.length) {
			var on = 0, i;
			for (i = 0; i < cpuList.length; i++) if (cpuOn[cpuList[i].cpu]) on++;
			parts.push(on + "/" + cpuList.length + " CPUs");
		}
		parts.push(commify(grand) + " / " + commify(total) + " " + countname);
		statusEl.textContent = parts.join("  \u00b7  ");
	}

	function apply() {
		// Zoom rewrites the same x/width attributes, so drop it first rather
		// than fight over them; the search highlight is re-applied after.
		if (typeof unzoom === "function") {
			var zoomed = document.querySelector("#frames .parent");
			if (zoomed) unzoom(true);
		}
		var r = recompute();
		var grand = relayout(r);
		drawHist();
		paintCpus();
		setStatus(grand);
		updateSelUi();
		if (typeof search === "function") search();
	}

	function schedule() {
		if (pending) return;
		pending = requestAnimationFrame(function () { pending = 0; apply(); });
	}

	function updateSelUi() {
		var x0 = xpad + (selLo / nb) * innerW;
		var x1 = xpad + ((selHi + 1) / nb) * innerW;
		D.selL.setAttribute("x", xpad.toFixed(1));
		D.selL.setAttribute("width", Math.max(0, x0 - xpad).toFixed(1));
		D.selR.setAttribute("x", x1.toFixed(1));
		D.selR.setAttribute("width", Math.max(0, xpad + innerW - x1).toFixed(1));
		var full = (selLo === 0 && selHi === nb - 1);
		D.edgeL.classList.toggle("hide", full);
		D.edgeR.classList.toggle("hide", full);
		D.edgeL.setAttribute("x", x0.toFixed(1));
		D.edgeR.setAttribute("x", (x1 - 3).toFixed(1));
		// Axis ends: the absolute window the graph covers, at a glance.
		D.t1.textContent = fmtAxis(D.span, false);
		if (D.t0el) D.t0el.textContent = fmtAxis(0, false);
	}

	// Grab radius for the selection edges, in SVG px.
	var HANDLE_PX = 7;

	function svgX(evt) {
		var pt = D.svg.createSVGPoint();
		pt.x = evt.clientX; pt.y = evt.clientY;
		return pt.matrixTransform(D.svg.getScreenCTM().inverse()).x;
	}
	function bucketFromX(x) {
		var f = (x - xpad) / innerW;
		return Math.max(0, Math.min(nb - 1, Math.floor(f * nb)));
	}
	function selX0() { return xpad + (selLo / nb) * innerW; }
	function selX1() { return xpad + ((selHi + 1) / nb) * innerW; }
	function isFullRange() { return selLo === 0 && selHi === nb - 1; }

	// What the cursor is over: an edge (resize that edge only), the interior
	// (slide the window), or empty track (start a new selection).
	function hitMode(x) {
		if (isFullRange()) return "new";
		if (Math.abs(x - selX0()) <= HANDLE_PX) return "left";
		if (Math.abs(x - selX1()) <= HANDLE_PX) return "right";
		if (x > selX0() && x < selX1()) return "pan";
		return "new";
	}

	function init() {
		var dataEl = document.getElementById("ext-data");
		if (!dataEl) return;
		D = JSON.parse(dataEl.textContent);
		var cfg = document.getElementById("ext-cfg");
		xpad = parseFloat(cfg.getAttribute("data-xpad"));
		innerW = parseFloat(cfg.getAttribute("data-innerw"));
		minwidthPx = parseFloat(cfg.getAttribute("data-minwidth"));
		fontsize = parseFloat(cfg.getAttribute("data-fontsize"));
		fontwidth = parseFloat(cfg.getAttribute("data-fontwidth"));
		countname = cfg.getAttribute("data-countname");
		D.barY = parseFloat(cfg.getAttribute("data-bary"));
		D.tbH = parseFloat(cfg.getAttribute("data-tbh"));
		D.histH = parseFloat(cfg.getAttribute("data-histh"));
		D.t0off = 0;
		D.svg = document.getElementsByTagName("svg")[0];

		nb = D.nb; total = D.total;
		D.span = D.span;
		frames = Array.prototype.slice.call(
			document.getElementById("frames").children);
		nf = frames.length;
		decodeParents(D.parent, nf);
		nCells = decodeCells(D.cells);
		selLo = 0; selHi = nb - 1;

		var i;
		hist = Array.prototype.slice.call(
			document.getElementById("ext-hist").children);
		histCols = hist.length;
		D.selL = document.getElementById("ext-sel-left");
		D.selR = document.getElementById("ext-sel-right");
		D.edgeL = document.getElementById("ext-sel-edge-l");
		D.edgeR = document.getElementById("ext-sel-edge-r");
		D.t1 = document.getElementById("ext-tb-t1");
		D.t0el = document.getElementById("ext-tb-t0");
		statusEl = document.getElementById("ext-status");

		var gridEl = document.getElementById("ext-cpu-grid");
		if (gridEl) {
			var maxCpu = 0;
			for (i = 0; i < D.cpus.length; i++)
				if (D.cpus[i] > maxCpu) maxCpu = D.cpus[i];
			cpuOn = new Uint8Array(maxCpu + 2);
			var kids = gridEl.children;
			for (i = 0; i < kids.length; i++) {
				var g = kids[i], cpu = parseInt(g.getAttribute("data-cpu"), 10);
				cpuOn[cpu] = 1;
				cpuIdx[cpu] = i;
				cpuList.push({
					cpu: cpu, g: g,
					rect: g.querySelector("rect"),
					title: g.querySelector("title")
				});
			}
		}

		// Remember each frame's function name before any filtering rewrites
		// the <title>, so titles can be rebuilt from scratch.
		for (i = 0; i < frames.length; i++) {
			var t = frames[i].querySelector("title");
			if (!t) continue;
			var txt = t.textContent.replace(/\s*\([^(]*\)\s*$/, "");
			frames[i].setAttribute("data-func", i === 0 ? "" : txt);
		}

		wire();
		apply();
	}

	function setCpu(cpu, on) {
		if (!cpuOn) return;
		cpuOn[cpu] = on ? 1 : 0;
		var e = cpuList[cpuIdx[cpu]];
		if (e) e.g.classList.toggle("off", !on);
	}

	function wire() {
		var hit = document.getElementById("ext-tb-hit");
		if (hit) {
			hit.addEventListener("mousedown", function (evt) {
				evt.preventDefault();
				var x = svgX(evt);
				var mode = hitMode(x);
				if (mode === "left") {
					// Resize: anchor on the edge that must NOT move. Crucially
					// the selection is left alone until the pointer actually
					// moves, so grabbing a handle no longer snaps the far edge
					// to the click position.
					dragging = { mode: "edge", anchor: selHi, startX: x, moved: false };
				} else if (mode === "right") {
					dragging = { mode: "edge", anchor: selLo, startX: x, moved: false };
				} else if (mode === "pan") {
					dragging = {
						mode: "pan", startX: x, lo: selLo, hi: selHi, moved: false
					};
				} else {
					dragging = {
						mode: "new", anchor: bucketFromX(x), startX: x, moved: false
					};
					selLo = selHi = dragging.anchor;
					schedule();
				}
			});
			hit.addEventListener("dblclick", function (evt) {
				evt.preventDefault();
				dragging = null;
				selLo = 0; selHi = nb - 1;
				schedule();
			});
			// Cursor tells which gesture is available before committing to it.
			hit.addEventListener("mousemove", function (evt) {
				if (dragging) return;
				var m = hitMode(svgX(evt));
				hit.style.cursor = m === "pan" ? "move"
					: (m === "left" || m === "right") ? "ew-resize"
					: "crosshair";
			});
		}
		window.addEventListener("mousemove", function (evt) {
			if (!dragging) return;
			var x = svgX(evt);
			if (Math.abs(x - dragging.startX) > 2) dragging.moved = true;
			if (dragging.mode === "pan") {
				var w = dragging.hi - dragging.lo;
				var shift = Math.round(((x - dragging.startX) / innerW) * nb);
				var lo = Math.max(0, Math.min(nb - 1 - w, dragging.lo + shift));
				selLo = lo; selHi = lo + w;
			} else {
				var b = bucketFromX(x);
				selLo = Math.min(dragging.anchor, b);
				selHi = Math.max(dragging.anchor, b);
			}
			schedule();
		});
		window.addEventListener("mouseup", function () {
			if (dragging) {
				// A click with no drag would otherwise leave a single-bucket
				// window, which reads as "the graph went blank". Treat it as
				// clearing the selection instead.
				if (dragging.mode === "new" && !dragging.moved) {
					selLo = 0; selHi = nb - 1;
				}
				dragging = null;
				schedule();
			}
			if (cpuDrag) { cpuDrag = null; schedule(); }
		});

		var gridEl = document.getElementById("ext-cpu-grid");
		if (gridEl) {
			gridEl.addEventListener("mousedown", function (evt) {
				var g = evt.target.closest ? evt.target.closest(".ext-cpu") : null;
				if (!g) return;
				evt.preventDefault();
				var cpu = parseInt(g.getAttribute("data-cpu"), 10);
				cpuDrag = { on: !(cpuOn[cpu]) };
				setCpu(cpu, cpuDrag.on);
				schedule();
			});
			gridEl.addEventListener("mouseover", function (evt) {
				if (!cpuDrag) return;
				var g = evt.target.closest ? evt.target.closest(".ext-cpu") : null;
				if (!g) return;
				setCpu(parseInt(g.getAttribute("data-cpu"), 10), cpuDrag.on);
				schedule();
			});
			gridEl.addEventListener("dblclick", function (evt) {
				var g = evt.target.closest ? evt.target.closest(".ext-cpu") : null;
				if (!g) return;
				evt.preventDefault();
				var only = parseInt(g.getAttribute("data-cpu"), 10), i;
				for (i = 0; i < cpuList.length; i++)
					setCpu(cpuList[i].cpu, cpuList[i].cpu === only);
				schedule();
			});
		}
		bindBtn("ext-cpu-all", function (e) { return true; });
		bindBtn("ext-cpu-none", function (e) { return false; });
		bindBtn("ext-cpu-invert", function (e) { return !cpuOn[e.cpu]; });
	}

	var cpuDrag = null;

	function bindBtn(id, fn) {
		var el = document.getElementById(id);
		if (!el) return;
		el.addEventListener("click", function (evt) {
			evt.preventDefault();
			evt.stopPropagation();
			var want = [], i;
			for (i = 0; i < cpuList.length; i++) want.push(fn(cpuList[i]));
			for (i = 0; i < cpuList.length; i++) setCpu(cpuList[i].cpu, want[i]);
			schedule();
		});
	}

	if (document.readyState === "complete" || document.readyState === "interactive") {
		init();
	} else {
		window.addEventListener("load", init);
	}
})();
]]>
</script>
"##;

#[cfg(test)]
mod tests {
    use super::*;

    fn stats(t0_ns: u64, span_ns: u64, wall_clock: bool, tz: i32) -> ExtStats {
        ExtStats {
            t0_ns,
            span_ns,
            wall_clock,
            tz_offset_sec: tz,
            ..Default::default()
        }
    }

    const EPOCH_T0: u64 = 1_787_670_907_000_000_000; // 2026-08-25 23:15:07 +08

    #[test]
    fn label_states_the_window_for_wall_clock_captures() {
        let l = capture_window_label(&stats(EPOCH_T0, 59_000_000_000, true, 8 * 3600));
        assert!(
            l.starts_with("2026-08-25 23:15:07 → 23:16:06 UTC+08:00 · "),
            "got {l}"
        );
        // The gesture hints must survive; they are the only discoverability
        // the timebar has.
        assert!(l.contains("drag to select"), "got {l}");
    }

    #[test]
    fn label_repeats_the_date_only_when_the_capture_crosses_midnight() {
        // 23:15:07 + 59s stays on the same day -> short end form.
        let same = capture_window_label(&stats(EPOCH_T0, 59_000_000_000, true, 8 * 3600));
        assert!(same.contains("→ 23:16:06 "), "got {same}");

        // + 60 min crosses into the next day -> the end carries its date,
        // otherwise "23:15 → 00:15" reads as going backwards.
        let over = capture_window_label(&stats(EPOCH_T0, 3_600_000_000_000, true, 8 * 3600));
        assert!(over.contains("→ 2026-08-26 00:15:07 "), "got {over}");
    }

    #[test]
    fn label_falls_back_to_hints_without_wall_clock() {
        let l = capture_window_label(&stats(158_665_570_607_000, 5_000_000_000, false, 0));
        assert_eq!(
            l,
            "Time: drag to select · drag edges to resize · dbl-click resets"
        );
        assert!(
            !l.contains("19"),
            "a boot-relative capture must show no date: {l}"
        );
    }

    #[test]
    fn label_text_is_xml_escaped() {
        assert_eq!(escape_text("a & b"), "a &amp; b");
        assert_eq!(escape_text("<x>"), "&lt;x&gt;");
        assert_eq!(escape_text("2026-08-25 → 23:16"), "2026-08-25 → 23:16");
    }
}
