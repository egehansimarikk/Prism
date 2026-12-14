//! Filter lists (Layer 2): subscriptions, imports, "My filters" and the
//! built-in list, compiled into WebKit content blockers.
//!
//! Each enabled list is converted on a worker thread ([`filters::convert`])
//! and compiled by WebKit into a bytecode cache under
//! `extensions/filters/compiled`. A list whose text did not change since the
//! last compile is loaded from that cache at startup. Compiled lists go into
//! the shared `UserContent`, so every tab gets them; blocking is paused per
//! tab for the sites in the allowlist (Site Info).

use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, HashMap};
use std::path::PathBuf;
use std::time::{Duration, Instant};

use sha2::Digest;
use slint::{ComponentHandle, ModelRc, SharedString, VecModel};

use super::{App, post};
use crate::browser::engine::content_filter;
use crate::browser::extensions::filters::{self, ContentFilter, Conversion, FilterStore};
use crate::storage::db::format_relative;
use crate::storage::filters_db::FilterListRecord;
use crate::{AppWindow, ExtensionsState, FilterRow};

/// Downloads larger than this are refused.
const MAX_LIST_BYTES: usize = 20 << 20;
/// First update check after startup, then once a minute.
const FIRST_CHECK: Duration = Duration::from_secs(10);
const CHECK_EVERY: Duration = Duration::from_secs(60);

/// One-click subscriptions (off until added).
pub(super) const PRESETS: &[(&str, &str)] = &[
    ("EasyList", "https://easylist.to/easylist/easylist.txt"),
    ("EasyPrivacy", "https://easylist.to/easylist/easyprivacy.txt"),
    ("Peter Lowe's list", "https://pgl.yoyo.org/adservers/serverlist.php?hostformat=adblockplus&showintro=0&mimetype=plaintext"),
];

/// A finished WebKit compile or cache load, applied in `tick`.
struct Done {
    id: i64,
    sha: String,
    /// Counts and metadata of a fresh compile (`None` = loaded from the cache).
    conversion: Option<(usize, usize, Option<String>, Option<u64>)>,
    result: Result<ContentFilter, String>,
}

enum Download {
    NotModified,
    Text { text: String, etag: String, last_modified: String },
}

pub(super) struct FiltersCtl {
    dir: PathBuf,
    store: Option<FilterStore>,
    compiled: RefCell<BTreeMap<i64, ContentFilter>>,
    /// Lists being downloaded or compiled, with what is happening.
    busy: RefCell<HashMap<i64, &'static str>>,
    done: std::rc::Rc<RefCell<Vec<Done>>>,
    builtin_id: Cell<i64>,
    started: Instant,
    last_check: Cell<Option<Instant>>,
    /// The "My filters" editor is open on this list.
    pub(super) editing: Cell<Option<i64>>,
}

impl FiltersCtl {
    pub(super) fn new(dir: PathBuf) -> Self {
        let store = FilterStore::new(&dir.join("compiled"));
        if store.is_none() {
            eprintln!("prism: WebKit's content-filter store is unavailable; using the script filter");
        }
        Self {
            dir,
            store,
            compiled: RefCell::new(BTreeMap::new()),
            busy: RefCell::new(HashMap::new()),
            done: std::rc::Rc::new(RefCell::new(Vec::new())),
            builtin_id: Cell::new(0),
            started: Instant::now(),
            last_check: Cell::new(None),
            editing: Cell::new(None),
        }
    }

    fn text_path(&self, id: i64) -> PathBuf {
        self.dir.join(format!("{id}.txt"))
    }

    fn read_text(&self, id: i64) -> Option<String> {
        std::fs::read_to_string(self.text_path(id)).ok()
    }

    fn write_text(&self, id: i64, text: &str) -> std::io::Result<()> {
        std::fs::create_dir_all(&self.dir)?;
        let path = self.text_path(id);
        let tmp = path.with_extension("tmp");
        std::fs::write(&tmp, text)?;
        std::fs::rename(&tmp, path)
    }
}

