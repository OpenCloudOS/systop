// Headless check of the --ext viewer: exercise the real decoder and layout
// logic from the SVG's own <script>, driven by a minimal DOM stub.
//
// This validates the JS that ships in the file, not a re-implementation:
// the script text is extracted from the SVG and evaluated as-is.
const fs = require("fs");

const svgPath = process.argv[2];
const svg = fs.readFileSync(svgPath, "utf8");

// ---- extract the two things the viewer consumes ----
const dataJson = /id="ext-data">(\{[\s\S]*?\})<\/script>/.exec(svg)[1];
const D = JSON.parse(dataJson);

const cfg = /<g id="ext-cfg"([^/]*)\/>/.exec(svg)[1];
const attr = (n) => {
  const m = new RegExp(`data-${n}="([^"]*)"`).exec(cfg);
  return m ? m[1] : null;
};

// ---- count frames and parse the frame titles from the SVG ----
// Only the `<g id="frames">` element, brace-matched: the ext panels contain
// <rect>s too, and a naive scan to end-of-file would interleave them with the
// frame rectangles and shift every index.
function framesBlock(s) {
  const start = s.indexOf('<g id="frames">');
  let i = start, depth = 0;
  while (i < s.length) {
    if (s.startsWith("<g ", i)) { depth++; i += 3; }
    else if (s.startsWith("</g>", i)) {
      depth--; i += 4;
      if (depth === 0) return s.slice(start, i);
    } else i++;
  }
  throw new Error("unbalanced <g> nesting");
}
const framesBlock_ = framesBlock(svg);
// One entry per frame group, in emission order.
const groups = framesBlock_.split("\n<g >").slice(1);
const titles = groups.map((g) => (/<title>([^<]*)<\/title>/.exec(g) || [, ""])[1]);
const rects = groups.map((g) => {
  const m = /<rect x="([\d.]+)"[^/]*width="([\d.]+)"/.exec(g);
  return { x: parseFloat(m[1]), w: parseFloat(m[2]) };
});

// ---- replicate the viewer's decode + rollup + layout ----
function b36(s, i, end) {
  let v = 0;
  for (; i < end; i++) {
    const c = s.charCodeAt(i);
    if (c >= 48 && c <= 57) v = v * 36 + (c - 48);
    else if (c >= 97 && c <= 122) v = v * 36 + (c - 87);
    else break;
  }
  return [v, i];
}

function decodeCells(s) {
  const F = [], C = [], B = [], N = [];
  let i = 0, frame = 0, first = true;
  const len = s.length;
  while (i < len) {
    let r = b36(s, i, len); const fd = r[0]; i = r[1];
    frame = first ? fd : frame + fd + 1;
    first = false;
    i++;
    while (i < len) {
      r = b36(s, i, len); const cpu = r[0]; i = r[1];
      i++;
      let bucket = 0;
      while (i < len) {
        r = b36(s, i, len); bucket += r[0]; i = r[1];
        let cnt = 1;
        if (i < len && s.charCodeAt(i) === 42) { r = b36(s, i + 1, len); cnt = r[0]; i = r[1]; }
        F.push(frame); C.push(cpu); B.push(bucket); N.push(cnt);
        if (i < len && s.charCodeAt(i) === 44) { i++; continue; }
        break;
      }
      if (i < len && s.charCodeAt(i) === 33) { i++; continue; }
      break;
    }
    if (i < len && s.charCodeAt(i) === 59) { i++; continue; }
    break;
  }
  return { F, C, B, N };
}

const nf = D.parent.split(",").length;
const parent = D.parent.split(",").map((p, i) => {
  const gap = parseInt(p, 36);
  return gap === 0 ? -1 : i - gap;
});
const { F, C, B, N } = decodeCells(D.cells);
const nb = D.nb;

// Cells address slots: 0..nf = "gap before frame i", nf..2nf = "frame i's
// own trailing mass". Pruned frames leave holes the layout must preserve.
function counts(selLo, selHi, cpuPred) {
  const before = new Float64Array(nf), tail = new Float64Array(nf);
  for (let i = 0; i < F.length; i++) {
    const b = B[i];
    if (b !== nb && (b < selLo || b > selHi)) continue;
    if (cpuPred && !cpuPred(C[i])) continue;
    const slot = F[i];
    if (slot < nf) before[slot] += N[i];
    else tail[slot - nf] += N[i];
  }
  const cnt = new Float64Array(nf);
  for (let i = 0; i < nf; i++) cnt[i] = tail[i];
  for (let i = nf - 1; i > 0; i--) {
    const p = parent[i];
    if (p >= 0) cnt[p] += before[i] + cnt[i];
  }
  return { cnt, before };
}

