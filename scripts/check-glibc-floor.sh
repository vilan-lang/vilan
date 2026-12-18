#!/bin/sh
# Asserts a Linux build of the dev host's node addon loads on glibc 2.28
# (gfx-dev-host.md §6, slice S5):
#
#   scripts/check-glibc-floor.sh target/gfx-node/x86_64-unknown-linux-gnu/release/libvilan_rt_gfx_node.so
#
# Two checks, each of which a build on a current distribution fails:
#
# 1. The highest `GLIBC_x.y` symbol version the library references is at most
#    the floor (2.28, node's own; a second argument names another). A library
#    that asks for a newer one is refused by the dynamic loader of every older
#    glibc, with a message naming the symbol version and nothing about vilan.
# 2. It needs no shared library beyond the C runtime's own: libc, libm,
#    libgcc_s, libdl, libpthread and the dynamic loader. Anything else is a
#    package a user would have to install before `vilan run --watch` works.
#
# `release.yml` runs it on each Linux leg's addon before packaging; the
# failure names the versions and the symbols that need them.
set -eu

LIBRARY="${1:?usage: scripts/check-glibc-floor.sh <library.so> [floor, default 2.28]}"
FLOOR="${2:-2.28}"

fail() { printf 'check-glibc-floor: %s\n' "$1" >&2; exit 1; }

[ -f "$LIBRARY" ] || fail "no such file: $LIBRARY"
command -v readelf > /dev/null 2>&1 || fail "readelf is required (binutils)"

# Is version $1 above $2? Both `major.minor[.patch]`, compared numerically.
above() {
    awk -v left="$1" -v right="$2" 'BEGIN {
        split(left, a, "."); split(right, b, ".")
        for (i = 1; i <= 3; i++) {
            if (a[i] + 0 > b[i] + 0) exit 0
            if (a[i] + 0 < b[i] + 0) exit 1
        }
        exit 1
    }'
}

# Every `GLIBC_x.y[.z]` the library's version-NEEDS section names (not its
# definitions section: a library that defines versions of its own, as glibc's
# do, names them there, and they are nothing it asks of the system).
versions="$(readelf --version-info --wide "$LIBRARY" |
    awk '/^Version needs section/ { inside = 1; next } /^Version .* section/ { inside = 0 } inside' |
    grep -o 'GLIBC_[0-9][0-9.]*' | sed 's/^GLIBC_//' | sort -u)"
[ -n "$versions" ] || fail "$LIBRARY references no GLIBC symbol version: is it a glibc build at all?"

highest=""
for version in $versions; do
    if [ -z "$highest" ] || above "$version" "$highest"; then
        highest="$version"
    fi
done

problems=""
if above "$highest" "$FLOOR"; then
    over=""
    for version in $versions; do
        above "$version" "$FLOOR" && over="$over GLIBC_$version"
    done
    # The symbols that ask for them, so the failure says what to look for:
    # `name@GLIBC_x.y` is a symbol it needs (`@@` would be one it defines).
    symbols="$(readelf --dyn-syms --wide "$LIBRARY" |
        awk -v floor="$FLOOR" '{
            for (i = 1; i <= NF; i++) if ($i ~ /[^@]@GLIBC_[0-9]/) {
                name = $i; sub(/ \(.*/, "", name)
                version = name; sub(/.*@GLIBC_/, "", version)
                split(version, a, "."); split(floor, b, ".")
                if (a[1] + 0 > b[1] + 0 || (a[1] + 0 == b[1] + 0 && a[2] + 0 > b[2] + 0)) print name
            }
        }' | sort -u | tr '\n' ' ')"
    problems="$problems
  it needs GLIBC_$highest, above the floor $FLOOR (versions above it:$over; symbols: $symbols)"
fi

needed="$(readelf --dynamic --wide "$LIBRARY" | sed -n 's/.*(NEEDED).*\[\(.*\)\]/\1/p')"
for library in $needed; do
    case "$library" in
        libc.so.6 | libm.so.6 | libgcc_s.so.1 | libdl.so.2 | libpthread.so.0 | \
            ld-linux-x86-64.so.2 | ld-linux-aarch64.so.1) ;;
        *) problems="$problems
  it needs $library, which is not part of the C runtime" ;;
    esac
done

[ -z "$problems" ] || fail "$LIBRARY does not load on glibc $FLOOR:$problems"
printf 'check-glibc-floor: %s needs GLIBC_%s at most (floor %s) and links only %s\n' \
    "$LIBRARY" "$highest" "$FLOOR" "$(printf '%s' "$needed" | tr '\n' ' ' | sed 's/ $//')"
