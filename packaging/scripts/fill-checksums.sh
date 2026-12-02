#!/usr/bin/env bash
# Fill checksum placeholders in recipes from the artifacts in dist/.
#
# Ordering matters. The source tarball CONTAINS a copy of packaging/, so its
# own checksum can only be computed after the final tarball is built:
#
#   1. make -C packaging dist && make -C packaging bindist
#   2. upload dist/*.tar.xz to the release host
#   3. make -C packaging checksums          (this script)
#   4. do NOT rebuild the source tarball afterwards, or the checksums below
#      become stale. Re-run step 3 after any recipe edit + rebuild + upload.
#
# Binary tarballs contain no recipes, so their checksums are stable.
set -euo pipefail

HERE="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
ROOT="$(cd "$HERE/.." && pwd)"
DIST="${DIST_DIR:-$ROOT/dist}"
. "$HERE/common.env"

sum_file() { sha256sum "$1" | awk '{print $1}'; }
subst()    { sed -i "s|$2|$3|g" "$1"; }

SRC="$DIST/$PKG_NAME-$PKG_VERSION.tar.xz"
X86="$DIST/$PKG_NAME-$PKG_VERSION-x86_64-linux-musl.tar.xz"
ARM="$DIST/$PKG_NAME-$PKG_VERSION-aarch64-linux-musl.tar.xz"
for f in "$SRC" "$X86" "$ARM"; do
    [[ -f "$f" ]] || { echo "missing artifact: $f" >&2; exit 1; }
done

SRC256=$(sum_file "$SRC")
X86256=$(sum_file "$X86")
ARM256=$(sum_file "$ARM")
SRC512=$(sha512sum "$SRC" | awk '{print $1}')

echo "source tarball sha256 = $SRC256"
echo "source tarball sha512 = $SRC512"
echo "x86_64 binary sha256  = $X86256"
echo "aarch64 binary sha256 = $ARM256"
echo

# Binary tarballs: always safe to fill.
subst "$HERE/homebrew/systop.rb" FIXME-SHA256-X86_64 "$X86256"
subst "$HERE/homebrew/systop.rb" FIXME-SHA256-AARCH64 "$ARM256"
echo "filled: homebrew (binary tarball checksums)"

# Source tarball checksums are only meaningful for recipes submitted to their
# own repositories (not for the copy embedded in the published tarball).
if [[ "${1:-}" == "--source" ]]; then
    subst "$HERE/flatpak/com.woa.systop.yml" FIXME-SHA256-SOURCE "$SRC256"
    subst "$HERE/void/template"              FIXME-SHA256-SOURCE "$SRC256"
    subst "$HERE/arch/PKGBUILD"              FIXME-SHA256-SOURCE "$SRC256"
    subst "$HERE/alpine/APKBUILD"            FIXME-SHA512-SOURCE "$SRC512"
    echo "filled: flatpak, void, arch, alpine (source tarball checksums)"
    echo "Guix still needs base32: guix hash -f base32 $SRC"
else
    echo "source checksums left as FIXME-* placeholders."
    echo "After uploading the tarball, run: $0 --source"
fi

echo
echo "Remaining placeholders are release-host / license values:"
grep -rIoh 'FIXME-[A-Z0-9_-]*' "$HERE" | sort | uniq -c | sed 's/^/  /'
