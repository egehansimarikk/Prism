//! Installed userscripts and user styles.
//!
//! The source of each item is a file under `~/.local/share/prism/extensions/`
//! (`scripts/<uuid>.user.js`, `styles/<uuid>.user.css`); `@require` and
//! `@resource` downloads sit next to them, named by their SHA-256. The
//! registry (order, enabled state, user settings, stored values) lives in
//! `prism.db`. The files are the truth for the code: editing one by hand and
//! choosing "Reload from disk" picks up the change.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, anyhow, bail};
use base64::Engine as _;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use sha2::Digest;

use super::gm::{self, ScriptBuild};
use super::matcher::{self, Rules};
use super::meta::{self, InjectInto, Kind, Meta, RunAt};
use super::usercss;
use super::{ContentSpec, world_names};
use crate::storage::db::Database;
use crate::storage::extensions_db::ExtensionRecord;

/// Largest userscript / user style source accepted.
pub const MAX_SOURCE_BYTES: usize = 5 << 20;
const MAX_REQUIRE_BYTES: usize = 5 << 20;
const MAX_RESOURCE_BYTES: usize = 2 << 20;

/// The user's per-item choices (`settings_json`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct ExtSettings {
    pub user_matches: Vec<String>,
    pub user_excludes: Vec<String>,
    pub run_at: Option<RunAt>,
    pub inject_into: Option<InjectInto>,
    /// Hosts the user allowed for `GM_xmlhttpRequest` beyond `@connect`.
    pub approved_connects: Vec<String>,
    /// UserCSS `@var` values.
    pub vars: HashMap<String, String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct Asset {
    pub url: String,
    pub sha256: String,
    #[serde(default)]
    pub mime: String,
}

/// Downloads of `@require` and `@resource` (`assets_json`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct Assets {
    pub requires: Vec<Asset>,
    pub resources: Vec<Asset>,
}

#[derive(Debug, Clone)]
pub struct Extension {
    pub id: i64,
    pub kind: Kind,
    pub uuid: String,
    pub meta: Meta,
    pub enabled: bool,
    pub source: String,
    pub source_url: String,
    pub settings: ExtSettings,
    pub assets: Assets,
    /// The file is missing or no longer parses; the item does not run.
    pub error: Option<String>,
    requires_src: Vec<String>,
    resources_data: HashMap<String, (String, String)>,
}

impl Extension {
    /// Runs in its own script world with the Rust channel.
    pub fn isolated(&self) -> bool {
        match self.settings.inject_into.unwrap_or(self.meta.inject_into) {
            InjectInto::Page => false,
            InjectInto::Content => true,
            InjectInto::Auto => self.meta.is_privileged(),
        }
    }

    pub fn run_at(&self) -> RunAt {
        self.settings.run_at.unwrap_or(self.meta.run_at)
    }

    pub fn rules(&self) -> Rules<'_> {
        Rules {
            matches: &self.meta.matches,
            includes: &self.meta.includes,
            excludes: &self.meta.excludes,
            exclude_matches: &self.meta.exclude_matches,
            user_matches: &self.settings.user_matches,
            user_excludes: &self.settings.user_excludes,
        }
    }

    /// The URL patterns this item names (for the "where it runs" summary).
    pub fn site_entries(&self) -> Vec<String> {
        match self.kind {
            Kind::Script => {
                self.meta.matches.iter().chain(&self.meta.includes).chain(&self.settings.user_matches).cloned().collect()
            }
            Kind::Style => style_sites(&self.source, &self.meta),
        }
    }

    pub fn site_summary(&self) -> String {
        matcher::site_summary(&self.site_entries())
    }
}

/// Hosts a user style applies to, as patterns (`All sites` when it has global CSS).
fn style_sites(source: &str, meta: &Meta) -> Vec<String> {
    let mut out = Vec::new();
    for section in usercss::compile(source, meta, &HashMap::new()) {
        if section.allow.iter().any(|a| matcher::ALL_WEB.contains(&a.as_str())) {
            return vec!["*".into()];
        }
        out.extend(section.allow);
        out.extend(section.regexps.into_iter().map(|r| format!("/{r}/")));
    }
    out
}

/// One line of the install dialog's permission list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Risk {
    pub text: String,
    /// 0 information, 1 caution, 2 danger.
    pub level: u8,
}

/// What the install dialog shows before anything is written.
#[derive(Debug, Clone)]
pub struct Preview {
    pub meta: Meta,
    pub source: String,
    pub source_url: String,
    pub risks: Vec<Risk>,
    /// The installed item this would update: `(id, installed version)`.
    pub existing: Option<(i64, String)>,
}