fn identifier(id: i64) -> String {
    format!("prism-list-{id}")
}

fn sha(text: &str) -> String {
    sha2::Sha256::digest(text.as_bytes()).iter().map(|b| format!("{b:02x}")).collect()
}

fn thousands(n: i64) -> String {
    let s = n.to_string();
    let mut out = String::new();
    for (i, c) in s.chars().enumerate() {
        if i > 0 && (s.len() - i) % 3 == 0 {
            out.push(',');
        }
        out.push(c);
    }
    out
}

/// The list's host, as its title until the list names itself.
fn host_title(url: &str) -> String {
    url::Url::parse(url).ok().and_then(|u| u.host_str().map(str::to_string)).unwrap_or_else(|| url.to_string())
}

impl App {
    // ---------------- Startup ----------------

    /// Create the built-in list, then load or compile every enabled list.
    pub(super) fn filters_init(&self) {
        let paused = self.db.filter_allowlist().unwrap_or_default();
        *self.flags.paused_hosts.borrow_mut() = paused;
        let records = self.db.list_filter_lists().unwrap_or_default();
        let builtin = match records.iter().find(|r| r.kind == "builtin") {
            Some(r) => r.id,
            None => match self.db.insert_filter_list("builtin", "Prism built-in", "") {
                Ok(id) => id,
                Err(err) => {
                    eprintln!("prism: cannot register the built-in filter list: {err:#}");
                    return;
                }
            },
        };
        self.filters.builtin_id.set(builtin);
        // Regenerated each start: it follows the code.
        let text = filters::builtin_list(content_filter::BLOCKED_HOSTS, content_filter::HIDE_SELECTORS);
        if self.filters.read_text(builtin).as_deref() != Some(text.as_str()) {
            if let Err(err) = self.filters.write_text(builtin, &text) {
                eprintln!("prism: cannot write the built-in filter list: {err}");
            }
        }
        for r in self.db.list_filter_lists().unwrap_or_default() {
            if r.enabled {
                self.filter_prepare(&r);
            }
        }
    }

    /// Load the cached bytecode of `r`, or compile it when its text changed.
    fn filter_prepare(&self, r: &FilterListRecord) {
        let Some(store) = &self.filters.store else {
            return;
        };
        let Some(text) = self.filters.read_text(r.id) else {
            // A subscription that was never downloaded: the update check fetches it.
            return;
        };
        let digest = sha(&text);
        if r.compiled_sha == digest {
            let id = r.id;
            let done = self.filters.done.clone();
            self.filters.busy.borrow_mut().insert(id, "Loading…");
            store.load(&identifier(id), move |result| {
                done.borrow_mut().push(Done { id, sha: digest, conversion: None, result });
            });
        } else {
            self.filter_compile(r.id, text);
        }
    }

    /// Convert `text` on a worker thread, then have WebKit compile it.
    fn filter_compile(&self, id: i64, text: String) {
        if self.filters.store.is_none() {
            return;
        }
        self.filters.busy.borrow_mut().insert(id, "Compiling…");
        self.refresh_filters();
        let digest = sha(&text);
        self.rt.spawn(async move {
            let conversion = tokio::task::spawn_blocking(move || filters::convert(&text)).await.unwrap_or_default();
            post(move |app, _| app.filter_converted(id, digest, conversion));
        });
    }

    fn filter_converted(&self, id: i64, digest: String, conversion: Conversion) {
        let Some(store) = &self.filters.store else {
            return;
        };
        let done = self.filters.done.clone();
        let counts = (conversion.converted, conversion.unsupported, conversion.title.clone(), conversion.expires);
        let started = Instant::now();
        store.save(&identifier(id), conversion.json(), move |result| {
            if cfg!(debug_assertions) {
                eprintln!("prism: filter list {id} compiled in {:.1} s", started.elapsed().as_secs_f64());
            }
            done.borrow_mut().push(Done { id, sha: digest, conversion: Some(counts), result });
        });
    }

