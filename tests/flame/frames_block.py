#!/usr/bin/env python3
"""Extract the brace-matched `<g id="frames">` element from an SVG."""
import sys

s = open(sys.argv[1], encoding="utf-8").read()
start = s.index('<g id="frames">')
i, depth = start, 0
while i < len(s):
    if s.startswith("<g ", i):
        depth += 1
        i += 3
    elif s.startswith("</g>", i):
        depth -= 1
        i += 4
        if depth == 0:
            sys.stdout.write(s[start:i])
            break
    else:
        i += 1
else:
    sys.exit("unbalanced <g> nesting")
