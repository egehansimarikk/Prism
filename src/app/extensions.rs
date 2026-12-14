//! Extensions manager (Ctrl+Shift+E): userscripts and user styles.
//!
//! The installed items live in [`ExtensionStore`]; what runs is compiled into
//! the shared [`UserContent`] handle, which the engine attaches to every tab.
//! GM API calls from isolated-world scripts arrive as `EngineEvent::Extension`
//! and are answered here; `GM_xmlhttpRequest` runs on the tokio runtime.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::time::{Duration, Instant};

use serde_json::Value;
use slint::{Color, ComponentHandle, ModelRc, SharedString, VecModel};

use super::{App, BannerAction, is_web, post};
use crate::browser::extensions::gm::{self, GmRequest, XhrPolicy, XhrRequest, XhrResponse};
use crate::browser::extensions::meta::{self, InjectInto, Kind, RunAt};
use crate::browser::extensions::store::{self, ExtensionStore, Fetched, MAX_SOURCE_BYTES, Preview};
use crate::browser::extensions::{GmReply, UserContent};
use crate::{AppWindow, ExtensionRow, ExtensionsState, RiskRow, ValueRow, VarRow};

/// Stored values are written at once; the scripts' embedded snapshot is
/// rebuilt this long after the last write.
const REBUILD_DELAY: Duration = Duration::from_secs(1);

/// The "Run at" choices of the settings sheet; index 0 follows the script.
const RUN_AT_CHOICES: [RunAt; 4] = [RunAt::DocumentStart, RunAt::DocumentBody, RunAt::DocumentEnd, RunAt::DocumentIdle];

/// One `GM_xmlhttpRequest` in flight.
struct Xhr {
    ext_id: i64,
    tab: i32,
    /// The script's own request id (for `abort()`).
    js_id: u64,
    reply: GmReply,
    abort: tokio::task::AbortHandle,
}

/// The install dialog's subject.
struct PendingInstall {
    preview: Preview,
}

/// A registered menu command: `(ext id, command id, caption)`.
type MenuCommand = (i64, String, String);

/// Extensions state owned by [`App`].
pub(super) struct ExtensionsCtl {
    pub(super) store: RefCell<ExtensionStore>,
    pub(super) content: UserContent,
    gm_client: RefCell<Option<reqwest::Client>>,
    fetch_client: RefCell<Option<reqwest::Client>>,
    xhrs: RefCell<HashMap<u64, Xhr>>,
    next_key: Cell<u64>,
    rebuild_at: Cell<Option<Instant>>,
    pending: RefCell<Option<PendingInstall>>,
    /// Bumped on every new install attempt: late results of an older one are dropped.
    install_token: Cell<u64>,
    /// Kind of the item a new editor starts.
    editor_kind: Cell<Kind>,
    editor_saved: RefCell<String>,
    editor_discard_armed: Cell<bool>,
    /// `GM_registerMenuCommand`s of each tab's page.
    menus: RefCell<HashMap<i32, Vec<MenuCommand>>>,
    /// Newer versions found by "Check for updates": ext id → version.
    updates: RefCell<HashMap<i64, String>>,
    checking_updates: Cell<bool>,
}

impl ExtensionsCtl {
    pub(super) fn new(store: ExtensionStore, content: UserContent) -> Self {
        Self {
            store: RefCell::new(store),
            content,
            gm_client: RefCell::new(None),
            fetch_client: RefCell::new(None),
            xhrs: RefCell::new(HashMap::new()),
            next_key: Cell::new(1),
            rebuild_at: Cell::new(None),
            pending: RefCell::new(None),
            install_token: Cell::new(0),
            editor_kind: Cell::new(Kind::Script),
            editor_saved: RefCell::new(String::new()),
            editor_discard_armed: Cell::new(false),
            menus: RefCell::new(HashMap::new()),
            updates: RefCell::new(HashMap::new()),
            checking_updates: Cell::new(false),
        }
    }

    fn gm_client(&self) -> Option<reqwest::Client> {
        let mut slot = self.gm_client.borrow_mut();
        if slot.is_none() {
            *slot = gm::client().map_err(|e| eprintln!("prism: GM_xmlhttpRequest client: {e}")).ok();
        }
        slot.clone()
    }

    /// Downloads sources and `@require`s: anonymous, redirects followed.
    fn fetch_client(&self) -> Option<reqwest::Client> {
        let mut slot = self.fetch_client.borrow_mut();
        if slot.is_none() {
            *slot = reqwest::Client::builder()
                .user_agent(concat!("Prism/", env!("CARGO_PKG_VERSION")))
                .redirect(reqwest::redirect::Policy::limited(10))
                .connect_timeout(Duration::from_secs(15))
                .timeout(Duration::from_secs(60))
                .build()
                .map_err(|e| eprintln!("prism: extension download client: {e}"))
                .ok();
        }
        slot.clone()
    }

    fn next_token(&self) -> u64 {
        let token = self.install_token.get() + 1;
        self.install_token.set(token);
        token
    }
}

fn s(text: impl AsRef<str>) -> SharedString {
    SharedString::from(text.as_ref())
}

fn strings(items: impl IntoIterator<Item = String>) -> ModelRc<SharedString> {
    ModelRc::new(VecModel::from(items.into_iter().map(SharedString::from).collect::<Vec<_>>()))
}

/// `#rgb` / `#rrggbb` / `#rrggbbaa` → colour (transparent when unparsable).
fn parse_color(text: &str) -> Color {
    let hex = text.trim().trim_start_matches('#');
    let expand: String = if hex.len() == 3 { hex.chars().flat_map(|c| [c, c]).collect() } else { hex.to_string() };
    let byte = |i: usize| expand.get(i..i + 2).and_then(|h| u8::from_str_radix(h, 16).ok());
    match (expand.len(), byte(0), byte(2), byte(4)) {
        (6, Some(r), Some(g), Some(b)) => Color::from_rgb_u8(r, g, b),
        (8, Some(r), Some(g), Some(b)) => Color::from_argb_u8(byte(6).unwrap_or(255), r, g, b),
        _ => Color::from_argb_u8(0, 0, 0, 0),
    }
}

/// A user-entered site: a bare domain becomes `*://*.domain/*`, a pattern is kept.
fn normalize_site(input: &str) -> Option<String> {
    let text = input.trim();
    if text.is_empty() || text.chars().any(char::is_whitespace) {
        return None;
    }
    if text.contains("://") || text.starts_with('/') || text.contains('*') {
        return Some(text.to_string());
    }
    let host = text.trim_start_matches("www.").trim_end_matches('/').to_ascii_lowercase();
    (!host.is_empty() && host.contains('.')).then_some(host)
}

fn kb(bytes: usize) -> String {
    if bytes < 1024 { format!("{bytes} bytes") } else { format!("{:.1} KB", bytes as f64 / 1024.0) }
}

impl App {
    /// The anonymous download client (sources, `@require`s, filter lists).
    pub(super) fn ext_fetch_client(&self) -> Option<reqwest::Client> {
        self.ext.fetch_client()
    }

