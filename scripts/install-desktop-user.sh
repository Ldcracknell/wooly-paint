#!/usr/bin/env bash
# Install Freedesktop menu entry + themed icon (~/.local/share).
# File managers do not show a custom icon on the raw ELF binary; the launcher does.
# Works from a git checkout (scripts/install-desktop-user.sh [binary]) and from a
# portable tarball (install-portable-menu.sh next to wooly-paint and icon.png).
set -euo pipefail
SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
ROOT="$(cd "$SCRIPT_DIR/.." && pwd)"
APP_ID="dev.woolymelon.WoolyPaint"

BIN="${1:-}"
if [[ -z "$BIN" ]]; then
  if [[ -x "$ROOT/target/release/wooly-paint" ]]; then
    BIN="$ROOT/target/release/wooly-paint"
  elif [[ -x "$ROOT/target/debug/wooly-paint" ]]; then
    BIN="$ROOT/target/debug/wooly-paint"
  elif [[ -x "$SCRIPT_DIR/wooly-paint" ]]; then
    BIN="$SCRIPT_DIR/wooly-paint"
  fi
fi
if [[ -z "$BIN" ]]; then
  echo "No executable binary found. Build first, or pass the path: $0 /path/to/wooly-paint" >&2
  exit 1
fi
chmod +x "$BIN" 2>/dev/null || true
if [[ ! -x "$BIN" ]]; then
  echo "No executable binary found. Build first, or pass the path: $0 /path/to/wooly-paint" >&2
  exit 1
fi

BIN_DIR="$(cd "$(dirname "$BIN")" && pwd)"
BIN="$BIN_DIR/$(basename "$BIN")"
if [[ -f "$ROOT/src/assets/icon.png" ]]; then
  ICON_SRC="$ROOT/src/assets/icon.png"
  WORK_DIR="$ROOT"
elif [[ -f "$BIN_DIR/icon.png" ]]; then
  ICON_SRC="$BIN_DIR/icon.png"
  WORK_DIR="$BIN_DIR"
else
  echo "No icon found (expected $ROOT/src/assets/icon.png or $BIN_DIR/icon.png)." >&2
  exit 1
fi

ICON_DEST="${HOME}/.local/share/icons/hicolor/128x128/apps/${APP_ID}.png"
DESKTOP="${HOME}/.local/share/applications/${APP_ID}.desktop"
ICON_CHANGED=0
DESKTOP_CHANGED=0

if [[ ! -f "$ICON_DEST" ]] || ! cmp -s "$ICON_SRC" "$ICON_DEST"; then
  mkdir -p "$(dirname "$ICON_DEST")"
  cp "$ICON_SRC" "$ICON_DEST"
  ICON_CHANGED=1
fi

DESKTOP_CONTENT="$(cat <<EOF
[Desktop Entry]
Type=Application
Name=Wooly Paint
Comment=Raster paint
Exec="$BIN" %F
TryExec="$BIN"
Icon=$ICON_DEST
Path=$WORK_DIR
Terminal=false
Categories=Graphics;2DGraphics;
StartupWMClass=$APP_ID
EOF
)"
if [[ ! -f "$DESKTOP" ]] || [[ "$(cat "$DESKTOP")" != "$DESKTOP_CONTENT" ]]; then
  mkdir -p "$(dirname "$DESKTOP")"
  printf '%s\n' "$DESKTOP_CONTENT" > "$DESKTOP"
  DESKTOP_CHANGED=1
fi

if [[ "$ICON_CHANGED" == 1 ]]; then
  gtk-update-icon-cache -f ~/.local/share/icons/hicolor/ 2>/dev/null || true
fi
if [[ "$DESKTOP_CHANGED" == 1 ]]; then
  update-desktop-database ~/.local/share/applications/ 2>/dev/null || true
  # KDE Plasma keeps its own cache; without this, pinned taskbar icons can stay blank when the app is closed.
  if [[ "${XDG_CURRENT_DESKTOP:-}" == *KDE* || "${KDE_FULL_SESSION:-}" == true ]]; then
    kbuildsycoca6 --noincremental 2>/dev/null || kbuildsycoca5 --noincremental 2>/dev/null || true
  fi
fi

echo "Installed $DESKTOP"
echo "KDE Plasma: if the taskbar icon was already pinned, unpin it, run this script again if you changed anything, then pin Wooly Paint from the app menu once more."
echo "Otherwise: open the app menu, launch Wooly Paint, then pin that entry — the icon should stay when the app is closed."
