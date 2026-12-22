#!/usr/bin/env bash
# Print the crate version from Cargo.toml; fail if GITHUB_REF_NAME is a v* tag that doesn't match.
set -euo pipefail
ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
VER="$(awk -F'"' '/^version = / {print $2; exit}' "$ROOT/Cargo.toml")"
if [[ -n "${GITHUB_REF_NAME:-}" && "$GITHUB_REF_NAME" == v* && "v${VER}" != "$GITHUB_REF_NAME" ]]; then
  echo "Tag $GITHUB_REF_NAME does not match Cargo.toml version v$VER" >&2
  exit 1
fi
printf '%s\n' "$VER"
