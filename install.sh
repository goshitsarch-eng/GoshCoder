#!/bin/sh
# Keep the entire install inside one compound command for curl | sh.
(
    set -eu
    umask 077
    fail() { printf 'GoshCoder: %s\n' "$*" >&2; exit 1; }

    version=4.0.0
    bin=${GOSHCODER_INSTALL_DIR:-"$HOME/.local/bin"}
    while [ "$#" -gt 0 ]; do
        case $1 in
            --dir) [ "$#" -ge 2 ] || fail '--dir needs a path'; bin=$2; shift ;;
            --dir=*) bin=${1#--dir=} ;;
            --no-modify-path) ;; # Shell startup files are always left alone.
            -h|--help) echo 'Usage: sh install.sh [--dir /absolute/bin/path]'; exit 0 ;;
            *) fail "Unsupported option $1. For source builds see INSTALL.md." ;;
        esac
        shift
    done
    case "$bin" in /*) ;; *) fail 'Use an absolute installation directory.' ;; esac
    case "$(uname -s):$(uname -m)" in
        Linux:x86_64)
            target=debian13-amd64
            expected=0dd28d486fd42938b0e3dd4925529462f90a082b84bc8dd4021c5db5c651dc3e ;;
        Linux:aarch64|Linux:arm64)
            target=debian13-arm64
            expected=ac4224b5c67cc3be97a287974fa8681dc152d40577ab2fbfc4e01e00685e9090 ;;
        Darwin:x86_64)
            target=macos-amd64
            expected=5a361a410705879329873570c02d20aa5ec3591caed6a7d5e99409f924359b56 ;;
        Darwin:arm64)
            target=macos-arm64
            expected=74feb612d6035050a4f84d437afeb49e40cc14b491f9c907e31510ac45735af2 ;;
        *) fail 'Supported builds are Debian 13 and macOS on x86-64 or ARM64. On Windows x64 use install.ps1.' ;;
    esac

    name=goshcoder-$version-$target
    base="$HOME/.local/share/goshcoder"
    dest="$base/$name"
    link="$bin/goshcoder"
    if [ -e "$link" ] || [ -L "$link" ]; then
        [ -L "$link" ] && [ "$(readlink "$link")" = "$dest/goshcoder" ] ||
            fail "Keeping existing $link. Choose another bin directory with --dir."
    fi

    mkdir -p "$base" "$bin"
    tmp=$(mktemp -d "$base/.install.XXXXXXXX")
    trap 'rm -rf "$tmp"' EXIT
    trap 'exit 1' HUP INT TERM
    url=https://github.com/goshitsarch-eng/GoshCoder/releases/download/v$version/$name.tar.gz
    echo "Downloading $name"
    curl -q -fsSL --retry 2 --proto '=https' "$url" -o "$tmp/package.tar.gz"
    if command -v sha256sum >/dev/null 2>&1; then
        digest=$(sha256sum < "$tmp/package.tar.gz")
    else
        digest=$(shasum -a 256 < "$tmp/package.tar.gz")
    fi
    [ "${digest%% *}" = "$expected" ] || fail 'Archive SHA-256 mismatch.'
    tar -xzf "$tmp/package.tar.gz" -C "$tmp"
    app="$tmp/$name/goshcoder"
    result=$("$app" version) || fail "Cannot run $target on this system."
    [ "$result" = "GoshCoder $version" ] || fail "Unexpected version: $result"
    if [ -e "$dest" ] || [ -L "$dest" ]; then
        [ ! -L "$dest" ] && [ ! -L "$dest/goshcoder" ] && cmp -s "$app" "$dest/goshcoder" ||
            fail "Existing installation differs at $dest. Move it aside before retrying."
    else
        mv "$tmp/$name" "$dest"
    fi
    if [ ! -L "$link" ]; then
        ln -s "$dest/goshcoder" "$link"
    fi
    "$link" version
    echo "Installed at $link"
    if [ "$(command -v goshcoder || :)" != "$link" ]; then
        echo "Put $bin first on PATH or run $link directly."
    fi
)
