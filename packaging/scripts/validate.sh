#!/usr/bin/env bash
# Syntax / consistency checks for every packaging recipe.
# Tools that are not installed locally are reported as SKIP, not failures.
set -uo pipefail

HERE="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
ROOT="$(cd "$HERE/.." && pwd)"
. "$HERE/common.env"
FAIL=0
WARN=0

ok()   { printf '  OK    %s\n' "$1"; }
bad()  { printf '  FAIL  %s\n' "$1"; FAIL=$((FAIL + 1)); }
skip() { printf '  SKIP  %s\n' "$1"; WARN=$((WARN + 1)); }

echo "=== shell scripts (bash -n) ==="
while IFS= read -r f; do
    if bash -n "$f" 2>/dev/null; then ok "${f#$ROOT/}"; else bad "${f#$ROOT/}"; fi
done < <(find "$HERE" -type f \( -name '*.sh' -o -name '*.install' -o -name '*.initd' \
         -o -name '*.pre-install' -o -name 'PKGBUILD' -o -name 'APKBUILD' \
         -o -name '*.ebuild' -o -name '*.SlackBuild' -o -name 'template' \
         -o -name 'rules' \) | sort)

echo "=== rpm specs (rpmspec -P) ==="
if command -v rpmspec >/dev/null; then
    for f in "$HERE"/rpm/*.spec; do
        if rpmspec -P --define "pkg_version $PKG_VERSION" "$f" >/dev/null 2>"$ROOT/.dist-work/rpmspec.err"; then
            ok "${f#$ROOT/}"
        else
            bad "${f#$ROOT/}: $(head -1 "$ROOT/.dist-work/rpmspec.err")"
        fi
    done
else
    skip "rpmspec not installed"
fi

echo "=== YAML / Ruby / Nix / Scheme syntax ==="
if python3 -c 'import yaml' >/dev/null 2>&1; then
    for f in "$HERE"/snap/*.yaml "$HERE"/flatpak/*.yml; do
        if python3 -c "import yaml,sys; yaml.safe_load(open(sys.argv[1]))" "$f" >/dev/null 2>&1; then
            ok "${f#$ROOT/}"
        else
            bad "${f#$ROOT/}"
        fi
    done
else
    skip "PyYAML not installed (snap/flatpak YAML)"
fi
if command -v ruby >/dev/null; then
    ruby -c "$HERE/homebrew/systop.rb" >/dev/null 2>&1 && ok "homebrew/systop.rb" || bad "homebrew/systop.rb"
else
    skip "ruby not installed (Homebrew formula)"
fi
command -v nix-instantiate >/dev/null && \
    nix-instantiate --parse "$HERE/nix/default.nix" >/dev/null 2>&1 && ok "nix/default.nix" || skip "nix not installed"
command -v guile >/dev/null && \
    guile -c "(read (open-file \"$HERE/guix/systop.scm\"))" >/dev/null 2>&1 && ok "guix/systop.scm" || skip "guile not installed"

echo "=== XML metadata ==="
python3 -c "import xml.etree.ElementTree as E,sys; E.parse(sys.argv[1])" \
    "$HERE/gentoo/metadata.xml" >/dev/null 2>&1 && ok "gentoo/metadata.xml" || bad "gentoo/metadata.xml"

echo "=== Cargo manifest ==="
if (cd "$ROOT" && cargo metadata --no-deps --offline --format-version 1 >/dev/null 2>&1); then
    ok "Cargo.toml"
else
    bad "Cargo.toml"
fi
if (cd "$ROOT" && cargo package --list --allow-dirty --offline >/dev/null 2>&1); then
    ok "cargo package --list"
else
    bad "cargo package --list"
fi

echo "=== license consistency ==="
if [[ -f "$ROOT/LICENSE" ]] && grep -q 'GNU GENERAL PUBLIC LICENSE' "$ROOT/LICENSE" \
   && grep -q 'Version 3, 29 June 2007' "$ROOT/LICENSE"; then
    ok "LICENSE contains GPLv3 text"
else
    bad "LICENSE missing or not GPLv3"
fi
if grep -qE '^license\s*=\s*"GPL-3\.0-or-later"' "$ROOT/Cargo.toml"; then
    ok "Cargo.toml SPDX license"
else
    bad "Cargo.toml SPDX license"
fi
if grep -rIq --exclude='validate.sh' 'FIXME-LICENSE' "$HERE"; then
    bad "unresolved license placeholders remain"
else
    ok "no unresolved license placeholders"
fi

echo "=== packaged default config ==="
if [[ -x "$ROOT/target/debug/systop" ]]; then
    if "$ROOT/target/debug/systop" daemon dryrun \
        --config "$HERE/common/daemon.toml" --json >/dev/null 2>&1; then
        ok "daemon.toml parses and dryrun passes"
    else
        bad "daemon.toml: daemon dryrun failed"
    fi
else
    skip "no local debug binary (config parse)"
fi

echo "=== systemd unit ==="
if command -v systemd-analyze >/dev/null; then
    # systemd-analyze resolves ExecStart and Documentation=man: against the
    # running host, so an uninstalled package always produces these two
    # expected diagnostics. Anything else is a real unit error.
    unit_err=$(systemd-analyze verify "$HERE/common/systop.service" 2>&1 \
        | grep -v 'Command /usr/bin/systop is not executable' \
        | grep -v 'man systop(1) command failed' || true)
    if [[ -z "$unit_err" ]]; then
        ok "systop.service (only missing-install warnings)"
    else
        bad "systop.service: $unit_err"
    fi
else
    skip "systemd-analyze not installed"
fi

echo "=== placeholder report (must be resolved before publishing) ==="
COUNT=$(grep -rIl --exclude='validate.sh' 'FIXME-' "$HERE" | wc -l)
printf '  %s files contain FIXME-* placeholders\n' "$COUNT"
grep -rIoh --exclude='validate.sh' 'FIXME-[A-Z0-9_-]*' "$HERE" | sort | uniq -c | sed 's/^/    /'

echo
echo "result: FAIL=$FAIL SKIP=$WARN"
exit "$FAIL"