    // ---------------- Compiling what runs ----------------

    /// Recompile every enabled item and re-attach it to the open tabs.
    pub(super) fn rebuild_user_content(&self) {
        self.ext.rebuild_at.set(None);
        let (scripts_on, styles_on) = {
            let config = self.config.borrow();
            (config.extensions.userscripts_enabled, config.extensions.userstyles_enabled)
        };
        let specs = self.ext.store.borrow().specs(&self.db, scripts_on, styles_on);
        self.ext.content.set(&specs);
        self.engine.borrow_mut().sync_user_content();
    }

    /// Called twice a second from `tick`.
    pub(super) fn extensions_tick(&self) {
        if self.ext.rebuild_at.get().is_some_and(|at| Instant::now() >= at) {
            self.rebuild_user_content();
            if let Some(ui) = self.ui.upgrade() {
                if ui.global::<ExtensionsState>().get_detail_id() > 0 {
                    self.populate_detail(&ui);
                }
            }
        }
    }

    // ---------------- The page ----------------

    pub(super) fn open_extensions(&self, ui: &AppWindow) {
        self.close_popovers(ui);
        ui.set_show_settings(false);
        ui.set_show_library(false);
        let state = ui.global::<ExtensionsState>();
        state.set_status(SharedString::new());
        state.set_confirm_remove_id(-1);
        self.refresh_extensions();
        self.refresh_filters();
        self.refresh_container();
        ui.set_show_extensions(true);
    }

    pub(super) fn close_extensions(&self, ui: &AppWindow) {
        let state = ui.global::<ExtensionsState>();
        state.set_detail_id(-1);
        state.set_confirm_remove_id(-1);
        state.set_show_url_dialog(false);
        if !state.get_install_busy() {
            self.cancel_install();
        }
        ui.set_show_extensions(false);
    }

    pub(super) fn refresh_extensions(&self) {
        let Some(ui) = self.ui.upgrade() else { return };
        let state = ui.global::<ExtensionsState>();
        let (scripts, styles) = {
            let store = self.ext.store.borrow();
            let rows = |kind: Kind| -> Vec<ExtensionRow> {
                store
                    .items
                    .iter()
                    .filter(|e| e.kind == kind)
                    .map(|e| ExtensionRow {
                        id: e.id as i32,
                        name: s(e.meta.display_name()),
                        version: s(if e.meta.version.is_empty() { String::new() } else { format!("v{}", e.meta.version) }),
                        description: s(&e.meta.description),
                        sites: s(e.site_summary()),
                        initial: s(e.meta.display_name().chars().find(|c| c.is_alphanumeric()).map(|c| c.to_uppercase().to_string()).unwrap_or("?".into())),
                        enabled: e.enabled,
                        world: s(match e.kind {
                            Kind::Style => "",
                            Kind::Script if e.isolated() => "Isolated",
                            Kind::Script => "Page",
                        }),
                        error: s(e.error.as_deref().unwrap_or_default()),
                        update: s(self.ext.updates.borrow().get(&e.id).map(|v| format!("v{v} available")).unwrap_or_default()),
                    })
                    .collect()
            };
            (rows(Kind::Script), rows(Kind::Style))
        };
        state.set_scripts(ModelRc::new(VecModel::from(scripts)));
        state.set_styles(ModelRc::new(VecModel::from(styles)));
        let config = self.config.borrow();
        state.set_scripts_enabled(config.extensions.userscripts_enabled);
        state.set_styles_enabled(config.extensions.userstyles_enabled);
        state.set_install_from_web(config.extensions.install_from_web);
    }

    pub(super) fn extensions_set_master(&self, key: &str, on: bool) {
        self.update_config(|c| match key {
            "scripts" => c.extensions.userscripts_enabled = on,
            "styles" => c.extensions.userstyles_enabled = on,
            _ => c.extensions.install_from_web = on,
        });
        if key == "web" {
            self.flags.intercept_user_content.set(on);
        } else {
            self.rebuild_user_content();
            if key == "scripts" {
                self.offer_reload(if on { "Userscripts are on." } else { "Userscripts are off." });
            }
        }
        self.refresh_extensions();
    }

    /// Scripts change from the next page load: offer to reload the active tab.
    fn offer_reload(&self, text: &str) {
        let tab = {
            let engine = self.engine.borrow();
            engine.active_tab().filter(|t| is_web(&t.url)).map(|t| t.id)
        };
        match tab {
            Some(tab) => self.banner_with_action(&format!("{text} Reload the page to apply."), "Reload", BannerAction::ReloadTab { tab }, Some(10)),
            None => self.banner(text, false, Some(5)),
        }
    }

    pub(super) fn extensions_toggle(&self, id: i32, on: bool) {
        let result = self.ext.store.borrow_mut().set_enabled(&self.db, id as i64, on);
        if let Err(err) = result {
            self.banner(&format!("Could not save: {err:#}"), true, Some(6));
        }
        self.rebuild_user_content();
        self.refresh_extensions();
        let script = self.ext.store.borrow().get(id as i64).map(|e| (e.kind, e.meta.display_name().to_string()));
        if let Some((Kind::Script, name)) = script {
            self.offer_reload(&format!("{name} is {}.", if on { "on" } else { "off" }));
        }
    }

    pub(super) fn extensions_open_link(&self, url: &str) {
        if !is_web(url) {
            return;
        }
        if let Some(ui) = self.ui.upgrade() {
            self.close_extensions(&ui);
        }
        self.pending_tabs.borrow_mut().push(Some(url.to_string()));
    }

    // ---------------- Remove ----------------

    pub(super) fn extensions_ask_remove(&self, id: i32) {
        let Some(ui) = self.ui.upgrade() else { return };
        let Some(name) = self.ext.store.borrow().get(id as i64).map(|e| e.meta.display_name().to_string()) else { return };
        let state = ui.global::<ExtensionsState>();
        state.set_confirm_remove_name(name.into());
        state.set_confirm_remove_id(id);
    }

    pub(super) fn extensions_confirm_remove(&self) {
        let Some(ui) = self.ui.upgrade() else { return };
        let state = ui.global::<ExtensionsState>();
        let id = state.get_confirm_remove_id();
        state.set_confirm_remove_id(-1);
        if id <= 0 {
            return;
        }
        let name = self.ext.store.borrow().get(id as i64).map(|e| e.meta.display_name().to_string()).unwrap_or_default();
        let result = self.ext.store.borrow_mut().remove(&self.db, id as i64);
        match result {
            Ok(()) => state.set_status(format!("{name} was removed.").into()),
            Err(err) => state.set_status(format!("Could not remove {name}: {err:#}").into()),
        }
        // Its requests in flight end now.
        let keys: Vec<u64> = self.ext.xhrs.borrow().iter().filter(|(_, x)| x.ext_id == id as i64).map(|(k, _)| *k).collect();
        for key in keys {
            if let Some(xhr) = self.ext.xhrs.borrow_mut().remove(&key) {
                xhr.abort.abort();
                xhr.reply.send(&gm::error_reply("The script was removed.", "error"));
            }
        }
        if state.get_detail_id() == id {
            state.set_detail_id(-1);
        }
        if state.get_editor_id() == id {
            state.set_editor_id(-1);
        }
        self.rebuild_user_content();
        self.refresh_extensions();
    }

