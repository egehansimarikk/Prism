//! Container extensions (Layer 3): unpacked Chromium extensions loaded into
//! the compatibility container with `--load-extension`, plus shortcuts to
//! the Chrome Web Store and `chrome://extensions` inside the container profile.

use std::cell::RefCell;
use std::path::PathBuf;

use slint::{ComponentHandle, ModelRc, SharedString, VecModel};

use super::{App, BannerAction, post};
use crate::browser::extensions::container::{self, ManifestInfo};
use crate::storage::filters_db::ContainerExtensionRecord;
use crate::{ContainerRow, ExtensionsState, RiskRow};

pub(super) const WEB_STORE: &str = "https://chromewebstore.google.com/";
pub(super) const EXTENSIONS_PAGE: &str = "chrome://extensions";

#[derive(Default)]
pub(super) struct ContainerCtl {
    /// The folder the add dialog is about.
    pending: RefCell<Option<(PathBuf, ManifestInfo)>>,
}

impl App {
    fn container_root(&self) -> Option<PathBuf> {
        self.router.borrow().runtime().and_then(|r| r.extensions_dir())
    }

    /// Hand the enabled unpacked extensions to the router (at startup and after
    /// every change); offers a restart when a running container needs one.
    pub(super) fn container_sync_dirs(&self, announce: bool) {
        let Some(root) = self.container_root() else {
            return;
        };
        let dirs: Vec<PathBuf> = self
            .db
            .list_container_extensions()
            .unwrap_or_default()
            .into_iter()
            .filter(|r| r.enabled)
            .map(|r| root.join(r.dir_name))
            .collect();
        let restart = self.router.borrow_mut().set_extension_dirs(dirs);
        if restart && announce {
            self.banner_with_action(
                "The container is running: restart it to apply the extension change.",
                "Restart",
                BannerAction::RestartContainer,
                Some(20),
            );
        }
    }

    pub(super) fn refresh_container(&self) {
        let Some(ui) = self.ui.upgrade() else { return };
        let state = ui.global::<ExtensionsState>();
        let router = self.router.borrow();
        let runtime = router.runtime().cloned();
        state.set_container_available(runtime.is_some());
        state.set_container_runtime(runtime.as_ref().map(|r| r.describe()).unwrap_or_default().into());
        let supported = runtime.as_ref().is_some_and(|r| r.supports_load_extension());
        state.set_container_supported(supported);
        state.set_container_restart_needed(router.restart_needed());
        let root = runtime.as_ref().and_then(|r| r.extensions_dir());
        let note = match (&runtime, supported) {
            (None, _) => "No Chromium-based browser is installed. Settings › System can set one up.".to_string(),
            (Some(_), true) => "Unpacked extensions load each time the container starts. Extensions installed from the Chrome Web Store stay in the container profile.".to_string(),
            (Some(_), false) => format!(
                "Google Chrome ignores --load-extension. Open “Manage in container”, turn on Developer mode and choose “Load unpacked” with the folder below. Unpacked copies are kept in {}.",
                root.as_ref().map(|r| r.display().to_string()).unwrap_or_default()
            ),
        };
        state.set_container_note(note.into());
        let rows: Vec<ContainerRow> = self
            .db
            .list_container_extensions()
            .unwrap_or_default()
            .into_iter()
            .map(|r| ContainerRow {
                id: r.id as i32,
                name: r.name.into(),
                detail: format!(
                    "v{} · Manifest V{} · {}",
                    r.version,
                    r.manifest_version,
                    root.as_ref().map(|root| root.join(&r.dir_name).display().to_string()).unwrap_or(r.dir_name)
                )
                .into(),
                enabled: r.enabled,
            })
            .collect();
        state.set_container_extensions(ModelRc::new(VecModel::from(rows)));
        let installed: Vec<SharedString> = runtime
            .as_ref()
            .and_then(|r| r.profile_dir())
            .map(|p| container::profile_extensions(&p))
            .unwrap_or_default()
            .into_iter()
            .map(|e| SharedString::from(format!("{} {}", e.name, e.version)))
            .collect();
        state.set_container_installed(ModelRc::new(VecModel::from(installed)));
    }

    /// "Chrome Web Store" and "Manage in container" (`chrome://extensions`).
    pub(super) fn container_open(&self, which: &str) {
        let url = if which == "store" { WEB_STORE } else { EXTENSIONS_PAGE };
        let result = self.router.borrow_mut().open_utility(url);
        match result {
            Ok(()) => self.banner(
                if which == "store" {
                    "The Chrome Web Store opened in the container. Extensions added there stay in the container profile."
                } else {
                    "The container's extension manager opened."
                },
                false,
                Some(8),
            ),
            Err(err) => self.banner(&format!("{err:#}"), true, Some(10)),
        }
    }

