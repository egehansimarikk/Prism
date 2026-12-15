//! Installing userscripts and user styles, and the list in the site panel.

use anyhow::{Result, anyhow};

use super::prompts::Spec;
use super::{App, notify_error, on_ui_thread};
use crate::extensions::userscripts::matcher;
use crate::extensions::userscripts::meta::Kind;
use crate::extensions::userscripts::store::{self, Extension, MAX_SOURCE_BYTES, Preview};
use crate::services::{self, db};
use crate::system::plain_client;
use crate::ui::{Icons, MenuRow};
use slint::ComponentHandle;

async fn confirm(preview: &Preview) -> bool {
    let (tx, rx) = tokio::sync::oneshot::channel();
    let kind = preview.meta.kind.as_str();
    let (title, accept) = match &preview.existing {
        Some((_, version)) => (format!("Update “{}” from {version} to {}?", preview.meta.display_name(), preview.meta.version), "Update"),
        None => (format!("Install the {kind} “{}”?", preview.meta.display_name()), "Install"),
    };
    let spec = Spec {
        title,
        message: preview.meta.description.clone(),
        lines: preview.risks.iter().map(|r| r.text.clone()).collect(),
        accept: accept.into(),
        reject: "Cancel".into(),
        danger: preview.risks.iter().any(|r| r.level >= 2),
        ..Default::default()
    };
    on_ui_thread(move |app| app.prompt(None, spec, move |_, answer| {
            let _ = tx.send(answer.is_some());
        }));
    rx.await.unwrap_or(false)
}

/// Download, ask, install. `Ok(None)` if the user said no.
pub async fn install(url: &str) -> Result<Option<String>> {
    let services = services::get();
    let client = plain_client(std::time::Duration::from_secs(20))?;
    let (bytes, _) = store::fetch(&client, url, MAX_SOURCE_BYTES, false).await.map_err(|e| anyhow!(e))?;
    let source = String::from_utf8(bytes).map_err(|_| anyhow!("the file is not text"))?;
    let preview = services.userscripts.store().preview(&source).map_err(|e| anyhow!(e))?;
    if !confirm(&preview).await {
        return Ok(None);
    }
    save(None, true, &source, url).await?;
    Ok(Some(preview.meta.display_name().to_string()))
}

/// Store `source` as a new item or as a new version of `target`, with everything it requires.
pub async fn save(target: Option<i64>, replace: bool, source: &str, url: &str) -> Result<i64> {
    let services = services::get();
    let (requires, resources) = {
        let store = services.userscripts.store();
        let preview = store.preview(source).map_err(|e| anyhow!(e))?;
        let existing = target.or(preview.existing.as_ref().map(|(id, _)| *id));
        store.missing_assets(existing, &preview.meta, target.is_none())
    };
    let client = plain_client(std::time::Duration::from_secs(20))?;
    let fetched = store::fetch_assets(client, requires, resources).await.map_err(|e| anyhow!(e))?;
    let id = services.userscripts.store().commit(&db(), target, replace, source, url, &fetched)?;
    changed();
    Ok(id)
}

/// The set of scripts or their settings changed: use it from the next page load on.
pub fn changed() {
    let services = services::get();
    services.userscripts.rebuild(&services.config());
    on_ui_thread(App::refresh_user_content);
}

fn applies(item: &Extension, url: &str) -> bool {
    match item.kind {
        Kind::Script => matcher::compile(&item.rules()).matches(url),
        Kind::Style => {
            let host = services::host_of(url);
            item.site_entries().iter().any(|site| site == "*" || host == *site || host.ends_with(&format!(".{site}")))
        }
    }
}

impl App {
    pub(super) fn install_script(&self, url: &str) {
        let url = url.to_string();
        self.services.runtime.spawn(async move {
            match install(&url).await {
                Ok(Some(name)) => on_ui_thread(move |app| app.toast(&format!("“{name}” is installed. Reload pages to use it."))),
                Ok(None) => {}
                Err(err) => notify_error(format!("The script was not installed: {err:#}")),
            }
        });
    }

    /// Scripts and styles that apply to the open page.
    pub(super) fn scripts_here(&self) -> Vec<MenuRow> {
        let url = self.strip.borrow().active_tab().map(|t| t.url.clone()).unwrap_or_default();
        if !url.starts_with("http") {
            return Vec::new();
        }
        let icons = self.ui.global::<Icons>();
        self.services
            .userscripts
            .store()
            .items
            .iter()
            .filter(|item| applies(item, &url))
            .map(|item| MenuRow {
                id: item.id.to_string().into(),
                text: item.meta.display_name().into(),
                icon: icons.get_code(),
                trailing: if item.enabled { "On" } else { "Off" }.into(),
                enabled: true,
                checked: item.enabled,
                ..Default::default()
            })
            .collect()
    }

    pub(super) fn toggle_script(&self, id: i64) {
        let result = {
            let mut store = self.services.userscripts.store();
            let enabled = store.get(id).is_some_and(|e| e.enabled);
            store.set_enabled(&db(), id, !enabled)
        };
        if let Err(err) = result {
            self.error(&format!("{err:#}"));
        }
        changed();
        self.refresh_site_panel();
        self.toast_with("Reload the page to apply this.", "Reload", |app| app.command("reload"));
    }
}
