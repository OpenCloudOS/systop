#!/usr/bin/env python3
"""Geometry assertions for the --ext panels.

These check the three classes of defect reported against the first version:
  1. the status text must not share a row with the upstream `details` label
  2. every histogram bar must stay inside its box, clear of the tick gutter
  3. the selection edge handles must be inside the track

Run: python3 tests/flame/ext_geom_check.py <svg>
"""
import re
import sys

svg = open(sys.argv[1], encoding="utf-8").read()
fail = 0


def ok(cond, msg):
    global fail
    print(f"  {'PASS' if cond else 'FAIL'} {msg}")
    if not cond:
        fail += 1


def attrs(pattern):
    m = re.search(pattern, svg)
    if not m:
        return None
    return m.group(0)


def num(blob, name):
    m = re.search(rf'{name}="(-?[\d.]+)"', blob)
    return float(m.group(1)) if m else None


# ---------------------------------------------------------------------------
cfg = attrs(r'<g id="ext-cfg"[^/]*/>')
assert cfg, "ext-cfg missing"
xpad = num(cfg, "data-xpad")
innerw = num(cfg, "data-innerw")
bary = num(cfg, "data-bary")
tbh = num(cfg, "data-tbh")
histh = num(cfg, "data-histh")
print(f"cfg: xpad={xpad} innerw={innerw} barY={bary} tbH={tbh} histH={histh}")

box = attrs(r'<rect id="ext-tb-bg"[^/]*/>')
box_y = num(box, "y")
box_h = num(box, "height")
box_x = num(box, "x")
box_w = num(box, "width")

# 1. The coordinates the viewer reads back must be the box that was drawn.
#    A drift here is what put the histogram outside its own frame.
ok(abs(bary - box_y) < 0.01, f"data-bary == drawn box y ({bary} vs {box_y})")
ok(abs(tbh - box_h) < 0.01, f"data-tbh == drawn box height ({tbh} vs {box_h})")
ok(0 < histh < tbh, f"histogram area leaves a tick gutter (histh={histh}, tbh={tbh})")

# 2. Histogram bars: baseline inside the box, and a full-height bar must not
#    escape either edge. Bars start at height 0, so check the geometry the
#    viewer will produce rather than the static height.
bars = re.findall(r'<rect x="([\d.]+)" y="([\d.]+)" width="([\d.]+)" height="0" class="ext-hist-bar" />', svg)
ok(len(bars) > 0, f"histogram columns present ({len(bars)})")
baseline = {float(b[1]) for b in bars}
ok(len(baseline) == 1, f"all bars share one baseline ({sorted(baseline)})")
base = baseline.pop()
ok(abs(base - (box_y + histh)) < 0.01, f"baseline == box_y + histh ({base})")
ok(base <= box_y + box_h + 0.01, f"baseline inside the box bottom ({base} <= {box_y + box_h})")
top_of_tallest = base - (histh - 1)
ok(top_of_tallest >= box_y - 0.01,
   f"tallest bar stays below the box top ({top_of_tallest:.1f} >= {box_y})")

xs = [float(b[0]) for b in bars]
ws = [float(b[2]) for b in bars]
ok(min(xs) >= box_x - 0.01, f"bars start inside the track ({min(xs)} >= {box_x})")
ok(max(x + w for x, w in zip(xs, ws)) <= box_x + box_w + 0.5,
   f"bars end inside the track ({max(x + w for x, w in zip(xs, ws)):.1f} <= {box_x + box_w})")

# 3. Status text must be on its own row, not the `details` row.
status = attrs(r'<text id="ext-status"[^>]*>')
details = attrs(r'<text id="details"[^>]*>')
ok(status is not None, "ext-status present")
ok(details is not None, "upstream details label present")
if status and details:
    sy, dy = num(status, "y"), num(details, "y")
    ok(abs(sy - dy) > 1.0, f"status row != details row (status y={sy}, details y={dy})")
    label = attrs(r'<text id="ext-tb-label"[^>]*>')
    ly = num(label, "y")
    ok(abs(sy - ly) < 0.01, f"status shares the time-axis label row (y={sy})")
    # Right-aligned, so it grows leftwards away from the label text.
    ok('class="ext-right"' in status, "status is right-aligned")
    ok(abs(num(status, "x") - (box_x + box_w)) < 0.01,
       "status is anchored at the right edge of the track")

# 4. Edge handles live inside the track and are wide enough to grab.
for eid in ("ext-sel-edge-l", "ext-sel-edge-r"):
    e = attrs(rf'<rect id="{eid}"[^/]*/>')
    ok(e is not None, f"{eid} present")
    if e:
        ok(num(e, "width") >= 3.0, f"{eid} is at least 3px wide")
        ok(abs(num(e, "y") - box_y) < 0.01, f"{eid} aligned with the track")
        ok(abs(num(e, "height") - box_h) < 0.01, f"{eid} spans the track height")

# 5. The hit area must cover exactly the track (that is what the drag maths
#    assumes when it converts pixels to buckets).
hit = attrs(r'<rect id="ext-tb-hit"[^/]*/>')
ok(hit is not None, "hit area present")
if hit:
    ok(abs(num(hit, "x") - box_x) < 0.01 and abs(num(hit, "width") - box_w) < 0.01,
       "hit area matches the track horizontally")
    ok(abs(num(hit, "x") - xpad) < 0.01 and abs(num(hit, "width") - innerw) < 0.01,
       "hit area matches data-xpad/data-innerw used by the drag maths")

# 6. CPU cells must not overflow the canvas, and labels must fit the cell.
svg_w = float(re.search(r'<svg version="1.1" width="(\d+)"', svg).group(1))
cells = re.findall(r'<rect x="([\d.]+)" y="([\d.]+)" width="([\d.]+)" height="([\d.]+)" />', svg)
grid_block = re.search(r'id="ext-cpu-grid">(.*?)</g>\n</g>', svg, re.S)
if grid_block:
    g = grid_block.group(1)
    cell_rects = re.findall(r'<rect x="([\d.]+)" y="([\d.]+)" width="([\d.]+)"', g)
    ok(len(cell_rects) > 0, f"CPU cells present ({len(cell_rects)})")
    right = max(float(x) + float(w) for x, _, w in cell_rects)
    ok(right <= svg_w - xpad + 0.01,
       f"CPU grid stays inside the canvas (right edge {right} <= {svg_w - xpad})")
    labels = re.findall(r'<text x="[\d.]+" y="[\d.]+">(\d+)</text>', g)
    if labels:
        cell_w = float(cell_rects[0][2])
        widest = max(len(l) for l in labels)
        ok(cell_w >= widest * 6.0,
           f"labelled cells fit their digits (cell {cell_w}px for {widest} digits)")
    else:
        print(f"  INFO  cells unlabelled (ids shown via tooltip)")

print()
print("GEOMETRY OK" if fail == 0 else f"{fail} GEOMETRY CHECK(S) FAILED")
sys.exit(0 if fail == 0 else 1)