    /// Apply finished compiles (from `extensions_tick`).
    pub(super) fn filters_tick(&self) {
        let finished: Vec<Done> = self.filters.done.borrow_mut().drain(..).collect();
        let changed = !finished.is_empty();
        for done in finished {
            self.filters.busy.borrow_mut().remove(&done.id);
            let Ok(Some(mut record)) = self.db.filter_list(done.id) else {
                continue;
            };
            match done.result {
                Ok(filter) => {
                    if let Some((converted, unsupported, title, expires)) = done.conversion {
                        record.rule_count = converted as i64;
                        record.unsupported_count = unsupported as i64;
                        if let (Some(t), "url" | "file") = (title, record.kind.as_str()) {
                            record.title = t;
                        }
                        record.expires_secs = expires.map_or(0, |e| e as i64);
                        record.compiled_sha = done.sha;
                    }
                    record.error.clear();
                    if record.enabled {
                        self.filters.compiled.borrow_mut().insert(done.id, filter);
                    }
                }
                Err(_) if done.conversion.is_none() => {
                    // The cache is gone or stale: compile from the text.
                    if let Some(text) = self.filters.read_text(done.id) {
                        self.filter_compile(done.id, text);
                    }
                    continue;
                }
                Err(err) => record.error = format!("WebKit could not compile this list: {err}"),
            }
            let _ = self.db.update_filter_list(&record);
            if self.filters.editing.get() == Some(done.id) {
                let note = if record.error.is_empty() {
                    format!("Saved: {} rules, {} unsupported.", thousands(record.rule_count), thousands(record.unsupported_count))
                } else {
                    record.error.clone()
                };
                if let Some(ui) = self.ui.upgrade() {
                    let state = ui.global::<ExtensionsState>();
                    state.set_editor_status(note.into());
                    state.set_editor_error(!record.error.is_empty());
                    state.set_editor_busy(false);
                }
            }
        }
        if changed {
            self.push_filters();
            self.refresh_filters();
        }
        let due = match self.filters.last_check.get() {
            None => self.filters.started.elapsed() >= FIRST_CHECK,
            Some(at) => at.elapsed() >= CHECK_EVERY,
        };
        if due {
            self.filters.last_check.set(Some(Instant::now()));
            self.filters_update_due();
        }
    }

    /// Give the tabs the compiled lists that are on (none while blocking is off).
    pub(super) fn push_filters(&self) {
        let on = self.flags.adblock.get();
        let enabled: Vec<i64> = self.db.list_filter_lists().unwrap_or_default().into_iter().filter(|r| r.enabled).map(|r| r.id).collect();
        let list: Vec<ContentFilter> = if on {
            let compiled = self.filters.compiled.borrow();
            enabled.iter().filter_map(|id| compiled.get(id).cloned()).collect()
        } else {
            Vec::new()
        };
        let builtin = self.filters.builtin_id.get();
        self.flags.compiled_filters.set(on && self.filters.compiled.borrow().contains_key(&builtin));
        if list.len() != self.ext.content.filter_count() || on {
            self.ext.content.set_filters(list);
            self.engine.borrow_mut().sync_user_content();
        }
    }

    // ---------------- The Filters section ----------------

