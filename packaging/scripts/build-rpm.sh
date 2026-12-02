#!/usr/bin/env bash
# Build portable RPMs from dist/ artifacts.
#
# Default (--bin) packages the statically linked musl binaries: no runtime
# dependencies, no %{?dist} tag, no Release increment, and no release in the
# filename (systop-<version>.<arch>.rpm). Both x86_64 and aarch64 are built.
#
# --source builds from the vendored source tarball for the HOST architecture
# only; that variant is dynamically linked and therefore declares its libc
# requirements, so it is not dependency-free.
#
# Usage: build-rpm.sh [--bin|--source]
set -euo pipefail

HERE="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
. "$HERE/common.env"
ROOT="$(cd "$HERE/.." && pwd)"
DIST="${DIST_DIR:-$ROOT/dist}"
TOP="$ROOT/.dist-work/rpmbuild"
OUT="${SYSTOP_RPM_OUT:-$ROOT/rpm-out}"

# Release is optional packager input. RPM still requires the metadata field,
# so neutral 0 is supplied automatically and omitted from package filenames.
# Set SYSTOP_RPM_RELEASE only when a downstream package revision is needed.
PKG_RELEASE="${SYSTOP_RPM_RELEASE:-$PKG_RELEASE}"

command -v rpmbuild >/dev/null || { echo "rpmbuild not installed" >&2; exit 1; }
mkdir -p "$TOP"/{BUILD,RPMS,SOURCES,SPECS,SRPMS,BUILDROOT} "$OUT"

MODE="${1:---bin}"
case "$MODE" in
    --bin)
        SPEC="$HERE/rpm/systop-bin.spec"
        ARCHES="${SYSTOP_RPM_ARCHES:-x86_64 aarch64}"
        ;;
    --source)
        SPEC="$HERE/rpm/systop.spec"
        ARCHES="$(uname -m)"
        ;;
    *)
        echo "usage: $0 [--bin|--source]" >&2
        exit 2
        ;;
esac

for f in "$DIST"/*.tar.xz; do
    [[ -e "$f" ]] && cp -f "$f" "$TOP/SOURCES/"
done

# Avoid mixing stale packages from an earlier run into this output.
find "$TOP/RPMS" -type f -name '*.rpm' -delete

for arch in $ARCHES; do
    echo "== rpmbuild -bb --target $arch $SPEC =="
    rpmbuild --nodeps --define "_topdir $TOP" --define "pkg_version $PKG_VERSION" \
        --define "pkg_release $PKG_RELEASE" --target "$arch" -bb "$SPEC" \
        2>&1 | tee "$TOP/build-$arch.log"
done

echo "== produced packages =="
find "$TOP/RPMS" -type f -name '*.rpm' -print

echo "== copying to $OUT =="
for r in $(find "$TOP/RPMS" -type f -name '*.rpm' | sort); do
    cp -f "$r" "$OUT/"
done
( cd "$OUT" && for r in *.rpm; do [[ -e "$r" ]] && sha256sum "$r" > "$r.sha256"; done )
ls -lh "$OUT"
