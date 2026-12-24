//! Desktop-environment integration: file manager, colour scheme, default browser.
//!
//! D-Bus goes through zbus. Everything here blocks for a moment; call it from
//! `spawn_blocking` unless noted.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

/// The file name of Prism's desktop entry; [`APP_ID`] with its extension.
pub const DESKTOP_ID: &str = "prism.desktop";

/// Reveal `path` in the file manager (`org.freedesktop.FileManager1.ShowItems`),
/// falling back to opening the parent folder.
pub async fn show_in_folder(path: &Path) {
    let shown = async {
        let uri = url::Url::from_file_path(path).ok()?.to_string();
        let bus = zbus::Connection::session().await.ok()?;
        let name = Some("org.freedesktop.FileManager1");
        bus.call_method(name, "/org/freedesktop/FileManager1", name, "ShowItems", &(vec![uri], "")).await.ok()
    };
    if shown.await.is_none() {
        open_path(path.parent().unwrap_or(path));
    }
}

/// Open a file or folder with the default application.
pub fn open_path(path: &Path) {
    if let Err(err) = Command::new("xdg-open")
        .arg(path)
        // Names Prism (see `cef_engine::branding`), which the program that opens is not.
        .env_remove("CHROME_DESKTOP")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
    {
        eprintln!("prism: xdg-open {} failed: {err}", path.display());
    }
}

/// The desktop's preferred colour scheme from the XDG settings portal
/// (`Some(true)` = dark, `None` = no preference or no portal).
pub async fn prefers_dark() -> Option<bool> {
    let bus = zbus::Connection::session().await.ok()?;
    let reply = bus
        .call_method(
            Some("org.freedesktop.portal.Desktop"),
            "/org/freedesktop/portal/desktop",
            Some("org.freedesktop.portal.Settings"),
            "Read",
            &("org.freedesktop.appearance", "color-scheme"),
        )
        .await
        .ok()?;
    let body = reply.body();
    let value: zbus::zvariant::Value = body.deserialize().ok()?;
    scheme(&value)
}

/// 1 = prefer dark, 2 = prefer light; possibly wrapped in several variants.
pub fn scheme(value: &zbus::zvariant::Value) -> Option<bool> {
    match value {
        zbus::zvariant::Value::Value(inner) => scheme(inner),
        zbus::zvariant::Value::U32(1) => Some(true),
        zbus::zvariant::Value::U32(2) => Some(false),
        _ => None,
    }
}

/// Call `changed` whenever the desktop switches between dark and light.
pub async fn watch_scheme(changed: impl Fn(Option<bool>)) -> zbus::Result<()> {
    use futures_util::StreamExt;
    let bus = zbus::Connection::session().await?;
    let rule = zbus::MatchRule::builder()
        .msg_type(zbus::message::Type::Signal)
        .interface("org.freedesktop.portal.Settings")?
        .member("SettingChanged")?
        .build();
    let mut signals = zbus::MessageStream::for_match_rule(rule, &bus, Some(8)).await?;
    while let Some(Ok(message)) = signals.next().await {
        let body = message.body();
        if let Ok((namespace, key, value)) = body.deserialize::<(String, String, zbus::zvariant::Value)>()
            && namespace == "org.freedesktop.appearance"
            && key == "color-scheme"
        {
            changed(scheme(&value));
        }
    }
    Ok(())
}

/// Call `away` when the computer is about to sleep or the session is locked (logind).
pub async fn watch_absence(away: impl Fn()) -> zbus::Result<()> {
    use futures_util::StreamExt;
    let bus = zbus::Connection::system().await?;
    let signal = |interface: &'static str, member: &'static str| -> zbus::Result<zbus::MatchRule<'static>> {
        let rule = zbus::MatchRule::builder().msg_type(zbus::message::Type::Signal).sender("org.freedesktop.login1")?;
        Ok(rule.interface(interface)?.member(member)?.build())
    };
    let sleep = zbus::MessageStream::for_match_rule(signal("org.freedesktop.login1.Manager", "PrepareForSleep")?, &bus, Some(8)).await?;
    let lock = zbus::MessageStream::for_match_rule(signal("org.freedesktop.login1.Session", "Lock")?, &bus, Some(8)).await?;
    // Also on waking up, which costs nothing. Another user's session being locked is not worth telling apart.
    let mut signals = futures_util::stream::select(sleep, lock);
    while let Some(Ok(_)) = signals.next().await {
        away();
    }
    Ok(())
}

