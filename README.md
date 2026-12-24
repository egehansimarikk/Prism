<p align="center">
  <img src="assets/icons/prism-256x256.png" width="128" alt="Prism logo">
</p>

<h1 align="center">Prism</h1>

<p align="center">
  A fast, private, Material You web browser for Linux.<br>
  A <a href="https://slint.dev">Slint</a> interface over an offscreen-rendered Chromium, built with <a href="https://github.com/tauri-apps/cef-rs">cef-rs</a>.
</p>

<p align="center">
  <a href="LICENSE"><img alt="License: GPL-3.0" src="https://img.shields.io/badge/license-GPL--3.0--only-blue"></a>
  <a href="https://github.com/egehansimarikk/prism/releases/latest"><img alt="Latest release" src="https://img.shields.io/github/v/release/egehansimarikk/prism"></a>
  <img alt="Platform: Linux" src="https://img.shields.io/badge/platform-Linux%20%C2%B7%20Wayland%20%2F%20X11-lightgrey">
</p>

---

## Screenshots

<table>
  <tr>
    <td width="50%"><img src="assets/screenshots/newtab.png" alt="The New Tab page with a custom wallpaper, search box and shortcut tiles"></td>
    <td width="50%"><img src="assets/screenshots/settings.png" alt="prism://settings, with General, Appearance, Privacy, Passwords, Import and Profiles sections"></td>
  </tr>
  <tr>
    <td align="center"><sub><b>New Tab</b> with a custom wallpaper, search and shortcut tiles</sub></td>
    <td align="center"><sub><b>prism://settings</b> in the dark Material You theme</sub></td>
  </tr>
  <tr>
    <td colspan="2"><img src="assets/screenshots/extensions.png" alt="prism://extensions, listing suggested Chrome Web Store extensions"></td>
  </tr>
  <tr>
    <td colspan="2" align="center"><sub><b>prism://extensions</b>: add extensions from the Chrome Web Store (CRX3) with one click</sub></td>
  </tr>
</table>

## Features

