#!/usr/bin/env bash
# Build the portable tarball from a staged tree.
#
#   scripts/build-tarball.sh <stage-dir> <version> <out-dir>
#
# Result: <out-dir>/prism-<version>-linux-x86_64.tar.gz, which unpacks into a self-contained
# folder (prism + CEF runtime, share/, install.sh, uninstall.sh) that also runs in place.
set -euo pipefail

[[ $# -eq 3 ]] || { echo "usage: $0 <stage-dir> <version> <out-dir>" >&2; exit 2; }
root=$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)
stage=$1 version=$2 out=$3
name=prism-$version-linux-x86_64

mkdir -p "$out"
work=$(mktemp -d "$out/.prism-tar.XXXXXX")
trap 'rm -rf "$work"' EXIT
top=$work/$name
mkdir -p "$top" "$out"

cp -a "$stage"/usr/lib/prism/. "$top/"
cp -a "$stage/usr/share" "$top/share"
install -m 755 "$root/packaging/portable/install.sh" "$root/packaging/portable/uninstall.sh" "$top/"
install -m 644 "$root/LICENSE" "$root/README.md" "$top/"

tar -C "$work" --owner=0 --group=0 --numeric-owner --sort=name -cf - "$name" | gzip -9n >"$out/$name.tar.gz"
echo "==> $out/$name.tar.gz"
