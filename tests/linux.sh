#!/bin/sh
# Build in a private copy so no build products are reused.
set -eu
case $(uname -sm) in
    'Linux x86_64'|'Linux aarch64') ;;
    *) echo 'A native Linux x86-64 or ARM64 host is required' >&2; exit 1 ;;
esac
test -x /usr/bin/bwrap
test "$(id -u)" != 0
umask 077
dir=$(mktemp -d)
trap 'rm -rf "$dir"' EXIT
cp -R VERSION Makefile foundation.package foundation.lock src unit native.c tests tools \
    LICENSE NOTICE FOUNDATION-LICENSE INSTALL.md SECURITY-REVIEW.md CONFIGURATION.md PROVIDERS.md \
    README.md ARCHITECTURE.md CONTRIBUTING.md CHANGELOG.md SECURITY.md VERIFICATION.md docs data "$dir/"
cd "$dir"
make test
python3 tests/package.py
make reproduce
sha256sum goshcoder
