#!/usr/bin/env bash
# Build a Slackware .txz package with the SlackBuild. Runs on Slackware.
set -euo pipefail

HERE="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
. "$HERE/common.env"
ROOT="$(cd "$HERE/.." && pwd)"
DIST="${DIST_DIR:-$ROOT/dist}"
WORK="$ROOT/.dist-work/slackware"

command -v makepkg >/dev/null || { echo "makepkg not installed (needs Slackware)" >&2; exit 1; }

rm -rf "$WORK"
mkdir -p "$WORK"
cp "$HERE/slackware/systop.SlackBuild" "$HERE/slackware/slack-desc" \
   "$HERE/slackware/doinst.sh" "$WORK/"
cp "$DIST/$PKG_NAME-$PKG_VERSION.tar.xz" "$WORK/"
printf '%s\n' "PRGNAM=\"$PKG_NAME\"" "VERSION=\"$PKG_VERSION\"" \
    "HOMEPAGE=\"$PKG_HOMEPAGE\"" "DOWNLOAD=\"$PKG_RELEASE_BASE\"" \
    "MD5SUM=\"$(md5sum "$WORK/$PKG_NAME-$PKG_VERSION.tar.xz" | awk '{print $1}')\"" \
    > "$WORK/$PKG_NAME.info"

cd "$WORK"
chmod +x systop.SlackBuild doinst.sh
TMP="$WORK/tmp" OUTPUT="$WORK" ./systop.SlackBuild 2>&1 | tee build.log
echo "== produced packages =="
find "$WORK" -maxdepth 1 -name '*.txz' -print
