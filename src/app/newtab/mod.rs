//! New Tab page customization: theme presets, the background image and its
//! dim overlay, the shortcut tiles ([`sites`]) and the weather card
//! ([`weather`]). The page's panel sends [`NewTabAction`]s; the results are
//! saved to `[appearance]` (or `prism.db`) and pushed live into every open
//! New Tab page.
//!
//! The chosen image is copied to `~/.local/share/prism/wallpaper.<ext>` (so
//! moving or deleting the original does no harm) and handed to the page as a
//! `data:` URL, cached in the engine.

mod sites;
mod weather;

use std::path::{Path, PathBuf};
use std::rc::Rc;

use anyhow::{Context, Result, bail};
use base64::Engine as _;

use super::{App, data_dir, palette, post};
use crate::browser::engine::NewTabAction;
use crate::browser::scripts::{NewTabLook, PageAccent};
use crate::config::{Config, NewTabTheme};

/// Larger images are refused: the page carries the whole image inline.
const MAX_WALLPAPER_BYTES: u64 = 32 * 1024 * 1024;
const WALLPAPER_STEM: &str = "wallpaper";
const WALLPAPER_EXTENSIONS: [&str; 3] = ["png", "jpg", "webp"];

/// The New Tab look for `config` (everything but the image).
pub(super) fn newtab_look(config: &Config) -> NewTabLook {
    let (light, dark) = palette::from_seed(&config.appearance.accent_hex);
    NewTabLook {
        theme: config.appearance.newtab_theme,
        dim: config.appearance.newtab_wallpaper_dim,
        rows: config.appearance.newtab_shortcut_rows,
        weather_enabled: config.appearance.newtab_weather_enabled,
        weather_city: config.appearance.newtab_weather_city.clone(),
        light: page_accent(&light),
        dark: page_accent(&dark),
    }
}

fn page_accent(a: &palette::Accent) -> PageAccent {
    let hex = |c: slint::Color| format!("#{:02x}{:02x}{:02x}", c.red(), c.green(), c.blue());
    PageAccent {
        primary: hex(a.primary),
        on_primary: hex(a.on_primary),
        primary_container: hex(a.primary_container),
        on_primary_container: hex(a.on_primary_container),
        secondary_container: hex(a.secondary_container),
        on_secondary_container: hex(a.on_secondary_container),
    }
}

/// `(MIME type, file extension)` of a PNG, JPEG or WebP image, from its
/// signature (the file name may lie).
fn sniff_image(bytes: &[u8]) -> Option<(&'static str, &'static str)> {
    if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        Some(("image/png", "png"))
    } else if bytes.starts_with(&[0xFF, 0xD8, 0xFF]) {
        Some(("image/jpeg", "jpg"))
    } else if bytes.len() >= 12 && &bytes[..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        Some(("image/webp", "webp"))
    } else {
        None
    }
}

/// Read an image file, check it, and return its bytes and type.
fn read_image(path: &Path) -> Result<(Vec<u8>, &'static str, &'static str)> {
    let size = std::fs::metadata(path).with_context(|| format!("cannot read {}", path.display()))?.len();
    if size > MAX_WALLPAPER_BYTES {
        bail!("the image is {} MiB; the limit is {} MiB", size / (1024 * 1024), MAX_WALLPAPER_BYTES / (1024 * 1024));
    }
    let bytes = std::fs::read(path).with_context(|| format!("cannot read {}", path.display()))?;
    let Some((mime, ext)) = sniff_image(&bytes) else { bail!("not a PNG, JPEG or WebP image") };
    Ok((bytes, mime, ext))
}

fn data_url(mime: &str, bytes: &[u8]) -> String {
    format!("data:{mime};base64,{}", base64::engine::general_purpose::STANDARD.encode(bytes))
}

/// The configured wallpaper as a `data:` URL.
fn load_wallpaper(path: &Path) -> Result<String> {
    let (bytes, mime, _) = read_image(path)?;
    Ok(data_url(mime, &bytes))
}