    // ---------------- Install ----------------

    /// A `.user.js` / `.user.css` link was opened in a page.
    pub(super) fn extensions_install_request(&self, url: String) {
        let Some(ui) = self.ui.upgrade() else { return };
        let state = ui.global::<ExtensionsState>();
        if state.get_show_install() || state.get_url_busy() {
            self.banner("Finish the install that is already open first.", false, Some(5));
            return;
        }
        if !ui.get_show_extensions() {
            self.open_extensions(&ui);
        }
        state.set_url_input(url.clone().into());
        self.extensions_install_url(&url);
    }

    pub(super) fn extensions_install_url(&self, input: &str) {
        let Some(ui) = self.ui.upgrade() else { return };
        let state = ui.global::<ExtensionsState>();
        // The same dialog adds filter-list subscriptions.
        if state.get_url_dialog_kind() == 1 && state.get_show_url_dialog() {
            match self.filter_add_url(input) {
                Ok(()) => {
                    state.set_show_url_dialog(false);
                    state.set_url_dialog_kind(0);
                }
                Err(err) => state.set_url_error(err.into()),
            }
            return;
        }
        state.set_url_dialog_kind(0);
        let text = input.trim().to_string();
        let parsed = url::Url::parse(&text).ok().filter(|u| matches!(u.scheme(), "http" | "https" | "file"));
        let Some(parsed) = parsed else {
            state.set_url_error("Enter a full http(s) or file URL.".into());
            state.set_show_url_dialog(true);
            return;
        };
        state.set_url_error(SharedString::new());
        state.set_url_busy(true);
        state.set_show_url_dialog(true);
        let token = self.ext.next_token();
        if parsed.scheme() == "file" {
            let Ok(path) = parsed.to_file_path() else {
                state.set_url_busy(false);
                state.set_url_error("That file URL cannot be opened.".into());
                return;
            };
            self.rt.spawn(async move {
                let result = tokio::task::spawn_blocking(move || read_source_file(&path)).await.unwrap_or_else(|e| Err(e.to_string()));
                post(move |app, _| app.show_install_preview(token, result.map(|source| (source, text))));
            });
            return;
        }
        let Some(client) = self.ext.fetch_client() else {
            state.set_url_busy(false);
            state.set_url_error("Networking is unavailable.".into());
            return;
        };
        self.rt.spawn(async move {
            let result = store::fetch(&client, &text, MAX_SOURCE_BYTES, false).await.and_then(|(bytes, _)| {
                String::from_utf8(bytes).map_err(|_| "The download is not a text file.".to_string())
            });
            post(move |app, _| app.show_install_preview(token, result.map(|source| (source, text))));
        });
    }

    pub(super) fn extensions_install_file(&self) {
        let token = self.ext.next_token();
        self.rt.spawn(async move {
            let picked = rfd::AsyncFileDialog::new()
                .set_title("Install a userscript or user style")
                .add_filter("Userscripts and user styles", &["js", "css"])
                .pick_file()
                .await
                .map(|h| h.path().to_path_buf());
            let Some(path) = picked else { return };
            let result = tokio::task::spawn_blocking({
                let path = path.clone();
                move || read_source_file(&path)
            })
            .await
            .unwrap_or_else(|e| Err(e.to_string()));
            let url = url::Url::from_file_path(&path).map(|u| u.to_string()).unwrap_or_default();
            post(move |app, _| app.show_install_preview(token, result.map(|source| (source, url))));
        });
    }

    fn show_install_preview(&self, token: u64, result: Result<(String, String), String>) {
        if token != self.ext.install_token.get() {
            return;
        }
        let Some(ui) = self.ui.upgrade() else { return };
        let state = ui.global::<ExtensionsState>();
        state.set_url_busy(false);
        let preview = result.and_then(|(source, url)| self.ext.store.borrow().preview(&source, &url));
        let preview = match preview {
            Ok(p) => p,
            Err(err) => {
                if state.get_show_url_dialog() {
                    state.set_url_error(err.into());
                } else {
                    self.banner(&format!("Cannot install: {err}"), true, Some(10));
                }
                return;
            }
        };
        if !ui.get_show_extensions() {
            self.open_extensions(&ui);
        }
        let meta = &preview.meta;
        let noun = match meta.kind {
            Kind::Script => "userscript",
            Kind::Style => "user style",
        };
        let (heading, action) = match &preview.existing {
            None => (format!("Install this {noun}?"), "Install"),
            Some((_, old)) if old == &meta.version => (format!("Reinstall this {noun}?"), "Reinstall"),
            Some((_, old)) if old.is_empty() => (format!("Update this {noun}?"), "Update"),
            Some((_, old)) => (format!("Update this {noun} from v{old}?"), "Update"),
        };
        state.set_install_heading(heading.into());
        state.set_install_action(action.into());
        state.set_install_name(meta.display_name().into());
        state.set_install_version(if meta.version.is_empty() { SharedString::new() } else { format!("v{}", meta.version).into() });
        state.set_install_author(s(&meta.author));
        state.set_install_description(s(&meta.description));
        state.set_install_source(s(&preview.source_url));
        let risks: Vec<RiskRow> = preview.risks.iter().map(|r| RiskRow { text: s(&r.text), level: r.level as i32 }).collect();
        state.set_install_risks(ModelRc::new(VecModel::from(risks)));
        state.set_install_code(s(&preview.source));
        state.set_install_show_code(false);
        state.set_install_error(SharedString::new());
        state.set_install_busy(false);
        state.set_section(if meta.kind == Kind::Script { 0 } else { 1 });
        state.set_show_url_dialog(false);
        state.set_show_install(true);
        *self.ext.pending.borrow_mut() = Some(PendingInstall { preview });
    }

    pub(super) fn extensions_confirm_install(&self) {
        let Some(ui) = self.ui.upgrade() else { return };
        let state = ui.global::<ExtensionsState>();
        let Some((requires, resources)) = self.ext.pending.borrow().as_ref().map(|p| self.ext.store.borrow().missing_assets(None, &p.preview.meta, true))
        else {
            return;
        };
        let token = self.ext.next_token();
        if requires.is_empty() && resources.is_empty() {
            self.finish_install(token, Ok(Fetched::default()));
            return;
        }
        let Some(client) = self.ext.fetch_client() else {
            state.set_install_error("Networking is unavailable.".into());
            return;
        };
        state.set_install_busy(true);
        state.set_install_error(SharedString::new());
        self.rt.spawn(async move {
            let result = store::fetch_assets(client, requires, resources).await;
            post(move |app, _| app.finish_install(token, result));
        });
    }

