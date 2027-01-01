#!/bin/sh
# Compare independent source trees, including Mach-O signatures.
set -eu
export FOUNDATION_NO_NATIVE_CACHE=1
d=$(mktemp -d)
trap 'rm -rf "$d"' EXIT
for name in a b; do
    mkdir "$d/$name"
    cp -R foundation.lock foundation.package src unit native.c "$d/$name"
    (cd "$d/$name" && foundationc build . --backend c --native native.c -o goshcoder)
done
cmp "$d/a/goshcoder" "$d/b/goshcoder"
shasum -a 256 "$d/a/goshcoder"
