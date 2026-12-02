#!/usr/bin/env bash
# Installer for the portable binary tarball. DESTDIR and PREFIX are supported.
# Usage: [sudo] ./install.sh [--prefix /usr/local] [--uninstall]
set -euo pipefail

PREFIX="${PREFIX:-/usr/local}"
DESTDIR="${DESTDIR:-}"
ACTION=install

while [[ $# -gt 0 ]]; do
    case "$1" in
        --prefix) PREFIX="$2"; shift 2 ;;
        --uninstall) ACTION=uninstall; shift ;;
        *) echo "unknown option: $1" >&2; exit 2 ;;
    esac
done

SRC="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
BIN="$DESTDIR$PREFIX/bin/systop"
MAN="$DESTDIR$PREFIX/share/man/man1/systop.1"
LICENSE="$DESTDIR$PREFIX/share/licenses/systop/LICENSE"
NOTICES="$DESTDIR$PREFIX/share/licenses/systop/THIRD-PARTY-NOTICES"

# The systemd unit, tmpfiles and logrotate snippets reference these absolute
# paths, so they are independent of PREFIX.
ETC="$DESTDIR/etc/systop"
UNIT="$DESTDIR/usr/lib/systemd/system/systop.service"
TMPFILES="$DESTDIR/usr/lib/tmpfiles.d/systop.conf"
LOGROTATE="$DESTDIR/etc/logrotate.d/systop"

if [[ "$ACTION" == uninstall ]]; then
    rm -f "$BIN" "$ETC/daemon.toml" "$MAN" "$UNIT" "$TMPFILES" "$LOGROTATE" "$LICENSE" "$NOTICES"
    rmdir "$ETC" "$DESTDIR$PREFIX/share/licenses/systop" 2>/dev/null || true
    echo "systop removed from $PREFIX"
    exit 0
fi

install -Dpm 755 "$SRC/bin/systop" "$BIN"
install -Dpm 644 "$SRC/etc/systop/daemon.toml" "$ETC/daemon.toml"
install -Dpm 644 "$SRC/share/man/man1/systop.1" "$MAN"
install -Dpm 644 "$SRC/LICENSE" "$LICENSE"
install -Dpm 644 "$SRC/THIRD-PARTY-NOTICES" "$NOTICES"

if [[ -d "$DESTDIR/usr/lib/systemd/system" || -d "$DESTDIR/lib/systemd/system" ]]; then
    install -Dpm 644 "$SRC/lib/systemd/system/systop.service" "$UNIT"
    install -Dpm 644 "$SRC/usr/lib/tmpfiles.d/systop.conf" "$TMPFILES"
    install -Dpm 644 "$SRC/etc/logrotate.d/systop" "$LOGROTATE"
    echo "systemd unit installed (not enabled); review $ETC/daemon.toml first:"
    echo "  systop daemon dryrun --config /etc/systop/daemon.toml"
    echo "  systemctl enable --now systop"
else
    echo "no systemd directory found; run 'systop daemon start --config ...' manually"
fi

echo "installed: $BIN"
