#!/bin/sh
# Build in a private copy so the checked-in macOS lock stays untouched.
set -eu
test "$(uname -sm)" = "Linux aarch64"
test -x /usr/bin/bwrap
test "$(id -u)" != 0
umask 077
dir=$(mktemp -d)
trap 'rm -rf "$dir"' EXIT
cp -R Makefile foundation.package foundation.lock src unit native.c tests "$dir/"
cd "$dir"
sed -i 's/^target macos$/target linux/' foundation.lock
make test
python3 tests/install.py
make reproduce
sha256sum goshcoder
