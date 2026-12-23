#!/usr/bin/env bash
# Build prism_<version>_amd64.deb from a staged tree.
#
#   scripts/build-deb.sh <stage-dir> <version> <out-dir>
set -euo pipefail

[[ $# -eq 3 ]] || { echo "usage: $0 <stage-dir> <version> <out-dir>" >&2; exit 2; }
stage=$1 version=$2 out=$3

mkdir -p "$out"
work=$(mktemp -d "$out/.prism-deb.XXXXXX")
trap 'rm -rf "$work"' EXIT
pkg=$work/pkg
mkdir -p "$out"
cp -a "$stage" "$pkg"

# Debian keeps the licence as the package's copyright file.
install -d "$pkg/usr/share/doc/prism"
mv "$pkg/usr/share/licenses/prism/LICENSE" "$pkg/usr/share/doc/prism/copyright"
rm -rf "$pkg/usr/share/licenses"

# The /t64 names are Ubuntu 24.04 / Debian 13; the plain names cover everything older.
depends=(
    libx11-6 libxcb1 libxcomposite1 libxdamage1 libxext6 libxfixes3 libxrandr2
    libgbm1 libdrm2 libnss3 libnspr4
    libnss3-tools
    "libasound2t64 | libasound2"
    libwayland-client0
    xdg-desktop-portal
    "libglib2.0-0t64 | libglib2.0-0"
    "libatk1.0-0t64 | libatk1.0-0"
    "libatk-bridge2.0-0t64 | libatk-bridge2.0-0"
    "libatspi2.0-0t64 | libatspi2.0-0"
    "libcups2t64 | libcups2"
    libdbus-1-3 libexpat1 libxkbcommon0 libcairo2 libpango-1.0-0 libudev1 libfontconfig1
)
joined=$(printf '%s, ' "${depends[@]}")
size_kb=$(du -sk "$pkg" | cut -f1)

install -d "$pkg/DEBIAN"
cat >"$pkg/DEBIAN/control" <<CONTROL
Package: prism
Version: $version
Section: web
Priority: optional
Architecture: amd64
Installed-Size: $size_kb
Maintainer: Prism contributors <noreply@github.com>
Depends: ${joined%, }
Recommends: xdg-desktop-portal-gtk | xdg-desktop-portal-kde | xdg-desktop-portal-gnome, polkitd | policykit-1
Homepage: https://github.com/egehansimarikk/prism
Description: Material You web browser for Linux
 Prism is a fast, private web browser with a Slint interface over an
 offscreen-rendered Chromium (CEF). It has per-profile data with custom
 avatars, a one-click importer for Firefox, Chrome and Brave, encrypted
 backups, Chrome Web Store extension support, a built-in ad, tracker and
 cookie-banner shield, and MPRIS media controls.
 .
 The Chromium runtime is bundled in /usr/lib/prism.
CONTROL

# Normalise modes: directories 755, regular files 644 unless already executable.
find "$pkg" -type d -exec chmod 755 {} +
find "$pkg" -type f ! -perm -u+x -exec chmod 644 {} +

file=$out/prism_${version}_amd64.deb
TMPDIR=$work dpkg-deb --root-owner-group -Zxz -z6 --build "$pkg" "$file"
echo "==> $file"
