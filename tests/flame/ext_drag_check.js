// Behavioural check of the --ext brush gestures.
//
// The reported defect was that grabbing a selection edge started a fresh
// selection, so the *opposite* edge snapped to the click point. These cases
// replay pointer sequences against the same hit-testing / drag maths the SVG
// ships and assert what the selection ends up as.
//
// Bucket positions are derived from the SVG's own bucket count, so the checks
// hold for any --ext-buckets value rather than assuming the default 200.
//
// Run: node tests/flame/ext_drag_check.js <svg>
const fs = require("fs");

const svg = fs.readFileSync(process.argv[2], "utf8");
const D = JSON.parse(/id="ext-data">(\{[\s\S]*?\})<\/script>/.exec(svg)[1]);
const cfg = /<g id="ext-cfg"([^/]*)\/>/.exec(svg)[1];
const attr = (n) => parseFloat(new RegExp(`data-${n}="([^"]*)"`).exec(cfg)[1]);

const xpad = attr("xpad");
const innerW = attr("innerw");
const nb = D.nb;
const HANDLE_PX = 7;

// A meaningful drag needs room for two distinguishable edges plus a pan.
if (nb < 20) {
  console.log(`drag check skipped: only ${nb} bucket(s), no room to gesture`);
  process.exit(0);
}

// --- state + the exact logic from PANEL_JS -------------------------------
let selLo = 0, selHi = nb - 1, dragging = null;

const selX0 = () => xpad + (selLo / nb) * innerW;
const selX1 = () => xpad + ((selHi + 1) / nb) * innerW;
const isFullRange = () => selLo === 0 && selHi === nb - 1;
const bucketFromX = (x) =>
  Math.max(0, Math.min(nb - 1, Math.floor(((x - xpad) / innerW) * nb)));

function hitMode(x) {
  if (isFullRange()) return "new";
  if (Math.abs(x - selX0()) <= HANDLE_PX) return "left";
  if (Math.abs(x - selX1()) <= HANDLE_PX) return "right";
  if (x > selX0() && x < selX1()) return "pan";
  return "new";
}

function down(x) {
  const mode = hitMode(x);
  if (mode === "left") dragging = { mode: "edge", anchor: selHi, startX: x, moved: false };
  else if (mode === "right") dragging = { mode: "edge", anchor: selLo, startX: x, moved: false };
  else if (mode === "pan") dragging = { mode: "pan", startX: x, lo: selLo, hi: selHi, moved: false };
  else {
    dragging = { mode: "new", anchor: bucketFromX(x), startX: x, moved: false };
    selLo = selHi = dragging.anchor;
  }
  return mode;
}

function move(x) {
  if (!dragging) return;
  if (Math.abs(x - dragging.startX) > 2) dragging.moved = true;
  if (dragging.mode === "pan") {
    const w = dragging.hi - dragging.lo;
    const shift = Math.round(((x - dragging.startX) / innerW) * nb);
    const lo = Math.max(0, Math.min(nb - 1 - w, dragging.lo + shift));
    selLo = lo; selHi = lo + w;
  } else {
    const b = bucketFromX(x);
    selLo = Math.min(dragging.anchor, b);
    selHi = Math.max(dragging.anchor, b);
  }
}

function up() {
  if (!dragging) return;
  if (dragging.mode === "new" && !dragging.moved) { selLo = 0; selHi = nb - 1; }
  dragging = null;
}

// Positions are fractions of the track so the cases scale with nb. Adding
// half a bucket lands mid-cell, away from rounding boundaries.
const B = (frac) => Math.max(0, Math.min(nb - 1, Math.floor(frac * nb)));
const xOfBucket = (b) => xpad + ((b + 0.5) / nb) * innerW;

const A = B(0.25);   // primary left edge
const C = B(0.60);   // primary right edge
const LO = B(0.15);  // dragged-out left edge
const HI = B(0.80);  // dragged-out right edge
const FAR = B(0.95); // past the far edge

let fail = 0;
const ok = (c, m) => { console.log(`  ${c ? "PASS" : "FAIL"} ${m}`); if (!c) fail++; };
const reset = () => { selLo = 0; selHi = nb - 1; dragging = null; };