    fn finish_install(&self, token: u64, fetched: Result<Fetched, String>) {
        if token != self.ext.install_token.get() {
            return;
        }
        let Some(ui) = self.ui.upgrade() else { return };
        let state = ui.global::<ExtensionsState>();
        state.set_install_busy(false);
        let fetched = match fetched {
            Ok(f) => f,
            Err(err) => {
                state.set_install_error(format!("A download failed: {err}").into());
                return;
            }
        };
        let Some(pending) = self.ext.pending.borrow_mut().take() else { return };
        let preview = &pending.preview;
        let result = self.ext.store.borrow_mut().commit(&self.db, None, true, &preview.source, &preview.source_url, &fetched);
        match result {
            Ok(id) => {
                state.set_show_install(false);
                state.set_section(if preview.meta.kind == Kind::Script { 0 } else { 1 });
                let verb = if preview.existing.is_some() { "updated" } else { "installed" };
                state.set_status(format!("{} was {verb}.", preview.meta.display_name()).into());
                self.rebuild_user_content();
                self.refresh_extensions();
                if preview.meta.kind == Kind::Script && self.ext.store.borrow().get(id).is_some_and(|e| e.enabled) {
                    self.offer_reload(&format!("{} was {verb}.", preview.meta.display_name()));
                }
            }
            Err(err) => {
                state.set_install_error(format!("{err:#}").into());
                *self.ext.pending.borrow_mut() = Some(pending);
            }
        }
    }

    pub(super) fn cancel_install(&self) {
        self.ext.next_token();
        *self.ext.pending.borrow_mut() = None;
        if let Some(ui) = self.ui.upgrade() {
            let state = ui.global::<ExtensionsState>();
            state.set_show_install(false);
            state.set_install_busy(false);
            state.set_url_busy(false);
            state.set_install_code(SharedString::new());
        }
    }

    // ---------------- Editor ----------------

    pub(super) fn extensions_new_item(&self, section: i32) {
        let Some(ui) = self.ui.upgrade() else { return };
        let kind = if section == 1 { Kind::Style } else { Kind::Script };
        let host = {
            let engine = self.engine.borrow();
            engine.active_tab().and_then(|t| url::Url::parse(&t.url).ok()).filter(|u| is_web(u.as_str())).and_then(|u| u.host_str().map(str::to_string))
        };
        let text = store::template(kind, host.as_deref());
        self.ext.editor_kind.set(kind);
        self.open_editor(&ui, 0, &text, if kind == Kind::Script { "New userscript" } else { "New user style" }, "Ctrl+S saves and installs.");
    }

    pub(super) fn extensions_edit(&self, id: i32) {
        let Some(ui) = self.ui.upgrade() else { return };
        let Some((text, title, path)) = self.ext.store.borrow().get(id as i64).map(|e| {
            (e.source.clone(), e.meta.display_name().to_string(), self.ext.store.borrow().source_path(e).display().to_string())
        }) else {
            return;
        };
        self.open_editor(&ui, id, &text, &title, &path);
    }

    fn open_editor(&self, ui: &AppWindow, id: i32, text: &str, title: &str, status: &str) {
        let state = ui.global::<ExtensionsState>();
        *self.ext.editor_saved.borrow_mut() = text.to_string();
        self.ext.editor_discard_armed.set(false);
        state.set_editor_kind(0);
        state.set_editor_text(text.into());
        state.set_editor_title(title.into());
        state.set_editor_status(status.into());
        state.set_editor_error(false);
        state.set_editor_busy(false);
        state.set_detail_id(-1);
        state.set_editor_id(id);
    }

    fn editor_status(&self, text: &str, error: bool) {
        if let Some(ui) = self.ui.upgrade() {
            let state = ui.global::<ExtensionsState>();
            state.set_editor_status(text.into());
            state.set_editor_error(error);
        }
    }

    pub(super) fn extensions_save_editor(&self) {
        let Some(ui) = self.ui.upgrade() else { return };
        let state = ui.global::<ExtensionsState>();
        let id = state.get_editor_id();
        if id < 0 || state.get_editor_busy() {
            return;
        }
        if state.get_editor_kind() == 1 {
            *self.ext.editor_saved.borrow_mut() = state.get_editor_text().to_string();
            self.ext.editor_discard_armed.set(false);
            self.filter_save_editor(&ui);
            return;
        }
        let text = state.get_editor_text().to_string();
        let meta = match meta::parse(&text) {
            Ok(m) => m,
            Err(err) => {
                let still = if id > 0 { " The saved version keeps running." } else { "" };
                self.editor_status(&format!("{err}{still}"), true);
                return;
            }
        };
        let target = (id > 0).then_some(id as i64);
        let (requires, resources) = self.ext.store.borrow().missing_assets(target, &meta, false);
        if requires.is_empty() && resources.is_empty() {
            self.finish_save(text, Ok(Fetched::default()));
            return;
        }
        let Some(client) = self.ext.fetch_client() else {
            self.editor_status("Networking is unavailable to download @require files.", true);
            return;
        };
        state.set_editor_busy(true);
        self.editor_status("Downloading @require and @resource files…", false);
        self.rt.spawn(async move {
            let result = store::fetch_assets(client, requires, resources).await;
            post(move |app, _| app.finish_save(text, result));
        });
    }

    fn finish_save(&self, text: String, fetched: Result<Fetched, String>) {
        let Some(ui) = self.ui.upgrade() else { return };
        let state = ui.global::<ExtensionsState>();
        state.set_editor_busy(false);
        let id = state.get_editor_id();
        if id < 0 {
            return;
        }
        let fetched = match fetched {
            Ok(f) => f,
            Err(err) => {
                self.editor_status(&format!("A download failed: {err}"), true);
                return;
            }
        };
        let target = (id > 0).then_some(id as i64);
        let result = self.ext.store.borrow_mut().commit(&self.db, target, false, &text, "", &fetched);
        match result {
            Ok(new_id) => {
                *self.ext.editor_saved.borrow_mut() = text;
                self.ext.editor_discard_armed.set(false);
                let (title, kind, path) = {
                    let store = self.ext.store.borrow();
                    let ext = store.get(new_id);
                    (
                        ext.map(|e| e.meta.display_name().to_string()).unwrap_or_default(),
                        ext.map(|e| e.kind).unwrap_or(self.ext.editor_kind.get()),
                        ext.map(|e| store.source_path(e).display().to_string()).unwrap_or_default(),
                    )
                };
                state.set_editor_id(new_id as i32);
                state.set_editor_title(title.into());
                state.set_section(if kind == Kind::Script { 0 } else { 1 });
                let note = match kind {
                    Kind::Script => "Saved. Reload a page to run the new version.",
                    Kind::Style => "Saved and applied.",
                };
                self.editor_status(&format!("{note} {path}"), false);
                self.rebuild_user_content();
                self.refresh_extensions();
            }
            Err(err) => {
                let still = if id > 0 { " The saved version keeps running." } else { "" };
                self.editor_status(&format!("{err:#}{still}"), true);
            }
        }
    }