/// Copy `source` to `dir/wallpaper.<ext>` (atomically, replacing any earlier
/// copy) and return the new path with the image as a `data:` URL.
fn install_wallpaper(source: &Path, dir: &Path) -> Result<(PathBuf, String)> {
    let (bytes, mime, ext) = read_image(source)?;
    std::fs::create_dir_all(dir).with_context(|| format!("cannot create {}", dir.display()))?;
    let dest = dir.join(format!("{WALLPAPER_STEM}.{ext}"));
    let tmp = dir.join(format!(".{WALLPAPER_STEM}.tmp"));
    std::fs::write(&tmp, &bytes).with_context(|| format!("cannot write {}", tmp.display()))?;
    std::fs::rename(&tmp, &dest).with_context(|| format!("cannot write {}", dest.display()))?;
    remove_wallpapers(dir, Some(&dest));
    Ok((dest, data_url(mime, &bytes)))
}

/// Delete Prism's wallpaper copies in `dir`, except `keep`.
fn remove_wallpapers(dir: &Path, keep: Option<&Path>) {
    for ext in WALLPAPER_EXTENSIONS {
        let path = dir.join(format!("{WALLPAPER_STEM}.{ext}"));
        if Some(path.as_path()) != keep {
            let _ = std::fs::remove_file(path);
        }
    }
}

impl App {
    /// Load the saved wallpaper into the engine (at startup, before any tab
    /// exists, so the first New Tab already shows it). A missing file only
    /// means the page falls back to the default theme; the setting is kept.
    pub(super) fn load_saved_wallpaper(&self) {
        let Some(path) = self.config.borrow().appearance.newtab_wallpaper_path.clone() else { return };
        match load_wallpaper(Path::new(&path)) {
            Ok(url) => self.engine.borrow_mut().set_newtab_wallpaper(Some(url.into())),
            Err(err) => eprintln!("prism: New Tab wallpaper unavailable: {err:#}"),
        }
    }

    /// Push the configured look to the engine (and open New Tab pages).
    pub(super) fn push_newtab_look(&self) {
        let look = newtab_look(&self.config.borrow());
        self.engine.borrow_mut().set_newtab_look(look);
    }

    pub(super) fn newtab_action(&self, tab: i32, action: NewTabAction) {
        // Only Prism's own New Tab page may change these settings.
        if !self.engine.borrow().is_start_page(tab) {
            return;
        }
        match action {
            NewTabAction::Theme(NewTabTheme::CustomImage) if self.config.borrow().appearance.newtab_wallpaper_path.is_none() => {
                self.choose_wallpaper();
            }
            NewTabAction::Theme(theme) => {
                self.update_config(|c| c.appearance.newtab_theme = theme);
                self.push_newtab_look();
            }
            NewTabAction::Dim(dim) => {
                self.update_config(|c| c.appearance.newtab_wallpaper_dim = dim);
                self.push_newtab_look();
            }
            NewTabAction::ChooseWallpaper => self.choose_wallpaper(),
            NewTabAction::ResetWallpaper => self.reset_wallpaper(),
            NewTabAction::Rows(rows) => {
                self.update_config(|c| c.appearance.newtab_shortcut_rows = rows);
                self.push_newtab_look();
                self.refresh_newtab_sites();
            }
            NewTabAction::Weather { enabled, city } => {
                self.update_config(|c| {
                    c.appearance.newtab_weather_enabled = enabled;
                    if !city.is_empty() {
                        c.appearance.newtab_weather_city = city;
                    }
                });
                self.push_newtab_look();
                self.refresh_weather(true);
            }
            NewTabAction::AddShortcut { url, title } => self.add_shortcut(&url, &title),
            NewTabAction::Pin { slot, url, title } => self.pin_shortcut(slot, &url, &title),
            NewTabAction::Unpin { slot } => self.unpin_shortcut(slot),
            NewTabAction::Remove { slot, url } => self.remove_shortcut(slot, &url),
        }
    }

