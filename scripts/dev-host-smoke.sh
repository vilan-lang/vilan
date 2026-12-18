#!/bin/sh
# Runs a GPU `std::ui` app on the JavaScript dev host with ONLY a toolchain
# directory's own `vilan` and the addon beside it (gfx-dev-host.md S5):
#
#   scripts/dev-host-smoke.sh <directory a release archive was unpacked into>
#
# The release runs it on each leg that can run its own target, on the archive
# it has just packaged, before uploading it. It proves the shipped PAIR loads
# on that system: `vilan` finds the addon beside itself by its versioned name,
# node opens it (the N-API lookup; on Linux, the glibc floor), and the
# loader's version check agrees. Nothing from a checkout's build reaches it:
# `VILAN_GFX_NODE_ADDON` is unset and the directory's `vilan` is run by path.
#
# The program is `vilan/examples/ui-counter` in its windowless check mode
# (`--check`, with the test font): no display and no GPU adapter, so it runs on
# a bare CI runner. What it prints is held to the listing the native build is
# held to (`crates/vilan-cli/tests/ui/counter-check.txt`), which `ui_node.rs`
# already holds the dev host to on Linux.
#
# Needs `node` (18 or later) on PATH.
set -eu

DIRECTORY="${1:?usage: scripts/dev-host-smoke.sh <unpacked toolchain directory>}"

fail() { printf 'dev-host-smoke: %s\n' "$1" >&2; exit 1; }

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
[ -d "$DIRECTORY" ] || fail "no such directory: $DIRECTORY"
DIRECTORY="$(cd "$DIRECTORY" && pwd)"

if [ -x "$DIRECTORY/vilan.exe" ]; then
    VILAN="$DIRECTORY/vilan.exe"
elif [ -x "$DIRECTORY/vilan" ]; then
    VILAN="$DIRECTORY/vilan"
else
    fail "$DIRECTORY holds no vilan"
fi
command -v node > /dev/null 2>&1 || fail "node is required on PATH"

addons="$(cd "$DIRECTORY" && ls libvilan_rt_gfx_node-*.so libvilan_rt_gfx_node-*.dylib \
    vilan_rt_gfx_node-*.dll 2> /dev/null || true)"
[ -n "$addons" ] || fail "$DIRECTORY holds no dev host addon by its versioned name"
[ -f "$DIRECTORY/THIRD-PARTY-NOTICES-gfx-node.txt" ] ||
    fail "$DIRECTORY holds the addon without its notices (THIRD-PARTY-NOTICES-gfx-node.txt)"

work="$(mktemp -d)"
trap 'rm -rf "$work"' EXIT
mkdir "$work/counter"
cp "$ROOT/vilan/examples/ui-counter/main.vl" "$work/counter/main.vl"
printf '[package]\nname = "counter"\nroot = "."\n' > "$work/counter/vilan.toml"

font="$ROOT/crates/vilan-rt-gfx/tests/fonts/NotoMono-Regular.ttf"
# A native Windows `vilan.exe` reads a Windows path: git-bash's `/d/a/...`
# spelling is converted only for arguments it recognises as paths.
if command -v cygpath > /dev/null 2>&1; then
    font="$(cygpath -m "$font")"
fi

status=0
(
    cd "$work/counter"
    env -u VILAN_GFX_NODE_ADDON -u DISPLAY -u WAYLAND_DISPLAY -u WAYLAND_SOCKET \
        "$VILAN" run --backend js main.vl --check --font "$font" < /dev/null
) > "$work/stdout" 2> "$work/stderr" || status=$?

if [ "$status" -ne 0 ]; then
    cat "$work/stderr" >&2
    fail "the counter's check mode on the dev host ended with $status (above)"
fi

tr -d '\r' < "$work/stdout" > "$work/listed"
tr -d '\r' < "$ROOT/crates/vilan-cli/tests/ui/counter-check.txt" > "$work/recorded"
if ! cmp -s "$work/recorded" "$work/listed"; then
    diff -u "$work/recorded" "$work/listed" >&2 || true
    fail "the counter's check mode on the dev host printed something other than the recorded listing (above)"
fi

printf 'dev-host-smoke: %s ran ui-counter --check on the dev host through %s: %s lines, the recorded listing\n' \
    "$("$VILAN" --version)" "$addons" "$(wc -l < "$work/listed" | tr -d ' ')"
