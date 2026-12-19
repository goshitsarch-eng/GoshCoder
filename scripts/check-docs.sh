#!/bin/sh
# Validate documentation, release metadata, and generated handbook freshness.
set -eu

root=$(CDPATH= cd -- "$(dirname -- "$0")/.." && pwd)
cd "$root"

if ! command -v goshdocs >/dev/null 2>&1; then
    echo "goshdocs is required: https://github.com/goshitsarch-eng/GoshDocs" >&2
    exit 2
fi
if command -v python3 >/dev/null 2>&1 && python3 --version >/dev/null 2>&1; then
    python_bin=python3
elif command -v python >/dev/null 2>&1 && python --version >/dev/null 2>&1; then
    python_bin=python
else
    echo "Python 3 is required to build the handbook" >&2
    exit 2
fi

version=$(sed -n 's/^version = "\([^"]*\)"/\1/p' Cargo.toml | head -n 1)
[ -n "$version" ] || {
    echo "could not read the package version from Cargo.toml" >&2
    exit 2
}

grep -q "\"current_version\": \"$version\"" docs/handbook/src/hb_lib.py || {
    echo "handbook current_version does not match Cargo.toml ($version)" >&2
    exit 1
}
grep -q "^## \[$version\]" CHANGELOG.md || {
    echo "CHANGELOG.md has no release heading for $version" >&2
    exit 1
}

goshdocs check
goshdocs evidence check
"$python_bin" scripts/check_doc_examples.py

handbook_tmp=$(mktemp)
trap 'rm -f "$handbook_tmp"' EXIT HUP INT TERM
cp docs/handbook/index.html "$handbook_tmp"
"$python_bin" docs/handbook/src/build.py >/dev/null
if ! cmp -s docs/handbook/index.html "$handbook_tmp"; then
    echo "docs/handbook/index.html is stale; run python3 docs/handbook/src/build.py" >&2
    exit 1
fi

echo "documentation checks passed for GoshCoder $version"