/// Whether Prism is the desktop's default web browser.
pub fn is_default_browser() -> Option<bool> {
    let out = Command::new("xdg-settings").args(["get", "default-web-browser"]).stderr(Stdio::null()).output().ok()?;
    out.status.success().then(|| String::from_utf8_lossy(&out.stdout).trim() == DESKTOP_ID)
}

/// Install `~/.local/share/applications/prism.desktop` (when no packaged entry
/// exists) and register it as the default browser.
pub fn make_default_browser() -> anyhow::Result<()> {
    let packaged = ["/usr/share/applications", "/usr/local/share/applications"]
        .iter()
        .any(|d| Path::new(d).join(DESKTOP_ID).exists());
    if !packaged {
        write_desktop_entry()?;
    }
    let status = Command::new("xdg-settings")
        .args(["set", "default-web-browser", DESKTOP_ID])
        .stdin(Stdio::null())
        .status()
        .map_err(|e| anyhow::anyhow!("xdg-settings is not available: {e}"))?;
    anyhow::ensure!(status.success(), "xdg-settings refused to change the default browser");
    Ok(())
}

/// The app icon, installed next to a self-written desktop entry.
const ICON_SVG: &[u8] = include_bytes!("../../assets/icons/prism.svg");
const ICON_PNGS: [(u32, &[u8]); 6] = [
    (32, include_bytes!("../../assets/icons/prism-32x32.png")),
    (48, include_bytes!("../../assets/icons/prism-48x48.png")),
    (64, include_bytes!("../../assets/icons/prism-64x64.png")),
    (128, include_bytes!("../../assets/icons/prism-128x128.png")),
    (256, include_bytes!("../../assets/icons/prism-256x256.png")),
    (512, include_bytes!("../../assets/icons/prism-512x512.png")),
];

/// Write `bytes` to `path` unless it already holds exactly that; `true` when the file changed.
fn write_if_changed(path: &Path, bytes: &[u8]) -> std::io::Result<bool> {
    if std::fs::read(path).is_ok_and(|old| old == bytes) {
        return Ok(false);
    }
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    std::fs::write(path, bytes)?;
    Ok(true)
}

/// Install the `prism` icon into `<data>/icons/hicolor` (best effort); `true` when a file changed.
fn install_icon(data: &Path) -> bool {
    let hicolor = data.join("icons").join("hicolor");
    let mut files: Vec<(PathBuf, &[u8])> = vec![(hicolor.join("scalable/apps/prism.svg"), ICON_SVG)];
    files.extend(ICON_PNGS.iter().map(|(size, bytes)| (hicolor.join(format!("{size}x{size}/apps/prism.png")), *bytes)));
    let mut changed = false;
    for (path, bytes) in files {
        match write_if_changed(&path, bytes) {
            Ok(did) => changed |= did,
            Err(err) => eprintln!("prism: could not install {}: {err}", path.display()),
        }
    }
    changed
}

/// What the desktop entry's `Exec=` line launches.
pub(crate) fn launcher_path() -> anyhow::Result<PathBuf> {
    let exe = crate::system::updater::current_exe_path().ok_or_else(|| anyhow::anyhow!("cannot locate the Prism executable"))?;
    Ok(std::env::var_os("APPIMAGE").map(PathBuf::from).unwrap_or(exe))
}

fn entry_text(exec: &Path) -> String {
    format!(
        "[Desktop Entry]\nType=Application\nName=Prism\nGenericName=Web Browser\nComment=Browse the web\n\
         Exec=\"{}\" %u\nIcon=prism\nTerminal=false\nStartupNotify=true\nStartupWMClass={APP_ID}\nCategories=Network;WebBrowser;\n\
         MimeType=text/html;application/xhtml+xml;x-scheme-handler/http;x-scheme-handler/https;\n",
        exec.display()
    )
}

