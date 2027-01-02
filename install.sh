#!/bin/sh
# Keep the entire install inside one compound command for curl | sh.
(
    set -eu
    umask 077
    fail() { printf 'GoshCoder: %s\n' "$*" >&2; exit 1; }

    version=0.1.1-dev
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
            expected=3ec02098ca83b2fbd942f2c69687d62a596b9c0dc739c4f59866e29d1eded9ac ;;
        Linux:aarch64|Linux:arm64)
            target=debian13-arm64
            expected=7f65f38f77bf106c18d5f9a60789d7140f45936f4d901e971ff894e84d71e45a ;;
        Darwin:x86_64)
            target=macos-amd64
            expected=06868fcc862344d1c8cd7a2ec081212aebc88db6f3db192da3f8be3ccefabce6 ;;
        Darwin:arm64)
            target=macos-arm64
            expected=0b23d7f67c60e4175e33c1e07157e2d83b231987b4966c1cc2d2a0b502ce9787 ;;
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
