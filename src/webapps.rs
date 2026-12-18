//! Sites installed as desktop apps: a `.desktop` entry that starts
//! `prism --app=<url>`, and an icon beside it.
//!
//! The entries themselves are the list of installed apps; there is no second
//! record to fall out of step with what the desktop shows.

use std::io::Cursor;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use image::imageops::FilterType;
use image::{ImageFormat, ImageReader, Limits, RgbaImage};
use serde_json::Value;
use sha2::{Digest, Sha256};

pub const PREFIX: &str = "prism-app-";
pub const ICON_SIZE: u32 = 256;
pub const MAX_ICON_BYTES: usize = 4 * 1024 * 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WebApp {
    /// Names the files and is the window's application id.
    pub id: String,
    pub name: String,
    pub url: String,
    pub profile: String,
}

#[derive(Clone)]
pub enum Icon {
    /// A square 256×256 PNG.
    Png(Vec<u8>),
    Svg(Vec<u8>),
}

/// An address an app window may be started with.
pub fn app_url(url: &str) -> Result<String> {
    let parsed = url::Url::parse(url.trim()).with_context(|| format!("{url:?} is not an address"))?;
    if !matches!(parsed.scheme(), "http" | "https") || parsed.host_str().is_none() {
        bail!("an app needs an http or https address");
    }
    Ok(parsed.into())
}

/// The same site in the same profile is the same app; another profile another one.
pub fn app_id(url: &str, profile: &str) -> String {
    let host: String = crate::services::host_of(url)
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .take(40)
        .collect();
    let digest = Sha256::digest(format!("{url}\0{profile}").as_bytes());
    let hash: String = digest.iter().take(4).map(|b| format!("{b:02x}")).collect();
    format!("{PREFIX}{}-{hash}", host.trim_matches('-'))
}

fn valid_id(id: &str) -> bool {
    id.strip_prefix(PREFIX).is_some_and(|rest| !rest.is_empty() && rest.len() <= 64 && rest.chars().all(|c| c.is_ascii_alphanumeric() || c == '-'))
}

/// One line, printable, short enough for a launcher.
pub fn clean_name(name: &str) -> String {
    let name: String = name.chars().map(|c| if c.is_control() { ' ' } else { c }).collect();
    name.split_whitespace().collect::<Vec<_>>().join(" ").chars().take(60).collect()
}

/// Quote one argument of an `Exec=` line. Two layers, per the desktop entry
/// specification: the quoted argument, then the string value it sits in.
fn exec_argument(argument: &str) -> String {
    let mut quoted = String::from("\"");
    for c in argument.chars() {
        match c {
            '"' | '`' | '$' => {
                quoted.push_str("\\\\");
                quoted.push(c);
            }
            '\\' => quoted.push_str("\\\\\\\\"),
            '%' => quoted.push_str("%%"),
            _ => quoted.push(c),
        }
    }
    quoted.push('"');
    quoted
}

fn value(text: &str) -> String {
    text.replace('\\', "\\\\")
}

fn unvalue(text: &str) -> String {
    text.replace("\\\\", "\\")
}

fn entry_text(exec: &Path, app: &WebApp) -> String {
    format!(
        "[Desktop Entry]\nType=Application\nName={name}\nComment={comment}\n\
         Exec={exe} {url} {profile}\nIcon={id}\nTerminal=false\nStartupNotify=true\nStartupWMClass={id}\n\
         Categories=Network;\nX-Prism-URL={app_url}\nX-Prism-Profile={raw_profile}\n",
        name = value(&app.name),
        comment = value(&format!("{} (Prism web app)", crate::services::host_of(&app.url))),
        exe = exec_argument(&exec.to_string_lossy()),
        url = exec_argument(&format!("--app={}", app.url)),
        profile = exec_argument(&format!("--profile={}", app.profile)),
        id = app.id,
        app_url = value(&app.url),
        raw_profile = value(&app.profile),
    )
}

fn entry_path(data: &Path, id: &str) -> PathBuf {
    data.join("applications").join(format!("{id}.desktop"))
}

pub fn icon_paths(data: &Path, id: &str) -> [PathBuf; 2] {
    let hicolor = data.join("icons/hicolor");
    [hicolor.join(format!("256x256/apps/{id}.png")), hicolor.join(format!("scalable/apps/{id}.svg"))]
}

/// Write the entry and the icon under `data` (`~/.local/share`).
pub fn install(data: &Path, exec: &Path, app: &WebApp, icon: &Icon) -> Result<()> {
    if !valid_id(&app.id) || app.name.is_empty() || app.name != clean_name(&app.name) {
        bail!("the app needs a name");
    }
    if app_url(&app.url)? != app.url {
        bail!("the address is not in its normal form");
    }
    let [png, svg] = icon_paths(data, &app.id);
    let (path, bytes, other) = match icon {
        Icon::Png(bytes) => (png, bytes, svg),
        Icon::Svg(bytes) => (svg, bytes, png),
    };
    crate::profiles::write_atomic(&path, bytes)?;
    let _ = std::fs::remove_file(other);
    crate::profiles::write_atomic(&entry_path(data, &app.id), entry_text(exec, app).as_bytes())
}