/// Downloaded `@require` / `@resource` bodies, by URL (fragment included).
#[derive(Debug, Clone, Default)]
pub struct Fetched {
    pub requires: Vec<(String, Vec<u8>)>,
    pub resources: Vec<(String, Vec<u8>, String)>,
}

pub struct ExtensionStore {
    dir: PathBuf,
    pub items: Vec<Extension>,
}

fn kind_dir(kind: Kind) -> &'static str {
    match kind {
        Kind::Script => "scripts",
        Kind::Style => "styles",
    }
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// Write via a temp file and `rename(2)`.
fn write_atomic(path: &Path, bytes: &[u8]) -> Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).with_context(|| format!("cannot create {}", dir.display()))?;
    }
    let tmp = path.with_extension("tmp");
    std::fs::write(&tmp, bytes).with_context(|| format!("cannot write {}", tmp.display()))?;
    std::fs::rename(&tmp, path).with_context(|| format!("cannot replace {}", path.display()))?;
    Ok(())
}

impl ExtensionStore {
    pub fn default_dir() -> PathBuf {
        dirs::data_dir().unwrap_or_else(|| PathBuf::from(".local/share")).join("prism").join("extensions")
    }

    pub fn load(db: &Database, dir: PathBuf) -> Self {
        let records = db.list_extensions().unwrap_or_else(|err| {
            eprintln!("prism: cannot read installed extensions: {err:#}");
            Vec::new()
        });
        let mut store = Self { dir, items: Vec::new() };
        store.items = records.into_iter().map(|r| store.load_record(r)).collect();
        store
    }

    fn load_record(&self, r: ExtensionRecord) -> Extension {
        let kind = Kind::parse(&r.kind);
        let mut ext = Extension {
            id: r.id,
            kind,
            uuid: r.uuid,
            meta: serde_json::from_str(&r.meta_json).unwrap_or_default(),
            enabled: r.enabled,
            source: String::new(),
            source_url: r.source_url,
            settings: serde_json::from_str(&r.settings_json).unwrap_or_default(),
            assets: serde_json::from_str(&r.assets_json).unwrap_or_default(),
            error: None,
            requires_src: Vec::new(),
            resources_data: HashMap::new(),
        };
        if ext.meta.name.is_empty() {
            ext.meta.name = r.name;
        }
        self.read_source(&mut ext);
        ext
    }

    pub fn source_path(&self, ext: &Extension) -> PathBuf {
        self.dir.join(kind_dir(ext.kind)).join(format!("{}.{}", ext.uuid, ext.kind.extension()))
    }

    fn asset_path(&self, folder: &str, sha: &str) -> PathBuf {
        self.dir.join(folder).join(sha)
    }

    /// (Re)read the source file and cached assets of `ext`.
    fn read_source(&self, ext: &mut Extension) {
        ext.error = None;
        match std::fs::read_to_string(self.source_path(ext)) {
            Ok(text) => match meta::parse(&text) {
                Ok(m) if m.kind == ext.kind => {
                    ext.meta = m;
                    ext.source = text;
                }
                Ok(_) => ext.error = Some("The file no longer holds the same kind of item.".into()),
                Err(e) => {
                    ext.source = text;
                    ext.error = Some(e);
                }
            },
            Err(e) => ext.error = Some(format!("Cannot read {}: {e}", self.source_path(ext).display())),
        }
        ext.requires_src.clear();
        for asset in &ext.assets.requires {
            match std::fs::read(self.asset_path("requires", &asset.sha256)) {
                Ok(bytes) => ext.requires_src.push(String::from_utf8_lossy(&bytes).into_owned()),
                Err(_) => ext.error = Some(format!("A required library is missing: {}", asset.url)),
            }
        }
        ext.resources_data.clear();
        for r in &ext.meta.resources {
            let Some(asset) = ext.assets.resources.iter().find(|a| a.url == r.url) else { continue };
            if let Ok(bytes) = std::fs::read(self.asset_path("resources", &asset.sha256)) {
                let b64 = base64::engine::general_purpose::STANDARD.encode(bytes);
                ext.resources_data.insert(r.name.clone(), (asset.mime.clone(), b64));
            }
        }
    }

    pub fn get(&self, id: i64) -> Option<&Extension> {
        self.items.iter().find(|e| e.id == id)
    }

    fn get_mut(&mut self, id: i64) -> Option<&mut Extension> {
        self.items.iter_mut().find(|e| e.id == id)
    }

    fn find_existing(&self, meta: &Meta) -> Option<&Extension> {
        self.items.iter().find(|e| e.kind == meta.kind && e.meta.name == meta.name && e.meta.namespace == meta.namespace)
    }

