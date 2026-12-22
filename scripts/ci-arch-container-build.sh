#!/usr/bin/env bash
# Run inside an Arch Linux container with the repository mounted at /src (see GitHub workflow).
# The workflow mounts a Rust toolchain at /cargo-home and /rustup-home and passes HOST_UID/HOST_GID.
set -euo pipefail
cd /src
export CARGO_TERM_COLOR=always
export CARGO_HOME="${CARGO_HOME:-/cargo-home}"
export RUSTUP_HOME="${RUSTUP_HOME:-/rustup-home}"
export PATH="$CARGO_HOME/bin:$PATH"

# Only the C toolchain (ring's cc build), pkgconf and pigz (packaging) are needed;
# X11/Wayland/Vulkan are dlopen'd at runtime.
# The base image is digest-pinned, so sync the package DB without a full system upgrade.
if [[ "$(id -u)" == "0" ]]; then
  pacman -Sy --noconfirm --needed gcc pkgconf pigz
fi

if [[ "$(id -u)" == "0" && -n "${HOST_UID:-}" && -n "${HOST_GID:-}" ]]; then
  # Build as the host user so files in the bind-mounted workspace stay host-owned.
  mkdir -p /tmp/build-home
  chown "$HOST_UID:$HOST_GID" /tmp/build-home
  setpriv --reuid="$HOST_UID" --regid="$HOST_GID" --clear-groups \
    env HOME=/tmp/build-home CARGO_HOME="$CARGO_HOME" RUSTUP_HOME="$RUSTUP_HOME" PATH="$PATH" \
    bash "$0"
else
  cargo build --release --locked
  bash ./scripts/package-linux-release.sh
fi

# Restore ownership on the mounted workspace so the host runner can read artifacts.
if [[ -n "${HOST_UID:-}" && -n "${HOST_GID:-}" ]]; then
  chown -R "$HOST_UID:$HOST_GID" /src/dist 2>/dev/null || true
fi
