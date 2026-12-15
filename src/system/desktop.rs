//! Desktop-environment integration: file manager, colour scheme, default browser.
//!
//! D-Bus goes through zbus. Everything here blocks for a moment; call it from
//! `spawn_blocking` unless noted.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

const DESKTOP_ID: &str = "prism.desktop";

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
const ICON_PNGS: [(u32, &[u8]); 5] = [
    (32, include_bytes!("../../assets/icons/prism-32x32.png")),
    (64, include_bytes!("../../assets/icons/prism-64x64.png")),
    (128, include_bytes!("../../assets/icons/prism-128x128.png")),
    (256, include_bytes!("../../assets/icons/prism-256x256.png")),
    (512, include_bytes!("../../assets/icons/prism-512x512.png")),
];

/// Install the `prism` icon into `<data>/icons/hicolor` (best effort).
fn install_icon(data: &Path) {
    let hicolor = data.join("icons").join("hicolor");
    let mut files: Vec<(PathBuf, &[u8])> = vec![(hicolor.join("scalable/apps/prism.svg"), ICON_SVG)];
    files.extend(ICON_PNGS.iter().map(|(size, bytes)| (hicolor.join(format!("{size}x{size}/apps/prism.png")), *bytes)));
    for (path, bytes) in files {
        let written = path.parent().map_or(Ok(()), std::fs::create_dir_all).and_then(|()| std::fs::write(&path, bytes));
        if let Err(err) = written {
            eprintln!("prism: could not install {}: {err}", path.display());
        }
    }
}

fn write_desktop_entry() -> anyhow::Result<PathBuf> {
    let data = dirs::data_dir().ok_or_else(|| anyhow::anyhow!("no XDG data dir"))?;
    let path = write_entry_in(&data)?;
    let _ = Command::new("update-desktop-database").arg(path.parent().unwrap_or(&data)).stderr(Stdio::null()).status();
    Ok(path)
}

fn write_entry_in(data: &Path) -> anyhow::Result<PathBuf> {
    let exe = crate::system::updater::current_exe_path().ok_or_else(|| anyhow::anyhow!("cannot locate the Prism executable"))?;
    let exec = std::env::var_os("APPIMAGE").map(PathBuf::from).unwrap_or(exe);
    install_icon(data);
    let dir = data.join("applications");
    std::fs::create_dir_all(&dir)?;
    let path = dir.join(DESKTOP_ID);
    let entry = format!(
        "[Desktop Entry]\nType=Application\nName=Prism\nGenericName=Web Browser\nComment=Browse the web\n\
         Exec=\"{}\" %u\nIcon=prism\nTerminal=false\nStartupNotify=true\nStartupWMClass={APP_ID}\nCategories=Network;WebBrowser;\n\
         MimeType=text/html;application/xhtml+xml;x-scheme-handler/http;x-scheme-handler/https;\n",
        exec.display()
    );
    std::fs::write(&path, entry)?;
    Ok(path)
}

/// The window's application id; it must match the desktop entry's name and `StartupWMClass`.
pub const APP_ID: &str = "prism";

/// Make sure the desktop shows Prism's icon: installs the entry and icons into the user's
/// data folder when they are missing (best effort; a packaged entry is left alone).
pub fn ensure_desktop_integration() {
    let packaged = ["/usr/share/applications", "/usr/local/share/applications"].iter().any(|d| Path::new(d).join(DESKTOP_ID).exists());
    let Some(data) = dirs::data_dir().filter(|_| !packaged) else { return };
    if integration_missing(&data) {
        match write_entry_in(&data) {
            Ok(path) => {
                let _ = Command::new("update-desktop-database").arg(path.parent().unwrap_or(&data)).stderr(Stdio::null()).status();
            }
            Err(err) => eprintln!("prism: the desktop entry could not be installed: {err:#}"),
        }
    }
}

fn integration_missing(data: &Path) -> bool {
    !data.join("applications").join(DESKTOP_ID).is_file() || !data.join("icons/hicolor/256x256/apps/prism.png").is_file()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_entry_or_icon_is_installed() {
        let dir = tempfile::tempdir().unwrap();
        assert!(integration_missing(dir.path()));
        let path = write_entry_in(dir.path()).unwrap();
        assert!(!integration_missing(dir.path()));
        let text = std::fs::read_to_string(path).unwrap();
        assert!(text.contains("Icon=prism\n") && text.contains("StartupWMClass=prism\n"));
        assert!(text.contains(&std::env::current_exe().unwrap().display().to_string()) || std::env::var_os("APPIMAGE").is_some());
        std::fs::remove_file(dir.path().join("icons/hicolor/256x256/apps/prism.png")).unwrap();
        assert!(integration_missing(dir.path()));
    }
}