    /// Parse `source` for the install dialog.
    pub fn preview(&self, source: &str, source_url: &str) -> Result<Preview, String> {
        if source.len() > MAX_SOURCE_BYTES {
            return Err("The file is larger than 5 MiB.".into());
        }
        let meta = meta::parse(source)?;
        let existing = self.find_existing(&meta);
        let risks = risks(&meta, source, existing.map(|e| (&e.meta, e.source.as_str())));
        Ok(Preview {
            existing: existing.map(|e| (e.id, e.meta.version.clone())),
            meta,
            source: source.to_string(),
            source_url: source_url.to_string(),
            risks,
        })
    }

    /// URLs of `@require` / `@resource` that must be downloaded before
    /// committing `meta` (all of them on install/update; only new ones on an edit).
    pub fn missing_assets(&self, target: Option<i64>, meta: &Meta, refetch: bool) -> (Vec<String>, Vec<String>) {
        let cached = target.and_then(|id| self.get(id)).map(|e| e.assets.clone()).unwrap_or_default();
        let have = |list: &[Asset], url: &str| !refetch && list.iter().any(|a| a.url == url);
        let requires = meta.requires.iter().filter(|u| !have(&cached.requires, u)).cloned().collect();
        let resources = meta.resources.iter().map(|r| r.url.clone()).filter(|u| !have(&cached.resources, u)).collect();
        (requires, resources)
    }

    /// Install, update or save `source`. `target` is the item being edited
    /// (`None` = install; an item with the same name and namespace is
    /// updated when `replace` is set, otherwise that is an error).
    pub fn commit(
        &mut self,
        db: &Database,
        target: Option<i64>,
        replace: bool,
        source: &str,
        source_url: &str,
        fetched: &Fetched,
    ) -> Result<i64> {
        if source.len() > MAX_SOURCE_BYTES {
            bail!("The source is larger than 5 MiB.");
        }
        let meta = meta::parse(source).map_err(|e| anyhow!(e))?;
        let target = match target {
            Some(id) => {
                let ext = self.get(id).ok_or_else(|| anyhow!("The item no longer exists."))?;
                if ext.kind != meta.kind {
                    bail!("A {} cannot be turned into a {}.", ext.kind.as_str(), meta.kind.as_str());
                }
                if let Some(other) = self.find_existing(&meta).filter(|o| o.id != id) {
                    bail!("Another {} is already named {:?}.", other.kind.as_str(), other.meta.name);
                }
                Some(id)
            }
            None => match self.find_existing(&meta).map(|e| e.id) {
                Some(id) if replace => Some(id),
                Some(_) => bail!("A {} named {:?} is already installed.", meta.kind.as_str(), meta.name),
                None => None,
            },
        };
        let previous = target.and_then(|id| self.get(id)).map(|e| e.assets.clone()).unwrap_or_default();

        // Downloads first: nothing is written if one is missing.
        let mut assets = Assets::default();
        for url in &meta.requires {
            let asset = match fetched.requires.iter().find(|(u, _)| u == url) {
                Some((_, bytes)) => self.store_asset("requires", url, bytes, "application/javascript")?,
                None => previous.requires.iter().find(|a| &a.url == url).cloned().ok_or_else(|| anyhow!("@require {url} was not downloaded."))?,
            };
            assets.requires.push(asset);
        }
        for r in &meta.resources {
            let asset = match fetched.resources.iter().find(|(u, _, _)| *u == r.url) {
                Some((_, bytes, mime)) => self.store_asset("resources", &r.url, bytes, mime)?,
                None => previous.resources.iter().find(|a| a.url == r.url).cloned().ok_or_else(|| anyhow!("@resource {} was not downloaded.", r.url))?,
            };
            assets.resources.push(asset);
        }

        let mut record = ExtensionRecord {
            kind: meta.kind.as_str().into(),
            name: meta.name.clone(),
            namespace: meta.namespace.clone(),
            version: meta.version.clone(),
            description: meta.description.clone(),
            enabled: true,
            source_url: source_url.to_string(),
            meta_json: serde_json::to_string(&meta)?,
            settings_json: "{}".into(),
            assets_json: serde_json::to_string(&assets)?,
            ..ExtensionRecord::default()
        };
        let id = match target {
            Some(id) => {
                let ext = self.get(id).ok_or_else(|| anyhow!("The item no longer exists."))?;
                write_atomic(&self.source_path(ext), source.as_bytes())?;
                record.id = id;
                if source_url.is_empty() {
                    record.source_url = ext.source_url.clone();
                }
                db.update_extension_content(&record)?;
                id
            }
            None => {
                record.uuid = crate::browser::scripts::session_token();
                let probe = Extension {
                    id: 0,
                    kind: meta.kind,
                    uuid: record.uuid.clone(),
                    meta: meta.clone(),
                    enabled: true,
                    source: String::new(),
                    source_url: String::new(),
                    settings: ExtSettings::default(),
                    assets: Assets::default(),
                    error: None,
                    requires_src: Vec::new(),
                    resources_data: HashMap::new(),
                };
                write_atomic(&self.source_path(&probe), source.as_bytes())?;
                let id = db.insert_extension(&record)?;
                self.items.push(Extension { id, ..probe });
                id
            }
        };
        let source_url = record.source_url.clone();
        let mut ext = self.get(id).cloned().ok_or_else(|| anyhow!("The item no longer exists."))?;
        ext.assets = assets;
        ext.source_url = source_url;
        self.read_source(&mut ext);
        if let Some(slot) = self.get_mut(id) {
            *slot = ext;
        }
        Ok(id)
    }

