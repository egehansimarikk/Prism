# AGENTS.md

This file provides guidance to Codex when working with code in this repository.

Prism is a Linux web browser: a Slint interface over an offscreen-rendered Chromium (CEF, via `cef-rs`). One Rust binary crate, edition 2024, MSRV 1.88, GPL-3.0-only.

## Commands

```sh
cargo build                    # first build downloads CEF (~1.5 GB) into target/cef
cargo run -- --disable-gpu     # flags: URL…, --profile <id>, --app <url>
cargo clippy --all-targets     # must be warning-free
cargo test
cargo test <name_substring>    # one unit test (no lib target, so no --lib)
cargo test --test segmented_download <name>   # one download-engine integration test
cargo test -- --ignored        # the test that needs the network
dbus-run-session -- cargo test --release --locked   # what CI runs
```

- **Do not run `cargo fmt`.** The code is deliberately written wider than rustfmt's defaults and there is no rustfmt config; it would rewrite most of the tree.
- MPRIS tests skip silently without a D-Bus session bus.
- To try a build without touching the real profile, point `HOME` and `XDG_{CONFIG,DATA,CACHE}_HOME` at temporary folders. A second start on the same profile only hands its URL to the running Prism. Build before changing `HOME`, or rustup stops working.

## Release

The version lives in `Cargo.toml` and `Cargo.lock` (the README's packaging examples repeat it). Pushing a `v<version>` tag runs `.github/workflows/release.yml`, which fails if tag and `Cargo.toml` differ, then builds tarball, deb, rpm and Arch packages with the `scripts/` also usable locally.

The CEF version is pinned in `Cargo.toml` (`cef`, `cef-dll-sys`) and in `build.rs` (`CEF_VERSION`); change them together.

`vendor/smithay-clipboard` is a patched copy that provides Wayland file drag and drop; read its `PRISM.md` before updating Slint.

## Architecture

### Processes and threads

`main` first checks whether it is a Chromium subprocess (`cef_engine::run_subprocess`); nothing may come before that. Each profile is its own process with its own database and Chromium data. Inside one process there are at most one browser window plus one per installed web app (`app/windows.rs`).

Three thread worlds, crossed only in these ways:

| From → to | How |
|---|---|
| anything → Slint thread (`app/`) | `cef_engine::emit(EngineEvent)`, handled in `app/engine_events.rs`; or `on_ui_thread` / `on_view` / `on_every_window` |
| anything → CEF UI thread | `cef_engine::on_ui`, `View::with_host` |
| anything → background | `services::get().runtime` (tokio) |

CEF runs its own UI thread (`multi_threaded_message_loop`); CEF callbacks are in `cef_engine/client.rs`. Some run on CEF's IO thread and must not block.

### Shared state

`services::get()` holds everything per profile that crosses threads: database, config, adblock, sites, vault, userscripts, extensions, downloads, media.

- `services::db()` is a mutex guard. In `match` and `if let` it lives until the end of the block, so locking it again inside deadlocks. Bind the result first. Take it after, not before, other locks.
- In `app/`, `RefCell`s follow: borrow, copy out, release, then call into the UI or elsewhere.
- Change settings through `set_config` / `update_config`, which persist and apply them live. A new setting needs a serde default and, if bounded, a clamp in `Config::normalized`.
- Storage is SQLite (`<profile>/prism.db`); raise `SCHEMA_VERSION` in `storage/db.rs` when the schema changes.

### UI

`ui/app.slint` is compiled by `build.rs`. The `Shell` global in `ui/state.slint` is the whole Rust ↔ Slint interface; callbacks are wired in `app/input.rs`. Lists (tabs, downloads, media cards) are `VecModel`s updated row by row, because replacing a model destroys animations, focus and drags.

### Rendering

Chromium draws off screen. `cef_engine/surface.rs` turns frames into Slint textures by one of three paths: dmabuf (GPU), pixel upload, or pixel buffers when there is no OpenGL.

### `prism://` pages

HTML/JS in `ui/pages/`, embedded with `include_str!` (rebuild after editing) and served by `app/internal.rs`; a new page is an entry in `PAGES` there. Pages call `prism://<page>/api/<call>`, answered on a worker thread by `app/api.rs`. Access control (frame origin plus per-run token) is in `cef_engine/pages.rs`; the CSP there forbids inline scripts.

### Getting code into web pages

- `cef_engine/cdp.rs`: per-page DevTools session that registers Prism's content script (`extensions/content.js` ↔ `content.rs`, in an isolated world), userscripts and user styles (`extensions/userscripts/`).
- `extensions/shim.js` ↔ `bridge.rs`: what installed extensions ask of Prism, over `prism-bridge://` (`prism://` is display-isolated, so they cannot fetch it). The caller is CEF's request initiator; custom schemes get no `Origin` header, and service workers' requests only reach the second request context made in `pages::register`. A changed shim reaches installed extensions through `crx::refresh` plus a disable/enable to re-register the worker.
- `cef_engine/pipe.rs`: browser-wide DevTools over `--remote-debugging-pipe` (fds 3/4), the only way to load Chrome extensions at run time (`extensions/manager.rs`).
- `hid/`: Prism's own `navigator.hid`, since CEF has no device chooser off screen.

### Desktop notifications

Chromium sends web notifications over D-Bus itself. `cef_engine/branding.rs` makes them Prism's: `CHROME_DESKTOP` (set in `main` before any thread) gives the desktop entry, a `ResourceBundleHandler` gives the name and the logo. The logo has to be a Lottie image (`assets/icons/prism-64x64.lottie.json`, redraw it when `prism.svg` changes), because Chromium ignores a PNG there. Its resource number `LOGO_ID` belongs to the pinned CEF version; a unit test checks it. Remove `CHROME_DESKTOP` from the environment of other programs Prism starts.

CEF drops a page's `window.focus()`. `extensions/focus_hook.js` reports it, and if `system/notifications.rs` saw a notification clicked just before, `App::come_forward` shows the tab and takes the focus with the click's activation token (`system/activation.rs`). A service worker's `clients.focus()` is not covered.

### Optional CEF runtime (H.264/AAC)

`cef_engine/runtime.rs`. Opt-in from `prism://settings`: downloads the `.tar.zst` named by the manifest at `MANIFEST_URL` (https, same host, SHA-256 and size checked, plain files only) into `<data>/cef-runtime/<release>-<sha8>/` and puts a copy of the Prism binary beside it. `libcef.so` is linked in (`DT_NEEDED`), so it cannot be swapped in-process: `main` calls `runtime::use_installed()` after `Cli::parse()` and `exec`s the copy (env `PRISM_CEF_RUNTIME`, `PRISM_REAL_EXE`). Use `updater::current_exe_path()`, never `current_exe()`, to name Prism for launchers and child processes. The copy must pass `--version` first; a start that never reaches `runtime::started()` (state `starting` pid dead) or a failed `start()` switches the runtime off and falls back to stock (`PRISM_STOCK_CEF=1` forces that). The runtime's CEF release must equal `CEF_VERSION` in `build.rs` (exported as `PRISM_CEF_VERSION`). Restart = `runtime::request_restart()` + quit; `main` re-execs after `cef::shutdown`. `scripts/pack-cef-runtime.sh` makes archive and manifest.

### Downloads

Two transfer paths behind `downloads::Downloads`. Chromium handles everything by default. For large `GET` downloads from servers that serve byte ranges, `downloads/native.rs` cancels Chromium's stream and runs `downloads/segmented.rs`, carrying over cookies (read from CEF, never stored), `Referer` and `User-Agent`. Partial files are `<name>.prismpart` with resume data in `.prismpart.meta`; a download interrupted by a restart stays resumable.

`segmented.rs` must not use `crate::`: `tests/segmented_download.rs` compiles it on its own with `#[path]`.
