#!/bin/sh
# On Debian 13 ARM64 or x86-64, pass the directory of downloaded release assets.
set -eu
assets=$(cd "${1:?provide a release directory}" && pwd)
export assets
cd "$(dirname "$0")/.."
version="$(cat VERSION)"
(cd "$assets" && sha256sum -c SHA256SUMS)
for target in debian13-amd64 debian13-arm64 macos-amd64 macos-arm64 windows-amd64; do
    case $target in
        windows-*) script=install.ps1; ext=zip ;;
        *) script=install.sh; ext=tar.gz ;;
    esac
    archive="$assets/goshcoder-$version-$target.$ext"
    digest=$(sha256sum < "$archive")
    grep -Fq "${digest%% *}" "$script"
done

tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
export HOME="$tmp/home with spaces" PATH="$tmp/bin:$PATH"
mkdir -p "$HOME" "$tmp/bin"
cat > "$tmp/bin/curl" <<'FETCH'
#!/bin/sh
set -eu
while [ "$#" -gt 0 ]; do
    case $1 in
        https://github.com/goshitsarch-eng/GoshCoder/releases/download/*) file=${1##*/} ;;
        -o) output=$2; shift ;;
    esac
    shift
done
cp "$assets/$file" "$output"
if [ "${corrupt:-}" = yes ]; then printf x >> "$output"; fi
FETCH
chmod +x "$tmp/bin/curl"
bin="$HOME/.local/bin"
if corrupt=yes sh install.sh >"$tmp/log" 2>&1; then exit 1; fi
grep -F 'SHA-256 mismatch' "$tmp/log"
test ! -L "$bin/goshcoder"
echo 'keep this' > "$bin/goshcoder"
if sh install.sh >"$tmp/log" 2>&1; then exit 1; fi
grep -F 'Keeping existing' "$tmp/log"
test "$(cat "$bin/goshcoder")" = 'keep this'
mv "$bin/goshcoder" "$bin/original"
sh < install.sh
sh install.sh
sh install.sh --dir "$HOME/custom bin"
for dir in "$bin" "$HOME/custom bin"; do
    test "$("$dir/goshcoder" version)" = "GoshCoder $version"
    test -f "$(dirname "$(readlink "$dir/goshcoder")")/data/catalog.json"
done
echo 'PASS release pins, checksum rejection, command preservation, install and reinstall'
