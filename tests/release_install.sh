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
if [ "${changed:-}" = yes ]; then
    mv "$HOME/.local/bin/goshcoder" "$HOME/before"
    echo 'another command' > "$HOME/.local/bin/goshcoder"
fi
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
base="$HOME/.local/share/goshcoder"
case $(uname -m) in
    aarch64|arm64) target=debian13-arm64 ;;
    x86_64) target=debian13-amd64 ;;
    *) exit 1 ;;
esac
old="$base/goshcoder-4.0.0-$target/goshcoder"
mkdir -p "$(dirname "$old")"
cat > "$old" <<'OLD'
#!/bin/sh
touch "$HOME/ran-old"
exit 1
OLD
chmod +x "$old"
for path in "$HOME/foreign" "$base/goshcoder-4.0.0-other/goshcoder" \
    "$base/goshcoder-new-$target/goshcoder" "$base/goshcoder-4.0.0/../nested-$target/goshcoder" \
    "$base/goshcoder-99.0.0-$target/goshcoder"; do
    mkdir -p "$(dirname "$path")"
    cp "$old" "$path"
    ln -s "$path" "$bin/goshcoder"
    if sh install.sh >"$tmp/log" 2>&1; then exit 1; fi
    grep -q 'Keeping existing' "$tmp/log"
    test "$(readlink "$bin/goshcoder")" = "$path"
    unlink "$bin/goshcoder"
done
ln -s "$old" "$bin/goshcoder"
if corrupt=yes sh install.sh >"$tmp/log" 2>&1; then exit 1; fi
grep -F 'SHA-256 mismatch' "$tmp/log"
test "$(readlink "$bin/goshcoder")" = "$old"
if changed=yes sh install.sh >"$tmp/log" 2>&1; then exit 1; fi
grep -q 'Keeping existing' "$tmp/log"
test "$(cat "$bin/goshcoder")" = 'another command'
mv "$HOME/before" "$bin/goshcoder"
sh < install.sh >"$tmp/log"
grep -F 'Upgraded from 4.0.0' "$tmp/log"
test -x "$old"
test "$(readlink "$bin/goshcoder")" = "$base/goshcoder-$version-$target/goshcoder"
sh install.sh
sh install.sh --dir "$HOME/custom bin"
mkdir -p "$HOME/preview bin" "$base/goshcoder-0.1.1-dev-$target"
preview="$base/goshcoder-0.1.1-dev-$target/goshcoder"
cp "$old" "$preview"
ln -s "$preview" "$HOME/preview bin/goshcoder"
sh install.sh --dir="$HOME/preview bin"
test -x "$preview"
test ! -e "$HOME/ran-old"
for dir in "$bin" "$HOME/custom bin" "$HOME/preview bin"; do
    test "$("$dir/goshcoder" version)" = "GoshCoder $version"
    test -f "$(dirname "$(readlink "$dir/goshcoder")")/data/catalog.json"
done
test -z "$(find "$HOME" \( -name '.install.*' -o -name '.goshcoder-link.*' \) -print)"
echo 'PASS release pins, checksum rejection, command preservation, install, upgrade and reinstall'
