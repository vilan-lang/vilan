#!/bin/sh
# Builds the JavaScript dev host's node addon (`crates/vilan-rt-gfx-node`) for
# Linux against an OLD glibc, inside a manylinux_2_28 container
# (gfx-dev-host.md §6, slice S5):
#
#   scripts/gfx-addon-manylinux.sh x86_64-unknown-linux-gnu target/gfx-node
#
# writes `target/gfx-node/<target>/release/libvilan_rt_gfx_node.so`.
#
# Why a container: the toolchain's own Linux binaries are musl builds that run
# anywhere, but an addon must match the C library of the `node` that loads it,
# which is glibc on nearly every desktop. A glibc build asks for the glibc it
# was LINKED against - built on a current distribution it needs GLIBC_2.39 and
# refuses to load on anything older. manylinux_2_28 links against glibc 2.28,
# node's own floor, so the addon loads wherever a released node does.
# `scripts/check-glibc-floor.sh` asserts the result.
#
# The container runs the CALLER's Rust toolchain: `$CARGO_HOME` and
# `$RUSTUP_HOME` are mounted at their own paths (rustup's toolchains run on
# glibc 2.17), and so are the repository and the target directory, so every
# path rustc sees is the one the host sees and the caller's `RUSTFLAGS` (the
# release's `--remap-path-prefix` pair) remap them the same way. It runs as
# the caller's user, so nothing it writes is root's.
#
# The images are pinned by DIGEST, never by tag: the tag moves with every
# manylinux rebuild, and the release must not link against whatever was pushed
# last. Looked up 2026-12-18 with `docker buildx imagetools inspect`:
#
#   quay.io/pypa/manylinux_2_28_x86_64:latest
#     sha256:a68affc83eb85ea2d53c3ae9a72166148da53633b0a0e78b09b4ada08d958f5e
#   quay.io/pypa/manylinux_2_28_aarch64:latest
#     sha256:daedec8eee37001857cff8e048a301ccb6b70ac8e3c7200b6c431a8748028e96
#
# Each image runs on its own architecture only: the release builds the x86_64
# addon on the x86_64 runner and the aarch64 one on the arm runner.
set -eu

TARGET="${1:?usage: scripts/gfx-addon-manylinux.sh <x86_64|aarch64>-unknown-linux-gnu <target-dir>}"
TARGET_DIR="${2:?usage: scripts/gfx-addon-manylinux.sh <target> <target-dir>}"

fail() { printf 'gfx-addon-manylinux: %s\n' "$1" >&2; exit 1; }

case "$TARGET" in
    x86_64-unknown-linux-gnu)
        IMAGE="quay.io/pypa/manylinux_2_28_x86_64@sha256:a68affc83eb85ea2d53c3ae9a72166148da53633b0a0e78b09b4ada08d958f5e"
        ;;
    aarch64-unknown-linux-gnu)
        IMAGE="quay.io/pypa/manylinux_2_28_aarch64@sha256:daedec8eee37001857cff8e048a301ccb6b70ac8e3c7200b6c431a8748028e96"
        ;;
    *) fail "no manylinux image for $TARGET (the two Linux glibc targets only)" ;;
esac

command -v docker > /dev/null 2>&1 || fail "docker is required"

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
CARGO_HOME="${CARGO_HOME:-$HOME/.cargo}"
RUSTUP_HOME="${RUSTUP_HOME:-$HOME/.rustup}"
[ -x "$CARGO_HOME/bin/cargo" ] || fail "no cargo at $CARGO_HOME/bin/cargo (set CARGO_HOME)"
[ -d "$RUSTUP_HOME/toolchains" ] || fail "no rustup toolchains under $RUSTUP_HOME (set RUSTUP_HOME)"

mkdir -p "$TARGET_DIR"
TARGET_DIR="$(cd "$TARGET_DIR" && pwd)"

# `RUSTFLAGS`, `RUSTUP_TOOLCHAIN` and `CARGO_BUILD_JOBS` pass through when the
# caller set them (`-e NAME` without a value copies the caller's, and leaves it
# unset when the caller has none).
docker run --rm \
    --user "$(id -u):$(id -g)" \
    -v "$ROOT:$ROOT" -w "$ROOT" \
    -v "$TARGET_DIR:$TARGET_DIR" \
    -v "$CARGO_HOME:$CARGO_HOME" -v "$RUSTUP_HOME:$RUSTUP_HOME" \
    -e CARGO_HOME="$CARGO_HOME" -e RUSTUP_HOME="$RUSTUP_HOME" -e HOME=/tmp \
    -e RUSTFLAGS -e RUSTUP_TOOLCHAIN -e CARGO_BUILD_JOBS \
    "$IMAGE" \
    sh -c 'export PATH="$CARGO_HOME/bin:$PATH" &&
        cargo build --release --locked --target "$1" \
            --manifest-path crates/vilan-rt-gfx-node/Cargo.toml --target-dir "$2"' \
    sh "$TARGET" "$TARGET_DIR"

LIBRARY="$TARGET_DIR/$TARGET/release/libvilan_rt_gfx_node.so"
[ -f "$LIBRARY" ] || fail "the build wrote no $LIBRARY"
printf 'built %s (glibc 2.28, manylinux_2_28)\n' "$LIBRARY"
