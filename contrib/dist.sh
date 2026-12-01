#!/bin/sh
# Build the release tarball. Run it inside a Debian trixie container, whose
# glibc sets the floor: the binaries need glibc 2.39 or newer, and the
# calendar Evolution Data Server's libecal-2.0.so.3, loaded at run time.
#
#   podman run --rm -v "$PWD:/src:Z" -w /src debian:trixie contrib/dist.sh
#
# The release workflow runs the same script in the same image. The tarball
# lands in target/dist/.
set -eu

"$(dirname "$0")"/debian-deps.sh
. "$HOME/.cargo/env"

# The host's own target/ holds build scripts linked against its glibc, which
# would not load here.
export CARGO_TARGET_DIR=target/dist
cargo build --release --locked --bins

# No version in the name, so releases/latest/download/<name> always works; the
# release's tag and `cosmicbar --version` say which one it is.
name=cosmicbar-x86_64-linux-gnu
stage=$CARGO_TARGET_DIR/package/cosmicbar
rm -rf "$stage"
mkdir -p "$stage"
cp "$CARGO_TARGET_DIR"/release/cosmicbar \
    "$CARGO_TARGET_DIR"/release/cosmicbar-calendar \
    "$CARGO_TARGET_DIR"/release/cosmicbar-mlq \
    contrib/cosmicbar.service contrib/niri.kdl LICENSE README.md "$stage"/
# The README's links into docs/ work offline; its screenshots don't need to.
mkdir "$stage"/docs
cp docs/configuration.md docs/extensions.md "$stage"/docs/
tar -C "$CARGO_TARGET_DIR/package" -czf "$CARGO_TARGET_DIR/$name.tar.gz" cosmicbar
(cd "$CARGO_TARGET_DIR" && sha256sum "$name.tar.gz" >"$name.tar.gz.sha256")
echo "$CARGO_TARGET_DIR/$name.tar.gz"
