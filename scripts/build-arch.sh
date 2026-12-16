#!/usr/bin/env bash
# Build prism-<version>-1-x86_64.pkg.tar.zst with makepkg from the portable tarball.
# Intended for an Arch container (archlinux:latest); run as root or as a normal user.
#
#   scripts/build-arch.sh <tarball> <version> <out-dir>
#
# Also writes <out-dir>/PKGBUILD pointing at the GitHub release asset, ready for `makepkg -si`.
set -euo pipefail

[[ $# -eq 3 ]] || { echo "usage: $0 <tarball> <version> <out-dir>" >&2; exit 2; }
root=$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)
tarball=$(realpath "$1") version=$2
mkdir -p "$3"
out=$(realpath "$3")

# makepkg refuses to run as root: install tooling, then re-run as an unprivileged user.
if [[ $EUID -eq 0 ]]; then
    pacman -Syu --noconfirm --needed base-devel sudo >/dev/null
    id builder >/dev/null 2>&1 || useradd -m builder
    chown -R builder: "$out"
    exec sudo -u builder -H env "PATH=$PATH" bash "$0" "$tarball" "$version" "$out"
fi

pkgver=${version//-/_}   # pacman versions may not contain '-'
sha=$(sha256sum "$tarball" | cut -d' ' -f1)
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT

sed -e "s|@VERSION@|$version|" -e "s|@PKGVER@|$pkgver|" -e "s|@SHA256@|$sha|" "$root/packaging/PKGBUILD.in" >"$work/PKGBUILD"
cp "$root/packaging/prism.install" "$work/"
cp "$work/PKGBUILD" "$out/PKGBUILD"
# The asset is already next to the PKGBUILD, so makepkg uses it instead of downloading.
cp "$tarball" "$work/prism-${version}-linux-x86_64.tar.gz"

(cd "$work" && makepkg --noconfirm --nodeps --cleanbuild PKGDEST="$out")
printf '==> %s\n' "$out"/prism-*.pkg.tar.zst
