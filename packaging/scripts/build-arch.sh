#!/usr/bin/env bash
# Build an Arch package with makepkg (also usable to regenerate .SRCINFO
# for the AUR).
set -euo pipefail

HERE="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
. "$HERE/common.env"
ROOT="$(cd "$HERE/.." && pwd)"
DIST="${DIST_DIR:-$ROOT/dist}"
WORK="$ROOT/.dist-work/arch"

command -v makepkg >/dev/null || { echo "makepkg not installed (needs Arch)" >&2; exit 1; }

rm -rf "$WORK"
mkdir -p "$WORK"
cp "$HERE/arch/PKGBUILD" "$HERE/arch/systop.install" "$WORK/"
cp "$DIST/$PKG_NAME-$PKG_VERSION.tar.xz" "$WORK/"

cd "$WORK"
makepkg -sf --noconfirm 2>&1 | tee build.log
echo "== produced packages =="
find "$WORK" -maxdepth 1 -name '*.pkg.tar.*' -print