    fn store_asset(&self, folder: &str, url: &str, bytes: &[u8], mime: &str) -> Result<Asset> {
        let sha = hex(&sha2::Sha256::digest(bytes));
        let path = self.asset_path(folder, &sha);
        if !path.exists() {
            write_atomic(&path, bytes)?;
        }
        Ok(Asset { url: url.to_string(), sha256: sha, mime: mime.to_string() })
    }

    /// Re-read an item's file (after editing it in another program).
    pub fn reload_from_disk(&mut self, db: &Database, id: i64) -> Result<()> {
        let mut ext = self.get(id).cloned().ok_or_else(|| anyhow!("The item no longer exists."))?;
        self.read_source(&mut ext);
        if let Some(err) = &ext.error {
            let message = err.clone();
            if let Some(slot) = self.get_mut(id) {
                slot.error = Some(message.clone());
            }
            bail!(message);
        }
        let record = ExtensionRecord {
            id,
            name: ext.meta.name.clone(),
            namespace: ext.meta.namespace.clone(),
            version: ext.meta.version.clone(),
            description: ext.meta.description.clone(),
            source_url: ext.source_url.clone(),
            meta_json: serde_json::to_string(&ext.meta)?,
            assets_json: serde_json::to_string(&ext.assets)?,
            ..ExtensionRecord::default()
        };
        db.update_extension_content(&record)?;
        if let Some(slot) = self.get_mut(id) {
            *slot = ext;
        }
        Ok(())
    }

    pub fn set_enabled(&mut self, db: &Database, id: i64, enabled: bool) -> Result<()> {
        db.set_extension_enabled(id, enabled)?;
        if let Some(ext) = self.get_mut(id) {
            ext.enabled = enabled;
        }
        Ok(())
    }

    pub fn update_settings(&mut self, db: &Database, id: i64, f: impl FnOnce(&mut ExtSettings)) -> Result<()> {
        let ext = self.get_mut(id).ok_or_else(|| anyhow!("The item no longer exists."))?;
        let mut settings = ext.settings.clone();
        f(&mut settings);
        db.set_extension_settings(id, &serde_json::to_string(&settings)?)?;
        ext.settings = settings;
        Ok(())
    }

    /// Uninstall: the database row (and its stored values) and the source file.
    /// Shared `@require` downloads are kept unless nothing else uses them.
    pub fn remove(&mut self, db: &Database, id: i64) -> Result<()> {
        let Some(index) = self.items.iter().position(|e| e.id == id) else { return Ok(()) };
        db.delete_extension(id)?;
        let ext = self.items.remove(index);
        let _ = std::fs::remove_file(self.source_path(&ext));
        for (folder, list) in [("requires", &ext.assets.requires), ("resources", &ext.assets.resources)] {
            for asset in list {
                let used = self.items.iter().any(|o| {
                    o.assets.requires.iter().chain(&o.assets.resources).any(|a| a.sha256 == asset.sha256)
                });
                if !used {
                    let _ = std::fs::remove_file(self.asset_path(folder, &asset.sha256));
                }
            }
        }
        Ok(())
    }