    pub(super) fn refresh_filters(&self) {
        let Some(ui) = self.ui.upgrade() else { return };
        let state = ui.global::<ExtensionsState>();
        let records = self.db.list_filter_lists().unwrap_or_default();
        let busy = self.filters.busy.borrow();
        let rows: Vec<FilterRow> = records
            .iter()
            .map(|r| {
                let mut parts = Vec::new();
                if let Some(what) = busy.get(&r.id) {
                    parts.push(what.to_string());
                } else if r.rule_count > 0 || r.compiled_sha.len() > 1 {
                    parts.push(format!("{} rules", thousands(r.rule_count)));
                    if r.unsupported_count > 0 {
                        parts.push(format!("{} unsupported", thousands(r.unsupported_count)));
                    }
                } else if r.kind == "url" {
                    parts.push("Not downloaded yet".into());
                }
                if r.kind == "url" && r.last_updated > 0 {
                    parts.push(format!("updated {}", format_relative(r.last_updated)));
                }
                let kind = match r.kind.as_str() {
                    "builtin" => "Built in",
                    "custom" => "Your own rules",
                    "file" => "Imported",
                    _ => "",
                };
                if !kind.is_empty() {
                    parts.insert(0, kind.to_string());
                }
                FilterRow {
                    id: r.id as i32,
                    title: r.title.clone().into(),
                    detail: parts.join(" · ").into(),
                    source: SharedString::from(if r.kind == "url" { r.url.as_str() } else { "" }),
                    enabled: r.enabled,
                    kind: r.kind.clone().into(),
                    busy: busy.contains_key(&r.id),
                    error: r.error.clone().into(),
                }
            })
            .collect();
        state.set_filters(ModelRc::new(VecModel::from(rows)));
        let presets: Vec<SharedString> =
            PRESETS.iter().filter(|(_, url)| !records.iter().any(|r| r.url == *url)).map(|(name, _)| SharedString::from(*name)).collect();
        state.set_filter_presets(ModelRc::new(VecModel::from(presets)));
        state.set_filters_enabled(self.config.borrow().privacy.adblock_enabled);
        let compiled_rules: i64 =
            records.iter().filter(|r| r.enabled && self.filters.compiled.borrow().contains_key(&r.id)).map(|r| r.rule_count).sum();
        let paused = self.flags.paused_hosts.borrow().len();
        let mut summary = format!(
            "{} rules active in {} list{}",
            thousands(compiled_rules),
            self.filters.compiled.borrow().len(),
            if self.filters.compiled.borrow().len() == 1 { "" } else { "s" }
        );
        if self.filters.store.is_none() {
            summary = "WebKit's content-filter store is unavailable: only the script filter runs.".into();
        } else if paused > 0 {
            summary.push_str(&format!(" · paused on {paused} site{}", if paused == 1 { "" } else { "s" }));
        }
        state.set_filter_summary(summary.into());
    }

    /// The Settings › Privacy switch and the Filters section's master switch.
    pub(super) fn set_adblock(&self, on: bool) {
        self.update_config(|c| c.privacy.adblock_enabled = on);
        self.flags.adblock.set(on && !self.no_content_filter);
        if let Some(ui) = self.ui.upgrade() {
            ui.global::<crate::SettingsState>().set_adblock(on);
        }
        self.push_filters();
        self.refresh_filters();
    }

    pub(super) fn filter_toggle(&self, id: i32, on: bool) {
        let Ok(Some(mut record)) = self.db.filter_list(id as i64) else {
            return;
        };
        record.enabled = on;
        let _ = self.db.update_filter_list(&record);
        if on {
            if !self.filters.compiled.borrow().contains_key(&record.id) {
                self.filter_prepare(&record);
                if record.kind == "url" && self.filters.read_text(record.id).is_none() {
                    self.filter_update(record.id);
                }
            }
        } else {
            self.filters.compiled.borrow_mut().remove(&record.id);
        }
        self.push_filters();
        self.refresh_filters();
    }

    pub(super) fn filter_remove(&self, id: i32) {
        let id = id as i64;
        if id == self.filters.builtin_id.get() {
            return;
        }
        let _ = self.db.delete_filter_list(id);
        let _ = std::fs::remove_file(self.filters.text_path(id));
        if let Some(store) = &self.filters.store {
            store.remove(&identifier(id));
        }
        self.filters.compiled.borrow_mut().remove(&id);
        self.push_filters();
        self.refresh_filters();
    }

