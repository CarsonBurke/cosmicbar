#!/bin/sh
# Install what building cosmicbar needs on Debian 13 (trixie) or Ubuntu 25.04
# and later, plus a Rust toolchain from rustup if there is none. Run as root.
set -eu

export DEBIAN_FRONTEND=noninteractive
apt-get update -qq
apt-get install -qq --no-install-recommends \
    ca-certificates curl git build-essential pkg-config clang libclang-dev \
    libwayland-dev libxkbcommon-dev libpulse-dev libfontconfig-dev \
    libfreetype-dev libexpat1-dev libecal2.0-dev libedataserver1.2-dev \
    dbus-daemon \
    >/dev/null

# Reuse a toolchain a cache mount already holds (~/.cargo and ~/.rustup).
[ -f "$HOME/.cargo/env" ] && . "$HOME/.cargo/env"
if ! cargo --version >/dev/null 2>&1; then
    curl -sSf https://sh.rustup.rs | sh -s -- -y -q --profile minimal -c rustfmt,clippy
fi
