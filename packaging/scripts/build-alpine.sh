#!/usr/bin/env bash
# Build an Alpine .apk with abuild. Run on an Alpine host / container.
set -euo pipefail

HERE="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
. "$HERE/common.env"
ROOT="$(cd "$HERE/.." && pwd)"
DIST="${DIST_DIR:-$ROOT/dist}"
WORK="$ROOT/.dist-work/alpine"

command -v abuild >/dev/null || { echo "abuild not installed (needs Alpine)" >&2; exit 1; }

rm -rf "$WORK"
mkdir -p "$WORK"
cp "$HERE/alpine/APKBUILD" "$HERE/alpine/systop.pre-install" "$WORK/"
cp "$DIST/$PKG_NAME-$PKG_VERSION.tar.xz" "$WORK/"

cd "$WORK"
abuild -r 2>&1 | tee build.log
echo "== produced packages =="
find ~/packages -name 'systop*.apk' -print 2>/dev/null || true