    // ---------------- Subscriptions ----------------

    /// Download the lists whose interval passed (one at a time).
    fn filters_update_due(&self) {
        if self.filters.busy.borrow().values().any(|w| *w == "Downloading…") {
            return;
        }
        let interval = i64::from(self.config.borrow().extensions.filter_update_interval_hours.max(1)) * 3600;
        let now = crate::storage::db::now();
        let due = self.db.list_filter_lists().unwrap_or_default().into_iter().find(|r| {
            let every = if r.expires_secs > 0 { r.expires_secs.min(interval) } else { interval };
            r.kind == "url" && r.enabled && now - r.last_updated >= every && !self.filters.busy.borrow().contains_key(&r.id)
        });
        if let Some(r) = due {
            self.filter_update(r.id);
        }
    }

    pub(super) fn filter_update(&self, id: i64) {
        let Ok(Some(record)) = self.db.filter_list(id) else {
            return;
        };
        if record.kind != "url" || self.filters.busy.borrow().contains_key(&id) {
            return;
        }
        let Some(client) = self.ext_fetch_client() else {
            return;
        };
        self.filters.busy.borrow_mut().insert(id, "Downloading…");
        self.refresh_filters();
        // Conditional only when the text we have is still on disk.
        let have_text = self.filters.read_text(id).is_some();
        let (etag, modified) = if have_text { (record.etag.clone(), record.last_modified.clone()) } else { (String::new(), String::new()) };
        let url = record.url.clone();
        self.rt.spawn(async move {
            let result = download_list(&client, &url, &etag, &modified).await;
            post(move |app, _| app.filter_downloaded(id, result));
        });
    }

    fn filter_downloaded(&self, id: i64, result: Result<Download, String>) {
        self.filters.busy.borrow_mut().remove(&id);
        let Ok(Some(mut record)) = self.db.filter_list(id) else {
            return;
        };
        match result {
            Ok(Download::NotModified) => {
                record.last_updated = crate::storage::db::now();
                record.error.clear();
                let _ = self.db.update_filter_list(&record);
            }
            Ok(Download::Text { text, etag, last_modified }) => {
                record.last_updated = crate::storage::db::now();
                record.etag = etag;
                record.last_modified = last_modified;
                record.error.clear();
                match self.filters.write_text(id, &text) {
                    Ok(()) => {
                        let _ = self.db.update_filter_list(&record);
                        if record.enabled && sha(&text) != record.compiled_sha {
                            self.filter_compile(id, text);
                        } else if record.enabled && !self.filters.compiled.borrow().contains_key(&id) {
                            self.filter_prepare(&record);
                        }
                    }
                    Err(err) => {
                        record.error = format!("Cannot save the list: {err}");
                        let _ = self.db.update_filter_list(&record);
                    }
                }
            }
            Err(err) => {
                // Retried at the next interval; the old text keeps working.
                record.last_updated = crate::storage::db::now();
                record.error = err;
                let _ = self.db.update_filter_list(&record);
            }
        }
        self.refresh_filters();
    }

    pub(super) fn filter_update_all(&self) {
        for r in self.db.list_filter_lists().unwrap_or_default() {
            if r.kind == "url" && r.enabled {
                self.filter_update(r.id);
            }
        }
    }

    /// Subscribe to `url` (https only).
    pub(super) fn filter_add_url(&self, input: &str) -> Result<(), String> {
        let url = input.trim();
        let parsed = url::Url::parse(url).map_err(|_| "Enter the full https:// address of a filter list.".to_string())?;
        if parsed.scheme() != "https" {
            return Err("Filter lists are only downloaded over https.".into());
        }
        if self.db.list_filter_lists().unwrap_or_default().iter().any(|r| r.url == url) {
            return Err("That list is already added.".into());
        }
        let id = self.db.insert_filter_list("url", &host_title(url), url).map_err(|e| format!("{e:#}"))?;
        self.filter_update(id);
        self.refresh_filters();
        Ok(())
    }

