#!/usr/bin/env bash
# Build the release source tarball: git archive + Cargo.lock + vendored crates.
# The result is self-contained and builds with `cargo build --locked --offline`.
set -euo pipefail

HERE="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
. "$HERE/common.env"
ROOT="$(cd "$HERE/.." && pwd)"
OUT="${DIST_DIR:-$ROOT/dist}"
PREFIX="$PKG_NAME-$PKG_VERSION"

mkdir -p "$OUT" "$ROOT/.dist-work"
WORK="$(mktemp -d "$ROOT/.dist-work/systop.XXXXXX")"
trap 'rm -rf "$WORK" "$WORK.index"' EXIT

# Build a throwaway git tree from the CURRENT worktree so uncommitted
# packaging files are included without creating a commit. Set SYSTOP_REF
# (e.g. v<version>) to build from a tag instead.
if [[ -n "${SYSTOP_REF:-}" ]]; then
    TREE=$(git -C "$ROOT" rev-parse "$SYSTOP_REF^{tree}")
    echo "== archiving tag/commit $SYSTOP_REF =="
else
    INDEX="$WORK.index"
    GIT_INDEX_FILE="$INDEX" git -C "$ROOT" read-tree HEAD
    GIT_INDEX_FILE="$INDEX" git -C "$ROOT" add -A
    TREE=$(GIT_INDEX_FILE="$INDEX" git -C "$ROOT" write-tree)
    echo "== archiving current worktree =="
fi

git -C "$ROOT" archive --format=tar --prefix="$PREFIX/" "$TREE" | tar -xf - -C "$WORK"
STAGE="$WORK/$PREFIX"

# Cargo.lock is required for --locked builds and may be untracked locally.
cp -f "$ROOT/Cargo.lock" "$STAGE/Cargo.lock"
cp -f "$ROOT/README.zh-CN.md" "$STAGE/README.zh-CN.md"

echo "== vendoring crates (network needed once) =="
( cd "$STAGE" && cargo vendor --locked --versioned-dirs vendor >/dev/null )

echo "== writing THIRD-PARTY-NOTICES =="
bash "$HERE/scripts/gen-notices.sh" > "$STAGE/THIRD-PARTY-NOTICES"

mkdir -p "$STAGE/.cargo"
cat >> "$STAGE/.cargo/config.toml" <<'EOF'

# Added for offline distro builds: the source tarball carries vendored crates.
[source.crates-io]
replace-with = "vendored-sources"

[source.vendored-sources]
directory = "vendor"
EOF

echo "== writing $PREFIX.tar.xz =="
tar -C "$WORK" -cJf "$OUT/$PREFIX.tar.xz" "$PREFIX"

echo "== writing checksums =="
( cd "$OUT" && sha256sum "$PREFIX.tar.xz" > "$PREFIX.tar.xz.sha256" )

echo "done: $OUT/$PREFIX.tar.xz"
ls -lh "$OUT/$PREFIX.tar.xz"
