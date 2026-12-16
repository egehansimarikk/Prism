//! Userscripts (Tampermonkey-compatible) and user styles (Stylus-compatible)
//! that Prism runs itself, without an extension.
//!
//! [`store`] keeps the installed items and compiles them into
//! [`Injection`]s; `cef_engine::cdp` registers those with every page. Scripts
//! that use privileged `GM_` functions run in an isolated world of their own
//! with a message channel only that world can see. Which script sent a
//! message is known from the channel, so each request is checked against that
//! script's own grants and `@connect` list.

pub mod gm;
pub mod matcher;
pub mod meta;
pub mod store;
pub mod usercss;

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, RwLock};

use serde::Deserialize;
use serde_json::{Value, json};

use crate::cef_engine::cdp::{self, Origin};
use crate::cef_engine::{View, ViewId};
use crate::config::Config;
use crate::services;
use crate::storage::db::Database;
use gm::{GmRequest, XhrPolicy};
use store::ExtensionStore;

/// One script to run in every new document; it checks the address itself.
#[derive(Debug, Clone, PartialEq)]
pub struct Injection {
    pub source: String,
    /// Isolated world, or `None` for the page's own.
    pub world: Option<String>,
    /// `(world, binding)` of a script with a channel to Prism.
    pub channel: Option<(String, String)>,
}

/// The world and the channel of script `id`.
pub fn world_names(id: i64) -> (String, String) {
    (format!("prism-us-{id}"), format!("prismus{id}"))
}

/// A `GM_registerMenuCommand` of an open page.
#[derive(Debug, Clone)]
pub struct MenuCommand {
    pub script: i64,
    pub id: String,
    pub caption: String,
    origin: Origin,
}

type Requests = HashMap<(ViewId, i64, u64), tokio::task::AbortHandle>;

pub struct Userscripts {
    store: Mutex<ExtensionStore>,
    injections: RwLock<Arc<Vec<Injection>>>,
    menus: Mutex<HashMap<ViewId, Vec<MenuCommand>>>,
    requests: Mutex<Requests>,
    client: OnceLock<reqwest::Client>,
}

#[derive(Deserialize)]
struct Envelope {
    n: u64,
    m: GmRequest,
}

impl Userscripts {
    pub fn load(db: &Database, dir: PathBuf, config: &Config) -> Self {
        let store = ExtensionStore::load(db, dir);
        let injections = store.injections(db, config.extensions.userscripts_enabled, config.extensions.userstyles_enabled);
        Self {
            store: Mutex::new(store),
            injections: RwLock::new(Arc::new(injections)),
            menus: Mutex::default(),
            requests: Mutex::default(),
            client: OnceLock::new(),
        }
    }

    /// Lock order: the store before the database.
    pub fn store(&self) -> MutexGuard<'_, ExtensionStore> {
        self.store.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn injections(&self) -> Arc<Vec<Injection>> {
        self.injections.read().unwrap_or_else(|e| e.into_inner()).clone()
    }

    /// Compile again after a change; open pages are updated by the caller.
    pub fn rebuild(&self, config: &Config) {
        let new = {
            let store = self.store();
            store.injections(&services::db(), config.extensions.userscripts_enabled, config.extensions.userstyles_enabled)
        };
        *self.injections.write().unwrap_or_else(|e| e.into_inner()) = Arc::new(new);
    }

    pub fn menu_commands(&self, view: ViewId) -> Vec<MenuCommand> {
        self.menus.lock().ok().and_then(|m| m.get(&view).cloned()).unwrap_or_default()
    }

    pub fn run_menu(&self, view: &View, command: &MenuCommand) {
        cdp::reply_to(view, &command.origin, "__prismMenu", &json!(command.id));
    }

    /// The page in `view` went away.
    pub fn forget(&self, view: ViewId) {
        if let Ok(mut menus) = self.menus.lock() {
            menus.remove(&view);
        }
        if let Ok(mut requests) = self.requests.lock() {
            requests.retain(|(owner, _, _), handle| {
                if *owner == view {
                    handle.abort();
                }
                *owner != view
            });
        }
    }

    /// A message over the channel `binding` (CEF's UI thread; must not block).
    pub fn received(&'static self, view: &View, origin: Origin, binding: &str, payload: &str) {
        let Some(id) = binding.strip_prefix("prismus").and_then(|n| n.parse::<i64>().ok()) else { return };
        if payload.len() > gm::MAX_MESSAGE_BYTES {
            return;
        }
        let Ok(Envelope { n, m }) = serde_json::from_str::<Envelope>(payload) else { return };
        let view = view.clone();
        services::get().runtime.spawn(async move {
            let answer = self.handle(&view, &origin, id, m).await.unwrap_or_else(|(kind, message)| gm::error_reply(&message, kind));
            cdp::reply_to(&view, &origin, "__prismReply", &json!({ "n": n, "r": answer }));
        });
    }

