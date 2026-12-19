//! Installed Chromium extensions.
//!
//! CEF has no API to load extensions any more; Prism uses the browser-level
//! DevTools command `Extensions.loadUnpacked` over its private pipe. Loads do
//! not outlive the process, so every enabled extension is loaded again at
//! start (its stored data is kept by Chromium). Disabling goes through a tiny
//! helper extension, because unloading over DevTools would erase that data.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard, RwLock};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use serde::Serialize;
use serde_json::{Value, json};

use super::crx::{self, Info};
use crate::cef_engine::view::{Geometry, ViewKind};
use crate::cef_engine::{View, ViewId, cdp, pipe};
use crate::services::{self, db};
use crate::storage::browser_db::ChromeExtensionRecord;
use crate::storage::db::now;

pub const HELPER_ID: &str = "oeebhpgpnhnggafakcghhgagkjdccnhn";
const HELPER_FILES: [(&str, &str); 3] = [
    ("manifest.json", include_str!("helper/manifest.json")),
    ("host.html", include_str!("helper/host.html")),
    ("host.js", include_str!("helper/host.js")),
];
const STORE: &str = "https://clients2.google.com/service/update2/crx";
const MAX_PACKAGE: usize = 256 << 20;
/// For tabs Chromium has not numbered (yet).
const UNKNOWN_TAB: i64 = 1 << 30;

/// A tab as extensions see it.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct TabInfo {
    pub view: ViewId,
    pub url: String,
    pub title: String,
    pub active: bool,
    pub pinned: bool,
    pub muted: bool,
    pub audible: bool,
    pub loading: bool,
    pub sleeping: bool,
}

#[derive(Debug, Clone)]
pub struct Entry {
    pub record: ChromeExtensionRecord,
    pub info: Info,
    pub loaded: bool,
    pub error: Option<String>,
    pub badge: String,
    /// `action.setPopup`: `Some("")` means "no pop-up".
    popup: Option<String>,
    listens: HashSet<String>,
}

impl Entry {
    pub fn popup_url(&self) -> Option<String> {
        let page = self.popup.clone().or_else(|| self.info.popup.clone()).filter(|p| !p.is_empty())?;
        Some(self.url(&page))
    }

    pub fn url(&self, page: &str) -> String {
        format!("chrome-extension://{}/{}", self.record.id, page.trim_start_matches('/'))
    }
}

/// For `prism://extensions`.
#[derive(Debug, Serialize)]
pub struct Row {
    pub id: String,
    pub name: String,
    pub version: String,
    pub description: String,
    pub enabled: bool,
    pub pinned: bool,
    pub unpacked: bool,
    pub options: bool,
    pub icon: Option<String>,
    pub permissions: Vec<String>,
    pub error: Option<String>,
}

pub struct Manager {
    dir: PathBuf,
    entries: Mutex<Vec<Entry>>,
    helper: Mutex<Option<View>>,
    tabs: RwLock<Vec<TabInfo>>,
    /// `(view, Chromium's tab number)`.
    numbers: RwLock<Vec<(ViewId, i64)>>,
    /// Installs, updates and removals one at a time.
    work: tokio::sync::Mutex<()>,
}

fn load(dir: &Path) -> Result<String> {
    let reply = pipe::call("Extensions.loadUnpacked", json!({ "path": dir }))?;
    Ok(reply["id"].as_str().context("Chromium did not load the extension")?.to_string())
}

async fn evaluate(view: &View, code: String) -> Result<Value> {
    let (tx, rx) = tokio::sync::oneshot::channel();
    let params = json!({ "expression": code, "awaitPromise": true, "returnByValue": true });
    cdp::call(view, None, "Runtime.evaluate", params, move |reply| drop(tx.send(reply)));
    let reply = tokio::time::timeout(Duration::from_secs(10), rx).await.context("no answer")??.map_err(anyhow::Error::msg)?;
    if let Some(error) = reply.get("exceptionDetails") {
        bail!("{}", error.pointer("/exception/description").and_then(Value::as_str).unwrap_or("the helper failed"));
    }
    Ok(reply.pointer("/result/value").cloned().unwrap_or(Value::Null))
}

