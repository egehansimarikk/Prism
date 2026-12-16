#!/usr/bin/env bash
# Build prism-<version>-1.x86_64.rpm from a staged tree (needs rpmbuild).
#
#   scripts/build-rpm.sh <stage-dir> <version> <out-dir>
set -euo pipefail

[[ $# -eq 3 ]] || { echo "usage: $0 <stage-dir> <version> <out-dir>" >&2; exit 2; }
root=$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)
stage=$(cd "$1" && pwd) version=$2 out=$3
mkdir -p "$out"
out=$(cd "$out" && pwd)

mkdir -p "$out"
top=$(mktemp -d "$out/.prism-rpm.XXXXXX")
trap 'rm -rf "$top"' EXIT
mkdir -p "$top"/{BUILD,RPMS,SOURCES,SPECS,SRPMS}

# rpm versions may not contain '-'; a pre-release such as 1.0.0-rc.1 becomes 1.0.0~rc.1.
rpm_version=${version//-/\~}
sed -e "s|@VERSION@|$rpm_version|g" -e "s|@STAGE@|$stage|g" "$root/packaging/prism.spec.in" >"$top/SPECS/prism.spec"

rpmbuild -bb --target x86_64 --define "_topdir $top" --define "_build_id_links none" "$top/SPECS/prism.spec"
cp "$top"/RPMS/x86_64/prism-"$rpm_version"-1*.x86_64.rpm "$out/"
printf '==> %s\n' "$out"/prism-"$rpm_version"-1*.x86_64.rpm