    /// Everything that should run now, in order.
    pub fn specs(&self, db: &Database, scripts_on: bool, styles_on: bool) -> Vec<ContentSpec> {
        let mut specs = Vec::new();
        let mut regexp_sheets: Vec<(String, Vec<String>)> = Vec::new();
        for ext in self.items.iter().filter(|e| e.enabled && e.error.is_none()) {
            match ext.kind {
                Kind::Script if scripts_on => specs.push(self.script_spec(db, ext)),
                Kind::Style if styles_on => {
                    for section in usercss::compile(&ext.source, &ext.meta, &ext.settings.vars) {
                        if !section.regexps.is_empty() {
                            regexp_sheets.push((section.css.clone(), section.regexps.clone()));
                        }
                        if !section.allow.is_empty() {
                            specs.push(ContentSpec::Style { css: section.css, allow: section.allow, block: Vec::new() });
                        }
                    }
                }
                _ => {}
            }
        }
        if !regexp_sheets.is_empty() {
            specs.push(ContentSpec::Script {
                ext_id: 0,
                source: usercss::regexp_helper(&regexp_sheets),
                top_frame_only: false,
                at_document_start: true,
                allow: matcher::ALL_WEB.map(String::from).to_vec(),
                block: Vec::new(),
                isolated: None,
                world: Some("prism-userstyles".into()),
            });
        }
        specs
    }

    fn script_spec(&self, db: &Database, ext: &Extension) -> ContentSpec {
        let compiled = matcher::compile(&ext.rules());
        let isolated = ext.isolated();
        let values = if isolated { load_values(db, ext.id) } else { Map::new() };
        let (world, handler) = world_names(ext.id);
        let run_at = ext.run_at();
        let source = gm::build_script(&ScriptBuild {
            meta: &ext.meta,
            uuid: &ext.uuid,
            source: &ext.source,
            requires: &ext.requires_src,
            resources: &ext.resources_data,
            values: &values,
            isolated,
            handler: &handler,
            guard: compiled.guard.as_deref(),
            run_at,
        });
        ContentSpec::Script {
            ext_id: ext.id,
            source,
            top_frame_only: ext.meta.noframes,
            at_document_start: gm::injects_at_start(run_at),
            allow: compiled.allow,
            block: compiled.block,
            isolated: isolated.then_some((world, handler)),
            world: None,
        }
    }
}

pub fn load_values(db: &Database, id: i64) -> Map<String, Value> {
    db.extension_values(id)
        .unwrap_or_default()
        .into_iter()
        .filter_map(|(k, v)| serde_json::from_str(&v).ok().map(|v| (k, v)))
        .collect()
}

/// Hosts named by a list of URLs, deduplicated.
fn hosts(urls: &[String]) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for u in urls {
        let host = url::Url::parse(u).ok().and_then(|u| u.host_str().map(str::to_string)).unwrap_or_else(|| u.clone());
        if !out.contains(&host) {
            out.push(host);
        }
    }
    out
}

fn list(items: &[String], max: usize) -> String {
    if items.len() <= max {
        items.join(", ")
    } else {
        format!("{} and {} more", items[..max].join(", "), items.len() - max)
    }
}

fn risk_list(meta: &Meta, source: &str) -> Vec<Risk> {
    let mut out = Vec::new();
    let r = |text: String, level: u8| Risk { text, level };
    match meta.kind {
        Kind::Script => {
            let entries: Vec<String> = meta.matches.iter().chain(&meta.includes).cloned().collect();
            let summary = matcher::site_summary(&entries);
            if summary == "All sites" {
                out.push(r("Runs on every website".into(), 1));
            } else {
                let mut sites: Vec<String> = Vec::new();
                for e in &entries {
                    let s = matcher::site_summary(std::slice::from_ref(e));
                    if !sites.contains(&s) {
                        sites.push(s);
                    }
                }
                out.push(r(format!("Runs on {}", list(&sites, 4)), 0));
            }
            if meta.has_grant("GM_xmlhttpRequest") {
                if meta.connects.iter().any(|c| c == "*") {
                    out.push(r("Can send requests to any website".into(), 2));
                } else if !meta.connects.is_empty() {
                    out.push(r(format!("Can send requests to {}", list(&meta.connects, 4)), 1));
                } else {
                    out.push(r("Asks before sending requests to other websites".into(), 0));
                }
            }
            if meta.grants.iter().any(|g| g.contains("Value")) {
                out.push(r("Stores its own data".into(), 0));
            }
            if meta.has_grant("GM_openInTab") {
                out.push(r("Can open new tabs".into(), 0));
            }
            if !meta.requires.is_empty() {
                out.push(r(format!("Loads code from {}", list(&hosts(&meta.requires), 3)), 1));
            }
            if !meta.is_privileged() && meta.inject_into != InjectInto::Content {
                out.push(r("Runs inside the page, without special permissions".into(), 0));
            }
        }
        Kind::Style => {
            let summary = matcher::site_summary(&style_sites(source, meta));
            if summary == "All sites" {
                out.push(r("Changes the look of every website".into(), 1));
            } else {
                out.push(r(format!("Changes the look of {summary}"), 0));
            }
            if !meta.vars.is_empty() {
                out.push(r(format!("Has {} setting{}", meta.vars.len(), if meta.vars.len() == 1 { "" } else { "s" }), 0));
            }
        }
    }
    for w in &meta.warnings {
        out.push(r(w.clone(), 1));
    }
    out
}