    pub(super) fn filter_add_preset(&self, name: &str) {
        if let Some((title, url)) = PRESETS.iter().find(|(n, _)| *n == name) {
            if self.filter_add_url(url).is_ok() {
                if let Some(r) = self.db.list_filter_lists().unwrap_or_default().into_iter().find(|r| r.url == *url) {
                    let _ = self.db.update_filter_list(&FilterListRecord { title: title.to_string(), ..r });
                }
                self.refresh_filters();
            }
        }
    }

    pub(super) fn filter_import_file(&self) {
        self.rt.spawn(async move {
            let picked = rfd::AsyncFileDialog::new()
                .set_title("Import a filter list")
                .add_filter("Filter lists and hosts files", &["txt", "list", "hosts"])
                .add_filter("All files", &["*"])
                .pick_file()
                .await
                .map(|h| h.path().to_path_buf());
            let Some(path) = picked else { return };
            let result = tokio::task::spawn_blocking({
                let path = path.clone();
                move || -> Result<String, String> {
                    let meta = std::fs::metadata(&path).map_err(|e| e.to_string())?;
                    if meta.len() > MAX_LIST_BYTES as u64 {
                        return Err("The file is larger than 20 MiB.".into());
                    }
                    let bytes = std::fs::read(&path).map_err(|e| e.to_string())?;
                    Ok(String::from_utf8_lossy(&bytes).into_owned())
                }
            })
            .await
            .unwrap_or_else(|e| Err(e.to_string()));
            let title = path.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_else(|| "Imported list".into());
            post(move |app, _| match result {
                Ok(text) => app.filter_add_text("file", &title, text),
                Err(err) => app.banner(&format!("Cannot import the list: {err}"), true, Some(8)),
            });
        });
    }

    fn filter_add_text(&self, kind: &str, title: &str, text: String) {
        let id = match self.db.insert_filter_list(kind, title, "") {
            Ok(id) => id,
            Err(err) => {
                return self.banner(&format!("Cannot add the list: {err:#}"), true, Some(8));
            }
        };
        if let Err(err) = self.filters.write_text(id, &text) {
            return self.banner(&format!("Cannot save the list: {err}"), true, Some(8));
        }
        self.filter_compile(id, text);
        self.refresh_filters();
    }

    // ---------------- "My filters" ----------------

    /// Open the editor on a custom list (`id` 0 = the "My filters" list, created on save).
    pub(super) fn filter_edit(&self, ui: &AppWindow, id: i32) {
        let records = self.db.list_filter_lists().unwrap_or_default();
        let record = if id > 0 { records.iter().find(|r| r.id == id as i64) } else { records.iter().find(|r| r.kind == "custom") };
        let text = record.and_then(|r| self.filters.read_text(r.id)).unwrap_or_else(|| {
            "! My filters: one rule per line (Adblock Plus syntax).\n! ||ads.example.com^        block a host\n! example.com##.banner      hide an element\n! @@||example.com^$document allow a site\n".into()
        });
        let editable = record.is_none_or(|r| r.kind == "custom");
        self.filters.editing.set(Some(record.map_or(0, |r| r.id)));
        let state = ui.global::<ExtensionsState>();
        state.set_editor_kind(1);
        state.set_editor_text(text.into());
        state.set_editor_title(record.map_or("My filters".to_string(), |r| r.title.clone()).into());
        state.set_editor_status(
            if editable {
                "Ctrl+S saves and compiles. Adblock Plus / uBlock Origin syntax."
            } else {
                "This list is replaced when it updates; edits are not kept."
            }
            .into(),
        );
        state.set_editor_error(false);
        state.set_editor_busy(false);
        state.set_editor_id(1);
        self.editor_opened(&state.get_editor_text());
    }

