#!/usr/bin/env bash
# Package a portable zip for Windows (run after `cargo build --release` on Windows).
set -euo pipefail
# shellcheck source=scripts/package-common.sh
source "$(dirname "${BASH_SOURCE[0]}")/package-common.sh"
TARGET_DIR="${CARGO_TARGET_DIR:-target}"
EXE="${TARGET_DIR}/release/wooly-paint.exe"
if [[ ! -f "$EXE" ]]; then
  echo "Missing $EXE — build with: cargo build --release" >&2
  exit 1
fi
NAME="wooly-paint-${VER}-windows-x86_64"
EXEDIR="dist/$NAME"
rm -rf "$EXEDIR" "dist/${NAME}.zip"
mkdir -p "$EXEDIR/licenses"

ln "$EXE" "$EXEDIR/wooly-paint.exe" 2>/dev/null || cp "$EXE" "$EXEDIR/"
cp packaging/windows-portable.txt "$EXEDIR/README.txt"
copy_licenses "$EXEDIR/licenses"

if command -v zip >/dev/null 2>&1; then
  (cd dist && zip -r -q "${NAME}.zip" "$NAME")
elif command -v 7z >/dev/null 2>&1; then
  (cd dist && 7z a -tzip -mx=6 "${NAME}.zip" "$NAME" >/dev/null)
elif [[ -x /c/Windows/System32/tar.exe ]]; then
  (cd dist && /c/Windows/System32/tar.exe -a -c -f "${NAME}.zip" "$NAME")
elif command -v powershell.exe >/dev/null 2>&1; then
  powershell.exe -NoProfile -Command "Compress-Archive -Path 'dist/$NAME' -DestinationPath 'dist/${NAME}.zip' -Force"
else
  echo "No zip tool found (zip/7z/bsdtar/powershell.exe); leaving unpacked dir $EXEDIR" >&2
  exit 1
fi
echo "Wrote dist/${NAME}.zip"