/// The install dialog's list. For an update, lines that were not there
/// before are marked "New:" and shown at least as a caution.
pub fn risks(meta: &Meta, source: &str, previous: Option<(&Meta, &str)>) -> Vec<Risk> {
    let now = risk_list(meta, source);
    let Some((old_meta, old_source)) = previous else { return now };
    let before = risk_list(old_meta, old_source);
    now.into_iter()
        .map(|risk| {
            if before.iter().any(|b| b.text == risk.text) {
                risk
            } else {
                Risk { text: format!("New: {}", risk.text), level: risk.level.max(1) }
            }
        })
        .collect()
}

/// Is `new` a later version than `old`? Lenient, like the userscript
/// managers: numeric parts compare as numbers (`1.10 > 1.9`), a missing part
/// is 0, and text after a number (`1.2b`) sorts before the plain number.
pub fn version_newer(new: &str, old: &str) -> bool {
    fn parts(v: &str) -> Vec<(u64, String)> {
        v.trim()
            .trim_start_matches(['v', 'V'])
            .split(['.', '-', '+', '_'])
            .map(|p| {
                let digits: String = p.chars().take_while(char::is_ascii_digit).collect();
                (digits.parse().unwrap_or(0), p[digits.len()..].to_string())
            })
            .collect()
    }
    let (a, b) = (parts(new), parts(old));
    for i in 0..a.len().max(b.len()) {
        let x = a.get(i).cloned().unwrap_or_default();
        let y = b.get(i).cloned().unwrap_or_default();
        if x.0 != y.0 {
            return x.0 > y.0;
        }
        // "" (a release) is newer than any suffix ("b", "rc1").
        match (x.1.is_empty(), y.1.is_empty()) {
            (true, false) => return true,
            (false, true) => return false,
            _ if x.1 != y.1 => return x.1 > y.1,
            _ => {}
        }
    }
    false
}

fn web_url(url: &str) -> Option<String> {
    let u = url::Url::parse(url.trim()).ok()?;
    matches!(u.scheme(), "http" | "https").then(|| u.to_string())
}

/// `(where to read the latest version, where to download it)` for an item.
/// `@updateURL` may be a `.meta.js` (metadata only); the code comes from
/// `@downloadURL`, else an `@updateURL` that is a full source, else the
/// address it was installed from.
pub fn update_sources(ext: &Extension) -> Option<(String, String)> {
    let is_source = |u: &str| {
        let path = u.split(['?', '#']).next().unwrap_or_default().to_ascii_lowercase();
        path.ends_with(".user.js") || path.ends_with(".user.css")
    };
    let update = web_url(&ext.meta.update_url);
    let download = web_url(&ext.meta.download_url)
        .or_else(|| update.clone().filter(|u| is_source(u)))
        .or_else(|| web_url(&ext.source_url).filter(|u| is_source(u)))?;
    Some((update.unwrap_or_else(|| download.clone()), download))
}

/// The editor's starting point for a new item.
pub fn template(kind: Kind, host: Option<&str>) -> String {
    let host = host.filter(|h| !h.is_empty()).unwrap_or("example.com");
    match kind {
        Kind::Script => format!(
            "// ==UserScript==\n// @name        New script\n// @namespace   prism.local\n// @version     0.1\n\
             // @description What this script does\n// @match       https://{host}/*\n// @grant       none\n// ==/UserScript==\n\n\
             (function () {{\n  'use strict';\n  // Your code here.\n}})();\n"
        ),
        Kind::Style => format!(
            "/* ==UserStyle==\n@name        New style\n@namespace   prism.local\n@version     0.1\n==/UserStyle== */\n\n\
             @-moz-document domain(\"{host}\") {{\n  /* Your CSS here. */\n}}\n"
        ),
    }
}

// ---------------------------------------------------------------------------
// Downloads (I/O thread)
// ---------------------------------------------------------------------------

