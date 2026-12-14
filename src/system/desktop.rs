//! Desktop-environment integration: file manager, colour scheme, default browser.
//!
//! D-Bus calls go through GIO (already linked via GTK) on the UI thread with
//! short timeouts; process-spawning helpers are blocking and meant for
//! `spawn_blocking`.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use gtk::gio;
use gtk::glib::{self, ToVariant};

const DESKTOP_ID: &str = "prism.desktop";

fn session_bus() -> Option<gio::DBusConnection> {
    gio::bus_get_sync(gio::BusType::Session, None::<&gio::Cancellable>).ok()
}

/// Reveal `path` in the file manager (`org.freedesktop.FileManager1.ShowItems`),
/// falling back to opening the parent folder with `xdg-open`.
pub fn show_in_folder(path: &Path) {
    let uri = url::Url::from_file_path(path).map(|u| u.to_string()).ok();
    let shown = uri.zip(session_bus()).is_some_and(|(uri, bus)| {
        let args = (vec![uri], String::new()).to_variant();
        bus.call_sync(
            Some("org.freedesktop.FileManager1"),
            "/org/freedesktop/FileManager1",
            "org.freedesktop.FileManager1",
            "ShowItems",
            Some(&args),
            None,
            gio::DBusCallFlags::NONE,
            2000,
            None::<&gio::Cancellable>,
        )
        .is_ok()
    });
    if !shown {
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
/// (`Some(true)` = dark). Falls back to GNOME's `color-scheme` key.
pub fn prefers_dark() -> Option<bool> {
    if let Some(bus) = session_bus() {
        let args = ("org.freedesktop.appearance", "color-scheme").to_variant();
        for method in ["ReadOne", "Read"] {
            let reply = bus.call_sync(
                Some("org.freedesktop.portal.Desktop"),
                "/org/freedesktop/portal/desktop",
                "org.freedesktop.portal.Settings",
                method,
                Some(&args),
                None,
                gio::DBusCallFlags::NONE,
                500,
                None::<&gio::Cancellable>,
            );
            if let Ok(reply) = reply {
                if let Some(value) = unwrap_u32(&reply.child_value(0)) {
                    // 0 = no preference, 1 = prefer dark, 2 = prefer light.
                    return match value {
                        1 => Some(true),
                        2 => Some(false),
                        _ => None,
                    };
                }
            }
        }
    }
    let out = Command::new("gsettings")
        .args(["get", "org.gnome.desktop.interface", "color-scheme"])
        .stderr(Stdio::null())
        .output()
        .ok()?;
    let text = String::from_utf8_lossy(&out.stdout);
    if text.contains("dark") {
        Some(true)
    } else if text.contains("light") {
        Some(false)
    } else {
        None
    }
}

fn unwrap_u32(v: &glib::Variant) -> Option<u32> {
    let mut current = v.clone();
    for _ in 0..4 {
        if let Some(n) = current.get::<u32>() {
            return Some(n);
        }
        current = current.as_variant()?;
    }
    None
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
    let exe = crate::system::updater::current_exe_path().ok_or_else(|| anyhow::anyhow!("cannot locate the Prism executable"))?;
    let exec = std::env::var_os("APPIMAGE").map(PathBuf::from).unwrap_or(exe);
    let data = dirs::data_dir().ok_or_else(|| anyhow::anyhow!("no XDG data dir"))?;
    install_icon(&data);
    let dir = data.join("applications");
    std::fs::create_dir_all(&dir)?;
    let path = dir.join(DESKTOP_ID);
    let entry = format!(
        "[Desktop Entry]\nType=Application\nName=Prism\nGenericName=Web Browser\nComment=Browse the web\n\
         Exec=\"{}\" %u\nIcon=prism\nTerminal=false\nStartupWMClass=prism\nCategories=Network;WebBrowser;\n\
         MimeType=text/html;application/xhtml+xml;x-scheme-handler/http;x-scheme-handler/https;\n",
        exec.display()
    );
    std::fs::write(&path, entry)?;
    let _ = Command::new("update-desktop-database").arg(&dir).stderr(Stdio::null()).status();
    Ok(path)
}