fn data_url(path: &Path) -> Option<String> {
    use base64::Engine as _;
    let bytes = std::fs::read(path).ok().filter(|b| b.len() < 512 << 10)?;
    let mime = crate::system::favicons::sniff(&bytes)?.0;
    Some(format!("data:{mime};base64,{}", base64::engine::general_purpose::STANDARD.encode(bytes)))
}

impl Manager {
    pub fn new(dir: PathBuf) -> Self {
        Self {
            dir,
            entries: Mutex::default(),
            helper: Mutex::default(),
            tabs: RwLock::default(),
            numbers: RwLock::default(),
            work: tokio::sync::Mutex::new(()),
        }
    }

    fn lock(&self) -> MutexGuard<'_, Vec<Entry>> {
        self.entries.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn change(&self, id: &str, f: impl FnOnce(&mut Entry)) {
        if let Some(entry) = self.lock().iter_mut().find(|e| e.record.id == id) {
            f(entry);
        }
        crate::app::on_ui_thread(|app| app.extensions_changed());
    }

    pub fn entries(&self) -> Vec<Entry> {
        self.lock().clone()
    }

    pub fn get(&self, id: &str) -> Option<Entry> {
        self.lock().iter().find(|e| e.record.id == id).cloned()
    }

    pub fn rows(&self) -> Vec<Row> {
        self.entries()
            .into_iter()
            .map(|e| Row {
                permissions: crx::describe(&e.info),
                icon: e.info.icon.as_deref().and_then(data_url),
                options: e.info.options.is_some(),
                unpacked: e.record.source == "unpacked",
                id: e.record.id,
                name: e.record.name,
                version: e.record.version,
                description: e.record.description,
                enabled: e.record.enabled,
                pinned: e.record.pinned,
                error: e.error,
            })
            .collect()
    }

    /// Load what is installed. Blocking; run once after the engine started.
    pub fn start(&self) {
        self.clean_up();
        let records = db().chrome_extensions().unwrap_or_default();
        if records.is_empty() {
            return;
        }
        if let Err(err) = self.ensure_helper() {
            eprintln!("prism: the extension helper did not start: {err:#}");
        }
        let mut changed = Vec::new();
        for record in records {
            // Only what Prism itself unpacked; a developer's folder is left as it is.
            if record.source == "store" {
                match crx::refresh(Path::new(&record.dir)) {
                    Ok(true) => changed.push(record.id.clone()),
                    Ok(false) => {}
                    Err(err) => eprintln!("prism: {} was not brought up to date: {err:#}", record.name),
                }
            }
            self.open(record);
        }
        for id in changed {
            if let Err(err) = services::get().runtime.block_on(self.renew_worker(&id)) {
                eprintln!("prism: the extension {id} may still run its old background script: {err:#}");
            }
        }
        crate::app::on_ui_thread(|app| app.extensions_changed());
    }

    /// List an extension and load it if it is enabled.
    fn open(&self, record: ChromeExtensionRecord) -> Entry {
        let dir = PathBuf::from(&record.dir);
        let (info, mut error) = match crx::info(&dir) {
            Ok(info) => (info, None),
            Err(err) => (Info { name: record.name.clone(), ..Info::default() }, Some(format!("{err:#}"))),
        };
        let id = record.id.clone();
        let wanted = record.enabled && error.is_none();
        let mut entry = Entry { record, info, loaded: false, error: error.take(), badge: String::new(), popup: None, listens: HashSet::new() };
        // Listed before loading: the worker calls the bridge as soon as it starts,
        // and an unknown caller is turned away.
        self.put(entry.clone());
        if wanted {
            let result = load(&dir);
            let mut entries = self.lock();
            if let Some(listed) = entries.iter_mut().find(|e| e.record.id == id) {
                match result {
                    Ok(_) => listed.loaded = true,
                    Err(err) => listed.error = Some(format!("{err:#}")),
                }
                entry = listed.clone();
            }
        }
        entry
    }