    /// Back / Esc: unsaved changes need a second press.
    pub(super) fn extensions_close_editor(&self) {
        let Some(ui) = self.ui.upgrade() else { return };
        let state = ui.global::<ExtensionsState>();
        let dirty = state.get_editor_text().as_str() != self.ext.editor_saved.borrow().as_str();
        if dirty && !self.ext.editor_discard_armed.get() {
            self.ext.editor_discard_armed.set(true);
            self.editor_status("You have unsaved changes. Press Back again to discard them, or Ctrl+S to save.", true);
            return;
        }
        state.set_editor_id(-1);
        state.set_editor_kind(0);
        state.set_editor_text(SharedString::new());
        self.ext.editor_discard_armed.set(false);
        self.filters.editing.set(None);
    }

    /// The editor opened on `text` (a filter list): the unsaved-changes check starts here.
    pub(super) fn editor_opened(&self, text: &str) {
        *self.ext.editor_saved.borrow_mut() = text.to_string();
        self.ext.editor_discard_armed.set(false);
    }

    pub(super) fn extensions_editor_external(&self) {
        let Some(ui) = self.ui.upgrade() else { return };
        let id = ui.global::<ExtensionsState>().get_editor_id();
        let path = self.ext.store.borrow().get(id as i64).map(|e| self.ext.store.borrow().source_path(e));
        if let Some(path) = path {
            crate::system::desktop::open_path(&path);
            self.editor_status("Opened in your editor. Save there, then choose Reload from disk.", false);
        }
    }

    pub(super) fn extensions_editor_reload(&self) {
        let Some(ui) = self.ui.upgrade() else { return };
        let state = ui.global::<ExtensionsState>();
        let id = state.get_editor_id();
        if id <= 0 {
            return;
        }
        let result = self.ext.store.borrow_mut().reload_from_disk(&self.db, id as i64);
        let source = self.ext.store.borrow().get(id as i64).map(|e| e.source.clone()).unwrap_or_default();
        match result {
            Ok(()) => {
                *self.ext.editor_saved.borrow_mut() = source.clone();
                state.set_editor_text(source.into());
                self.editor_status("Reloaded from disk.", false);
                self.rebuild_user_content();
            }
            Err(err) => self.editor_status(&format!("The file on disk has an error: {err:#}"), true),
        }
        self.refresh_extensions();
    }

    // ---------------- Settings sheet ----------------

    pub(super) fn extensions_open_detail(&self, id: i32) {
        let Some(ui) = self.ui.upgrade() else { return };
        let state = ui.global::<ExtensionsState>();
        state.set_detail_status(SharedString::new());
        state.set_new_user_match(SharedString::new());
        state.set_new_user_exclude(SharedString::new());
        state.set_detail_id(id);
        self.populate_detail(&ui);
    }

    fn populate_detail(&self, ui: &AppWindow) {
        let state = ui.global::<ExtensionsState>();
        let id = state.get_detail_id() as i64;
        let store = self.ext.store.borrow();
        let Some(ext) = store.get(id) else {
            state.set_detail_id(-1);
            return;
        };
        let m = &ext.meta;
        state.set_detail_is_style(ext.kind == Kind::Style);
        state.set_detail_name(s(m.display_name()));
        let mut meta_line = Vec::new();
        if !m.version.is_empty() {
            meta_line.push(format!("v{}", m.version));
        }
        if !m.author.is_empty() {
            meta_line.push(format!("by {}", m.author));
        }
        meta_line.push(if ext.enabled { "On".into() } else { "Off".into() });
        state.set_detail_meta(meta_line.join(" · ").into());
        state.set_detail_description(s(match &ext.error {
            Some(err) => format!("Error: {err}"),
            None => m.description.clone(),
        }));
        let homepage = if is_web(&m.homepage) { m.homepage.clone() } else { String::new() };
        state.set_detail_homepage(homepage.into());
        state.set_detail_source_url(s(&ext.source_url));
        state.set_detail_can_update(store::update_sources(ext).is_some());
        state.set_detail_update(s(self.ext.updates.borrow().get(&ext.id).map(|v| format!("v{v} is available")).unwrap_or_default()));
        state.set_detail_file(store.source_path(ext).display().to_string().into());

        let mut sites: Vec<String> = match ext.kind {
            Kind::Script => m.matches.iter().chain(&m.includes).cloned().collect(),
            Kind::Style => ext.site_entries(),
        };
        sites.extend(m.excludes.iter().chain(&m.exclude_matches).map(|e| format!("not {e}")));
        state.set_detail_sites(strings(sites));
        state.set_detail_user_matches(strings(ext.settings.user_matches.clone()));
        state.set_detail_user_excludes(strings(ext.settings.user_excludes.clone()));

        let mut run_at = vec![format!("Script's choice ({})", m.run_at.as_str())];
        run_at.extend(RUN_AT_CHOICES.iter().map(|r| r.as_str().to_string()));
        state.set_run_at_options(strings(run_at));
        let run_at_index = ext.settings.run_at.and_then(|r| RUN_AT_CHOICES.iter().position(|c| *c == r)).map_or(0, |i| i as i32 + 1);
        state.set_detail_run_at(run_at_index);
        state.set_detail_inject_into(match ext.settings.inject_into {
            None | Some(InjectInto::Auto) => 0,
            Some(InjectInto::Page) => 1,
            Some(InjectInto::Content) => 2,
        });
        let world_note = if ext.isolated() {
            "Runs in its own isolated world: the GM API works and the page cannot see the script, but page JavaScript variables are not visible to it."
        } else if m.is_privileged() {
            "Runs inside the page: page variables are visible, but the GM APIs that need Prism (storage, requests, tabs) are unavailable."
        } else {
            "Runs inside the page, like a script the page loaded itself."
        };
        state.set_detail_world_note(world_note.into());
        state.set_detail_connects(strings(m.connects.clone()));
        state.set_detail_approved(strings(ext.settings.approved_connects.clone()));

        let values = self.db.extension_values(id).unwrap_or_default();
        let bytes = self.db.extension_storage_bytes(id).unwrap_or(0);
        state.set_detail_storage(
            if values.is_empty() {
                "Nothing stored.".to_string()
            } else {
                format!("{} key{} · {} of {} MB", values.len(), if values.len() == 1 { "" } else { "s" }, kb(bytes), gm::MAX_STORAGE_BYTES >> 20)
            }
            .into(),
        );
        let rows: Vec<ValueRow> = values
            .into_iter()
            .take(200)
            .map(|(key, value)| {
                let shown: String = value.chars().take(160).collect();
                ValueRow { key: key.into(), value: shown.into() }
            })
            .collect();
        state.set_detail_values(ModelRc::new(VecModel::from(rows)));

        let vars: Vec<VarRow> = m
            .vars
            .iter()
            .map(|v| {
                let value = ext.settings.vars.get(&v.name).cloned().unwrap_or_else(|| v.default.clone());
                let selected = v.options.iter().position(|(val, _)| *val == value).map_or(0, |i| i as i32);
                let shown = match v.kind.as_str() {
                    "range" | "number" if !v.unit.is_empty() => value.trim_end_matches(v.unit.as_str()).to_string(),
                    _ => value.clone(),
                };
                VarRow {
                    name: s(&v.name),
                    label: s(&v.label),
                    kind: s(&v.kind),
                    swatch: parse_color(&value),
                    value: shown.into(),
                    options: strings(v.options.iter().map(|(val, label)| if label.is_empty() { val.clone() } else { label.clone() })),
                    selected,
                }
            })
            .collect();
        state.set_detail_vars(ModelRc::new(VecModel::from(vars)));
    }

