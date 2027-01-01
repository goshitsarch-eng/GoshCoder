#!/bin/sh
# Foundation needs a host-specific package lock, even without dependencies.
# Build from the checkout when possible, otherwise stage an exact private copy.
set -eu
case $(uname -sm) in
    'Linux x86_64'|'Linux aarch64') platform=linux ;;
    'Darwin arm64'|'Darwin x86_64') platform=macos ;;
    *) echo 'Unsupported native target' >&2; exit 1 ;;
esac
if grep -qx "target $platform" foundation.lock; then
    exec "$@"
fi
dir=$(mktemp -d)
trap 'rm -rf "$dir"' EXIT
cp -R foundation.package src unit native.c "$dir/"
sed "s/^target linux$/target $platform/" foundation.lock > "$dir/foundation.lock"
(cd "$dir" && "$@")