    pub(super) fn container_load_unpacked(&self) {
        if self.container_root().is_none() {
            self.banner("Install a Chromium-based browser first (Settings › System).", true, Some(8));
            return;
        }
        self.rt.spawn(async move {
            let picked = rfd::AsyncFileDialog::new()
                .set_title("Choose an unpacked extension folder")
                .pick_folder()
                .await
                .map(|h| h.path().to_path_buf());
            let Some(dir) = picked else { return };
            let result = tokio::task::spawn_blocking({
                let dir = dir.clone();
                move || container::read_manifest(&dir).map_err(|e| format!("{e:#}"))
            })
            .await
            .unwrap_or_else(|e| Err(e.to_string()));
            post(move |app, _| app.container_show_add(dir, result));
        });
    }

    pub(super) fn container_show_add(&self, dir: PathBuf, result: Result<ManifestInfo, String>) {
        let Some(ui) = self.ui.upgrade() else { return };
        let state = ui.global::<ExtensionsState>();
        match result {
            Ok(info) => {
                state.set_container_add_name(info.name.clone().into());
                state.set_container_add_version(format!("v{}", info.version).into());
                state.set_container_add_description(info.description.clone().into());
                state.set_container_add_source(dir.display().to_string().into());
                let risks: Vec<RiskRow> = container::describe_permissions(&info)
                    .into_iter()
                    .map(|(text, level)| RiskRow { text: text.into(), level: level as i32 })
                    .collect();
                state.set_container_add_risks(ModelRc::new(VecModel::from(risks)));
                state.set_container_add_error(SharedString::new());
                state.set_container_add_busy(false);
                state.set_show_container_add(true);
                *self.container.pending.borrow_mut() = Some((dir, info));
            }
            Err(err) => self.banner(&format!("Not an extension folder: {err}"), true, Some(10)),
        }
    }

    pub(super) fn container_confirm_add(&self) {
        let Some(ui) = self.ui.upgrade() else { return };
        let state = ui.global::<ExtensionsState>();
        let Some(root) = self.container_root() else {
            return;
        };
        let Some((dir, info)) = self.container.pending.borrow().clone() else {
            return;
        };
        state.set_container_add_busy(true);
        let name = container::dir_name(&info.name, &dir);
        self.rt.spawn(async move {
            let result = tokio::task::spawn_blocking({
                let (dir, name) = (dir.clone(), name.clone());
                move || container::copy_extension(&dir, &root, &name).map_err(|e| format!("{e:#}"))
            })
            .await
            .unwrap_or_else(|e| Err(e.to_string()));
            post(move |app, ui| {
                let state = ui.global::<ExtensionsState>();
                state.set_container_add_busy(false);
                if let Err(err) = result {
                    state.set_container_add_error(err.into());
                    return;
                }
                let record = ContainerExtensionRecord {
                    name: info.name.clone(),
                    version: info.version.clone(),
                    manifest_version: info.manifest_version,
                    source_path: dir.display().to_string(),
                    dir_name: name,
                    enabled: true,
                    ..Default::default()
                };
                if let Err(err) = app.db.insert_container_extension(&record) {
                    state.set_container_add_error(format!("{err:#}").into());
                    return;
                }
                state.set_show_container_add(false);
                *app.container.pending.borrow_mut() = None;
                state.set_status(format!("{} was added to the container.", info.name).into());
                app.container_sync_dirs(true);
                app.refresh_container();
            });
        });
    }

    pub(super) fn container_cancel_add(&self) {
        *self.container.pending.borrow_mut() = None;
        if let Some(ui) = self.ui.upgrade() {
            ui.global::<ExtensionsState>().set_show_container_add(false);
        }
    }

    pub(super) fn container_toggle(&self, id: i32, on: bool) {
        if let Err(err) = self.db.set_container_extension_enabled(id as i64, on) {
            self.banner(&format!("Could not save: {err:#}"), true, Some(6));
        }
        self.container_sync_dirs(true);
        self.refresh_container();
    }

    pub(super) fn container_remove(&self, id: i32) {
        let record = self.db.list_container_extensions().unwrap_or_default().into_iter().find(|r| r.id == id as i64);
        let Some(record) = record else { return };
        let _ = self.db.delete_container_extension(record.id);
        if let Some(root) = self.container_root() {
            let dir = root.join(&record.dir_name);
            // Only ever inside Prism's own copy directory.
            if dir.starts_with(&root) && record.dir_name.chars().all(|c| c.is_ascii_alphanumeric() || c == '-') {
                let _ = std::fs::remove_dir_all(dir);
            }
        }
        self.container_sync_dirs(true);
        self.refresh_container();
    }

    /// Close every container window so the next one starts with the new flags.
    pub(super) fn container_restart(&self) {
        self.router.borrow_mut().close_all();
        self.banner("The container was closed. Open a site in it again to load the extensions.", false, Some(8));
        if let Some(ui) = self.ui.upgrade() {
            self.sync_tabs(&ui);
        }
        self.refresh_container();
    }
}
