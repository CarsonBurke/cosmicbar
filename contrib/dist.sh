#!/bin/sh
# Build the release tarball. Run it inside a Debian trixie container, so the
# binaries need nothing newer than glibc 2.41 and Evolution Data Server's
# libecal-2.0.so.3, which any current distribution has:
#
#   podman run --rm -v "$PWD:/src:Z" -w /src debian:trixie contrib/dist.sh
#
# The release workflow runs the same script in the same image. The tarball
# lands in target/dist/.
set -eu

export DEBIAN_FRONTEND=noninteractive
apt-get update -qq
apt-get install -qq --no-install-recommends \
    ca-certificates curl git build-essential pkg-config clang libclang-dev \
    libwayland-dev libxkbcommon-dev libpulse-dev libfontconfig-dev \
    libfreetype-dev libexpat1-dev libecal2.0-dev libedataserver1.2-dev \
    >/dev/null

# Reuse a toolchain a cache mount already holds (~/.cargo and ~/.rustup).
[ -f "$HOME/.cargo/env" ] && . "$HOME/.cargo/env"
if ! cargo --version >/dev/null 2>&1; then
    curl -sSf https://sh.rustup.rs | sh -s -- -y -q --profile minimal
    . "$HOME/.cargo/env"
fi

# The host's own target/ holds build scripts linked against its glibc, which
# would not load here.
export CARGO_TARGET_DIR=target/dist
cargo build --release --locked --bins

version=$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -n1)
name=cosmicbar-$version-x86_64-linux-gnu
stage=$CARGO_TARGET_DIR/$name
rm -rf "$stage"
mkdir -p "$stage"
cp "$CARGO_TARGET_DIR"/release/cosmicbar \
    "$CARGO_TARGET_DIR"/release/cosmicbar-calendar \
    "$CARGO_TARGET_DIR"/release/cosmicbar-mlq \
    contrib/cosmicbar.service contrib/niri.kdl LICENSE README.md "$stage"/
tar -C "$CARGO_TARGET_DIR" -czf "$CARGO_TARGET_DIR/$name.tar.gz" "$name"
(cd "$CARGO_TARGET_DIR" && sha256sum "$name.tar.gz" >"$name.tar.gz.sha256")
echo "$CARGO_TARGET_DIR/$name.tar.gz"