    fn put(&self, entry: Entry) {
        let mut entries = self.lock();
        match entries.iter_mut().find(|e| e.record.id == entry.record.id) {
            Some(listed) => *listed = entry,
            None => entries.push(entry),
        }
    }

    /// Close the helper page before the engine shuts down.
    pub fn stop(&self) {
        if let Some(view) = self.helper.lock().ok().and_then(|mut h| h.take()) {
            view.close();
        }
    }

    fn ensure_helper(&self) -> Result<()> {
        let mut helper = self.helper.lock().unwrap_or_else(|e| e.into_inner());
        if helper.is_some() {
            return Ok(());
        }
        let dir = self.dir.join("prism-helper");
        std::fs::create_dir_all(&dir)?;
        for (name, text) in HELPER_FILES {
            std::fs::write(dir.join(name), text)?;
        }
        let id = load(&dir)?;
        if id != HELPER_ID {
            bail!("unexpected helper id {id}");
        }
        let geometry = Geometry { width: 1, height: 1, scale: 1.0 };
        let view = View::open(ViewKind::ExtensionPopup, &format!("chrome-extension://{HELPER_ID}/host.html"), geometry, 0);
        view.set_visible(false);
        *helper = Some(view);
        Ok(())
    }

    /// Chromium keeps a service worker's script and security policy from when it
    /// was registered. Switching the extension off and on registers it anew and
    /// keeps its data.
    async fn renew_worker(&self, id: &str) -> Result<()> {
        if !self.get(id).is_some_and(|e| e.loaded) {
            return Ok(()); // A disabled one is registered anew when it is enabled.
        }
        self.ask_helper(format!("setEnabled({}, false)", json!(id))).await?;
        tokio::time::sleep(Duration::from_millis(500)).await;
        self.ask_helper(format!("setEnabled({}, true)", json!(id))).await?;
        Ok(())
    }