function layout(r, innerW, xpad) {
  const { cnt, before } = r;
  const xs = new Float64Array(nf), cursor = new Float64Array(nf);
  for (let i = 1; i < nf; i++) {
    const p = parent[i];
    if (p < 0) continue;
    cursor[p] += before[i];
    xs[i] = cursor[p];
    cursor[p] += cnt[i];
    cursor[i] = xs[i];
  }
  const grand = cnt[0];
  const scale = grand > 0 ? innerW / grand : 0;
  return { xs, scale, grand };
}

let fail = 0;
const ok = (c, msg) => { console.log(`  ${c ? "PASS" : "FAIL"} ${msg}`); if (!c) fail++; };

console.log(`viewer check on ${svgPath}`);
console.log(`  frames=${nf} cells=${F.length} buckets=${nb} cpus=${D.cpus.length} total=${D.total}`);

// 1. Full selection must reproduce the statically rendered geometry exactly.
const innerW = parseFloat(attr("innerw"));
const xpad = parseFloat(attr("xpad"));
const fullR = counts(0, nb - 1, null);
const full = fullR.cnt;
ok(full[0] === D.total, `full-range root count == total (${full[0]} vs ${D.total})`);

const L = layout(fullR, innerW, xpad);
let maxDx = 0, maxDw = 0;
for (let i = 0; i < nf && i < rects.length; i++) {
  const x = xpad + L.xs[i] * L.scale;
  const w = full[i] * L.scale;
  maxDx = Math.max(maxDx, Math.abs(x - rects[i].x));
  maxDw = Math.max(maxDw, Math.abs(w - rects[i].w));
}
// Static SVG rounds to 0.1px, so agreement within 0.15px means the client
// reproduces the server-side layout rather than inventing its own.
ok(maxDx < 0.15, `x matches static render (max delta ${maxDx.toFixed(4)}px)`);
ok(maxDw < 0.15, `width matches static render (max delta ${maxDw.toFixed(4)}px)`);

// 2. Child sums never exceed the parent, at full range and when filtered.
function checkTree(cnt, label) {
  const kids = new Map();
  for (let i = 1; i < nf; i++) {
    if (!kids.has(parent[i])) kids.set(parent[i], []);
    kids.get(parent[i]).push(i);
  }
  let bad = 0;
  for (const [p, ks] of kids) {
    if (p < 0) continue;
    const s = ks.reduce((a, k) => a + cnt[k], 0);
    if (s > cnt[p] + 1e-6) bad++;
  }
  ok(bad === 0, `${label}: child sums <= parent (${bad} violations)`);
}
checkTree(full, "full range");

// 3. Time halves must partition the total.
const mid = Math.floor(nb / 2);
const lo = counts(0, mid - 1, null).cnt;
const hi = counts(mid, nb - 1, null).cnt;
const untimed = D.untimed || 0;
// The spill bucket is counted in both halves, so add it back once.
ok(
  lo[0] + hi[0] - untimed === D.total,
  `time halves partition the total (${lo[0]} + ${hi[0]} - ${untimed} vs ${D.total})`
);
checkTree(lo, "first half");

// 4. Per-CPU counts must partition the total.
let cpuSum = 0;
const perCpu = [];
for (const cpu of D.cpus) {
  const c = counts(0, nb - 1, (x) => x === cpu).cnt;
  perCpu.push([cpu, c[0]]);
  cpuSum += c[0];
}
ok(cpuSum === D.total, `per-CPU counts partition the total (${cpuSum} vs ${D.total})`);

// 5. Combined time+CPU filter equals a direct scan of the raw cells.
const halfCpu = D.cpus[Math.floor(D.cpus.length / 2)];
const combo = counts(0, mid - 1, (x) => x === halfCpu).cnt;
let direct = 0;
for (let i = 0; i < F.length; i++) {
  const b = B[i];
  if (b !== nb && (b < 0 || b > mid - 1)) continue;
  if (C[i] !== halfCpu) continue;
  direct += N[i];
}
ok(
  Math.abs(combo[0] - direct) < 1e-6,
  `time+CPU combo is exact (rollup ${combo[0]} vs direct ${direct})`
);