    pub(super) fn filter_save_editor(&self, ui: &AppWindow) {
        let state = ui.global::<ExtensionsState>();
        let text = state.get_editor_text().to_string();
        let id = match self.filters.editing.get() {
            Some(id) if id > 0 => id,
            _ => match self.db.insert_filter_list("custom", "My filters", "") {
                Ok(id) => id,
                Err(err) => {
                    state.set_editor_status(format!("Cannot save: {err:#}").into());
                    state.set_editor_error(true);
                    return;
                }
            },
        };
        self.filters.editing.set(Some(id));
        if let Err(err) = self.filters.write_text(id, &text) {
            state.set_editor_status(format!("Cannot save: {err}").into());
            state.set_editor_error(true);
            return;
        }
        state.set_editor_busy(true);
        state.set_editor_status("Compiling…".into());
        state.set_editor_error(false);
        if let Ok(Some(mut record)) = self.db.filter_list(id) {
            if !record.enabled {
                record.enabled = true;
                let _ = self.db.update_filter_list(&record);
            }
        }
        self.filter_compile(id, text);
    }

    // ---------------- Pause blocking on a site ----------------

    pub(super) fn set_site_blocking(&self, host: &str, blocking: bool) {
        let host = host.trim_start_matches("www.").to_ascii_lowercase();
        if host.is_empty() {
            return;
        }
        if let Err(err) = self.db.set_filter_allowed(&host, !blocking) {
            self.banner(&format!("Could not save: {err:#}"), true, Some(6));
            return;
        }
        *self.flags.paused_hosts.borrow_mut() = self.db.filter_allowlist().unwrap_or_default();
        // Every open tab on that site follows at once; the page itself reloads
        // to drop or fetch what was (not) blocked.
        let tabs: Vec<(i32, bool)> = self.engine.borrow().tabs().iter().map(|t| (t.id, self.flags.filters_paused_for(&t.url))).collect();
        for (tab, paused) in tabs {
            self.engine.borrow_mut().set_filters_paused(tab, paused);
        }
        self.refresh_filters();
    }
}

async fn download_list(client: &reqwest::Client, url: &str, etag: &str, modified: &str) -> Result<Download, String> {
    let mut request = client.get(url);
    if !etag.is_empty() {
        request = request.header(reqwest::header::IF_NONE_MATCH, etag);
    }
    if !modified.is_empty() {
        request = request.header(reqwest::header::IF_MODIFIED_SINCE, modified);
    }
    let mut response = request.send().await.map_err(|e| format!("Download failed: {}", e.without_url()))?;
    if response.status() == reqwest::StatusCode::NOT_MODIFIED {
        return Ok(Download::NotModified);
    }
    if !response.status().is_success() {
        return Err(format!("Download failed: HTTP {}", response.status()));
    }
    let header =
        |name: reqwest::header::HeaderName| response.headers().get(name).and_then(|v| v.to_str().ok()).unwrap_or_default().to_string();
    let etag = header(reqwest::header::ETAG);
    let last_modified = header(reqwest::header::LAST_MODIFIED);
    let mut data = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(|e| format!("Download failed: {}", e.without_url()))? {
        if data.len() + chunk.len() > MAX_LIST_BYTES {
            return Err("The list is larger than 20 MiB.".into());
        }
        data.extend_from_slice(&chunk);
    }
    let text = String::from_utf8_lossy(&data).into_owned();
    if text.trim_start().starts_with('<') {
        return Err("The address returned a web page, not a filter list.".into());
    }
    Ok(Download::Text { text, etag, last_modified })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formatting() {
        assert_eq!(thousands(0), "0");
        assert_eq!(thousands(1234), "1,234");
        assert_eq!(thousands(1_234_567), "1,234,567");
        assert_eq!(host_title("https://easylist.to/easylist/easylist.txt"), "easylist.to");
        assert_eq!(identifier(7), "prism-list-7");
    }
}
