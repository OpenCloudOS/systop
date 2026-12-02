#!/usr/bin/env bash
# Wrap a prebuilt static binary into a portable per-architecture tarball.
# Usage: make-bin-dist.sh <rust-target-triple> <path-to-systop-binary>
set -euo pipefail

HERE="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
. "$HERE/common.env"
ROOT="$(cd "$HERE/.." && pwd)"
OUT="${DIST_DIR:-$ROOT/dist}"

TRIPLE="${1:?usage: make-bin-dist.sh <target-triple> <binary>}"
BIN="${2:?usage: make-bin-dist.sh <target-triple> <binary>}"

case "$TRIPLE" in
    x86_64-unknown-linux-musl)  ARCH=x86_64 ;;
    aarch64-unknown-linux-musl) ARCH=aarch64 ;;
    *) echo "unsupported triple: $TRIPLE" >&2; exit 2 ;;
esac

NAME="$PKG_NAME-$PKG_VERSION-$ARCH-linux-musl"
WORK="$(mktemp -d)"
trap 'rm -rf "$WORK"' EXIT
STAGE="$WORK/$NAME"
mkdir -p "$STAGE"/{bin,etc/systop,lib/systemd/system,usr/lib/tmpfiles.d,etc/logrotate.d,share/man/man1,share/completions}

install -m 755 "$BIN" "$STAGE/bin/systop"
cp "$HERE/common/daemon.toml" "$STAGE/etc/systop/daemon.toml"
cp "$HERE/common/systop.service" "$STAGE/lib/systemd/system/systop.service"
cp "$HERE/common/systop.tmpfiles.conf" "$STAGE/usr/lib/tmpfiles.d/systop.conf"
cp "$HERE/common/systop.logrotate" "$STAGE/etc/logrotate.d/systop"
cp "$HERE/common/systop.1" "$STAGE/share/man/man1/systop.1"
cp "$HERE/common/systop.bash" "$STAGE/share/completions/systop.bash"
cp "$HERE/common/systop.zsh" "$STAGE/share/completions/_systop"
cp "$HERE/common/systop.fish" "$STAGE/share/completions/systop.fish"
cp "$HERE/common/install.sh" "$STAGE/install.sh"
chmod +x "$STAGE/install.sh"
cp "$ROOT/README.md" "$STAGE/README.md"
cp "$ROOT/README.zh-CN.md" "$STAGE/README.zh-CN.md"
cp "$ROOT/LICENSE" "$STAGE/LICENSE"
bash "$HERE/scripts/gen-notices.sh" > "$STAGE/THIRD-PARTY-NOTICES"

mkdir -p "$OUT"
tar -C "$WORK" -cJf "$OUT/$NAME.tar.xz" "$NAME"
( cd "$OUT" && sha256sum "$NAME.tar.xz" > "$NAME.tar.xz.sha256" )
echo "done: $OUT/$NAME.tar.xz"
