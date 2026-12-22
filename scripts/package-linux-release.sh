#!/usr/bin/env bash
# Package a release tarball for Linux (run after `cargo build --release`).
set -euo pipefail
ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$ROOT"
TARGET_DIR="${CARGO_TARGET_DIR:-target}"
BIN="${TARGET_DIR}/release/wooly-paint"
if [[ ! -f "$BIN" ]]; then
  echo "Missing $BIN — build with: cargo build --release" >&2
  exit 1
fi
VER=$(awk -F'"' '/^version = / {print $2; exit}' Cargo.toml)
if [[ -n "${GITHUB_REF_NAME:-}" && "$GITHUB_REF_NAME" == v* && "v${VER}" != "$GITHUB_REF_NAME" ]]; then
  echo "Tag $GITHUB_REF_NAME does not match Cargo.toml version v$VER" >&2
  exit 1
fi
NAME="wooly-paint-${VER}-linux-arch-x86_64"
rm -rf "dist/$NAME" "dist/${NAME}.tar.gz"
mkdir -p "dist/$NAME/licenses"
cp "$BIN" "dist/$NAME/"
cp src/assets/icon.png "dist/$NAME/"
cp packaging/install-portable-menu.sh "dist/$NAME/"
chmod +x "dist/$NAME/install-portable-menu.sh"
cp packaging/linux-portable.txt "dist/$NAME/README.txt"
cp assets/fonts/LICENSE "dist/$NAME/licenses/fonts-LICENSE.txt"
cp assets/cursors/THIRD_PARTY_NOTICES.txt "dist/$NAME/licenses/cursors-THIRD_PARTY_NOTICES.txt"
cp assets/menu/THIRD_PARTY_NOTICES.txt "dist/$NAME/licenses/menu-THIRD_PARTY_NOTICES.txt"
tar -czvf "dist/${NAME}.tar.gz" -C dist "$NAME"
echo "Wrote dist/${NAME}.tar.gz"
