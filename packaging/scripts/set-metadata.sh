#!/usr/bin/env bash
# Replace the remaining FIXME-* placeholders in packaging metadata.
# The license is GPL-3.0-or-later and is already filled in everywhere; this
# script now only needs the public download base URL.
# Usage: SYSTOP_RELEASE_BASE=https://example.com/systop ./set-metadata.sh
set -euo pipefail

HERE="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
. "$HERE/common.env"

: "${SYSTOP_RELEASE_BASE:?set SYSTOP_RELEASE_BASE to the public download base URL}"

LICENSE="$PKG_LICENSE"
SYSTOP_EMAIL="${SYSTOP_EMAIL:-blingxue@tencent.com}"
MAINTAINER="blingxue <$SYSTOP_EMAIL>"

find "$HERE" -type f \( -name '*.spec' -o -name 'PKGBUILD' -o -name 'APKBUILD' \
    -o -name '*.rb' -o -name '*.ebuild' -o -name '*.nix' -o -name '*.sh' \
    -o -name '*.env' -o -name 'control' -o -name 'copyright' -o -name 'rules' \
    -o -name 'changelog' -o -name '*.install' -o -name 'metadata.xml' \) \
    -not -name 'set-metadata.sh' -print0 |
    xargs -0 sed -i \
        -e "s|systop maintainers <[^>]*>|$MAINTAINER|g" \
        -e "s|blingxue <[^>]*>|$MAINTAINER|g" \
        -e "s|https://FIXME-RELEASE-HOST/systop|$SYSTOP_RELEASE_BASE|g"

echo "metadata updated: license=$LICENSE maintainer=$MAINTAINER"
echo "LICENSE (GPLv3 text) is at the repository root; regenerate"
echo "debian/copyright vendor stanzas with cargo-about before a Debian upload."