    fn choose_wallpaper(&self) {
        // One dialog at a time.
        if self.wallpaper_dialog_open.replace(true) {
            return;
        }
        let dir = data_dir();
        let start = dirs::picture_dir().or_else(dirs::home_dir);
        self.rt.spawn(async move {
            let mut dialog = rfd::AsyncFileDialog::new()
                .set_title("Choose a New Tab background")
                .add_filter("Images", &["png", "jpg", "jpeg", "webp"]);
            if let Some(start) = &start {
                dialog = dialog.set_directory(start);
            }
            let picked = dialog.pick_file().await.map(|h| h.path().to_path_buf());
            let result = match picked {
                None => None,
                Some(source) => Some(
                    tokio::task::spawn_blocking(move || install_wallpaper(&source, &dir))
                        .await
                        .map_err(anyhow::Error::from)
                        .and_then(|r| r),
                ),
            };
            post(move |app, _| {
                app.wallpaper_dialog_open.set(false);
                match result {
                    None => {}
                    Some(Ok((path, url))) => app.wallpaper_installed(path, url),
                    Some(Err(err)) => app.banner(&format!("Could not use that image: {err:#}"), true, Some(8)),
                }
            });
        });
    }

    fn wallpaper_installed(&self, path: PathBuf, url: String) {
        self.update_config(|c| {
            c.appearance.newtab_wallpaper_path = Some(path.display().to_string());
            c.appearance.newtab_theme = NewTabTheme::CustomImage;
        });
        let url: Rc<str> = url.into();
        self.engine.borrow_mut().set_newtab_wallpaper(Some(url));
        self.push_newtab_look();
    }

    fn reset_wallpaper(&self) {
        remove_wallpapers(&data_dir(), None);
        self.update_config(|c| {
            c.appearance.newtab_wallpaper_path = None;
            if c.appearance.newtab_theme == NewTabTheme::CustomImage {
                c.appearance.newtab_theme = NewTabTheme::Default;
            }
        });
        self.engine.borrow_mut().set_newtab_wallpaper(None);
        self.push_newtab_look();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const PNG: &[u8] = b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR";

    #[test]
    fn images_are_recognised_by_content() {
        assert_eq!(sniff_image(PNG), Some(("image/png", "png")));
        assert_eq!(sniff_image(&[0xFF, 0xD8, 0xFF, 0xE0]), Some(("image/jpeg", "jpg")));
        assert_eq!(sniff_image(b"RIFF\x10\0\0\0WEBPVP8 "), Some(("image/webp", "webp")));
        assert_eq!(sniff_image(b"<svg xmlns="), None);
        assert_eq!(sniff_image(b"RIFF\x10\0\0\0WAVE"), None);
        assert_eq!(data_url("image/png", b"hi"), "data:image/png;base64,aGk=");
    }

    #[test]
    fn install_copies_replaces_and_resets() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("photo.JPEG");
        std::fs::write(&src, PNG).unwrap(); // a PNG with a misleading name
        let store = dir.path().join("prism");
        std::fs::create_dir_all(&store).unwrap();
        std::fs::write(store.join("wallpaper.jpg"), b"old").unwrap();

        let (path, url) = install_wallpaper(&src, &store).unwrap();
        assert_eq!(path, store.join("wallpaper.png"));
        assert_eq!(std::fs::read(&path).unwrap(), PNG);
        assert!(url.starts_with("data:image/png;base64,"));
        assert!(!store.join("wallpaper.jpg").exists(), "the previous copy is replaced");
        assert_eq!(load_wallpaper(&path).unwrap(), url);

        // Choosing the installed copy again must not lose it.
        let (again, _) = install_wallpaper(&path, &store).unwrap();
        assert_eq!(std::fs::read(again).unwrap(), PNG);

        let text = dir.path().join("notes.png");
        std::fs::write(&text, b"hello").unwrap();
        assert!(install_wallpaper(&text, &store).is_err());

        remove_wallpapers(&store, None);
        assert!(!path.exists());
    }

    #[test]
    fn look_carries_theme_dim_and_accent() {
        let mut config = Config::default();
        config.appearance.newtab_theme = NewTabTheme::Midnight;
        config.appearance.newtab_wallpaper_dim = 0.5;
        config.appearance.newtab_shortcut_rows = 2;
        let look = newtab_look(&config);
        assert_eq!(look.theme, NewTabTheme::Midnight);
        assert_eq!(look.dim, 0.5);
        assert_eq!((look.rows, look.weather_enabled, look.weather_city.as_str()), (2, false, "Denizli"));
        assert!(look.light.primary.starts_with('#') && look.light.primary.len() == 7);
        assert_ne!(look.light.primary, look.dark.primary);
    }
}