- **Smooth rendering.** Chromium is rendered offscreen and composited by Slint through zero-copy dmabuf frames, so pages run at your display's refresh rate (144 Hz measured). Wayland first, X11 as a fallback.
- **Profiles.** Every profile has its own cookies, history, logins and extensions, with custom avatars (cropped and clipped to a circle).
- **Saved passwords.** `prism://passwords` lists, searches and edits your logins. Before a password is shown, copied, changed or deleted, Prism asks for your system password through Polkit, or for a master password where the system cannot ask.
- **One-click importer.** Bring bookmarks, history and saved logins over from Firefox, Chrome and Brave. Your other browser's files are only read, never changed.
- **Encrypted backups.** Export a profile to a single `.prism-backup` file, encrypted with a passphrase (Argon2 + AES-GCM), and restore it anywhere.
- **Chrome Web Store extensions.** Install extensions straight from the store: Prism downloads the CRX3 package, checks its signature and loads it into Chromium.
- **Built-in shield.** Ad, tracker and cookie-banner blocking using Brave's filter engine with EasyList, EasyPrivacy, uBlock Origin and cookie-notice lists, plus cosmetic filters and scriptlets. Lists ship with the browser and refresh in the background.
- **Fast downloads.** Large files from servers that serve byte ranges are fetched over up to 16 connections, resume where they stopped (also after a restart), queue when there are many, and can be checked against a SHA-256.
- **Protected content.** Widevine (L3) video and music play with the module from an installed Chrome, Chromium, Brave, Edge or Vivaldi, or the one Prism downloads for itself (from its second start). The released packages bundle the stock Chromium build, which plays VP9, AV1, Opus, FLAC and MP3 but not H.264 or AAC; see [H.264 and AAC](#h264-and-aac-optional) below. Services that demand a certified browser may still refuse. `prism://settings` shows which module is in use.
- **Media hub.** Playback in any tab is exposed over MPRIS, so your desktop's media keys, lock screen and panel widgets control it.
- **Internal pages.** `prism://newtab`, `prism://settings`, `prism://passwords`, `prism://bookmarks`, `prism://history`, `prism://downloads`, `prism://extensions`, `prism://reader` and `prism://welcome`.
- **Material You theme.** Material 3 colour roles derived from an accent colour you choose, in light and dark.
- **Native integration.** Wayland `app_id` and window icon, a desktop entry that installs itself, persisted window geometry, a clipboard bridge between Chromium and Wayland, Secret Service for stored credentials, and XDG portals for file dialogs.

## Install

Pre-built packages for x86_64 Linux are attached to every [release](https://github.com/egehansimarikk/prism/releases/latest). Each one bundles the Chromium runtime (CEF) in `/usr/lib/prism`, and `prism` is on your `PATH`. Verify downloads against `SHA256SUMS.txt`:

```sh
sha256sum -c --ignore-missing SHA256SUMS.txt
```

Replace `X.Y.Z` below with the release version.

### Debian, Ubuntu, PikaOS

```sh
sudo apt install ./prism_X.Y.Z_amd64.deb
```

### Fedora, Kōon OS, RHEL and derivatives

```sh
sudo dnf install ./prism-X.Y.Z-1.x86_64.rpm
```

### Arch Linux

Install the pre-built package:

```sh
sudo pacman -U prism-X.Y.Z-1-x86_64.pkg.tar.zst
```

Or build it yourself with the `PKGBUILD` from the release, which downloads the portable tarball and checks its checksum:

```sh
curl -LO https://github.com/egehansimarikk/prism/releases/download/vX.Y.Z/PKGBUILD
makepkg -si
```

### Portable tarball (any distribution)

```sh
tar xf prism-X.Y.Z-linux-x86_64.tar.gz
cd prism-X.Y.Z-linux-x86_64

./prism                # run it in place, nothing is installed
./install.sh           # per-user install under ~/.local (system-wide under /usr/local as root)
./uninstall.sh         # remove it again
```

Use `--prefix DIR` with either script to pick another location. Your profiles live in `~/.local/share/prism` and are kept when you uninstall.

Unlocking `prism://passwords` with your system password needs a Polkit action in a system folder, which a per-user install cannot write. Set a master password in Settings → Passwords instead, or install the action yourself:

```sh
sudo install -Dm644 share/polkit-1/actions/io.github.egehansimarikk.prism.policy -t /usr/share/polkit-1/actions
```

### Runtime requirements

An x86_64 Linux system with glibc 2.35 or newer, and either Wayland or X11. The `.deb` and `.rpm` packages pull in everything Chromium needs (NSS, GBM, ALSA, GTK-free accessibility libraries and so on). For the tarball, install the same libraries yourself, plus `certutil` (`libnss3-tools`, `nss-tools` or `nss`) if you want to manage certificates; Settings → Certificates can install it for you. An XDG desktop portal (`xdg-desktop-portal` plus the backend for your desktop) provides the file dialogs. Unlocking saved passwords with your system password needs Polkit and an authentication agent, which most desktops start by themselves; on a bare Wayland compositor such as Wayfire, start one yourself or set a master password.

## H.264 and AAC (optional)

The Chromium in the released packages cannot play H.264 video or AAC audio. If you need them, open **Settings → General → H.264 and AAC** and choose **Download…**. Prism fetches a Chromium build that has them (about 120 MB) and, once you restart, uses it instead of the bundled one:

- It is off until you ask. Nothing is downloaded or changed otherwise, and **Turn off** and **Remove** put everything back.
- The download comes from one fixed host, `koon-os.duckdns.org`, over https. A small manifest (`https://koon-os.duckdns.org/prism/cef/manifest.json`) names the file, its size and its SHA-256; Prism checks all three, refuses a build of another CEF release than the one it was built with, and unpacks only plain files. It is native code that runs inside the browser, so only turn it on if you trust that host.
- It is installed under `$XDG_DATA_HOME/prism/cef-runtime/` (usually `~/.local/share/prism/cef-runtime/`), also on immutable systems, next to a copy of the Prism binary, and the copy is started from the next launch on. The copy has to answer `prism --version` before it is used; if Chromium does not start from it, Prism says so and goes back to the bundled one by itself. `PRISM_STOCK_CEF=1 prism` skips it for a single run.

To publish a runtime of your own, build CEF with [`scripts/build-cef-proprietary.sh`](scripts/build-cef-proprietary.sh), pack it with [`scripts/pack-cef-runtime.sh`](scripts/pack-cef-runtime.sh) (which writes the archive and the `manifest.json` for it), and serve both from the host named in `MANIFEST_URL` in [`src/cef_engine/runtime.rs`](src/cef_engine/runtime.rs).

## Build from source

You need a recent stable Rust (1.88 or newer), a C++ toolchain, CMake and Ninja. The first build downloads the CEF distribution (about 1.5 GB unpacked) into `target/cef`; later builds reuse it.

Debian, Ubuntu and PikaOS:

```sh
sudo apt install build-essential cmake ninja-build pkg-config clang \
    libfontconfig1-dev libxkbcommon-dev libwayland-dev libx11-dev libxcb1-dev \
    libnss3-dev libatk1.0-dev libatk-bridge2.0-dev libcups2-dev libgbm-dev libdrm-dev \
    libpango1.0-dev libcairo2-dev libasound2-dev libxcomposite-dev libxdamage-dev \
    libxrandr-dev libxfixes-dev libxext-dev libglib2.0-dev libdbus-1-dev libudev-dev libexpat1-dev
```

Then:

```sh
git clone https://github.com/egehansimarikk/prism.git
cd prism
cargo build --release
./target/release/prism            # rpath finds the CEF runtime in target/cef
```

To use a CEF copy you already have, set `CEF_PATH` to its folder. Run the checks with `cargo test` and `cargo clippy --all-targets`.

### Make your own packages

The release workflow is plain scripts you can run locally. `package-stage.sh` collects the binary, the whole CEF runtime, the desktop entry and the icons into one tree, and the other scripts cut packages from it:

```sh
scripts/package-stage.sh target/stage
scripts/build-tarball.sh target/stage 0.1.10 dist     # portable .tar.gz
scripts/build-deb.sh     target/stage 0.1.10 dist     # needs dpkg-deb
scripts/build-rpm.sh     target/stage 0.1.10 dist     # needs rpmbuild
scripts/build-arch.sh    dist/prism-0.1.10-linux-x86_64.tar.gz 0.1.10 dist   # needs makepkg (Arch)
```

Pushing a tag such as `v0.1.10` runs [`.github/workflows/release.yml`](.github/workflows/release.yml), which builds all four formats and publishes them as a GitHub Release.

## Privacy

Prism has no accounts and no telemetry. It contacts the network to load pages you ask for, to refresh its filter lists, to look for a newer Prism release, and for Chrome Web Store and Chromium runtime (H.264 and AAC) downloads you request.

## Contributing

Issues and pull requests are welcome. Please run `cargo test` and `cargo clippy --all-targets` before sending a change.

## License

Prism is free software, released under the [GNU General Public License v3.0 only](LICENSE). The bundled filter lists keep their own licenses, listed in [`assets/filters/README.md`](assets/filters/README.md). Chromium and CEF are distributed under their respective BSD-style licenses; see `CEF-CREDITS.html` in the package documentation.