/// Check an SRI-style URL fragment (`#sha256=<hex>`, `#sha256-<base64>`,
/// several separated by `,`). Unknown algorithms are ignored.
pub fn verify_fragment(url: &str, bytes: &[u8]) -> Result<(), String> {
    let Some((_, fragment)) = url.split_once('#') else { return Ok(()) };
    for part in fragment.split([',', ';']) {
        let (alg, expected) = match part.split_once(['=', '-']) {
            Some(pair) => pair,
            None => continue,
        };
        let digest = match alg.to_ascii_lowercase().as_str() {
            "sha256" => sha2::Sha256::digest(bytes).to_vec(),
            "sha384" => sha2::Sha384::digest(bytes).to_vec(),
            "sha512" => sha2::Sha512::digest(bytes).to_vec(),
            _ => continue,
        };
        let ok = expected.eq_ignore_ascii_case(&hex(&digest))
            || expected == base64::engine::general_purpose::STANDARD.encode(&digest);
        if !ok {
            return Err(format!("{} does not match its {alg} hash.", url.split('#').next().unwrap_or(url)));
        }
    }
    Ok(())
}

/// Download one text (source or `@require`) over http(s), at most `cap` bytes.
pub async fn fetch(client: &reqwest::Client, url: &str, cap: usize, https_only: bool) -> Result<(Vec<u8>, String), String> {
    let parsed = url::Url::parse(url).map_err(|_| format!("Invalid URL: {url}"))?;
    match parsed.scheme() {
        "https" => {}
        "http" if !https_only => {}
        _ => return Err(format!("Only https downloads are allowed: {url}")),
    }
    let mut fetch_url = parsed.clone();
    fetch_url.set_fragment(None);
    let mut response = client
        .get(fetch_url)
        .send()
        .await
        .and_then(|r| r.error_for_status())
        .map_err(|e| format!("{url}: {}", e.without_url()))?;
    let mime = response
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("application/octet-stream")
        .split(';')
        .next()
        .unwrap_or_default()
        .trim()
        .to_string();
    let mut data = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(|e| format!("{url}: {}", e.without_url()))? {
        if data.len() + chunk.len() > cap {
            return Err(format!("{url} is larger than {} MiB.", cap >> 20));
        }
        data.extend_from_slice(&chunk);
    }
    verify_fragment(url, &data)?;
    Ok((data, mime))
}

