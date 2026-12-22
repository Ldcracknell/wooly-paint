#!/usr/bin/env bash
# Package a portable zip for Windows (run after `cargo build --release` on Windows).
set -euo pipefail
ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$ROOT"
TARGET_DIR="${CARGO_TARGET_DIR:-target}"
EXE="${TARGET_DIR}/release/wooly-paint.exe"
if [[ ! -f "$EXE" ]]; then
  echo "Missing $EXE — build with: cargo build --release" >&2
  exit 1
fi
VER=$(awk -F'"' '/^version = / {print $2; exit}' Cargo.toml)
if [[ -n "${GITHUB_REF_NAME:-}" && "$GITHUB_REF_NAME" == v* && "v${VER}" != "$GITHUB_REF_NAME" ]]; then
  echo "Tag $GITHUB_REF_NAME does not match Cargo.toml version v$VER" >&2
  exit 1
fi
NAME="wooly-paint-${VER}-windows-x86_64"
EXEDIR="dist/$NAME"
rm -rf "$EXEDIR" "dist/${NAME}.zip"
mkdir -p "$EXEDIR/licenses"

cp "$EXE" "$EXEDIR/"
cp packaging/windows-portable.txt "$EXEDIR/README.txt"
cp src/assets/icon.ico "$EXEDIR/" 2>/dev/null || true
cp assets/fonts/LICENSE "$EXEDIR/licenses/fonts-LICENSE.txt"
cp assets/cursors/THIRD_PARTY_NOTICES.txt "$EXEDIR/licenses/cursors-THIRD_PARTY_NOTICES.txt"
cp assets/menu/THIRD_PARTY_NOTICES.txt "$EXEDIR/licenses/menu-THIRD_PARTY_NOTICES.txt"

if command -v zip >/dev/null 2>&1; then
  (cd dist && zip -r -q "${NAME}.zip" "$NAME")
elif command -v powershell.exe >/dev/null 2>&1; then
  powershell.exe -NoProfile -Command "Compress-Archive -Path 'dist/$NAME' -DestinationPath 'dist/${NAME}.zip' -Force"
else
  echo "zip not found; leaving unpacked dir $EXEDIR" >&2
  exit 1
fi
echo "Wrote dist/${NAME}.zip"