    async fn handle(&self, view: &View, origin: &Origin, id: i64, request: GmRequest) -> Result<Value, (&'static str, String)> {
        let refused = |what: &str| ("error", format!("The script has no @grant for {what}."));
        let (meta, approved) = {
            let store = self.store();
            let script = store.get(id).ok_or(("error", "The script was removed.".to_string()))?;
            (script.meta.clone(), script.settings.approved_connects.clone())
        };
        match request {
            GmRequest::Storage { set, del } => {
                if !meta.grants.iter().any(|g| g.contains("Value")) {
                    return Err(refused("storage"));
                }
                let db = services::db();
                let added: usize = set.values().map(gm::value_size).sum();
                if set.values().any(|v| gm::value_size(v) > gm::MAX_VALUE_BYTES)
                    || db.extension_storage_bytes(id).unwrap_or(0).saturating_add(added) > gm::MAX_STORAGE_BYTES
                {
                    return Err(("error", "The script's storage is full.".into()));
                }
                let set: Vec<(String, String)> = set.into_iter().map(|(k, v)| (k, v.to_string())).collect();
                db.apply_extension_storage(id, &set, &del).map_err(|e| ("error", format!("{e:#}")))?;
                drop(db);
                crate::app::on_ui_thread(|app| app.user_values_changed());
                Ok(json!({ "ok": true }))
            }
            GmRequest::Xhr(request) => {
                if !meta.has_grant("GM_xmlhttpRequest") {
                    return Err(refused("GM_xmlhttpRequest"));
                }
                let client = match self.client.get() {
                    Some(client) => client.clone(),
                    None => {
                        let client = gm::client().map_err(|e| ("error", e.to_string()))?;
                        self.client.get_or_init(|| client).clone()
                    }
                };
                let key = (view.id, id, request.id);
                let policy = XhrPolicy { connects: meta.connects, approved, page: request.page.clone() };
                let task = {
                    let mut requests = self.requests.lock().map_err(|_| ("error", "busy".to_string()))?;
                    if requests.keys().filter(|(v, s, _)| *v == view.id && *s == id).count() >= gm::MAX_INFLIGHT {
                        return Err(("error", "Too many requests at the same time.".into()));
                    }
                    let task = tokio::spawn(async move { gm::execute(&client, request, policy).await });
                    requests.insert(key, task.abort_handle());
                    task
                };
                let result = task.await;
                if let Ok(mut requests) = self.requests.lock() {
                    requests.remove(&key);
                }
                let response = result.map_err(|_| ("error", "The request was cancelled.".to_string()))??;
                serde_json::to_value(response).map_err(|e| ("error", e.to_string()))
            }
            GmRequest::Abort { id: request } => {
                if let Some(handle) = self.requests.lock().ok().and_then(|mut r| r.remove(&(view.id, id, request))) {
                    handle.abort();
                }
                Ok(json!({ "ok": true }))
            }
            GmRequest::OpenTab { url } => {
                if !meta.has_grant("GM_openInTab") {
                    return Err(refused("GM_openInTab"));
                }
                if !(url.starts_with("http://") || url.starts_with("https://")) {
                    return Err(("error", "Only web addresses can be opened.".into()));
                }
                let opener = view.id;
                crate::app::on_view(opener, move |app| app.open_tab_from(opener, &url, true));
                Ok(json!({ "ok": true }))
            }
            GmRequest::Menu { id: command, caption } => {
                if let Ok(mut menus) = self.menus.lock() {
                    let list = menus.entry(view.id).or_default();
                    list.retain(|c| !(c.script == id && c.id == command));
                    if let Some(caption) = caption.filter(|_| list.len() < 50) {
                        let caption = caption.chars().take(80).collect();
                        list.push(MenuCommand { script: id, id: command, caption, origin: origin.clone() });
                    }
                }
                Ok(json!({ "ok": true }))
            }
        }
    }
}

/// Fill `__KEY__` placeholders in one pass, so text inside a substituted
/// value is never itself treated as a placeholder.
pub(crate) fn fill(template: &str, values: &[(&str, &str)]) -> String {
    let extra: usize = values.iter().map(|(_, v)| v.len()).sum();
    let mut out = String::with_capacity(template.len() + extra);
    let mut rest = template;
    loop {
        let next = values.iter().filter_map(|(k, v)| rest.find(k).map(|at| (at, *k, *v))).min_by_key(|(at, _, _)| *at);
        let Some((at, key, value)) = next else { break };
        out.push_str(&rest[..at]);
        out.push_str(value);
        rest = &rest[at + key.len()..];
    }
    out.push_str(rest);
    out
}