/// Download the `@require`s and `@resource`s an install or save needs.
pub async fn fetch_assets(client: reqwest::Client, requires: Vec<String>, resources: Vec<String>) -> Result<Fetched, String> {
    let mut fetched = Fetched::default();
    for url in requires {
        let (bytes, _) = fetch(&client, &url, MAX_REQUIRE_BYTES, true).await?;
        fetched.requires.push((url, bytes));
    }
    for url in resources {
        let (bytes, mime) = fetch(&client, &url, MAX_RESOURCE_BYTES, true).await?;
        fetched.resources.push((url, bytes, mime));
    }
    Ok(fetched)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn versions_compare_leniently() {
        assert!(version_newer("1.10", "1.9"));
        assert!(version_newer("2", "1.9.9"));
        assert!(version_newer("1.2.1", "1.2"));
        assert!(!version_newer("1.2", "1.2.0"));
        assert!(version_newer("1.2", "1.2b"));
        assert!(!version_newer("1.2b", "1.2"));
        assert!(version_newer("v3.2.3", "3.2.2"));
        assert!(version_newer("2024.05.01", "2023.12.31"));
        assert!(!version_newer("1.0", "1.0"));
    }

    const SCRIPT: &str = "// ==UserScript==\n// @name Counter\n// @namespace t\n// @version 1\n// @match https://a.test/*\n\
                          // @grant GM_getValue\n// @grant GM_setValue\n// @require https://cdn.test/lib.js\n// ==/UserScript==\nlib();\n";

    fn fetched() -> Fetched {
        Fetched { requires: vec![("https://cdn.test/lib.js".into(), b"function lib(){}".to_vec())], resources: Vec::new() }
    }

    #[test]
    fn install_edit_update_remove() {
        let dir = tempfile::tempdir().unwrap();
        let db = Database::open_in_memory().unwrap();
        let mut store = ExtensionStore::load(&db, dir.path().to_path_buf());

        let preview = store.preview(SCRIPT, "https://x.test/c.user.js").unwrap();
        assert!(preview.existing.is_none());
        assert!(preview.risks.iter().any(|r| r.text == "Runs on a.test"));
        assert!(preview.risks.iter().any(|r| r.text.starts_with("Loads code from cdn.test")));
        assert_eq!(store.missing_assets(None, &preview.meta, true).0, vec!["https://cdn.test/lib.js"]);
        assert!(store.commit(&db, None, false, SCRIPT, "", &Fetched::default()).is_err(), "a @require must be downloaded");

        let id = store.commit(&db, None, false, SCRIPT, "https://x.test/c.user.js", &fetched()).unwrap();
        let ext = store.get(id).unwrap();
        assert!(ext.isolated() && ext.error.is_none());
        assert!(store.source_path(ext).exists());
        assert_eq!(ext.requires_src, vec!["function lib(){}".to_string()]);

        // Stored values are embedded into the isolated-world script.
        db.apply_extension_storage(id, &[("count".into(), "41".into())], &[]).unwrap();
        let specs = store.specs(&db, true, true);
        let ContentSpec::Script { source, isolated, allow, .. } = &specs[0] else { panic!("not a script") };
        assert!(source.contains(r#""count":41"#) && source.contains("function lib(){}"));
        assert_eq!(isolated.as_ref().map(|(w, h)| (w.as_str(), h.as_str())), Some((&*format!("prism-us-{id}"), &*format!("prismus{id}"))));
        assert_eq!(allow, &vec!["https://a.test/*".to_string()]);
        assert!(store.specs(&db, false, true).is_empty(), "the master switch turns scripts off");

        // An update that adds a permission is flagged; installing it without `replace` fails.
        let v2 = SCRIPT.replace("// @version 1", "// @version 2\n// @grant GM_openInTab");
        let preview = store.preview(&v2, "").unwrap();
        assert_eq!(preview.existing, Some((id, "1".into())));
        assert!(preview.risks.iter().any(|r| r.text == "New: Can open new tabs" && r.level == 1));
        assert!(store.commit(&db, None, false, &v2, "", &Fetched::default()).is_err());
        assert_eq!(store.commit(&db, None, true, &v2, "", &Fetched::default()).unwrap(), id, "cached @require is reused");
        assert_eq!(store.get(id).unwrap().meta.version, "2");
        assert_eq!(store.get(id).unwrap().source_url, "https://x.test/c.user.js", "an edit keeps the install URL");

        // Settings and disable survive a reload of the store.
        store.update_settings(&db, id, |s| s.user_matches.push("b.test".into())).unwrap();
        store.set_enabled(&db, id, false).unwrap();
        let reloaded = ExtensionStore::load(&db, dir.path().to_path_buf());
        let ext = reloaded.get(id).unwrap();
        assert!(!ext.enabled && ext.settings.user_matches == vec!["b.test"]);
        assert!(reloaded.specs(&db, true, true).is_empty(), "disabled items do not run");

        let path = store.source_path(store.get(id).unwrap());
        store.remove(&db, id).unwrap();
        assert!(!path.exists() && store.items.is_empty());
        assert!(db.extension_values(id).unwrap().is_empty());
        assert_eq!(std::fs::read_dir(dir.path().join("requires")).unwrap().count(), 0, "unused downloads are deleted");
    }

    #[test]
    fn styles_and_templates() {
        let dir = tempfile::tempdir().unwrap();
        let db = Database::open_in_memory().unwrap();
        let mut store = ExtensionStore::load(&db, dir.path().to_path_buf());
        let css = template(Kind::Style, Some("news.test")).replace("/* Your CSS here. */", "body { color: red; }");
        let id = store.commit(&db, None, false, &css, "", &Fetched::default()).unwrap();
        assert_eq!(store.get(id).unwrap().site_summary(), "news.test");
        let specs = store.specs(&db, true, true);
        assert!(matches!(&specs[0], ContentSpec::Style { allow, .. } if allow == &vec!["http://*.news.test/*".to_string(), "https://*.news.test/*".to_string()]));
        assert!(store.specs(&db, true, false).is_empty());

        let js = template(Kind::Script, None);
        let id = store.commit(&db, None, false, &js, "", &Fetched::default()).unwrap();
        assert!(!store.get(id).unwrap().isolated(), "@grant none runs in the page");
        assert!(store.commit(&db, None, false, &js, "", &Fetched::default()).is_err(), "names are unique");
        assert!(store.commit(&db, Some(id), false, &css, "", &Fetched::default()).is_err(), "a script cannot become a style");
    }

    #[test]
    fn subresource_integrity() {
        let body = b"alert(1)";
        let sha = hex(&sha2::Sha256::digest(body));
        assert!(verify_fragment(&format!("https://x/a.js#sha256={sha}"), body).is_ok());
        let b64 = base64::engine::general_purpose::STANDARD.encode(sha2::Sha256::digest(body));
        assert!(verify_fragment(&format!("https://x/a.js#sha256-{b64}"), body).is_ok());
        assert!(verify_fragment("https://x/a.js#sha256=00", body).is_err());
        assert!(verify_fragment("https://x/a.js#md5=abc", body).is_ok(), "unknown algorithms are ignored");
        assert!(verify_fragment("https://x/a.js", body).is_ok());
    }
}
