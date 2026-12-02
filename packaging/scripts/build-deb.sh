#!/usr/bin/env bash
# Build a .deb from the vendored source tarball. Requires debhelper,
# dpkg-dev, rustc >= 1.88 and cargo on the build host.
set -euo pipefail

HERE="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
. "$HERE/common.env"
ROOT="$(cd "$HERE/.." && pwd)"
DIST="${DIST_DIR:-$ROOT/dist}"
WORK="$ROOT/.dist-work/deb"
PREFIX="$PKG_NAME-$PKG_VERSION"

for t in dpkg-buildpackage dh cargo rustc gcc; do
    command -v "$t" >/dev/null || { echo "missing build tool: $t" >&2; exit 1; }
done

rm -rf "$WORK"
mkdir -p "$WORK"
tar -xf "$DIST/$PREFIX.tar.xz" -C "$WORK"

# Debian requires the debian/ directory at the source root.
cp -r "$HERE/debian" "$WORK/$PREFIX/debian"
chmod +x "$WORK/$PREFIX/debian/rules"

# Make the orig tarball name match debian/changelog (3.0 (quilt)).
cp -f "$DIST/$PREFIX.tar.xz" "$WORK/${PKG_NAME}_${PKG_VERSION}.orig.tar.xz"

cd "$WORK/$PREFIX"
dpkg-buildpackage -us -uc -b 2>&1 | tee "$WORK/build.log"
echo "== produced packages =="
find "$WORK" -maxdepth 1 -name '*.deb' -print
