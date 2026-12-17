#!/usr/bin/env bash
# Build the CEF that Prism pins, with H.264 and AAC, and pack it as a minimal distribution.
#
#   scripts/build-cef-proprietary.sh            # build (hours; rerun to resume)
#   scripts/build-cef-proprietary.sh --check    # only the checks, changes nothing
#
# Everything (sources, toolchains, caches, temporary files, output) stays under the build folder.
# Nothing needs root except turning swap on, which the script only asks for.
#
# Results:
#   <build>/dist/cef_binary_*_linux64_minimal.tar.bz2
#   <build>/cef-path/            unpacked the way cef-dll-sys expects it; use as CEF_PATH
#
# Environment:
#   CEF_BUILD_DIR   build folder             (default: $XDG_CACHE_HOME or ~/.cache, then /cef-build;
#                                             set it to use a larger drive; it must exist)
#   JOBS            compile jobs and cores   (default: 8)
#   MIN_FREE_GB     disk space required      (default: 150, counting an existing checkout)
#   MIN_SWAP_GB     disk swap required       (default: 30; zram does not count)
set -euo pipefail

# A Turkish locale changes how tools upper- and lower-case "i"; build in a neutral one.
export LC_ALL=C.UTF-8

# The commit behind `cef = "=158.0.0"` (158.0.0+158.0.6). Branch 8127 has moved on since, so the
# branch alone would build a different CEF. Change these together with Cargo.toml and build.rs.
CEF_VERSION=158.0.6
CEF_BRANCH=8127
CEF_COMMIT=23f1736e2d5e65155607a588e09ab3efd254dd38
CHROMIUM_VERSION=158.0.8127.89
FULL_VERSION="$CEF_VERSION+g${CEF_COMMIT:0:7}+chromium-$CHROMIUM_VERSION"
AUTOMATE_SHA256=94d3ddd1e0d35482132f45dc101a593c9371b6eb2d8ff4af6cfe2734d2e48c6a

WORK=${CEF_BUILD_DIR:-${XDG_CACHE_HOME:-$HOME/.cache}/cef-build}
JOBS=${JOBS:-8}
MIN_FREE_GB=${MIN_FREE_GB:-150}
MIN_SWAP_GB=${MIN_SWAP_GB:-30}

die() { echo "error: $*" >&2; exit 1; }
step() { echo; echo "==> [$(date '+%F %T')] $*"; }

check_only=0
case ${1:-} in
    "") ;;
    --check) check_only=1 ;;
    *) die "usage: $0 [--check]" ;;
esac

root=$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)
pinned=$(sed -n 's/^const CEF_VERSION: &str = "\(.*\)";/\1/p' "$root/build.rs")
[[ $pinned == "$CEF_VERSION" ]] ||
    die "build.rs pins CEF $pinned, this script builds $CEF_VERSION; update the values at its top"

# --- checks ----------------------------------------------------------------------------------
[[ $EUID -ne 0 ]] || die "run as your own user, not root"
[[ $(uname -m) == x86_64 ]] || die "this script builds for x86_64 only"
[[ $JOBS =~ ^[1-9][0-9]*$ ]] || die "JOBS must be a positive number"

# A folder you name must exist: with its drive not mounted it does not, and nothing gets written
# elsewhere. The default one is made by the build; until then, check the folder above it.
probe=$WORK
if [[ -z ${CEF_BUILD_DIR:-} ]]; then
    while [[ ! -e $probe ]]; do probe=$(dirname "$probe"); done
fi
[[ -d $probe && -w $probe ]] || die "$probe is not a writable folder (is the drive mounted?)"
WORK=$(realpath -m "$WORK")
[[ $WORK != *[[:space:]]* ]] || die "Chromium cannot build in a path with spaces: $WORK"
mount=$(findmnt -no TARGET -T "$probe")
fstype=$(findmnt -no FSTYPE -T "$probe")
[[ $fstype != tmpfs ]] || die "$WORK is on a tmpfs (is the drive mounted?)"
[[ ,$(findmnt -no OPTIONS -T "$probe"), != *,noexec,* ]] || die "$mount is mounted noexec"

missing=()
for tool in git python3 curl tar bzip2 xz file lsof pkg-config m4 taskset lscpu sha1sum sha256sum; do
    command -v "$tool" >/dev/null || missing+=("$tool")
done
if ! command -v bison >/dev/null; then
    command -v apt-get >/dev/null && command -v dpkg-deb >/dev/null || missing+=(bison)
