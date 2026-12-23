#!/usr/bin/env bash
# Install Prism from the portable tarball.
#
#   ./install.sh                    per-user install under ~/.local (system-wide /usr/local as root)
#   ./install.sh --prefix /opt/x    install under another prefix
#   DESTDIR=/pkgroot ./install.sh --prefix /usr    stage for a package; leaves caches alone
set -euo pipefail

here=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
prefix=
while [[ $# -gt 0 ]]; do
    case $1 in
        --prefix) prefix=${2:?--prefix needs a directory}; shift 2 ;;
        --prefix=*) prefix=${1#--prefix=}; shift ;;
        -h | --help) sed -n '2,7p' "${BASH_SOURCE[0]}" | sed 's/^# \?//'; exit 0 ;;
        *) echo "unknown option: $1" >&2; exit 2 ;;
    esac
done
if [[ -z $prefix ]]; then
    if [[ $EUID -eq 0 ]]; then prefix=/usr/local; else prefix=$HOME/.local; fi
fi
dest=${DESTDIR:-}
lib=$dest$prefix/lib/prism

[[ -x $here/prism && -f $here/libcef.so ]] || { echo "error: run this script from the unpacked Prism folder" >&2; exit 1; }

echo "Installing Prism to $dest$prefix"
rm -rf "$lib"
install -d "$lib" "$dest$prefix/bin"
for item in "$here"/*; do
    case $(basename "$item") in
        share | install.sh | uninstall.sh | LICENSE | README.md) ;;
        *) cp -a "$item" "$lib/" ;;
    esac
done
ln -sfn "$prefix/lib/prism/prism" "$dest$prefix/bin/prism"

install -d "$dest$prefix/share"
cp -a "$here/share/." "$dest$prefix/share/"

# Polkit reads actions from system folders only; elsewhere the file would do nothing.
case $prefix in
    /usr | /usr/local) ;;
    *) rm -f "$dest$prefix/share/polkit-1/actions/io.github.egehansimarikk.prism.policy" ;;
esac

# A launcher outside the default PATH needs an absolute Exec line.
entry=$dest$prefix/share/applications/prism.desktop
case $prefix in
    /usr | /usr/local) ;;
    *)
        sed -i -e "s|^Exec=.*|Exec=\"$prefix/bin/prism\" %u|" -e "s|^TryExec=.*|TryExec=$prefix/bin/prism|" "$entry"
        ;;
esac

if [[ -z $dest ]]; then
    if command -v update-desktop-database >/dev/null; then update-desktop-database -q "$prefix/share/applications" || true; fi
    if command -v gtk-update-icon-cache >/dev/null; then gtk-update-icon-cache -q -t -f "$prefix/share/icons/hicolor" || true; fi
    case :$PATH: in
        *":$prefix/bin:"*) ;;
        *) echo "Note: $prefix/bin is not on your PATH; launch Prism from your app menu or run $prefix/bin/prism" ;;
    esac
fi
echo "Done. Run 'prism' or find Prism in your application menu."
