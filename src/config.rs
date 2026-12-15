//! Unified persistent configuration: `~/.config/prism/config.toml`.
//!
//! Older releases stored the theme in `~/.config/prism/theme` and the container
//! rules in `~/.config/prism/hybrid-router.json`. [`Config::load`] folds those
//! into the TOML file on first start and renames them to `*.migrated`.
//! Saves are atomic: write a sibling temp file, fsync, `rename(2)`.

use std::io::Write as _;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

use crate::browser::hybrid_router::DEFAULT_DOMAINS;

/// Built-in search engines (`%s` is replaced by the URL-encoded query).
pub const SEARCH_ENGINES: [(&str, &str); 6] = [
    ("DuckDuckGo", "https://duckduckgo.com/?q=%s"),
    ("Google", "https://www.google.com/search?q=%s"),
    ("Bing", "https://www.bing.com/search?q=%s"),
    ("Brave Search", "https://search.brave.com/search?q=%s"),
    ("Startpage", "https://www.startpage.com/do/search?q=%s"),
    ("Ecosia", "https://www.ecosia.org/search?q=%s"),
];

/// Material 3 seed colours offered as accent swatches.
pub const ACCENT_SWATCHES: [&str; 7] = ["#6750A4", "#0061A4", "#006E1C", "#006A6A", "#8B5000", "#B4006A", "#BA1A1A"];

/// Zoom steps used by Ctrl+=/Ctrl+- and the default-zoom selector.
pub const ZOOM_LEVELS: [f64; 11] = [0.5, 0.67, 0.75, 0.8, 0.9, 1.0, 1.1, 1.25, 1.5, 1.75, 2.0];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum StartupMode {
    #[default]
    NewTab,
    Restore,
    Custom,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum ThemeMode {
    #[default]
    System,
    Dark,
    Light,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct General {
    pub search_engine_name: String,
    pub search_engine_url: String,
    pub startup_mode: StartupMode,
    pub homepage_url: String,
    pub show_home_button: bool,
    pub show_bookmarks_bar: bool,
}

impl Default for General {
    fn default() -> Self {
        Self {
            search_engine_name: SEARCH_ENGINES[0].0.into(),
            search_engine_url: SEARCH_ENGINES[0].1.into(),
            startup_mode: StartupMode::NewTab,
            homepage_url: String::new(),
            show_home_button: false,
            show_bookmarks_bar: true,
        }
    }
}

/// Background style of the built-in New Tab page.
///
/// Unknown names in a hand-edited file fall back to `default` instead of
/// invalidating the whole configuration.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case", from = "String")]
pub enum NewTabTheme {
    #[default]
    Default,
    OledBlack,
    TonalGradient,
    Midnight,
    ForestSlate,
    /// The image at `newtab_wallpaper_path`, under a dim overlay.
    CustomImage,
}

impl NewTabTheme {
    pub const ALL: [NewTabTheme; 6] = [
        NewTabTheme::Default,
        NewTabTheme::OledBlack,
        NewTabTheme::TonalGradient,
        NewTabTheme::Midnight,
        NewTabTheme::ForestSlate,
        NewTabTheme::CustomImage,
    ];

    /// The name used in `config.toml` and by the New Tab page.
    pub fn id(self) -> &'static str {
        match self {
            NewTabTheme::Default => "default",
            NewTabTheme::OledBlack => "oled_black",
            NewTabTheme::TonalGradient => "tonal_gradient",
            NewTabTheme::Midnight => "midnight",
            NewTabTheme::ForestSlate => "forest_slate",
            NewTabTheme::CustomImage => "custom_image",
        }
    }

    pub fn from_id(id: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|t| t.id() == id.trim())
    }
}

impl From<String> for NewTabTheme {
    fn from(id: String) -> Self {
        Self::from_id(&id).unwrap_or_default()
    }
}

/// Default and upper bound of the dim overlay over a New Tab wallpaper.
pub const NEWTAB_DIM_DEFAULT: f32 = 0.35;
pub const NEWTAB_DIM_MAX: f32 = 0.85;

