#!/bin/sh
# Installs a prebuilt dx release binary.
#
#   curl -fsSL https://github.com/deathlesz/dioxide/releases/latest/download/install.sh | sh
#
# Environment:
#   DX_VERSION      release to install, such as 0.1.0 (default: latest)
#   DX_INSTALL_DIR  destination directory (default: ~/.local/bin)
#
# The archive is checked against the release's SHA256SUMS before anything is
# installed.

set -eu

repo="deathlesz/dioxide"
install_dir="${DX_INSTALL_DIR:-$HOME/.local/bin}"

say() {
    printf 'dx-install: %s\n' "$*" >&2
}

die() {
    say "error: $*"
    exit 1
}

need() {
    command -v "$1" >/dev/null 2>&1 || die "'$1' is required but was not found on PATH"
}

need curl
need tar
need sha256sum
need uname
need mktemp

[ "$(uname -s)" = Linux ] || die "dx supports Linux only"

case "$(uname -m)" in
    x86_64 | amd64) arch=x86_64 ;;
    aarch64 | arm64) arch=aarch64 ;;
    *) die "no prebuilt binary for $(uname -m); build from source instead" ;;
esac

target="$arch-unknown-linux-gnu"

if [ -n "${DX_VERSION:-}" ]; then
    version="${DX_VERSION#v}"
else
    # The latest-release page redirects to its tag, which avoids the rate-limited
    # API and any JSON parsing.
    latest=$(curl -fsSLI -o /dev/null -w '%{url_effective}' "https://github.com/$repo/releases/latest") ||
        die "could not resolve the latest release"

    version="${latest##*/tag/v}"

    case "$version" in
        "" | */*) die "could not resolve the latest release from $latest" ;;
    esac
fi

asset="dx-$version-$target.tar.gz"
base="https://github.com/$repo/releases/download/v$version"

tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT INT TERM

say "downloading dx $version for $target"

curl -fsSL --proto '=https' --tlsv1.2 -o "$tmp/$asset" "$base/$asset" ||
    die "could not download $base/$asset"

curl -fsSL --proto '=https' --tlsv1.2 -o "$tmp/SHA256SUMS" "$base/SHA256SUMS" ||
    die "could not download $base/SHA256SUMS"

(
    cd "$tmp"
    grep -F "  $asset" SHA256SUMS > expected || die "SHA256SUMS has no entry for $asset"
    sha256sum --check --status expected || die "checksum mismatch for $asset"
)

tar -xzf "$tmp/$asset" -C "$tmp"

mkdir -p "$install_dir"
install -m 755 "$tmp/dx-$version-$target/dx" "$install_dir/dx"

say "installed $("$install_dir/dx" --version) to $install_dir/dx"

case ":$PATH:" in
    *":$install_dir:"*) ;;
    *) say "note: $install_dir is not on PATH; add it to your shell profile" ;;
esac

command -v bwrap >/dev/null 2>&1 ||
    say "note: plan mode needs Bubblewrap ('bwrap'); install your distribution's bubblewrap package"
