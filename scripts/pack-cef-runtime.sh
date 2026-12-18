#!/usr/bin/env bash
# Pack a CEF build as the optional runtime that Prism's settings page can download.
#
#   scripts/pack-cef-runtime.sh <cef-dir> <output-dir> <base-url>
#
#   <cef-dir>     a CEF distribution with libcef.so, e.g. <build>/cef-path/158.0.6/cef_linux_x86_64
#                 (the result of scripts/build-cef-proprietary.sh)
#   <output-dir>  receives cef-<version>-linux-x64.tar.zst and manifest.json
#   <base-url>    where both files will be served from, over https and from the host that serves
#                 the manifest (Prism refuses a runtime from any other host), e.g.
#                 https://koon-os.duckdns.org/prism/cef
#
# The archive is flat (libcef.so, *.pak, icudtl.dat, locales/ ... at its top) and holds only plain
# files. src/cef_engine/runtime.rs unpacks it next to a copy of Prism, so it must be the same CEF
# release as the one named by CEF_VERSION in build.rs.
set -euo pipefail

if [[ $# -ne 3 ]]; then
    echo "usage: $0 <cef-dir> <output-dir> <base-url>" >&2
    exit 2
fi
root=$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)
cef=$1
out=$2
base=${3%/}

[[ $base == https://* ]] || { echo "error: the base URL has to be https" >&2; exit 1; }
for tool in zstd tar sha256sum strip; do
    command -v "$tool" >/dev/null || { echo "error: $tool is not installed" >&2; exit 1; }
done
version=$(sed -n 's/^const CEF_VERSION: &str = "\(.*\)";/\1/p' "$root/build.rs")
[[ -n $version ]] || { echo "error: cannot read CEF_VERSION from build.rs" >&2; exit 1; }
for required in libcef.so icudtl.dat resources.pak v8_context_snapshot.bin; do
    [[ -f $cef/$required ]] || { echo "error: $cef/$required is missing" >&2; exit 1; }
done
[[ -d $cef/locales ]] || { echo "error: $cef/locales is missing" >&2; exit 1; }

# The full version is what the manifest says; it is in archive.json's name, or CEF_FULL_VERSION.
full=${CEF_FULL_VERSION:-}
if [[ -z $full && -f $cef/archive.json ]]; then
    full=$(sed -n 's/.*"name": "cef_binary_\(.*\)_linux64_.*/\1/p' "$cef/archive.json")
fi
[[ $full == "$version"+* ]] || {
    echo "error: cannot tell the full CEF version (expected $version+g<commit>+chromium-<version>)." >&2
    echo "       Set CEF_FULL_VERSION to it." >&2
    exit 1
}

mkdir -p "$out"
stage=$(mktemp -d)
trap 'rm -rf "$stage"' EXIT
chmod 755 "$stage"
shopt -s nullglob
for f in "$cef"/*.so "$cef"/*.so.* "$cef"/*.pak "$cef"/*.bin "$cef"/*.dat "$cef"/*.json; do
    [[ $(basename "$f") == archive.json ]] || install -m 644 "$f" "$stage/"
done
for so in "$stage"/*.so "$stage"/*.so.*; do
    chmod 755 "$so"
    strip --strip-unneeded "$so"
done
shopt -u nullglob
install -d "$stage/locales"
install -m 644 "$cef"/locales/* "$stage/locales/"

name=cef-$version-linux-x64.tar.zst
tar --sort=name --owner=0 --group=0 --numeric-owner -C "$stage" -cf - . | zstd -19 -T0 -q -f -o "$out/$name"

sum=$(sha256sum "$out/$name" | cut -d' ' -f1)
size=$(stat -c %s "$out/$name")
printf '{\n  "cef_version": "%s",\n  "url": "%s/%s",\n  "sha256": "%s",\n  "size_bytes": %s\n}\n' \
    "$full" "$base" "$name" "$sum" "$size" >"$out/manifest.json"

echo "==> $out/$name ($((size >> 20)) MB)"
echo "==> $out/manifest.json"
cat "$out/manifest.json"