fn parse_entry(id: &str, text: &str) -> Option<WebApp> {
    let field = |key: &str| text.lines().find_map(|l| l.strip_prefix(key)?.strip_prefix('=')).map(unvalue);
    Some(WebApp { id: id.to_string(), name: field("Name")?, url: field("X-Prism-URL")?, profile: field("X-Prism-Profile")? })
}

/// The installed apps, by name.
pub fn list(data: &Path) -> Vec<WebApp> {
    let mut apps: Vec<WebApp> = std::fs::read_dir(data.join("applications"))
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|entry| {
            let file = entry.file_name().into_string().ok()?;
            let id = file.strip_suffix(".desktop").filter(|id| valid_id(id))?;
            parse_entry(id, &std::fs::read_to_string(entry.path()).ok()?)
        })
        .collect();
    apps.sort_by_key(|a| (a.name.to_lowercase(), a.id.clone()));
    apps
}

pub fn uninstall(data: &Path, id: &str) -> Result<()> {
    if !valid_id(id) {
        bail!("this is not an app of Prism");
    }
    std::fs::remove_file(entry_path(data, id)).context("the app is not installed")?;
    for icon in icon_paths(data, id) {
        let _ = std::fs::remove_file(icon);
    }
    Ok(())
}

/// Decode PNG, ICO, JPEG or WebP and fit it into the launcher icon's square canvas.
pub fn launcher_canvas(bytes: &[u8]) -> Result<RgbaImage> {
    if bytes.is_empty() || bytes.len() > MAX_ICON_BYTES {
        bail!("the icon is empty or too large");
    }
    let mut reader = ImageReader::new(Cursor::new(bytes)).with_guessed_format().context("unreadable icon")?;
    let mut limits = Limits::default();
    limits.max_image_width = Some(4096);
    limits.max_image_height = Some(4096);
    limits.max_alloc = Some(128 * 1024 * 1024);
    reader.limits(limits);
    fit_canvas(reader.decode().context("undecodable icon")?.to_rgba8())
}

/// Centre `source` in a transparent 256×256 square, scaled to fit.
pub fn fit_canvas(source: RgbaImage) -> Result<RgbaImage> {
    let (w, h) = source.dimensions();
    if w == 0 || h == 0 {
        bail!("the icon is empty");
    }
    let scale = f64::from(ICON_SIZE) / f64::from(w.max(h));
    let fit = |edge: u32| ((f64::from(edge) * scale).round() as u32).clamp(1, ICON_SIZE);
    let (nw, nh) = (fit(w), fit(h));
    let fitted = image::imageops::resize(&source, nw, nh, FilterType::Lanczos3);
    let mut canvas = RgbaImage::new(ICON_SIZE, ICON_SIZE);
    image::imageops::overlay(&mut canvas, &fitted, i64::from((ICON_SIZE - nw) / 2), i64::from((ICON_SIZE - nh) / 2));
    Ok(canvas)
}

/// The launcher icon as the PNG file written beside the desktop entry.
pub fn encode_png(canvas: &RgbaImage) -> Result<Vec<u8>> {
    let mut out = Vec::new();
    canvas.write_to(&mut Cursor::new(&mut out), ImageFormat::Png)?;
    Ok(out)
}

/// What Prism takes from a Web App Manifest.
#[derive(Debug, Default, PartialEq)]
pub struct Manifest {
    pub name: String,
    /// Where the app starts; only an address of the manifest's own site counts.
    pub start_url: Option<String>,
    /// Icon addresses, the best first.
    pub icons: Vec<String>,
}