/// Clamp a dim value into `0..=NEWTAB_DIM_MAX` (NaN → default).
pub fn clamp_dim(dim: f32) -> f32 {
    if dim.is_nan() { NEWTAB_DIM_DEFAULT } else { dim.clamp(0.0, NEWTAB_DIM_MAX) }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Appearance {
    pub theme_mode: ThemeMode,
    pub accent_hex: String,
    pub default_zoom: f64,
    pub compact_tabs: bool,
    pub newtab_theme: NewTabTheme,
    /// Prism's own copy of the chosen image (`~/.local/share/prism/wallpaper.<ext>`).
    pub newtab_wallpaper_path: Option<String>,
    /// Opacity of the black overlay over the wallpaper, `0.0..=0.85`.
    pub newtab_wallpaper_dim: f32,
    /// Rows of shortcut tiles on the New Tab page (1 or 2, eight per row).
    pub newtab_shortcut_rows: u8,
    /// Show the weather card on the New Tab page (queries Open-Meteo).
    pub newtab_weather_enabled: bool,
    /// City for the weather card.
    pub newtab_weather_city: String,
}

/// Default weather city and its length cap.
pub const NEWTAB_WEATHER_CITY_DEFAULT: &str = "Denizli";
pub const NEWTAB_WEATHER_CITY_MAX: usize = 80;

impl Default for Appearance {
    fn default() -> Self {
        Self {
            theme_mode: ThemeMode::System,
            accent_hex: ACCENT_SWATCHES[0].into(),
            default_zoom: 1.0,
            compact_tabs: false,
            newtab_theme: NewTabTheme::Default,
            newtab_wallpaper_path: None,
            newtab_wallpaper_dim: NEWTAB_DIM_DEFAULT,
            newtab_shortcut_rows: 1,
            newtab_weather_enabled: false,
            newtab_weather_city: NEWTAB_WEATHER_CITY_DEFAULT.into(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Privacy {
    pub adblock_enabled: bool,
    pub https_only: bool,
    pub do_not_track: bool,
    pub clear_on_exit: bool,
}

impl Default for Privacy {
    fn default() -> Self {
        Self { adblock_enabled: true, https_only: false, do_not_track: false, clear_on_exit: false }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Downloads {
    pub download_dir: PathBuf,
    pub ask_where_to_save: bool,
}

impl Default for Downloads {
    fn default() -> Self {
        let dir = dirs::download_dir()
            .or_else(|| dirs::home_dir().map(|h| h.join("Downloads")))
            .unwrap_or_else(std::env::temp_dir);
        Self { download_dir: dir, ask_where_to_save: false }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Hybrid {
    pub auto_redirect_domains: Vec<String>,
    /// Show an "Open in container" banner instead of launching automatically.
    pub prompt_before_handoff: bool,
    /// Explicit Chromium-family binary; `None` means auto-detect.
    pub custom_container_binary: Option<String>,
    /// Extra flags for the container browser (carried over from hybrid-router.json).
    pub extra_args: Vec<String>,
}

impl Default for Hybrid {
    fn default() -> Self {
        Self {
            auto_redirect_domains: DEFAULT_DOMAINS.iter().map(|d| d.to_string()).collect(),
            prompt_before_handoff: false,
            custom_container_binary: None,
            extra_args: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct EngineConfig {
    pub hardware_acceleration: bool,
    pub custom_user_agent: Option<String>,
}

impl Default for EngineConfig {
    fn default() -> Self {
        Self { hardware_acceleration: true, custom_user_agent: None }
    }
}

/// Global switches of the extension system; each item's own state lives in `prism.db`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Extensions {
    pub userscripts_enabled: bool,
    pub userstyles_enabled: bool,
    /// Offer to install `*.user.js` / `*.user.css` links instead of showing their source.
    pub install_from_web: bool,
    /// Subscribed filter lists are re-downloaded after this many hours
    /// (sooner if a list's own `! Expires:` says so).
    pub filter_update_interval_hours: u32,
}

impl Default for Extensions {
    fn default() -> Self {
        Self { userscripts_enabled: true, userstyles_enabled: true, install_from_web: true, filter_update_interval_hours: 96 }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct Config {
    pub general: General,
    pub appearance: Appearance,
    pub privacy: Privacy,
    pub downloads: Downloads,
    pub hybrid: Hybrid,
    pub engine: EngineConfig,
    pub extensions: Extensions,
}

impl Config {
    pub fn dir() -> PathBuf {
        dirs::config_dir().unwrap_or_else(|| PathBuf::from(".config")).join("prism")
    }

    pub fn path() -> PathBuf {
        Self::dir().join("config.toml")
    }

    /// Load (or create and migrate) the user's configuration. Never fails:
    /// an unreadable file is backed up and replaced with defaults.
    pub fn load() -> Self {
        Self::load_from(&Self::dir())
    }

    pub fn load_from(dir: &Path) -> Self {
        let path = dir.join("config.toml");
        if let Ok(text) = std::fs::read_to_string(&path) {
            match toml::from_str::<Config>(&text) {
                Ok(cfg) => return cfg.normalized(),
                Err(err) => {
                    eprintln!("prism: {} is invalid ({err}); starting from defaults", path.display());
                    let _ = std::fs::rename(&path, dir.join("config.toml.invalid"));
                }
            }
        }
        let mut cfg = Config::default();
        let migrated = cfg.migrate_legacy(dir);
        if let Err(err) = cfg.save_to(dir) {
            eprintln!("prism: could not write {}: {err:#}", path.display());
        } else if migrated {
            for legacy in ["theme", "hybrid-router.json"] {
                let old = dir.join(legacy);
                if old.exists() {
                    let _ = std::fs::rename(&old, dir.join(format!("{legacy}.migrated")));
                }
            }
        }
        cfg
    }

    /// Fold pre-0.2 files into this config. Returns true if anything was found.
    fn migrate_legacy(&mut self, dir: &Path) -> bool {
        let mut found = false;
        if let Ok(theme) = std::fs::read_to_string(dir.join("theme")) {
            found = true;
            self.appearance.theme_mode = match theme.trim() {
                "light" => ThemeMode::Light,
                "dark" => ThemeMode::Dark,
                _ => ThemeMode::System,
            };
        }
        if let Ok(text) = std::fs::read_to_string(dir.join("hybrid-router.json")) {
            #[derive(Deserialize)]
            struct Legacy {
                #[serde(default)]
                domains: Option<Vec<String>>,
                #[serde(default)]
                auto_handoff_on_detection: Option<bool>,
                #[serde(default)]
                extra_args: Option<Vec<String>>,
            }
            if let Ok(legacy) = serde_json::from_str::<Legacy>(&text) {
                found = true;
                if let Some(d) = legacy.domains {
                    self.hybrid.auto_redirect_domains = d;
                }
                if let Some(auto) = legacy.auto_handoff_on_detection {
                    self.hybrid.prompt_before_handoff = !auto;
                }
                if let Some(a) = legacy.extra_args {
                    self.hybrid.extra_args = a;
                }
            }
        }
        found
    }

    fn normalized(mut self) -> Self {
        if !(0.25..=5.0).contains(&self.appearance.default_zoom) {
            self.appearance.default_zoom = 1.0;
        }
        if !self.general.search_engine_url.contains("%s") {
            self.general.search_engine_url = SEARCH_ENGINES[0].1.into();
            self.general.search_engine_name = SEARCH_ENGINES[0].0.into();
        }
        if parse_hex_color(&self.appearance.accent_hex).is_none() {
            self.appearance.accent_hex = ACCENT_SWATCHES[0].into();
        }
        let appearance = &mut self.appearance;
        appearance.newtab_wallpaper_dim = clamp_dim(appearance.newtab_wallpaper_dim);
        appearance.newtab_shortcut_rows = appearance.newtab_shortcut_rows.clamp(1, 2);
        let city: String = appearance.newtab_weather_city.trim().chars().take(NEWTAB_WEATHER_CITY_MAX).collect();
        appearance.newtab_weather_city = if city.is_empty() { NEWTAB_WEATHER_CITY_DEFAULT.into() } else { city };
        appearance.newtab_wallpaper_path = appearance.newtab_wallpaper_path.take().filter(|p| !p.trim().is_empty());
        if appearance.newtab_theme == NewTabTheme::CustomImage && appearance.newtab_wallpaper_path.is_none() {
            appearance.newtab_theme = NewTabTheme::Default;
        }
        self.engine.custom_user_agent = self.engine.custom_user_agent.filter(|ua| !ua.trim().is_empty());
        self.hybrid.custom_container_binary = self.hybrid.custom_container_binary.filter(|b| !b.trim().is_empty());
        self
    }

    pub fn save(&self) -> Result<()> {
        self.save_to(&Self::dir())
    }

    pub fn save_to(&self, dir: &Path) -> Result<()> {
        std::fs::create_dir_all(dir).with_context(|| format!("cannot create {}", dir.display()))?;
        let text = toml::to_string_pretty(self).context("cannot serialise config")?;
        let path = dir.join("config.toml");
        let tmp = dir.join(".config.toml.tmp");
        {
            let mut f = std::fs::File::create(&tmp)?;
            f.write_all(b"# Prism configuration. Edited by Settings; safe to edit by hand while Prism is closed.\n\n")?;
            f.write_all(text.as_bytes())?;
            f.sync_all()?;
        }
        std::fs::rename(&tmp, &path).with_context(|| format!("cannot replace {}", path.display()))?;
        Ok(())
    }

    /// Build a search URL for `query` from the configured template.
    pub fn search_url(&self, query: &str) -> String {
        let encoded: String = url::form_urlencoded::byte_serialize(query.as_bytes()).collect();
        self.general.search_engine_url.replace("%s", &encoded)
    }

    /// Index into [`SEARCH_ENGINES`], or `SEARCH_ENGINES.len()` for a custom engine.
    pub fn search_engine_index(&self) -> usize {
        SEARCH_ENGINES
            .iter()
            .position(|(_, url)| *url == self.general.search_engine_url)
            .unwrap_or(SEARCH_ENGINES.len())
    }

    pub fn zoom_index(&self) -> usize {
        nearest_zoom_index(self.appearance.default_zoom)
    }
}

pub fn nearest_zoom_index(zoom: f64) -> usize {
    ZOOM_LEVELS
        .iter()
        .enumerate()
        .min_by(|a, b| (a.1 - zoom).abs().total_cmp(&(b.1 - zoom).abs()))
        .map(|(i, _)| i)
        .unwrap_or(5)
}

/// `#RRGGBB` → (r, g, b).
pub fn parse_hex_color(hex: &str) -> Option<(u8, u8, u8)> {
    let h = hex.trim().trim_start_matches('#');
    if h.len() != 6 || !h.chars().all(|c| c.is_ascii_hexdigit()) {
        return None;
    }
    let v = u32::from_str_radix(h, 16).ok()?;
    Some(((v >> 16) as u8, (v >> 8) as u8, v as u8))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip_and_defaults() {
        let dir = tempfile::tempdir().unwrap();
        let mut cfg = Config::load_from(dir.path());
        assert_eq!(cfg, Config::default());
        cfg.privacy.https_only = true;
        cfg.engine.custom_user_agent = Some("Test/1".into());
        cfg.save_to(dir.path()).unwrap();
        let again = Config::load_from(dir.path());
        assert!(again.privacy.https_only);
        assert_eq!(again.engine.custom_user_agent.as_deref(), Some("Test/1"));
    }

    #[test]
    fn migrates_legacy_files() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("theme"), "light\n").unwrap();
        std::fs::write(
            dir.path().join("hybrid-router.json"),
            r#"{"domains":["example.org"],"auto_handoff_on_detection":false,"extra_args":["--x"]}"#,
        )
        .unwrap();
        let cfg = Config::load_from(dir.path());
        assert_eq!(cfg.appearance.theme_mode, ThemeMode::Light);
        assert_eq!(cfg.hybrid.auto_redirect_domains, vec!["example.org".to_string()]);
        assert!(cfg.hybrid.prompt_before_handoff);
        assert!(dir.path().join("config.toml").exists());
        assert!(dir.path().join("theme.migrated").exists());
        assert!(!dir.path().join("hybrid-router.json").exists());
    }

    #[test]
    fn partial_file_and_search() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("config.toml"), "[general]\nsearch_engine_url = \"https://s.test/?q=%s\"\n").unwrap();
        let cfg = Config::load_from(dir.path());
        assert!(cfg.privacy.adblock_enabled, "missing sections fall back to defaults");
        assert!(cfg.extensions.userscripts_enabled && cfg.extensions.install_from_web);
        assert_eq!(cfg.extensions.filter_update_interval_hours, 96);
        assert_eq!(cfg.search_url("a b&c"), "https://s.test/?q=a+b%26c");
        assert_eq!(cfg.search_engine_index(), SEARCH_ENGINES.len());
    }

    #[test]
    fn newtab_appearance_is_lenient_and_clamped() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("config.toml"),
            "[appearance]\nnewtab_theme = \"neon\"\nnewtab_wallpaper_dim = 3.0\naccent_hex = \"#0061A4\"\n",
        )
        .unwrap();
        let cfg = Config::load_from(dir.path());
        assert_eq!(cfg.appearance.newtab_theme, NewTabTheme::Default, "unknown theme falls back");
        assert_eq!(cfg.appearance.accent_hex, "#0061A4", "the rest of the file survives");
        assert_eq!(cfg.appearance.newtab_wallpaper_dim, NEWTAB_DIM_MAX);

        std::fs::write(
            dir.path().join("config.toml"),
            "[appearance]\nnewtab_shortcut_rows = 9\nnewtab_weather_city = \"  \"\n",
        )
        .unwrap();
        let cfg = Config::load_from(dir.path());
        assert_eq!(cfg.appearance.newtab_shortcut_rows, 2, "rows are clamped to 1..=2");
        assert_eq!(cfg.appearance.newtab_weather_city, NEWTAB_WEATHER_CITY_DEFAULT, "an empty city falls back");
        assert!(!cfg.appearance.newtab_weather_enabled, "the weather widget is off by default");
        std::fs::write(dir.path().join("config.toml"), "[appearance]\nnewtab_shortcut_rows = 0\n").unwrap();
        assert_eq!(Config::load_from(dir.path()).appearance.newtab_shortcut_rows, 1);

        // A custom-image theme without an image is not kept.
        std::fs::write(dir.path().join("config.toml"), "[appearance]\nnewtab_theme = \"custom_image\"\n").unwrap();
        assert_eq!(Config::load_from(dir.path()).appearance.newtab_theme, NewTabTheme::Default);

        let mut cfg = Config::default();
        cfg.appearance.newtab_theme = NewTabTheme::CustomImage;
        cfg.appearance.newtab_wallpaper_path = Some("/w/wallpaper.png".into());
        cfg.appearance.newtab_wallpaper_dim = 0.5;
        cfg.save_to(dir.path()).unwrap();
        let text = std::fs::read_to_string(dir.path().join("config.toml")).unwrap();
        assert!(text.contains("newtab_theme = \"custom_image\""), "{text}");
        assert_eq!(Config::load_from(dir.path()), cfg);
        for theme in NewTabTheme::ALL {
            assert_eq!(NewTabTheme::from_id(theme.id()), Some(theme));
        }
        assert!(clamp_dim(f32::NAN) == NEWTAB_DIM_DEFAULT && clamp_dim(-1.0) == 0.0);
    }

    #[test]
    fn zoom_and_colors() {
        assert_eq!(ZOOM_LEVELS[nearest_zoom_index(1.24)], 1.25);
        assert_eq!(parse_hex_color("#6750A4"), Some((0x67, 0x50, 0xA4)));
        assert_eq!(parse_hex_color("nope"), None);
    }
}