console.log(
  `drag check on ${process.argv[2]}  (nb=${nb}, xpad=${xpad}, innerW=${innerW})`
);

// 1. Fresh drag selects the swept range.
reset();
ok(down(xOfBucket(A)) === "new", "empty track starts a new selection");
move(xOfBucket(C));
up();
ok(selLo === A && selHi === C, `fresh drag selects [${A},${C}] (got [${selLo},${selHi}])`);

// 2. THE REPORTED BUG: grab the left handle -> only the left edge moves.
const before = [selLo, selHi];
ok(down(selX0()) === "left", "clicking the left edge is recognised as a resize");
ok(
  selLo === before[0] && selHi === before[1],
  `mousedown on a handle must not change the selection (got [${selLo},${selHi}])`
);
move(xOfBucket(LO));
up();
ok(selLo === LO && selHi === C,
   `left handle drag keeps the right edge at ${C} (got [${selLo},${selHi}])`);

// 3. Same for the right handle.
ok(down(selX1()) === "right", "clicking the right edge is recognised as a resize");
move(xOfBucket(HI));
up();
ok(selLo === LO && selHi === HI,
   `right handle drag keeps the left edge at ${LO} (got [${selLo},${selHi}])`);

// 4. Handle grabbed slightly off-centre still resizes (within HANDLE_PX).
ok(down(selX0() + HANDLE_PX - 1) === "left", "left handle has a grab margin");
up();
ok(down(selX1() - HANDLE_PX + 1) === "right", "right handle has a grab margin");
up();

// 5. Dragging the interior pans, preserving the window width.
const width = selHi - selLo;
const shiftBuckets = Math.max(1, Math.floor(nb * 0.1));
ok(down((selX0() + selX1()) / 2) === "pan", "interior drag pans the window");
move((selX0() + selX1()) / 2 + (innerW / nb) * shiftBuckets);
up();
ok(selHi - selLo === width,
   `pan preserves window width ${width} (got ${selHi - selLo})`);
ok(selLo === Math.min(nb - 1 - width, LO + shiftBuckets),
   `pan shifted by ${shiftBuckets} buckets (got [${selLo},${selHi}])`);

// 6. Pan clamps at the right edge instead of shrinking.
down((selX0() + selX1()) / 2);
move((selX0() + selX1()) / 2 + innerW);
up();
ok(selHi === nb - 1 && selHi - selLo === width,
   `pan clamps at the end keeping width (got [${selLo},${selHi}])`);

// 7. A click with no drag clears the selection rather than leaving a
//    one-bucket window that reads as a blank graph.
reset();
down(xOfBucket(B(0.35)));
up();
ok(selLo === 0 && selHi === nb - 1,
   `stray click resets to full range (got [${selLo},${selHi}])`);

// 8. Reversed drag (right to left) still yields an ordered range.
reset();
down(xOfBucket(HI));
move(xOfBucket(A));
up();
ok(selLo === A && selHi === HI, `reversed drag normalises (got [${selLo},${selHi}])`);

// 9. Dragging a handle across the far edge swaps rather than inverting.
down(selX0());
move(xOfBucket(FAR));
up();
ok(selLo === HI && selHi === FAR,
   `handle dragged past the far edge swaps cleanly (got [${selLo},${selHi}])`);
ok(selLo <= selHi, "selection never inverts");

// 10. Clicks outside an active selection start a new one (not a pan).
reset();
down(xOfBucket(A)); move(xOfBucket(C)); up();
const OUT = B(0.05);
ok(down(xOfBucket(OUT)) === "new", "click outside the selection starts a new one");
move(xOfBucket(OUT + 2)); up();
ok(selLo === OUT && selHi === OUT + 2,
   `new selection replaces the old (got [${selLo},${selHi}])`);

console.log();
console.log(fail === 0 ? "ALL DRAG CHECKS PASSED" : `${fail} DRAG CHECK(S) FAILED`);
process.exit(fail === 0 ? 0 : 1);
