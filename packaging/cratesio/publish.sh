#!/usr/bin/env bash
# Publish systop to crates.io (Rust package registry, platform-independent).
# Usage: ./publish.sh [--dry-run]
set -euo pipefail

HERE="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
ROOT="$(cd "$HERE/.." && pwd)"
cd "$ROOT"

if ! grep -qE '^license\s*=|^license-file\s*=' Cargo.toml; then
    echo "ERROR: Cargo.toml has no license / license-file." >&2
    echo "Choose an SPDX license, add it, then re-run." >&2
    exit 1
fi

if [[ ! -f LICENSE ]]; then
    echo "ERROR: LICENSE file missing (required by crates.io)." >&2
    exit 1
fi

echo "== cargo package (verify) =="
cargo package --locked --allow-dirty

if [[ "${1:-}" == "--dry-run" ]]; then
    echo "== cargo publish --dry-run =="
    cargo publish --dry-run --locked --allow-dirty
    echo "dry-run complete; run without --dry-run to publish"
else
    echo "== cargo publish =="
    cargo publish --locked --allow-dirty
fi
