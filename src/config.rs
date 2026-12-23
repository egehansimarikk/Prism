//! The settings of one profile, stored as JSON in its database.
//!
//! Every field has a default that needs no attention: blocking, cookie-banner
//! rejection, https upgrades, session restore and tab sleeping are on.

use serde::{Deserialize, Serialize};
use std::path::PathBuf;

use crate::vault::auth::Reauth;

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
    NewTab,
    #[default]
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
    /// Reopen the last session's tabs when Prism starts.
    pub restore_session_on_startup: bool,
    /// What opens instead when the session is not restored (`Restore` counts as the New Tab page).
    pub startup_mode: StartupMode,
    /// Off: closing the last tab leaves a New Tab page in its place.
    pub close_window_with_last_tab: bool,
    pub homepage_url: String,
    pub show_home_button: bool,
    pub show_bookmarks_bar: bool,
}

impl Default for General {
    fn default() -> Self {
        Self {
            search_engine_name: SEARCH_ENGINES[0].0.into(),
            search_engine_url: SEARCH_ENGINES[0].1.into(),
            restore_session_on_startup: true,
            startup_mode: StartupMode::Restore,
            close_window_with_last_tab: true,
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
    /// Tabs in a side panel instead of a strip.
    pub vertical_tabs: bool,
    pub vertical_tabs_width: u32,
    /// Leave the title bar to the window system instead of drawing the window's
    /// minimise, maximise and close buttons in the tab bar.
    pub system_title_bar: bool,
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
            vertical_tabs: false,
            vertical_tabs_width: 260,
            system_title_bar: false,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Privacy {
    pub adblock_enabled: bool,
    /// Answer "reject" to cookie banners and hide the ones without that choice.
    pub reject_cookie_banners: bool,
    /// Try https first; fall back to http when a site does not offer it.
    pub https_upgrade: bool,
    pub do_not_track: bool,
    pub block_third_party_cookies: bool,
    pub clear_on_exit: bool,
    /// Filter lists switched on or off by the user, by list id.
    pub lists: std::collections::BTreeMap<String, bool>,
    pub custom_filters: String,
}

impl Default for Privacy {
    fn default() -> Self {
        Self {
            adblock_enabled: true,
            reject_cookie_banners: true,
            https_upgrade: true,
            do_not_track: false,
            block_third_party_cookies: false,
            clear_on_exit: false,
            lists: Default::default(),
            custom_filters: String::new(),
        }
    }
}

/// Memory saver.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Tabs {
    #[serde(alias = "sleep_enabled")]
    pub tab_sleep_enabled: bool,
    #[serde(alias = "sleep_minutes")]
    pub tab_sleep_timeout_minutes: u32,
}

impl Default for Tabs {
    fn default() -> Self {
        Self { tab_sleep_enabled: true, tab_sleep_timeout_minutes: 30 }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Passwords {
    pub offer_to_save: bool,
    pub autofill: bool,
    /// How long `prism://passwords` stays unlocked after the user proved who they are.
    pub reauth_timeout: Reauth,
}

impl Default for Passwords {
    fn default() -> Self {
        Self { offer_to_save: true, autofill: true, reauth_timeout: Reauth::default() }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Reader {
    pub font_size: u32,
    /// Column width in characters.
    pub width: u32,
    /// `light`, `sepia` or `dark`.
    pub theme: String,
}

impl Default for Reader {
    fn default() -> Self {
        Self { font_size: 19, width: 68, theme: "sepia".into() }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Downloads {
    pub download_dir: PathBuf,
    pub ask_where_to_save: bool,
    /// Parallel connections per large file, `1..=16`.
    pub segments: u32,
    /// Large files transferred at once; the rest wait, `1..=10`.
    pub max_active: u32,
}

impl Default for Downloads {
    fn default() -> Self {
        let dir = dirs::download_dir()
            .or_else(|| dirs::home_dir().map(|h| h.join("Downloads")))
            .unwrap_or_else(std::env::temp_dir);
        Self { download_dir: dir, ask_where_to_save: false, segments: 8, max_active: 3 }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct EngineConfig {
    pub hardware_acceleration: bool,
    pub custom_user_agent: Option<String>,
    /// A `WidevineCdm` folder to use instead of the ones Prism finds itself.
    pub widevine_path: String,
}

impl Default for EngineConfig {
    fn default() -> Self {
        Self { hardware_acceleration: true, custom_user_agent: None, widevine_path: String::new() }
    }
}

/// Global switches of the extension system; each item's own state lives in the database.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Extensions {
    pub userscripts_enabled: bool,
    pub userstyles_enabled: bool,
    pub auto_update: bool,
    /// Show "Load unpacked" in prism://extensions.
    pub developer_mode: bool,
}

impl Default for Extensions {
    fn default() -> Self {
        Self { userscripts_enabled: true, userstyles_enabled: true, auto_update: true, developer_mode: false }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct Config {
    pub general: General,
    pub appearance: Appearance,
    pub privacy: Privacy,
    pub tabs: Tabs,
    pub passwords: Passwords,
    pub downloads: Downloads,
    pub reader: Reader,
    pub engine: EngineConfig,
    pub extensions: Extensions,
}

impl Config {
    /// Settings saved by this version, or defaults for anything unreadable.
    pub fn from_json(text: &str) -> Self {
        let value: serde_json::Value = serde_json::from_str(text).unwrap_or_default();
        let before_toggle = value["general"]["restore_session_on_startup"].is_null();
        let mut config: Config = serde_json::from_value(value).unwrap_or_default();
        // Settings from before the toggle said it with `startup_mode` alone.
        if before_toggle {
            config.general.restore_session_on_startup = config.general.startup_mode == StartupMode::Restore;
        }
        config.normalized()
    }

    /// Carry over what still applies from the pre-CEF `config.toml`.
    pub fn from_legacy_toml(text: &str) -> Self {
        let mut config: Config = toml::from_str(text).unwrap_or_default();
        // Restoring the session became the default; the old default was never a choice.
        if config.general.startup_mode == StartupMode::NewTab {
            config.general.startup_mode = StartupMode::Restore;
        }
        config.general.restore_session_on_startup = config.general.startup_mode == StartupMode::Restore;
        config.normalized()
    }

    /// Merge `patch` (a partial JSON object) into these settings.
    pub fn patched(&self, patch: &serde_json::Value) -> Option<Self> {
        fn merge(into: &mut serde_json::Value, patch: &serde_json::Value) -> bool {
            match (into, patch) {
                (serde_json::Value::Object(into), serde_json::Value::Object(patch)) => {
                    patch.iter().all(|(k, v)| match into.get_mut(k) {
                        Some(slot) => merge(slot, v),
                        None => {
                            into.insert(k.clone(), v.clone());
                            true
                        }
                    })
                }
                (into, patch) => {
                    *into = patch.clone();
                    true
                }
            }
        }
        let mut value = serde_json::to_value(self).ok()?;
        merge(&mut value, patch);
        serde_json::from_value::<Config>(value).ok().map(Self::normalized)
    }

    pub fn to_json(&self) -> String {
        serde_json::to_string(self).unwrap_or_else(|_| "{}".into())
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
        self.engine.widevine_path = self.engine.widevine_path.trim().to_string();
        self.tabs.tab_sleep_timeout_minutes = self.tabs.tab_sleep_timeout_minutes.clamp(1, 24 * 60);
        self.appearance.vertical_tabs_width = self.appearance.vertical_tabs_width.clamp(160, 480);
        self.reader.font_size = self.reader.font_size.clamp(12, 36);
        self.reader.width = self.reader.width.clamp(40, 120);
        self.downloads.segments = self.downloads.segments.clamp(1, crate::downloads::segmented::MAX_SEGMENTS);
        self.downloads.max_active = self.downloads.max_active.clamp(1, 10);
        self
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
    fn defaults_protect_without_setup() {
        let c = Config::default();
        assert!(c.privacy.adblock_enabled && c.privacy.reject_cookie_banners && c.privacy.https_upgrade);
        assert!(c.tabs.tab_sleep_enabled && c.tabs.tab_sleep_timeout_minutes == 30);
        assert_eq!(c.general.startup_mode, StartupMode::Restore);
        assert!(c.passwords.offer_to_save && c.engine.hardware_acceleration);
    }

    #[test]
    fn json_round_trips_and_bad_input_falls_back() {
        let mut c = Config::default();
        c.general.homepage_url = "https://example.com".into();
        assert_eq!(Config::from_json(&c.to_json()), c);
        assert_eq!(Config::from_json("{nonsense"), Config::default());
        assert_eq!(Config::from_json("{}"), Config::default());
    }

    #[test]
    fn closing_and_restoring_are_on_by_default() {
        for c in [Config::default(), Config::from_json("{}"), Config::from_json(r#"{"general":{"homepage_url":"a.test"}}"#)] {
            assert!(c.general.close_window_with_last_tab && c.general.restore_session_on_startup);
        }
        let off = Config::default().patched(&serde_json::json!({ "general": { "close_window_with_last_tab": false, "restore_session_on_startup": false } })).unwrap();
        let saved = Config::from_json(&off.to_json());
        assert!(!saved.general.close_window_with_last_tab && !saved.general.restore_session_on_startup);
        assert_eq!(saved, off);
    }

    #[test]
    fn an_earlier_startup_choice_is_kept() {
        for mode in ["new_tab", "custom"] {
            let c = Config::from_json(&format!(r#"{{"general":{{"startup_mode":"{mode}"}}}}"#));
            assert!(!c.general.restore_session_on_startup, "{mode}");
        }
        assert!(Config::from_json(r#"{"general":{"startup_mode":"restore"}}"#).general.restore_session_on_startup);
        assert!(!Config::from_legacy_toml("[general]\nstartup_mode='custom'\n").general.restore_session_on_startup);
        assert!(Config::from_legacy_toml("[general]\nstartup_mode='new_tab'\n").general.restore_session_on_startup);
        // Once stored, the toggle counts and the mode only says what opens without it.
        let on = Config::from_json(r#"{"general":{"startup_mode":"custom","restore_session_on_startup":true}}"#);
        assert!(on.general.restore_session_on_startup);
    }

    #[test]
    fn tab_sleep_survives_profile_reopen() {
        use crate::{services::CONFIG_KEY, storage::db::Database};

        assert_eq!(Config::from_json("{}").tabs, Tabs::default());
        let old = Config::from_json(r#"{"tabs":{"sleep_enabled":false,"sleep_minutes":15}}"#);
        assert!(!old.tabs.tab_sleep_enabled);
        assert_eq!(old.tabs.tab_sleep_timeout_minutes, 15);

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("prism.db");
        let config = Config::default().patched(&serde_json::json!({
            "tabs": { "tab_sleep_enabled": false, "tab_sleep_timeout_minutes": 120 }
        })).unwrap();
        Database::open(&path).unwrap().set_setting(CONFIG_KEY, &config.to_json()).unwrap();
        let saved = Database::open(&path).unwrap().setting(CONFIG_KEY).unwrap().unwrap();
        let restored = Config::from_json(&saved);
        assert!(!restored.tabs.tab_sleep_enabled);
        assert_eq!(restored.tabs.tab_sleep_timeout_minutes, 120);
    }

    #[test]
    fn patches_change_only_what_they_name() {
        let c = Config::default();
        let p = c.patched(&serde_json::json!({ "tabs": { "tab_sleep_timeout_minutes": 5 }, "privacy": { "lists": { "turkish": false } } })).unwrap();
        assert_eq!(p.tabs.tab_sleep_timeout_minutes, 5);
        assert!(p.tabs.tab_sleep_enabled);
        assert_eq!(p.privacy.lists.get("turkish"), Some(&false));
        assert!(c.patched(&serde_json::json!({ "tabs": { "tab_sleep_timeout_minutes": "soon" } })).is_none());
        let clamped = c.patched(&serde_json::json!({ "tabs": { "tab_sleep_timeout_minutes": 0 } })).unwrap();
        assert_eq!(clamped.tabs.tab_sleep_timeout_minutes, 1);
    }

    #[test]
    fn passwords_ask_again_after_two_minutes_unless_told_otherwise() {
        let old = Config::from_json(r#"{"passwords":{"autofill":false}}"#);
        assert!(!old.passwords.autofill);
        assert_eq!(old.passwords.reauth_timeout, Reauth::TwoMinutes);
        for (name, value) in [("every_time", Reauth::EveryTime), ("one_minute", Reauth::OneMinute), ("five_minutes", Reauth::FiveMinutes), ("until_tab_closes", Reauth::UntilTabCloses)] {
            let c = old.patched(&serde_json::json!({ "passwords": { "reauth_timeout": name } })).unwrap();
            assert_eq!(c.passwords.reauth_timeout, value);
            assert_eq!(Config::from_json(&c.to_json()), c);
        }
        assert!(old.patched(&serde_json::json!({ "passwords": { "reauth_timeout": "never" } })).is_none());
    }

    #[test]
    fn download_limits_have_defaults_and_bounds() {
        let old = Config::from_json(r#"{"downloads":{"ask_where_to_save":true}}"#);
        assert_eq!((old.downloads.segments, old.downloads.max_active), (8, 3));
        let wild = Config::default().patched(&serde_json::json!({ "downloads": { "segments": 99, "max_active": 0 } })).unwrap();
        assert_eq!((wild.downloads.segments, wild.downloads.max_active), (16, 1));
    }

    #[test]
    fn legacy_toml_is_carried_over() {
        let c = Config::from_legacy_toml("[general]\nsearch_engine_name='Ecosia'\nsearch_engine_url='https://www.ecosia.org/search?q=%s'\n[hybrid]\nprompt_before_handoff=true\n");
        assert_eq!(c.general.search_engine_name, "Ecosia");
        assert_eq!(c.general.startup_mode, StartupMode::Restore);
        assert_eq!(c.search_url("a b"), "https://www.ecosia.org/search?q=a+b");
    }

    #[test]
    fn zoom_and_colours() {
        assert_eq!(parse_hex_color("#6750A4"), Some((0x67, 0x50, 0xA4)));
        assert_eq!(parse_hex_color("nope"), None);
    }
}