    /// Call a function of the helper page.
    async fn ask_helper(&self, call: String) -> Result<Value> {
        let view = self.helper.lock().ok().and_then(|h| h.clone()).context("the extension helper is not running")?;
        for _ in 0..50 {
            if evaluate(&view, "typeof prism === 'object'".into()).await.is_ok_and(|v| v == true) {
                return evaluate(&view, format!("prism.{call}")).await;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        bail!("the extension helper is not ready")
    }

    // ---------------- Installing ----------------

    /// Install from the Chrome Web Store, after asking the user.
    pub async fn install(&'static self, id: &str) -> Result<()> {
        if !crx::valid_id(id) {
            bail!("this is not an extension address");
        }
        let _one = self.work.lock().await;
        if self.get(id).is_some_and(|e| e.error.is_none()) {
            bail!("it is already installed");
        }
        let file = download(&format!("{STORE}?response=redirect&prodversion={}&acceptformat=crx3&x=id%3D{id}%26uc", chromium_version())).await?;
        let staged = self.stage(id, file).await?;
        let info = crx::info(&staged)?;
        if !crate::app::confirm_extension(&info).await {
            let _ = std::fs::remove_dir_all(&staged);
            return Ok(());
        }
        let target = self.place(id, &info.version, &staged)?;
        self.finish(id, "store", target, info).await
    }

    /// Check and unpack a download into a temporary folder.
    async fn stage(&self, id: &str, file: Vec<u8>) -> Result<PathBuf> {
        let unique: String = crate::vault::random::<6>()?.iter().map(|b| format!("{b:02x}")).collect();
        let (staged, id) = (self.dir.join(format!("staging-{unique}")), id.to_string());
        tokio::task::spawn_blocking(move || {
            let unpacked = crx::open(&file, &id)
                .and_then(|p| crx::unpack(p.zip, &staged).map(|()| p))
                .and_then(|p| crx::adapt(&staged, &p.public_key));
            match unpacked {
                Ok(()) => Ok(staged),
                Err(err) => {
                    let _ = std::fs::remove_dir_all(&staged);
                    Err(err)
                }
            }
        })
        .await?
    }

    fn place(&self, id: &str, version: &str, staged: &Path) -> Result<PathBuf> {
        let version: String = version.chars().filter(|c| c.is_ascii_digit() || *c == '.').take(40).collect();
        let target = self.dir.join(id).join(if version.is_empty() { "0" } else { &version });
        if target.exists() {
            std::fs::remove_dir_all(&target)?;
        }
        if let Some(parent) = target.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::rename(staged, &target)?;
        Ok(target)
    }

    async fn finish(&'static self, id: &str, source: &str, dir: PathBuf, info: Info) -> Result<()> {
        let record = ChromeExtensionRecord {
            id: id.into(),
            name: info.name.clone(),
            version: info.version.clone(),
            description: info.description.clone(),
            dir: dir.to_string_lossy().into(),
            source: source.into(),
            enabled: true,
            pinned: true,
            installed_at: now(),
        };
        let before = self.get(id);
        let entry = tokio::task::spawn_blocking(move || -> Result<Entry> {
            self.ensure_helper()?;
            Ok(self.open(record))
        })
        .await??;
        if let Some(error) = &entry.error {
            match before {
                Some(old) => self.put(old),
                None => self.lock().retain(|e| e.record.id != id),
            }
            bail!("{error}");
        }
        db().put_chrome_extension(&entry.record)?;
        let name = entry.record.name.clone();
        self.number_tabs();
        crate::app::on_ui_thread(move |app| {
            app.extensions_changed();
            app.toast(&format!("{name} was added. Reload open pages to use it there."));
        });
        Ok(())
    }

    /// Developer mode: load a folder as it is.
    pub async fn install_unpacked(&'static self, dir: PathBuf) -> Result<()> {
        let _one = self.work.lock().await;
        let info = crx::info(&dir)?;
        if !crate::app::confirm_extension(&info).await {
            return Ok(());
        }
        let folder = dir.clone();
        let id = tokio::task::spawn_blocking(move || load(&folder)).await??;
        self.finish(&id, "unpacked", dir, info).await
    }

    pub async fn set_enabled(&'static self, id: &str, enabled: bool) -> Result<()> {
        let _one = self.work.lock().await;
        let entry = self.get(id).context("the extension is not installed")?;
        if entry.loaded {
            self.ask_helper(format!("setEnabled({}, {enabled})", json!(id))).await?;
        } else if enabled {
            let dir = PathBuf::from(&entry.record.dir);
            tokio::task::spawn_blocking(move || load(&dir)).await??;
        }
        db().set_chrome_extension_flags(id, enabled, entry.record.pinned)?;
        self.change(id, |e| {
            e.record.enabled = enabled;
            e.loaded |= enabled;
            e.error = None;
        });
        Ok(())
    }

    pub fn set_pinned(&self, id: &str, pinned: bool) -> Result<()> {
        let entry = self.get(id).context("the extension is not installed")?;
        db().set_chrome_extension_flags(id, entry.record.enabled, pinned)?;
        self.change(id, |e| e.record.pinned = pinned);
        Ok(())
    }

    /// Remove the extension, its data and (for store extensions) its files.
    pub async fn remove(&'static self, id: &str) -> Result<()> {
        let _one = self.work.lock().await;
        let entry = self.get(id).context("the extension is not installed")?;
        if entry.error.is_none() {
            if !entry.loaded {
                // Chromium only erases the data of extensions it knows.
                let dir = PathBuf::from(&entry.record.dir);
                tokio::task::spawn_blocking(move || load(&dir)).await??;
            }
            if let Err(err) = self.forget_uninstall_url(&entry).await {
                eprintln!("prism: {} may open a page as it goes: {err:#}", entry.record.name);
            }
            let owned = id.to_string();
            tokio::task::spawn_blocking(move || pipe::call("Extensions.uninstall", json!({ "id": owned }))).await??;
        }
        db().delete_chrome_extension(id)?;
        self.lock().retain(|e| e.record.id != id);
        let folder = self.dir.join(id);
        if folder.exists() {
            let _ = std::fs::remove_dir_all(folder);
        }
        crate::app::on_ui_thread(|app| app.extensions_changed());
        Ok(())
    }

    /// Clear `runtime.setUninstallURL`. Chromium would open that page in a window
    /// of its own, outside Prism. Only the extension itself may clear it, so one
    /// of its files is opened out of sight: the manifest, which runs no code.
    async fn forget_uninstall_url(&'static self, entry: &Entry) -> Result<()> {
        // A disabled extension's files cannot be opened, yet its page would be.
        // Switched on whatever Prism believes: Chromium can disable one itself.
        tokio::task::spawn_blocking(move || self.ensure_helper()).await??;
        self.ask_helper(format!("setEnabled({}, true)", json!(entry.record.id))).await?;
        let geometry = Geometry { width: 1, height: 1, scale: 1.0 };
        let url = entry.url("manifest.json");
        let view = View::open(ViewKind::ExtensionPopup, &url, geometry, 0);
        view.set_visible(false);
        let ready = "location.protocol === 'chrome-extension:' && typeof chrome?.runtime?.setUninstallURL === 'function'";
        let mut result = Err(anyhow::anyhow!("its page did not open"));
        for attempt in 1..=50 {
            // One asked for while the extension was still switching on is refused for good.
            if attempt % 10 == 0 {
                view.load(&url);
            }
            if evaluate(&view, ready.into()).await.is_ok_and(|v| v == true) {
                result = evaluate(&view, "chrome.runtime.setUninstallURL('').then(() => true)".into()).await.map(drop);
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        view.close();
        result
    }

    /// Bring store extensions up to date. New versions start with the next
    /// launch of Prism, so nothing changes under an open page.
    pub async fn update_all(&'static self) {
        // From the database: it already names versions that start next time.
        let installed = db().chrome_extensions().unwrap_or_default();
        for record in installed.into_iter().filter(|r| r.source == "store") {
            if let Err(err) = self.update(&record).await {
                eprintln!("prism: {} was not updated: {err:#}", record.name);
            }
        }
    }

    async fn update(&'static self, old: &ChromeExtensionRecord) -> Result<()> {
        let (id, have) = (old.id.as_str(), old.version.as_str());
        let query = format!(
            "{STORE}?response=updatecheck&prodversion={}&acceptformat=crx3&x=id%3D{id}%26v%3D{have}%26uc",
            chromium_version()
        );
        let answer = download(&query).await?;
        let Some((version, url)) = update_in(&String::from_utf8_lossy(&answer)) else { return Ok(()) };
        if !super::userscripts::store::version_newer(&version, have) {
            return Ok(());
        }
        let _one = self.work.lock().await;
        let staged = self.stage(id, download(&url).await?).await?;
        let info = crx::info(&staged)?;
        let known = crx::describe(&crx::info(Path::new(&old.dir))?);
        if crx::describe(&info).iter().any(|p| !known.contains(p) && p != "No special permissions") {
            // Asking for more than before needs the user's consent again.
            if !crate::app::confirm_extension(&info).await {
                let _ = std::fs::remove_dir_all(&staged);
                return Ok(());
            }
        }
        let dir = self.place(id, &info.version, &staged)?;
        let record = ChromeExtensionRecord {
            name: info.name.clone(),
            version: info.version.clone(),
            description: info.description.clone(),
            dir: dir.to_string_lossy().into(),
            ..old.clone()
        };
        db().put_chrome_extension(&record)?;
        Ok(())
    }

    /// Delete folders of versions that are no longer used.
    fn clean_up(&self) {
        let used: HashSet<PathBuf> = db().chrome_extensions().unwrap_or_default().into_iter().map(|r| r.dir.into()).collect();
        for folder in std::fs::read_dir(&self.dir).into_iter().flatten().flatten().map(|e| e.path()) {
            let name = folder.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
            if name.starts_with("staging-") {
                let _ = std::fs::remove_dir_all(&folder);
            } else if crx::valid_id(&name) {
                for version in std::fs::read_dir(&folder).into_iter().flatten().flatten().map(|e| e.path()) {
                    if !used.contains(&version) {
                        let _ = std::fs::remove_dir_all(version);
                    }
                }
            }
        }
    }

    // ---------------- Tabs, buttons and events ----------------

    fn number(&self, view: ViewId) -> i64 {
        let numbers = self.numbers.read().unwrap_or_else(|e| e.into_inner());
        numbers.iter().find(|(v, _)| *v == view).map_or(UNKNOWN_TAB + i64::from(view), |(_, n)| *n)
    }

    pub fn view_of(&self, tab: i64) -> Option<ViewId> {
        let tabs = self.tabs.read().ok()?;
        tabs.iter().map(|t| t.view).find(|v| self.number(*v) == tab)
    }

    /// `tabs.Tab` objects, with addresses only where the extension may see them.
    pub fn tabs_for(&self, entry: &Entry) -> Vec<Value> {
        let tabs = self.tabs.read().unwrap_or_else(|e| e.into_inner()).clone();
        tabs.iter().enumerate().map(|(index, tab)| self.describe_tab(entry, tab, index)).collect()
    }

    fn describe_tab(&self, entry: &Entry, tab: &TabInfo, index: usize) -> Value {
        let has = |p: &str| entry.info.permissions.iter().any(|x| x == p);
        let visible = has("tabs")
            || (tab.active && has("activeTab"))
            || entry.info.hosts.iter().any(|h| {
                h == "<all_urls>"
                    || super::userscripts::matcher::pattern_regex(h)
                        .and_then(|r| regex::Regex::new(&r).ok())
                        .is_some_and(|r| r.is_match(&tab.url))
            });
        let mut out = json!({
            "id": self.number(tab.view), "index": index, "windowId": 1, "active": tab.active, "highlighted": tab.active,
            "selected": tab.active, "pinned": tab.pinned, "audible": tab.audible, "discarded": tab.sleeping,
            "autoDiscardable": true, "incognito": false, "groupId": -1, "mutedInfo": { "muted": tab.muted },
            "status": if tab.loading { "loading" } else { "complete" },
        });
        if visible {
            out["url"] = tab.url.as_str().into();
            out["title"] = tab.title.as_str().into();
        }
        out
    }

    /// The app's tabs changed: remember them and tell the extensions that listen.
    pub fn set_tabs(&'static self, new: Vec<TabInfo>) {
        let old = {
            let mut tabs = self.tabs.write().unwrap_or_else(|e| e.into_inner());
            if *tabs == new {
                return;
            }
            std::mem::replace(&mut *tabs, new.clone())
        };
        let listeners: Vec<Entry> = self.lock().iter().filter(|e| e.loaded && !e.listens.is_empty()).cloned().collect();
        let unnumbered = new.iter().any(|t| self.number(t.view) >= UNKNOWN_TAB);
        if unnumbered && !self.lock().is_empty() {
            self.number_tabs();
        }
        for entry in listeners {
            for (event, args) in self.events(&entry, &old, &new) {
                self.send(&entry.record.id, event, args);
            }
        }
    }

    fn events(&self, entry: &Entry, old: &[TabInfo], new: &[TabInfo]) -> Vec<(&'static str, Value)> {
        let mut out = Vec::new();
        for (index, tab) in new.iter().enumerate() {
            let id = self.number(tab.view);
            let before = old.iter().find(|t| t.view == tab.view);
            let described = self.describe_tab(entry, tab, index);
            if before.is_none() {
                out.push(("created", json!([described])));
            }
            if tab.active && !before.is_some_and(|b| b.active) {
                out.push(("activated", json!([{ "tabId": id, "windowId": 1 }])));
            }
            if let Some(before) = before {
                let mut change = serde_json::Map::new();
                if before.loading != tab.loading {
                    change.insert("status".into(), described["status"].clone());
                }
                for (key, changed) in [("url", before.url != tab.url), ("title", before.title != tab.title)] {
                    if changed && let Some(value) = described.get(key) {
                        change.insert(key.into(), value.clone());
                    }
                }
                if before.audible != tab.audible {
                    change.insert("audible".into(), tab.audible.into());
                }
                if before.pinned != tab.pinned {
                    change.insert("pinned".into(), tab.pinned.into());
                }
                if !change.is_empty() {
                    out.push(("updated", json!([id, change, described])));
                }
            }
        }
        for tab in old.iter().filter(|t| !new.iter().any(|n| n.view == t.view)) {
            out.push(("removed", json!([self.number(tab.view), { "windowId": 1, "isWindowClosing": false }])));
        }
        out.retain(|(event, _)| entry.listens.contains(*event));
        out
    }

    fn send(&'static self, id: &str, event: &'static str, args: Value) {
        let call = format!("send({}, {}, {args})", json!(id), json!(event));
        services::get().runtime.spawn(async move {
            if let Err(err) = self.ask_helper(call).await {
                eprintln!("prism: an extension was not told about a tab: {err:#}");
            }
        });
    }

    /// The toolbar button of an extension without a pop-up was clicked.
    pub fn click(&'static self, id: &str) {
        let Some(entry) = self.get(id) else { return };
        let tab = self.tabs_for(&entry).into_iter().find(|t| t["active"] == true);
        self.send(id, "clicked", json!([tab]));
    }

    /// Learn Chromium's number for each open page.
    fn number_tabs(&'static self) {
        services::get().runtime.spawn(async move {
            // Let pages that are just opening register first.
            tokio::time::sleep(Duration::from_millis(400)).await;
            let Ok(Value::Object(targets)) = self.ask_helper("tabs()".into()).await else { return };
            let views = crate::app::tab_views().await;
            let mut numbers = Vec::new();
            for view in views {
                let (tx, rx) = tokio::sync::oneshot::channel();
                cdp::call(&view, None, "Target.getTargetInfo", json!({}), move |reply| drop(tx.send(reply)));
                let Ok(Ok(Ok(reply))) = tokio::time::timeout(Duration::from_secs(5), rx).await else { continue };
                let number = reply.pointer("/targetInfo/targetId").and_then(Value::as_str).and_then(|t| targets.get(t)?.as_i64());
                if let Some(number) = number {
                    numbers.push((view.id, number));
                }
            }
            *self.numbers.write().unwrap_or_else(|e| e.into_inner()) = numbers;
        });
    }

    pub(super) fn listen(&self, id: &str, event: &str) {
        if let Some(entry) = self.lock().iter_mut().find(|e| e.record.id == id)
            && ["clicked", "activated", "updated", "created", "removed"].contains(&event)
        {
            entry.listens.insert(event.to_string());
        }
    }

    /// `action.setBadgeText` / `setPopup`.
    pub(super) fn set_action(&self, id: &str, name: &str, details: &Value) {
        match name {
            "setBadgeText" => {
                let text: String = details["text"].as_str().unwrap_or_default().chars().take(4).collect();
                self.change(id, |e| e.badge = text);
            }
            "setPopup" => {
                let own = format!("chrome-extension://{id}/");
                let page = details["popup"].as_str().unwrap_or_default();
                let page = page.strip_prefix(&own).unwrap_or(page).to_string();
                if !page.contains("://") {
                    self.change(id, |e| e.popup = Some(page));
                }
            }
            _ => {}
        }
    }
}

fn chromium_version() -> String {
    format!("{}.0.0.0", cef::sys::CHROME_VERSION_MAJOR)
}

async fn download(url: &str) -> Result<Vec<u8>> {
    if !url.starts_with("https://") {
        bail!("only https downloads are allowed");
    }
    let client = crate::system::plain_client(Duration::from_secs(300))?;
    let mut response = client.get(url).send().await.context("the Chrome Web Store cannot be reached")?.error_for_status()?;
    if response.status() == reqwest::StatusCode::NO_CONTENT {
        bail!("the Chrome Web Store has no version of this extension for Prism");
    }
    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await? {
        body.extend_from_slice(&chunk);
        if body.len() > MAX_PACKAGE {
            bail!("the package is too large");
        }
    }
    Ok(body)
}

/// `(version, address)` in the store's answer to an update check.
fn update_in(xml: &str) -> Option<(String, String)> {
    let tag = xml.split("<updatecheck").nth(1)?.split('>').next()?;
    let attribute = |name: &str| {
        let value = tag.split(&format!(" {name}=")).nth(1)?;
        let quote = value.chars().next()?;
        Some(value[1..].split(quote).next()?.replace("&amp;", "&"))
    };
    Some((attribute("version")?, attribute("codebase")?)).filter(|(_, url)| url.starts_with("https://"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(permissions: &[&str], hosts: &[&str], listens: &[&str]) -> Entry {
        let own = |list: &[&str]| list.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        Entry {
            record: ChromeExtensionRecord {
                id: "a".repeat(32), name: "X".into(), version: "1".into(), description: String::new(), dir: String::new(),
                source: "store".into(), enabled: true, pinned: true, installed_at: 0,
            },
            info: Info { permissions: own(permissions), hosts: own(hosts), popup: Some("p.html".into()), ..Info::default() },
            loaded: true,
            error: None,
            badge: String::new(),
            popup: None,
            listens: own(listens).into_iter().collect(),
        }
    }

    fn tab(view: ViewId, url: &str, active: bool) -> TabInfo {
        TabInfo { view, url: url.into(), active, ..TabInfo::default() }
    }

    #[test]
    fn the_helper_manifest_matches_its_id() {
        use base64::Engine as _;
        let manifest: Value = serde_json::from_str(HELPER_FILES[0].1).unwrap();
        let key = base64::engine::general_purpose::STANDARD.decode(manifest["key"].as_str().unwrap()).unwrap();
        assert_eq!(crx::id_of(&key), HELPER_ID);
    }

    #[test]
    fn update_answers_are_read() {
        let xml = r#"<?xml version="1.0"?><gupdate><app appid="x"><updatecheck _esbAllowlist="false" codebase="https://c.test/a.crx?a=1&amp;b=2" status="ok" version="2.1"/></app></gupdate>"#;
        assert_eq!(update_in(xml), Some(("2.1".into(), "https://c.test/a.crx?a=1&b=2".into())));
        assert_eq!(update_in(r#"<gupdate><app><updatecheck status="noupdate"/></app></gupdate>"#), None);
        assert_eq!(update_in(""), None);
    }

    #[test]
    fn addresses_are_only_shown_with_permission() {
        let m = Manager::new(PathBuf::new());
        *m.tabs.write().unwrap() = vec![tab(1, "https://a.test/", true), tab(2, "https://b.test/", false)];
        let urls = |e: &Entry| m.tabs_for(e).iter().map(|t| t["url"].as_str().map(String::from)).collect::<Vec<_>>();
        assert_eq!(urls(&entry(&[], &[], &[])), [None, None]);
        assert_eq!(urls(&entry(&["activeTab"], &[], &[])), [Some("https://a.test/".into()), None]);
        assert_eq!(urls(&entry(&[], &["*://b.test/*"], &[])), [None, Some("https://b.test/".into())]);
        assert!(urls(&entry(&["tabs"], &[], &[])).iter().all(Option::is_some));
    }

    #[test]
    fn events_reach_only_those_who_listen() {
        let m = Manager::new(PathBuf::new());
        *m.numbers.write().unwrap() = vec![(1, 11), (2, 12)];
        let old = [tab(1, "https://a.test/", true)];
        let new = [tab(1, "https://a.test/x", false), tab(2, "https://b.test/", true)];
        let events = m.events(&entry(&["tabs"], &[], &["activated", "updated"]), &old, &new);
        assert_eq!(events.iter().map(|(e, _)| *e).collect::<Vec<_>>(), ["updated", "activated"]);
        assert_eq!(events[0].1[1]["url"], "https://a.test/x");
        assert_eq!(events[1].1[0]["tabId"], 12);
        assert!(m.events(&entry(&["tabs"], &[], &[]), &old, &new).is_empty());
    }

    #[test]
    fn set_popup_wins_over_the_manifest() {
        let mut e = entry(&[], &[], &[]);
        assert!(e.popup_url().unwrap().ends_with("/p.html"));
        e.popup = Some(String::new());
        assert_eq!(e.popup_url(), None);
    }
}