/// Read a manifest fetched from `manifest_url` for the page at `page_url`.
pub fn parse_manifest(json: &str, manifest_url: &str, page_url: &str) -> Manifest {
    let Ok(value) = serde_json::from_str::<Value>(json.trim_start_matches('\u{feff}')) else { return Manifest::default() };
    let base = url::Url::parse(manifest_url).or_else(|_| url::Url::parse(page_url));
    let Ok(base) = base else { return Manifest::default() };
    let page = url::Url::parse(page_url).ok();
    let name = ["name", "short_name"].iter().filter_map(|k| value[*k].as_str()).map(clean_name).find(|n| !n.is_empty()).unwrap_or_default();
    let start_url = value["start_url"]
        .as_str()
        .filter(|s| !s.is_empty())
        .and_then(|s| base.join(s).ok())
        .filter(|u| page.as_ref().is_some_and(|p| p.origin() == u.origin()))
        .and_then(|u| app_url(u.as_str()).ok());
    let mut icons: Vec<(u32, usize, String)> = value["icons"]
        .as_array()
        .into_iter()
        .flatten()
        .enumerate()
        // "maskable" icons have margins that only make sense under a mask.
        .filter(|(_, i)| i["purpose"].as_str().is_none_or(|p| p.split_whitespace().any(|p| p == "any")))
        .filter_map(|(order, i)| {
            let url = base.join(i["src"].as_str()?).ok()?;
            let size = i["sizes"]
                .as_str()
                .unwrap_or_default()
                .split_whitespace()
                .filter_map(|s| s.split(['x', 'X']).next()?.parse::<u32>().ok())
                .max()
                .unwrap_or(0);
            Some((size, order, url.into()))
        })
        .collect();
    icons.sort_by(|a, b| b.0.cmp(&a.0).then(a.1.cmp(&b.1)));
    Manifest { name, start_url, icons: icons.into_iter().map(|(.., url)| url).collect() }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn png(w: u32, h: u32) -> Vec<u8> {
        let mut out = Vec::new();
        RgbaImage::from_pixel(w, h, image::Rgba([1, 2, 3, 255])).write_to(&mut Cursor::new(&mut out), ImageFormat::Png).unwrap();
        out
    }

    fn app() -> WebApp {
        let url = "https://hub.atk.pro/".to_string();
        WebApp { id: app_id(&url, "default"), name: "ATK Hub".into(), url, profile: "default".into() }
    }

    #[test]
    fn ids_are_stable_and_differ_per_profile() {
        let a = app_id("https://hub.atk.pro/", "default");
        assert_eq!(a, app_id("https://hub.atk.pro/", "default"));
        assert_ne!(a, app_id("https://hub.atk.pro/", "work"));
        assert!(a.starts_with("prism-app-hub-atk-pro-") && valid_id(&a));
        assert!(!valid_id("prism") && !valid_id("prism-app-../x") && !valid_id("prism-app-"));
    }

    #[test]
    fn entry_and_icon_are_written_listed_and_removed() {
        let dir = tempfile::tempdir().unwrap();
        let app = app();
        install(dir.path(), Path::new("/opt/My Apps/prism"), &app, &Icon::Png(encode_png(&launcher_canvas(&png(64, 32)).unwrap()).unwrap())).unwrap();
        let entry = std::fs::read_to_string(dir.path().join(format!("applications/{}.desktop", app.id))).unwrap();
        assert!(entry.contains("Name=ATK Hub\n"), "{entry}");
        assert!(entry.contains("Exec=\"/opt/My Apps/prism\" \"--app=https://hub.atk.pro/\" \"--profile=default\"\n"), "{entry}");
        assert!(entry.contains(&format!("StartupWMClass={}\n", app.id)));
        assert!(entry.contains(&format!("Icon={}\n", app.id)));
        let icon = dir.path().join(format!("icons/hicolor/256x256/apps/{}.png", app.id));
        let image = image::load_from_memory(&std::fs::read(&icon).unwrap()).unwrap();
        assert_eq!((image.width(), image.height()), (256, 256));
        assert_eq!(list(dir.path()), std::slice::from_ref(&app));

        uninstall(dir.path(), &app.id).unwrap();
        assert!(!icon.exists() && list(dir.path()).is_empty());
        assert!(uninstall(dir.path(), &app.id).is_err());
        assert!(uninstall(dir.path(), "prism").is_err(), "Prism's own entry is not an app");
    }

    #[test]
    fn names_and_addresses_cannot_add_lines_or_commands() {
        assert_eq!(clean_name("A\nExec=rm\t b"), "A Exec=rm b");
        assert_eq!(exec_argument(r#"a"b$c`d%e\f"#), r#""a\\"b\\$c\\`d%%e\\\\f""#);
        assert!(app_url("file:///etc/passwd").is_err() && app_url("javascript:1").is_err() && app_url("x").is_err());
        assert_eq!(app_url("https://a.test/a b\n").unwrap(), "https://a.test/a%20b");
        let dir = tempfile::tempdir().unwrap();
        let mut bad = app();
        bad.name = "x\nExec=y".into();
        assert!(install(dir.path(), Path::new("/p"), &bad, &Icon::Svg(Vec::new())).is_err());
    }

    #[test]
    fn a_manifest_gives_name_start_and_the_largest_icon() {
        let json = r#"{"name":"ATK HUB","start_url":"/app?x=1","icons":[
            {"src":"i48.png","sizes":"48x48"},{"src":"mask.png","sizes":"1024x1024","purpose":"maskable"},
            {"src":"/i512.png","sizes":"192x192 512x512","purpose":"any maskable"}]}"#;
        let m = parse_manifest(json, "https://hub.atk.pro/static/manifest.json", "https://hub.atk.pro/home");
        assert_eq!(m.name, "ATK HUB");
        assert_eq!(m.start_url.as_deref(), Some("https://hub.atk.pro/app?x=1"));
        assert_eq!(m.icons, ["https://hub.atk.pro/i512.png", "https://hub.atk.pro/static/i48.png"]);
        let foreign = parse_manifest(r#"{"start_url":"https://evil.test/"}"#, "https://a.test/m.json", "https://a.test/");
        assert_eq!(foreign.start_url, None);
        assert_eq!(parse_manifest("<html>", "https://a.test/m", "https://a.test/"), Manifest::default());
    }
}