    /// Change the open item's settings, recompile, and refresh the sheet.
    fn change_detail(&self, note: &str, f: impl FnOnce(&mut store::ExtSettings)) {
        let Some(ui) = self.ui.upgrade() else { return };
        let state = ui.global::<ExtensionsState>();
        let id = state.get_detail_id() as i64;
        let result = self.ext.store.borrow_mut().update_settings(&self.db, id, f);
        match result {
            Ok(()) => state.set_detail_status(note.into()),
            Err(err) => state.set_detail_status(format!("Could not save: {err:#}").into()),
        }
        self.rebuild_user_content();
        self.refresh_extensions();
        self.populate_detail(&ui);
    }

    fn detail_is_script(&self) -> bool {
        let Some(ui) = self.ui.upgrade() else { return false };
        let id = ui.global::<ExtensionsState>().get_detail_id() as i64;
        self.ext.store.borrow().get(id).is_some_and(|e| e.kind == Kind::Script)
    }

    fn script_note(&self) -> &'static str {
        if self.detail_is_script() { "Saved. Applies from the next page load." } else { "Saved and applied." }
    }

    pub(super) fn extensions_add_site(&self, exclude: bool, input: &str) {
        let Some(site) = normalize_site(input) else {
            if let Some(ui) = self.ui.upgrade() {
                ui.global::<ExtensionsState>().set_detail_status("Enter a domain such as example.com or a match pattern.".into());
            }
            return;
        };
        let note = self.script_note();
        self.change_detail(note, |settings| {
            let list = if exclude { &mut settings.user_excludes } else { &mut settings.user_matches };
            if !list.contains(&site) {
                list.push(site);
            }
        });
        if let Some(ui) = self.ui.upgrade() {
            let state = ui.global::<ExtensionsState>();
            state.set_new_user_match(SharedString::new());
            state.set_new_user_exclude(SharedString::new());
        }
    }

    pub(super) fn extensions_remove_site(&self, exclude: bool, site: &str) {
        let note = self.script_note();
        self.change_detail(note, |settings| {
            let list = if exclude { &mut settings.user_excludes } else { &mut settings.user_matches };
            list.retain(|s| s != site);
        });
    }

    pub(super) fn extensions_set_run_at(&self, index: i32) {
        let choice = usize::try_from(index - 1).ok().and_then(|i| RUN_AT_CHOICES.get(i).copied());
        self.change_detail("Saved. Applies from the next page load.", |settings| settings.run_at = choice);
    }

    pub(super) fn extensions_set_inject_into(&self, index: i32) {
        let choice = match index {
            1 => Some(InjectInto::Page),
            2 => Some(InjectInto::Content),
            _ => None,
        };
        self.change_detail("Saved. Applies from the next page load.", |settings| settings.inject_into = choice);
    }

    pub(super) fn extensions_remove_approved(&self, host: &str) {
        self.change_detail("Permission revoked.", |settings| settings.approved_connects.retain(|h| h != host));
    }

    pub(super) fn extensions_set_var(&self, name: &str, value: &str) {
        let Some(ui) = self.ui.upgrade() else { return };
        let id = ui.global::<ExtensionsState>().get_detail_id() as i64;
        let unit = self.ext.store.borrow().get(id).and_then(|e| e.meta.vars.iter().find(|v| v.name == name).map(|v| (v.kind.clone(), v.unit.clone())));
        let Some((kind, unit)) = unit else { return };
        let mut value = value.trim().to_string();
        if matches!(kind.as_str(), "range" | "number") {
            if value.parse::<f64>().is_err() {
                ui.global::<ExtensionsState>().set_detail_status(format!("{name} needs a number.").into());
                return;
            }
            value.push_str(&unit);
        }
        let name = name.to_string();
        self.change_detail("Saved and applied.", move |settings| {
            settings.vars.insert(name, value);
        });
    }

    pub(super) fn extensions_set_var_index(&self, name: &str, index: i32) {
        let Some(ui) = self.ui.upgrade() else { return };
        let id = ui.global::<ExtensionsState>().get_detail_id() as i64;
        let value = self
            .ext
            .store
            .borrow()
            .get(id)
            .and_then(|e| e.meta.vars.iter().find(|v| v.name == name).and_then(|v| v.options.get(index as usize).map(|(val, _)| val.clone())));
        let Some(value) = value else { return };
        let name = name.to_string();
        self.change_detail("Saved and applied.", move |settings| {
            settings.vars.insert(name, value);
        });
    }

    pub(super) fn extensions_delete_value(&self, key: Option<&str>) {
        let Some(ui) = self.ui.upgrade() else { return };
        let state = ui.global::<ExtensionsState>();
        let id = state.get_detail_id() as i64;
        let result = match key {
            Some(key) => self.db.apply_extension_storage(id, &[], &[key.to_string()]),
            None => self.db.clear_extension_values(id),
        };
        match result {
            Ok(()) => state.set_detail_status("Deleted. Pages see the change after a reload.".into()),
            Err(err) => state.set_detail_status(format!("Could not delete: {err:#}").into()),
        }
        self.rebuild_user_content();
        self.populate_detail(&ui);
    }

    /// The banner's "Allow" for a refused `GM_xmlhttpRequest`.
    pub(super) fn approve_connect(&self, ext_id: i64, host: &str) {
        let result = self.ext.store.borrow_mut().update_settings(&self.db, ext_id, |settings| {
            if !settings.approved_connects.iter().any(|h| h == host) {
                settings.approved_connects.push(host.to_string());
            }
        });
        match result {
            Ok(()) => self.banner(&format!("Allowed {host}. The script's next request will go through."), false, Some(6)),
            Err(err) => self.banner(&format!("Could not save: {err:#}"), true, Some(6)),
        }
    }

    // ---------------- GM API ----------------

    /// A message from a userscript's isolated world. `ext_id` comes from the
    /// handler that received it, so it cannot be forged by the page.
    pub(super) fn gm_message(&self, tab: i32, ext_id: i64, body: String, reply: GmReply) {
        let scripts_on = self.config.borrow().extensions.userscripts_enabled;
        let ext = self.ext.store.borrow().get(ext_id).filter(|e| e.enabled && e.kind == Kind::Script).map(|e| {
            (e.meta.clone(), e.settings.approved_connects.clone(), e.isolated())
        });
        let Some((meta, approved, isolated)) = ext.filter(|_| scripts_on) else {
            reply.send(&gm::error_reply("Prism: this script is turned off.", "error"));
            return;
        };
        if !isolated {
            reply.send(&gm::error_reply("Prism: this script now runs in the page world.", "error"));
            return;
        }
        let request = match gm::parse_request(&body) {
            Ok(r) => r,
            Err(err) => {
                reply.send(&gm::error_reply(&err, "error"));
                return;
            }
        };
        let denied = |api: &str| gm::error_reply(&format!("Prism: the script has no @grant {api}."), "error");
        match request {
            GmRequest::Storage { set, del } => {
                if !set.is_empty() && !meta.has_grant("GM_setValue") {
                    reply.send(&denied("GM_setValue"));
                } else if !del.is_empty() && !meta.has_grant("GM_deleteValue") {
                    reply.send(&denied("GM_deleteValue"));
                } else {
                    reply.send(&self.gm_storage(ext_id, set, del));
                }
            }
            GmRequest::Xhr(req) => {
                if !meta.has_grant("GM_xmlhttpRequest") {
                    reply.send(&denied("GM_xmlhttpRequest"));
                } else {
                    self.gm_xhr(tab, ext_id, meta.display_name(), XhrPolicy { connects: meta.connects.clone(), approved, page: req.page.clone() }, req, reply);
                }
            }
            GmRequest::Abort { id } => {
                let key = self.ext.xhrs.borrow().iter().find(|(_, x)| x.ext_id == ext_id && x.tab == tab && x.js_id == id).map(|(k, _)| *k);
                if let Some(xhr) = key.and_then(|k| self.ext.xhrs.borrow_mut().remove(&k)) {
                    xhr.abort.abort();
                    xhr.reply.send(&gm::error_reply("aborted", "abort"));
                }
                reply.send(&gm::ok_reply());
            }
            GmRequest::Menu { id, caption } => {
                if !meta.has_grant("GM_registerMenuCommand") {
                    reply.send(&denied("GM_registerMenuCommand"));
                    return;
                }
                let mut menus = self.ext.menus.borrow_mut();
                let list = menus.entry(tab).or_default();
                list.retain(|(e, i, _)| !(*e == ext_id && *i == id));
                if let Some(caption) = caption {
                    // A page cannot flood Site Info.
                    if list.iter().filter(|(e, _, _)| *e == ext_id).count() < 50 {
                        list.push((ext_id, id, caption.chars().take(120).collect()));
                    }
                }
                reply.send(&gm::ok_reply());
            }
            GmRequest::OpenTab { url } => {
                if !meta.has_grant("GM_openInTab") {
                    reply.send(&denied("GM_openInTab"));
                } else if !is_web(&url) {
                    reply.send(&gm::error_reply("Prism: only http(s) pages can be opened.", "error"));
                } else {
                    self.pending_tabs.borrow_mut().push(Some(url));
                    reply.send(&gm::ok_reply());
                }
            }
        }
    }

    fn gm_storage(&self, ext_id: i64, set: serde_json::Map<String, Value>, del: Vec<String>) -> String {
        if let Some((key, _)) = set.iter().find(|(_, v)| gm::value_size(v) > gm::MAX_VALUE_BYTES) {
            return gm::error_reply(&format!("Prism: the value of {key:?} is larger than 1 MiB."), "quota");
        }
        let mut values = store::load_values(&self.db, ext_id);
        for key in &del {
            values.remove(key);
        }
        for (k, v) in &set {
            values.insert(k.clone(), v.clone());
        }
        let total: usize = values.iter().map(|(k, v)| k.len() + gm::value_size(v)).sum();
        if total > gm::MAX_STORAGE_BYTES {
            return gm::error_reply("Prism: the script's storage is full (5 MiB).", "quota");
        }
        let set: Vec<(String, String)> = set.into_iter().map(|(k, v)| (k, v.to_string())).collect();
        if let Err(err) = self.db.apply_extension_storage(ext_id, &set, &del) {
            return gm::error_reply(&format!("Prism: could not store the value: {err:#}"), "error");
        }
        // New page loads get the new snapshot, shortly.
        if self.ext.rebuild_at.get().is_none() {
            self.ext.rebuild_at.set(Some(Instant::now() + REBUILD_DELAY));
        }
        gm::ok_reply()
    }

    fn gm_xhr(&self, tab: i32, ext_id: i64, name: &str, policy: XhrPolicy, req: XhrRequest, reply: GmReply) {
        let target = match url::Url::parse(&req.url) {
            Ok(u) => u,
            Err(_) => {
                reply.send(&gm::error_reply("Invalid URL", "error"));
                return;
            }
        };
        if let Err(denied) = policy.check(&target) {
            if let gm::Denied::NotConnected(host) = &denied {
                self.banner_with_action(
                    &format!("{name} wants to connect to {host}."),
                    "Allow",
                    BannerAction::ApproveConnect { ext_id, host: host.clone() },
                    Some(20),
                );
            }
            reply.send(&gm::error_reply(&format!("Prism: {}", denied.message()), "error"));
            return;
        }
        let inflight = self.ext.xhrs.borrow().values().filter(|x| x.ext_id == ext_id).count();
        if inflight >= gm::MAX_INFLIGHT {
            reply.send(&gm::error_reply("Prism: too many requests at once.", "error"));
            return;
        }
        let Some(client) = self.ext.gm_client() else {
            reply.send(&gm::error_reply("Prism: networking is unavailable.", "error"));
            return;
        };
        let key = self.ext.next_key.get();
        self.ext.next_key.set(key + 1);
        let js_id = req.id;
        let handle = self.rt.spawn(async move {
            let result = gm::execute(&client, req, policy).await;
            post(move |app, _| app.gm_xhr_done(key, result));
        });
        self.ext.xhrs.borrow_mut().insert(key, Xhr { ext_id, tab, js_id, reply, abort: handle.abort_handle() });
    }

    fn gm_xhr_done(&self, key: u64, result: Result<XhrResponse, gm::XhrError>) {
        let Some(xhr) = self.ext.xhrs.borrow_mut().remove(&key) else { return };
        let json = match result {
            Ok(response) => serde_json::to_string(&response).unwrap_or_else(|e| gm::error_reply(&e.to_string(), "error")),
            Err((kind, message)) => gm::error_reply(&message, kind),
        };
        xhr.reply.send(&json);
    }

    /// A new page started loading in `tab`: its menu commands are gone.
    pub(super) fn menus_page_changed(&self, tab: i32) {
        self.ext.menus.borrow_mut().remove(&tab);
    }

    /// Site Info: the userscripts that run on `url` and their menu commands.
    pub(super) fn site_scripts(&self, tab: i32, url: &str) -> Vec<crate::SiteScript> {
        if !self.config.borrow().extensions.userscripts_enabled || !is_web(url) {
            return Vec::new();
        }
        let store = self.ext.store.borrow();
        let menus = self.ext.menus.borrow();
        let mut rows = Vec::new();
        for ext in store.items.iter().filter(|e| e.kind == Kind::Script && e.enabled && e.error.is_none()) {
            if !crate::browser::extensions::matcher::compile(&ext.rules()).matches(url) {
                continue;
            }
            rows.push(crate::SiteScript { ext_id: ext.id as i32, title: s(ext.meta.display_name()), command_id: SharedString::new(), is_command: false });
            for (_, id, caption) in menus.get(&tab).into_iter().flatten().filter(|(e, _, _)| *e == ext.id) {
                rows.push(crate::SiteScript { ext_id: ext.id as i32, title: s(caption), command_id: s(id), is_command: true });
            }
        }
        rows
    }

    /// Run a `GM_registerMenuCommand` callback in its script's world.
    pub(super) fn run_menu_command(&self, tab: i32, ext_id: i64, command: &str) {
        let known = self.ext.menus.borrow().get(&tab).is_some_and(|l| l.iter().any(|(e, i, _)| *e == ext_id && i == command));
        if !known {
            return;
        }
        let (world, _) = crate::browser::extensions::world_names(ext_id);
        let id = serde_json::to_string(command).unwrap_or_default();
        self.engine.borrow().run_in_world(tab, &world, &format!("window.__prismRunMenu && window.__prismRunMenu({id})"));
    }

    // ---------------- Updates ----------------

    /// Check `only` (or every item with an update address) for a newer version.
    pub(super) fn extensions_check_updates(&self, only: Option<i64>) {
        if self.ext.checking_updates.get() {
            return;
        }
        let targets: Vec<(i64, String, String, String)> = self
            .ext
            .store
            .borrow()
            .items
            .iter()
            .filter(|e| only.is_none_or(|id| id == e.id))
            .filter_map(|e| store::update_sources(e).map(|(check, _)| (e.id, e.meta.display_name().to_string(), e.meta.version.clone(), check)))
            .collect();
        let Some(ui) = self.ui.upgrade() else { return };
        let state = ui.global::<ExtensionsState>();
        let say = |text: String| if only.is_some() { state.set_detail_status(text.into()) } else { state.set_status(text.into()) };
        if targets.is_empty() {
            say("No installed item has an update address.".into());
            return;
        }
        let Some(client) = self.ext.fetch_client() else { return };
        self.ext.checking_updates.set(true);
        say(format!("Checking {} item{} for updates…", targets.len(), if targets.len() == 1 { "" } else { "s" }));
        self.rt.spawn(async move {
            let mut found = Vec::new();
            let mut failed = Vec::new();
            for (id, name, current, url) in targets {
                let latest = store::fetch(&client, &url, MAX_SOURCE_BYTES, false)
                    .await
                    .and_then(|(bytes, _)| meta::parse(&String::from_utf8_lossy(&bytes)).map(|m| m.version));
                match latest {
                    Ok(v) if store::version_newer(&v, &current) => found.push((id, name, v)),
                    Ok(_) => {}
                    Err(err) => failed.push(format!("{name}: {err}")),
                }
            }
            post(move |app, ui| app.updates_checked(ui, only, found, failed));
        });
    }

    fn updates_checked(&self, ui: &AppWindow, only: Option<i64>, found: Vec<(i64, String, String)>, failed: Vec<String>) {
        self.ext.checking_updates.set(false);
        let state = ui.global::<ExtensionsState>();
        {
            let mut updates = self.ext.updates.borrow_mut();
            if only.is_none() {
                updates.clear();
            }
            for (id, _, v) in &found {
                updates.insert(*id, v.clone());
            }
        }
        let mut text = match found.len() {
            0 => "Everything is up to date.".to_string(),
            1 => format!("{} v{} is available.", found[0].1, found[0].2),
            n => format!("{n} updates are available."),
        };
        if !failed.is_empty() {
            text.push_str(&format!(" Could not check: {}.", failed.join("; ")));
        }
        if only.is_some() {
            state.set_detail_status(text.into());
            self.populate_detail(ui);
        } else {
            state.set_status(text.into());
        }
        self.refresh_extensions();
    }

    /// Download the new version and show it in the install dialog (as an update).
    pub(super) fn extensions_install_update(&self, id: i32) {
        let download = self.ext.store.borrow().get(id as i64).and_then(store::update_sources).map(|(_, d)| d);
        let Some(url) = download else { return };
        self.ext.updates.borrow_mut().remove(&(id as i64));
        if let Some(ui) = self.ui.upgrade() {
            ui.global::<ExtensionsState>().set_detail_id(-1);
        }
        self.extensions_install_url(&url);
    }

    /// A tab closed: its requests are abandoned (their replies answer with an error).
    pub(super) fn gm_tab_closed(&self, tab: i32) {
        self.menus_page_changed(tab);
        let keys: Vec<u64> = self.ext.xhrs.borrow().iter().filter(|(_, x)| x.tab == tab).map(|(k, _)| *k).collect();
        for key in keys {
            if let Some(xhr) = self.ext.xhrs.borrow_mut().remove(&key) {
                xhr.abort.abort();
            }
        }
    }

    // ---------------- Esc ----------------

    /// Esc on the Extensions page: the innermost thing closes first.
    pub(super) fn extensions_escape(&self, ui: &AppWindow) {
        let state = ui.global::<ExtensionsState>();
        if state.get_confirm_remove_id() >= 0 {
            state.set_confirm_remove_id(-1);
        } else if state.get_show_container_add() {
            if !state.get_container_add_busy() {
                self.container_cancel_add();
            }
        } else if state.get_show_install() {
            if !state.get_install_busy() {
                self.cancel_install();
            }
        } else if state.get_show_url_dialog() {
            if !state.get_url_busy() {
                state.set_show_url_dialog(false);
            } else {
                self.cancel_install();
                state.set_show_url_dialog(false);
            }
        } else if state.get_detail_id() >= 0 {
            state.set_detail_id(-1);
        } else if state.get_editor_id() >= 0 {
            self.extensions_close_editor();
        } else {
            self.close_extensions(ui);
        }
    }
}

/// Read a local `.user.js` / `.user.css` (at most 5 MiB of UTF-8).
fn read_source_file(path: &std::path::Path) -> Result<String, String> {
    let meta = std::fs::metadata(path).map_err(|e| format!("{}: {e}", path.display()))?;
    if meta.len() > MAX_SOURCE_BYTES as u64 {
        return Err("The file is larger than 5 MiB.".into());
    }
    let bytes = std::fs::read(path).map_err(|e| format!("{}: {e}", path.display()))?;
    String::from_utf8(bytes).map_err(|_| "The file is not UTF-8 text.".into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sites_and_colors() {
        assert_eq!(normalize_site(" www.Example.com/ "), Some("example.com".into()));
        assert_eq!(normalize_site("https://a.test/*"), Some("https://a.test/*".into()));
        assert_eq!(normalize_site("localhost"), None);
        assert_eq!(normalize_site("a b.com"), None);
        assert_eq!(parse_color("#f00"), Color::from_rgb_u8(255, 0, 0));
        assert_eq!(parse_color("#336699"), Color::from_rgb_u8(0x33, 0x66, 0x99));
        assert_eq!(parse_color("red").alpha(), 0);
    }
}
