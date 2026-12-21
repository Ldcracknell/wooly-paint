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
NAME="wooly-paint-${VER}-windows-x86_64"
EXEDIR="dist/$NAME"
rm -rf "$EXEDIR" "dist/${NAME}.zip"
mkdir -p "$EXEDIR"

cp "$EXE" "$EXEDIR/"
cp packaging/windows-portable.txt "$EXEDIR/README.txt"
cp src/assets/icon.ico "$EXEDIR/" 2>/dev/null || true

if command -v zip >/dev/null 2>&1; then
  (cd dist && zip -r -q "${NAME}.zip" "$NAME")
elif command -v powershell.exe >/dev/null 2>&1; then
  powershell.exe -NoProfile -Command "Compress-Archive -Path 'dist/$NAME' -DestinationPath 'dist/${NAME}.zip' -Force"
else
  echo "zip not found; leaving unpacked dir $EXEDIR" >&2
  exit 1
fi
echo "Wrote dist/${NAME}.zip"