fn write_desktop_entry() -> anyhow::Result<PathBuf> {
    let data = dirs::data_dir().ok_or_else(|| anyhow::anyhow!("no XDG data dir"))?;
    let (path, changed) = sync_entry_in(&data, &launcher_path()?)?;
    if changed {
        refresh_caches(&data);
    }
    Ok(path)
}

/// Bring the entry and icons under `data` up to date for a launcher at `exec`.
/// Returns the entry's path and whether anything was newly written.
fn sync_entry_in(data: &Path, exec: &Path) -> anyhow::Result<(PathBuf, bool)> {
    let icons_changed = install_icon(data);
    let path = data.join("applications").join(DESKTOP_ID);
    let entry_changed = write_if_changed(&path, entry_text(exec).as_bytes())?;
    Ok((path, icons_changed || entry_changed))
}

/// Tell the desktop about new files, silently and without waiting for it.
pub(crate) fn refresh_caches(data: &Path) {
    let data = data.to_path_buf();
    std::thread::spawn(move || {
        let quiet = |program: &str, args: &[&std::ffi::OsStr]| {
            let _ = Command::new(program).args(args).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).status();
        };
        quiet("update-desktop-database", &[data.join("applications").as_os_str()]);
        quiet("gtk-update-icon-cache", &["-f".as_ref(), "-t".as_ref(), data.join("icons/hicolor").as_os_str()]);
        // Plasma keeps its own service cache; without this the icon can need a logout.
        quiet("kbuildsycoca6", &[]);
    });
}

/// The window's application id; it must match the desktop entry's name and `StartupWMClass`.
pub const APP_ID: &str = "prism";

/// Make sure the desktop shows Prism's icon: keeps the entry (including `Exec=`, which follows
/// the binary) and the icons in the user's data folder current (best effort; a packaged entry
/// is left alone). Caches are refreshed in the background only when something was written.
pub fn ensure_desktop_integration() {
    let packaged = ["/usr/share/applications", "/usr/local/share/applications"].iter().any(|d| Path::new(d).join(DESKTOP_ID).exists());
    let Some(data) = dirs::data_dir().filter(|_| !packaged) else { return };
    match launcher_path().and_then(|exec| sync_entry_in(&data, &exec)) {
        Ok((_, true)) => refresh_caches(&data),
        Ok((_, false)) => {}
        Err(err) => eprintln!("prism: the desktop entry could not be installed: {err:#}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn entry_and_every_icon_size_are_installed() {
        let dir = tempfile::tempdir().unwrap();
        let (path, changed) = sync_entry_in(dir.path(), Path::new("/opt/prism/prism")).unwrap();
        assert!(changed);
        let text = std::fs::read_to_string(path).unwrap();
        assert!(text.contains("Icon=prism\n") && text.contains("StartupWMClass=prism\n"));
        assert!(text.contains("Exec=\"/opt/prism/prism\" %u\n"));
        for size in [48, 128, 256, 512] {
            assert!(dir.path().join(format!("icons/hicolor/{size}x{size}/apps/prism.png")).is_file(), "{size}");
        }
    }

    #[test]
    fn unchanged_files_are_not_rewritten_but_a_moved_binary_is() {
        let dir = tempfile::tempdir().unwrap();
        let exec = Path::new("/opt/prism/prism");
        assert!(sync_entry_in(dir.path(), exec).unwrap().1);
        assert!(!sync_entry_in(dir.path(), exec).unwrap().1);
        let (path, changed) = sync_entry_in(dir.path(), Path::new("/home/me/bin/prism")).unwrap();
        assert!(changed);
        assert!(std::fs::read_to_string(path).unwrap().contains("Exec=\"/home/me/bin/prism\" %u\n"));
    }

    #[test]
    fn a_deleted_icon_is_restored() {
        let dir = tempfile::tempdir().unwrap();
        let exec = Path::new("/opt/prism/prism");
        sync_entry_in(dir.path(), exec).unwrap();
        std::fs::remove_file(dir.path().join("icons/hicolor/48x48/apps/prism.png")).unwrap();
        assert!(sync_entry_in(dir.path(), exec).unwrap().1);
        assert!(dir.path().join("icons/hicolor/48x48/apps/prism.png").is_file());
    }
}
