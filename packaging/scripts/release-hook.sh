#!/usr/bin/env bash
# cargo-release pre-release hook (see release.toml): add changelog entries
# and rename the versioned gentoo ebuild. Set RELEASE_NOTE to override the
# changelog text.
set -euo pipefail

HERE="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
. "$HERE/common.env"
V="${NEW_VERSION:?must be run by cargo release}"
NOTE="${RELEASE_NOTE:-New upstream release $V.}"

# Distro version grammars differ for pre-releases, and the regex
# replacements skip them too, so leave recipes alone.
if [[ "$V" == *-* ]]; then
    echo "release-hook: $V is a pre-release, recipes left unchanged"
    exit 0
fi

mapfile -t ebuilds < <(cd "$HERE/gentoo" && ls -- systop-*.ebuild)
[[ ${#ebuilds[@]} -eq 1 ]] || { echo "release-hook: expected one ebuild, found: ${ebuilds[*]}" >&2; exit 1; }
EBUILD_NEW="systop-$V.ebuild"

if [[ "${DRY_RUN:-true}" != false ]]; then
    echo "release-hook: would rename gentoo/${ebuilds[0]} -> $EBUILD_NEW"
    echo "release-hook: would add '$NOTE' to debian/changelog and rpm/*.spec"
    exit 0
fi

if [[ "${ebuilds[0]}" != "$EBUILD_NEW" ]]; then
    git -C "$HERE/gentoo" mv -- "${ebuilds[0]}" "$EBUILD_NEW"
fi

deb="$HERE/debian/changelog"
if [[ "$(head -1 "$deb")" != "systop ($V-"* ]]; then
    {
        printf 'systop (%s-1) unstable; urgency=medium\n\n  * %s\n\n -- %s  %s\n\n' \
            "$V" "$NOTE" "$PKG_MAINTAINER" "$(LC_ALL=C date -u -R)"
        cat "$deb"
    } > "$deb.new"
    mv "$deb.new" "$deb"
fi

entry="* $(LC_ALL=C date -u '+%a %b %d %Y') $PKG_MAINTAINER - $V"
for spec in "$HERE"/rpm/*.spec; do
    top=$(awk '/^%changelog/{c=1; next} c && /^\*/{print; exit}' "$spec")
    [[ "$top" == *" - $V" ]] && continue
    awk -v e="$entry" -v n="- $NOTE" \
        '{print} /^%changelog/{print e; print n; print ""}' "$spec" > "$spec.new"
    mv "$spec.new" "$spec"
done

echo "release-hook: gentoo/$EBUILD_NEW, debian/changelog and rpm/*.spec updated for $V"
