#!/bin/sh
# Keep the entire install inside one compound command for curl | sh.
(
    set -eu
    umask 077
    fail() { printf 'GoshCoder: %s\n' "$*" >&2; exit 1; }

    version=4.1.0
    bin=${GOSHCODER_INSTALL_DIR:-"$HOME/.local/bin"}
    while [ "$#" -gt 0 ]; do
        case $1 in
            --dir) [ "$#" -ge 2 ] || fail '--dir needs a path'; bin=$2; shift ;;
            --dir=*) bin=${1#--dir=} ;;
            --no-modify-path) ;; # Shell startup files are always left alone.
            -h|--help) echo 'Install or upgrade GoshCoder: sh install.sh [--dir /absolute/bin/path]'; exit 0 ;;
            *) fail "Unsupported option $1. For source builds see INSTALL.md." ;;
        esac
        shift
    done
    case "$bin" in /*) ;; *) fail 'Use an absolute installation directory.' ;; esac
    case "$HOME" in /*) ;; *) fail 'HOME must be an absolute path.' ;; esac
    case "$(uname -s):$(uname -m)" in
        Linux:x86_64)
            target=debian13-amd64
            expected=dad43f993d165b34e2e486e8c5eee3e476e501df11c938e252c5c0ab37fbe88b ;;
        Linux:aarch64|Linux:arm64)
            target=debian13-arm64
            expected=75a134dc2d90d94ddeb8c252e58720e090d9d53e585f8fdf84aaba9856fceeb9 ;;
        Darwin:x86_64)
            target=macos-amd64
            expected=0f488af924fd1f07598f153829765d5f8773b24188007b21765df41f338944fd ;;
        Darwin:arm64)
            target=macos-arm64
            expected=e3324cde45f66ae26ce9516830796020287faad348a7d2103d95c90d1a21325c ;;
        *) fail 'Supported builds are Debian 13 and macOS on x86-64 or ARM64. On Windows x64 use install.ps1.' ;;
    esac

    name=goshcoder-$version-$target
    base="$HOME/.local/share/goshcoder"
    dest="$base/$name"
    link="$bin/goshcoder"
    previous=
    conflict() { fail "Keeping existing $link. Choose another bin directory with --dir."; }
    # Only replace a link to an earlier release for this user and platform.
    # Inspect the path without running an unknown executable.
    if [ -e "$link" ] || [ -L "$link" ]; then
        if [ ! -L "$link" ] || [ ! -f "$link" ] || [ ! -x "$link" ]; then conflict; fi
        previous=$(readlink "$link")
        old=${previous#"$base/goshcoder-"}
        old=${old%"-$target/goshcoder"}
        if [ "$previous" != "$base/goshcoder-$old-$target/goshcoder" ] ||
            [ -L "${previous%/goshcoder}" ] || [ -L "$previous" ]; then conflict; fi
        case "${old%-dev}" in *[!0-9.]*) conflict ;; esac
        awk -v old="${old%-dev}" -v new="$version" 'BEGIN {
            if (old !~ /^[0-9]+[.][0-9]+[.][0-9]+$/) exit 1
            split(old, a, "[.]")
            split(new, b, "[.]")
            for (i = 1; i <= 3; i++) {
                if (a[i]+0 > b[i]+0) exit 1
                if (a[i]+0 < b[i]+0) break
            }
        }' || conflict
    fi

    mkdir -p "$base" "$bin"
    tmp=$(mktemp -d "$base/.install.XXXXXXXX")
    swap=
    trap 'rm -rf "$tmp"; [ -z "$swap" ] || rm -rf "$swap"' EXIT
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
        if [ -L "$dest" ] || [ -L "$dest/goshcoder" ] || [ ! -f "$dest/goshcoder" ] ||
            [ ! -x "$dest/goshcoder" ] || ! cmp -s "$app" "$dest/goshcoder"; then
            fail "Existing installation differs at $dest. Move it aside before retrying."
        fi
    else
        mv "$tmp/$name" "$dest"
    fi
    if [ -z "$previous" ]; then
        ln -s "$dest/goshcoder" "$bin/" || conflict
    else
        # Stage the link next to the command so the final rename is atomic,
        # including when --dir is on another filesystem. Keep the old files.
        swap=$(mktemp -d "$bin/.goshcoder-link.XXXXXXXX")
        ln -s "$dest/goshcoder" "$swap/goshcoder"
        if [ ! -L "$link" ] || [ "$(readlink "$link")" != "$previous" ] ||
            [ ! -f "$link" ]; then conflict; fi
        if [ "$previous" != "$dest/goshcoder" ]; then
            mv -f "$swap/goshcoder" "$link"
            echo "Upgraded from $old. Previous version kept at $previous"
        fi
    fi
    echo "$result"
    echo "Installed at $link"
    if [ "$(command -v goshcoder || :)" != "$link" ]; then
        echo "Put $bin first on PATH or run $link directly."
    fi
)