fi
[[ ${#missing[@]} -eq 0 ]] || die "missing tools: ${missing[*]}"

# A resumed build has already used part of the space it needs.
free_gb=$(df --output=avail -BG "$probe" | tail -n 1 | tr -dc '0-9')
used_gb=0
[[ -d $WORK/chromium ]] && used_gb=$(du -s -BG "$WORK/chromium" | cut -f1 | tr -dc '0-9')
((free_gb + used_gb >= MIN_FREE_GB)) ||
    die "$mount has ${free_gb} GB free and the checkout uses ${used_gb} GB; ${MIN_FREE_GB} GB are needed (CEF_BUILD_DIR picks another drive)"

swap_gb=$(awk 'NR > 1 && $1 !~ /zram/ { kib += $3 } END { printf "%d", (kib + 1023) / 1048576 }' /proc/swaps)
if ((swap_gb < MIN_SWAP_GB)); then
    hint="add a disk swapfile"
    [[ -f $WORK/swapfile ]] && hint="run: sudo swapon $WORK/swapfile"
    die "only ${swap_gb} GB of disk swap is active, ${MIN_SWAP_GB} GB are needed; $hint"
fi

# One logical CPU from each of $JOBS physical cores, which also bounds steps that size
# themselves by the CPU count whatever -j says.
cpus=$(lscpu -p=CPU,CORE | awk -F, -v n="$JOBS" \
    '!/^#/ && !seen[$2]++ && count < n { list = list (count++ ? "," : "") $1 } END { print list }')

echo "CEF $FULL_VERSION"
echo "build folder $WORK ($fstype, ${free_gb} GB free), disk swap ${swap_gb} GB"
echo "$JOBS jobs on CPUs $cpus"
if ((check_only)); then
    echo "checks passed; nothing was changed"
    exit 0
fi

# Keep the laptop awake while this runs (closing the lid can still suspend it).
if [[ -z ${CEF_BUILD_INHIBITED:-} ]] && command -v systemd-inhibit >/dev/null; then
    exec env CEF_BUILD_INHIBITED=1 systemd-inhibit --what=sleep:idle --who="$(basename "$0")" \
        --why="Building CEF" bash "$root/scripts/$(basename "$0")"
fi

mkdir -p "$WORK"
exec 9>"$WORK/.lock"
flock -n 9 || die "another build is running in $WORK"
exec > >(tee -ia "$WORK/build.log") 2>&1

# --- an environment that stays inside the build folder ---------------------------------------
export HOME=$WORK/home
export XDG_CACHE_HOME=$HOME/.cache XDG_CONFIG_HOME=$HOME/.config XDG_DATA_HOME=$HOME/.local/share
export TMPDIR=$WORK/tmp
export CIPD_CACHE_DIR=$WORK/cache/cipd
export VPYTHON_VIRTUALENV_ROOT=$WORK/cache/vpython
export DEPOT_TOOLS_METRICS=0
mkdir -p "$XDG_CACHE_HOME" "$XDG_CONFIG_HOME" "$XDG_DATA_HOME" "$TMPDIR" "$WORK/cache" \
    "$WORK/automate" "$WORK/state" "$WORK/dist"
unset CC CXX CFLAGS CXXFLAGS LDFLAGS CPPFLAGS NINJA_STATUS
export GIT_CONFIG_GLOBAL=$HOME/.gitconfig
git config --global core.autocrlf false
git config --global core.preloadindex true

# Blink generates its XPath parser with the host's bison (gperf comes with the checkout).
# If it is not installed, unpack the distribution's package here instead of into /.
if ! command -v bison >/dev/null; then
    tools=$WORK/host-tools
    if [[ ! -x $tools/bin/bison ]]; then
        step "unpacking bison into $tools"
        rm -rf "$tools"
        mkdir -p "$tools/deb" "$tools/bin"
        (cd "$tools/deb" && apt-get download bison)
        dpkg-deb -x "$tools"/deb/bison_*.deb "$tools/root"
        printf '#!/bin/sh\nBISON_PKGDATADIR=%s exec %s "$@"\n' \
            "$tools/root/usr/share/bison" "$tools/root/usr/bin/bison" >"$tools/bin/bison"
        chmod +x "$tools/bin/bison"
    fi
    export PATH=$tools/bin:$PATH
fi

# enable_nacl: NaCl has left Chromium, so GN only warns that it has no effect.
# is_cfi=false is what CEF's own Linux builds use. symbol_level=0 keeps RAM and disk use down.
# concurrent_links=1: two large links at once do not fit in 16 GB.
# use_thin_lto=false: keeps the final link of libcef lighter.
export GN_DEFINES="is_official_build=true proprietary_codecs=true ffmpeg_branding=Chrome \
symbol_level=0 enable_nacl=false use_sysroot=true is_cfi=false concurrent_links=1 use_thin_lto=false"
export CEF_ARCHIVE_FORMAT=tar.bz2

python=$(command -v python3)
src=$WORK/chromium/src
cef=$src/cef

# --- checkout: automate-git.py fetches depot_tools, CEF and the matching Chromium -------------
synced=$WORK/state/synced-$CEF_COMMIT
if [[ ! -f $synced ]]; then
    # automate-git.py cannot finish a half-done checkout without history: it would skip the
    # hooks that download the compilers. Better to say so than to fail hours later.
    [[ ! -e $src ]] || die "$src is from an interrupted or different checkout; remove it with: rm -rf $WORK/chromium"

    step "downloading automate-git.py"
    automate=$WORK/automate/automate-git.py
    curl -fsSL --retry 3 -o "$automate" \
        "https://raw.githubusercontent.com/chromiumembedded/cef/$CEF_COMMIT/tools/automate/automate-git.py"
    echo "$AUTOMATE_SHA256  $automate" | sha256sum -c - >/dev/null || die "automate-git.py does not match"

    step "checking out CEF $CEF_VERSION and Chromium $CHROMIUM_VERSION (tens of GB)"
    "$python" "$automate" --download-dir="$WORK" --branch="$CEF_BRANCH" --checkout="$CEF_COMMIT" \
        --x64-build --no-chromium-history --with-pgo-profiles --no-build --no-distrib
    touch "$synced"
fi

# --- build -------------------------------------------------------------------------------------
# Run here rather than by automate-git.py, which has no way to pass -j to the build.
export PATH=$WORK/depot_tools:$PATH
export DEPOT_TOOLS_UPDATE=0

step "applying CEF's patches and generating the build files"
(cd "$cef" && "$python" tools/gclient_hook.py)

args=$src/out/Release_GN_x64/args.gn
for want in proprietary_codecs=true 'ffmpeg_branding="Chrome"' is_official_build=true; do
    grep -qxF "$want" "$args" || die "$args does not have $want"
done

step "building libcef (rerun the script to resume after an interruption)"
(cd "$src" && taskset -c "$cpus" nice -n 10 autoninja -j "$JOBS" -C out/Release_GN_x64 cefsimple chrome_sandbox)

# --- package ----------------------------------------------------------------------------------
step "making the minimal distribution"
distrib=$cef/binary_distrib
rm -rf "$distrib"
(cd "$cef/tools" && "$python" make_distrib.py --output-dir="$distrib" --allow-partial \
    --ninja-build --x64-build --minimal --no-docs)

shopt -s nullglob
archives=("$distrib"/cef_binary_*_linux64_minimal.tar.bz2)
shopt -u nullglob
[[ ${#archives[@]} -eq 1 ]] || die "expected one minimal archive in $distrib"
name=$(basename "${archives[0]}")
# cef-dll-sys replaces anything that is not $CEF_VERSION or older with the stock download.
[[ $name == "cef_binary_${FULL_VERSION}_linux64_minimal.tar.bz2" ]] ||
    die "built $name, expected version $FULL_VERSION"
mv -f "${archives[0]}" "$WORK/dist/$name"

step "unpacking it for CEF_PATH"
versioned=$WORK/cef-path/$CEF_VERSION
final=$versioned/cef_linux_x86_64
rm -rf "$versioned"
mkdir -p "$versioned/unpack"
tar -xjf "$WORK/dist/$name" -C "$versioned/unpack"
top=$versioned/unpack/${name%.tar.bz2}
mv "$top/Release" "$final"
mv "$top/Resources"/* "$final/"
mv "$top/CMakeLists.txt" "$top/cmake" "$top/include" "$top/libcef_dll" "$top/CREDITS.html" "$final/"
rm -rf "$versioned/unpack"
printf '{\n  "type": "minimal",\n  "name": "%s",\n  "sha1": "%s"\n}\n' \
    "$name" "$(sha1sum "$WORK/dist/$name" | cut -d' ' -f1)" >"$final/archive.json"

step "done"
cat <<EOF
archive:  $WORK/dist/$name
use it:   cd $root && CEF_PATH=$WORK/cef-path cargo build --release
package:  CEF_PATH=$WORK/cef-path scripts/package-stage.sh <stage-dir>   (after that cargo build)
EOF
