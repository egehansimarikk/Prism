#!/usr/bin/env bash
# Remove a Prism installed by install.sh. Profiles and settings in your home folder are kept.
#
#   ./uninstall.sh [--prefix DIR]
set -euo pipefail

prefix=
while [[ $# -gt 0 ]]; do
    case $1 in
        --prefix) prefix=${2:?--prefix needs a directory}; shift 2 ;;
        --prefix=*) prefix=${1#--prefix=}; shift ;;
        -h | --help) sed -n '2,5p' "${BASH_SOURCE[0]}" | sed 's/^# \?//'; exit 0 ;;
        *) echo "unknown option: $1" >&2; exit 2 ;;
    esac
done
if [[ -z $prefix ]]; then
    if [[ $EUID -eq 0 ]]; then prefix=/usr/local; else prefix=$HOME/.local; fi
fi

echo "Removing Prism from $prefix"
rm -rf "$prefix/lib/prism"
rm -f "$prefix/bin/prism" "$prefix/share/applications/prism.desktop" "$prefix/share/icons/hicolor/scalable/apps/prism.svg"
rm -f "$prefix/share/polkit-1/actions/io.github.egehansimarikk.prism.policy"
for size in 32 48 64 128 256 512; do
    rm -f "$prefix/share/icons/hicolor/${size}x${size}/apps/prism.png"
done
if command -v update-desktop-database >/dev/null; then update-desktop-database -q "$prefix/share/applications" || true; fi
if command -v gtk-update-icon-cache >/dev/null; then gtk-update-icon-cache -q -t -f "$prefix/share/icons/hicolor" || true; fi
echo "Done."