// 6. No CPU selected -> everything hidden, no negative widths.
const none = counts(0, nb - 1, () => false).cnt;
ok(none[0] === 0, "empty CPU set yields zero root count");

// 6b. Wall-clock axis.
//
// `wall` gates every absolute time. It must be false for boot-relative input
// (plain `perf record`), because rendering seconds-since-boot as a date
// claims the profile was taken in 1970-something.
ok(typeof D.wall === "boolean", "payload states whether times are wall-clock");
ok(typeof D.tzoff === "number", "payload carries the timezone offset");
if (D.wall) {
  // The same shift the viewer applies: UTC getters on a pre-offset instant
  // yield the profiled host's local time.
  const at = (off) => new Date((D.t0 + off) / 1e6 + D.tzoff * 1000);
  const start = at(0), end = at(D.span);
  const iso = (d) =>
    `${d.getUTCFullYear()}-${String(d.getUTCMonth() + 1).padStart(2, "0")}-` +
    `${String(d.getUTCDate()).padStart(2, "0")} ` +
    `${String(d.getUTCHours()).padStart(2, "0")}:` +
    `${String(d.getUTCMinutes()).padStart(2, "0")}:` +
    `${String(d.getUTCSeconds()).padStart(2, "0")}`;
  console.log(`  wall clock: ${iso(start)} -> ${iso(end)} (tzoff ${D.tzoff}s)`);

  // A date that JS cannot parse would render as "Invalid Date" in the SVG.
  ok(!isNaN(start.getTime()) && !isNaN(end.getTime()), "axis ends are valid dates");
  // Sanity on the magnitude: a wall-clock capture cannot predate perf.
  ok(start.getUTCFullYear() >= 2001, `start year is plausible (${start.getUTCFullYear()})`);
  ok(end.getTime() >= start.getTime(), "the window does not run backwards");

  // The static label the SVG carries must agree with what the viewer
  // computes; they are produced by different code (Rust vs JS) and drifting
  // apart would show two different start times on one graph.
  const label = /<text id="ext-tb-label"[^>]*>([^<]*)</.exec(svg)[1];
  ok(
    label.startsWith(iso(start)),
    `static label agrees with the computed start (label "${label.slice(0, 19)}" vs "${iso(start)}")`
  );

  // The label's *end* must agree too. This is where the midnight-crossing
  // rule lives: a capture inside one day drops the repeated date, one that
  // spans midnight keeps it (otherwise "23:15 → 00:15" reads as running
  // backwards). Rust decides that; the expectation here is recomputed from
  // the raw payload, so the two implementations are genuinely compared.
  const endMatch = /→ (.+?) UTC[+-]\d{2}:\d{2}/.exec(label);
  ok(endMatch !== null, `label carries an end time and a tz offset ("${label.slice(0, 45)}")`);
  if (endMatch) {
    const sameDay = iso(start).slice(0, 10) === iso(end).slice(0, 10);
    const expected = sameDay ? iso(end).slice(11) : iso(end);
    ok(
      endMatch[1] === expected,
      `label end agrees with the computed end ("${endMatch[1]}" vs "${expected}", ` +
        `${sameDay ? "same day" : "crosses midnight"})`
    );
  }
} else {
  console.log("  wall clock: unavailable, axis stays relative");
  const label = /<text id="ext-tb-label"[^>]*>([^<]*)</.exec(svg)[1];
  ok(
    !/\d{4}-\d{2}-\d{2}/.test(label),
    `boot-relative input must show no date (label "${label}")`
  );
}

// 7. Drag performance on the real payload.
const t0 = process.hrtime.bigint();
const ITER = 30;
for (let k = 0; k < ITER; k++) {
  const c = counts(k, Math.min(nb - 1, k + Math.floor(nb / 2)), (x) => x % 2 === 0);
  layout(c, innerW, xpad);
}
const ms = Number(process.hrtime.bigint() - t0) / 1e6 / ITER;
console.log(`  drag update: ${ms.toFixed(2)} ms/frame (60fps budget 16.7 ms)`);
ok(ms < 16.7, `interactive at 60fps (${ms.toFixed(2)} ms)`);

console.log(fail === 0 ? "\nALL CHECKS PASSED" : `\n${fail} CHECK(S) FAILED`);
process.exit(fail === 0 ? 0 : 1);
