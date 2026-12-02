#!/usr/bin/env bash
# Validate an ebuild in a local Gentoo overlay (requires portage).
set -euo pipefail

HERE="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
. "$HERE/common.env"
ROOT="$(cd "$HERE/.." && pwd)"
DIST="${DIST_DIR:-$ROOT/dist}"
WORK="$ROOT/.dist-work/gentoo"

command -v ebuild >/dev/null || { echo "ebuild not installed (needs Gentoo)" >&2; exit 1; }

OVERLAY="${SYSTOP_OVERLAY:-$WORK/overlay}"
CATEGORY="${SYSTOP_CATEGORY:-app-admin}"
mkdir -p "$OVERLAY/$CATEGORY/systop" "$OVERLAY/metadata" /var/cache/distfiles

cp "$HERE/gentoo/systop-$PKG_VERSION.ebuild" "$OVERLAY/$CATEGORY/systop/"
cp "$HERE/gentoo/metadata.xml" "$OVERLAY/$CATEGORY/systop/"
printf '%s\n' 'masters = gentoo' > "$OVERLAY/metadata/layout.conf"
printf 'systop\n' > "$OVERLAY/profiles/categories" 2>/dev/null || true
cp "$DIST/$PKG_NAME-$PKG_VERSION.tar.xz" /var/cache/distfiles/

export PORTDIR_OVERLAY="$OVERLAY"
cd "$OVERLAY/$CATEGORY/systop"
ebuild "systop-$PKG_VERSION.ebuild" manifest
ebuild "systop-$PKG_VERSION.ebuild" clean compile install qmerge 2>&1 | tee "$WORK/build.log"
