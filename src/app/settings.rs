//! The Settings page: populating `SettingsState`, applying changes live,
//! persisting them, and the embedded dependency installer and updater.

use std::path::PathBuf;
use std::rc::Rc;

use slint::{Color, ComponentHandle, ModelRc, SharedString, VecModel};

use super::{App, post};
use crate::browser::hybrid_router::clean_domain;
use crate::config::{ACCENT_SWATCHES, SEARCH_ENGINES, StartupMode, ThemeMode, ZOOM_LEVELS, parse_hex_color};
use crate::system::deps::{self, DepReport, Health, InstallEvent};
use crate::system::desktop;
use crate::system::updater::{self, InstallKind, UpdateOutcome, UpdateProgress};
use crate::{AppWindow, DepItem, SettingsState};

const MAX_LOG_LINES: usize = 400;

/// "Clear browsing data" time ranges, matching the dialog's ComboBox.
const CLEAR_RANGES: [i64; 5] = [3600, 86_400, 7 * 86_400, 28 * 86_400, 0];

fn string_model(items: impl IntoIterator<Item = String>) -> ModelRc<SharedString> {
    ModelRc::new(VecModel::from(items.into_iter().map(SharedString::from).collect::<Vec<_>>()))
}

impl App {
    /// Fill every Settings control from the configuration.
    pub(super) fn populate_settings(&self, ui: &AppWindow) {
        let s = ui.global::<SettingsState>();
        let config = self.config.borrow();

        s.set_search_engines(string_model(
            SEARCH_ENGINES.iter().map(|(name, _)| name.to_string()).chain(std::iter::once("Custom…".to_string())),
        ));
        s.set_accent_hexes(string_model(ACCENT_SWATCHES.iter().map(|h| h.to_string())));
        s.set_accent_colors(ModelRc::new(VecModel::from(
            ACCENT_SWATCHES
                .iter()
                .map(|h| parse_hex_color(h).map(|(r, g, b)| Color::from_rgb_u8(r, g, b)).unwrap_or_default())
                .collect::<Vec<_>>(),
        )));
        s.set_zoom_levels(string_model(ZOOM_LEVELS.iter().map(|z| format!("{}%", (z * 100.0).round()))));

        s.set_startup_mode(match config.general.startup_mode {
            StartupMode::NewTab => 0,
            StartupMode::Restore => 1,
            StartupMode::Custom => 2,
        });
        s.set_homepage_url(config.general.homepage_url.clone().into());
        s.set_search_engine_index(config.search_engine_index() as i32);
        s.set_custom_search_url(
            if config.search_engine_index() == SEARCH_ENGINES.len() { config.general.search_engine_url.clone() } else { String::new() }
                .into(),
        );
        s.set_show_home_button(config.general.show_home_button);
        s.set_show_bookmarks_bar(config.general.show_bookmarks_bar);

        s.set_theme_mode(match config.appearance.theme_mode {
            ThemeMode::System => 0,
            ThemeMode::Dark => 1,
            ThemeMode::Light => 2,
        });
        s.set_accent_hex(config.appearance.accent_hex.clone().into());
        s.set_zoom_index(config.zoom_index() as i32);
        s.set_compact_tabs(config.appearance.compact_tabs);

        s.set_adblock(config.privacy.adblock_enabled);
        s.set_https_only(config.privacy.https_only);
        s.set_do_not_track(config.privacy.do_not_track);
        s.set_clear_on_exit(config.privacy.clear_on_exit);

        s.set_download_dir(config.downloads.download_dir.display().to_string().into());
        s.set_ask_where_to_save(config.downloads.ask_where_to_save);

        s.set_domains(string_model(config.hybrid.auto_redirect_domains.iter().cloned()));
        s.set_handoff_mode(if config.hybrid.prompt_before_handoff { 1 } else { 0 });
        s.set_custom_binary(config.hybrid.custom_container_binary.clone().unwrap_or_default().into());

        s.set_hardware_acceleration(config.engine.hardware_acceleration);
        s.set_user_agent(config.engine.custom_user_agent.clone().unwrap_or_default().into());
        s.set_engine_version(webkit_version().into());
        s.set_current_version(updater::CURRENT_VERSION.into());
        drop(config);
        self.refresh_runtime_label(ui);
    }

    /// Status that can change outside Prism: default browser, container runtime.
    pub(super) fn refresh_settings_status(&self, ui: &AppWindow) {
        let s = ui.global::<SettingsState>();
        s.set_default_browser_status("Checking…".into());
        s.set_container_status(SharedString::new());
        s.set_clear_status(SharedString::new());
        self.refresh_runtime_label(ui);
        self.rt.spawn(async move {
            let default = tokio::task::spawn_blocking(desktop::is_default_browser).await.ok().flatten();
            post(move |_, ui| apply_default_browser(ui, default));
        });
    }

    fn refresh_runtime_label(&self, ui: &AppWindow) {
        let label = match self.router.borrow().runtime() {
            Some(rt) => rt.describe(),
            None => "none — install Chromium, Chrome, Brave or Edge".into(),
        };
        ui.global::<SettingsState>().set_detected_runtime(label.into());
    }

    // ---------------- Changes from the Settings page ----------------

    pub(super) fn settings_set_bool(&self, key: &str, value: bool) {
        let Some(ui) = self.ui.upgrade() else { return };
        match key {
            "show_home_button" => self.update_config(|c| c.general.show_home_button = value),
            "show_bookmarks_bar" => self.update_config(|c| c.general.show_bookmarks_bar = value),
            "compact_tabs" => self.update_config(|c| c.appearance.compact_tabs = value),
            "adblock_enabled" => {
                self.update_config(|c| c.privacy.adblock_enabled = value);
                self.flags.adblock.set(value && !self.no_content_filter);
            }
            "https_only" => {
                self.update_config(|c| c.privacy.https_only = value);
                self.flags.https_only.set(value);
            }
            "do_not_track" => {
                self.update_config(|c| c.privacy.do_not_track = value);
                self.reapply_engine_options();
            }
            "clear_on_exit" => self.update_config(|c| c.privacy.clear_on_exit = value),
            "ask_where_to_save" => {
                self.update_config(|c| c.downloads.ask_where_to_save = value);
                self.apply_download_policy();
            }
            "prompt_before_handoff" => {
                self.update_config(|c| c.hybrid.prompt_before_handoff = value);
                self.apply_hybrid_config();
            }
            "hardware_acceleration" => {
                self.update_config(|c| c.engine.hardware_acceleration = value);
                self.reapply_engine_options();
            }
            other => eprintln!("prism: unknown boolean setting {other:?}"),
        }
        self.apply_chrome_prefs(&ui);
    }

    pub(super) fn settings_set_int(&self, key: &str, value: i32) {
        let Some(ui) = self.ui.upgrade() else { return };
        match key {
            "startup_mode" => self.update_config(|c| {
                c.general.startup_mode = match value {
                    1 => StartupMode::Restore,
                    2 => StartupMode::Custom,
                    _ => StartupMode::NewTab,
                }
            }),
            "search_engine" => {
                let index = usize::try_from(value).unwrap_or(0);
                if let Some((name, url)) = SEARCH_ENGINES.get(index) {
                    self.update_config(|c| {
                        c.general.search_engine_name = name.to_string();
                        c.general.search_engine_url = url.to_string();
                    });
                } else {
                    // "Custom…": use the custom URL once it is valid.
                    let custom = ui.global::<SettingsState>().get_custom_search_url().to_string();
                    if valid_search_template(&custom) {
                        self.update_config(|c| {
                            c.general.search_engine_name = "Custom".into();
                            c.general.search_engine_url = custom;
                        });
                    }
                }
                self.reapply_engine_options();
            }
            "theme_mode" => {
                let mode = match value {
                    1 => ThemeMode::Dark,
                    2 => ThemeMode::Light,
                    _ => ThemeMode::System,
                };
                if mode == ThemeMode::System {
                    self.system_dark.set(desktop::prefers_dark());
                }
                self.update_config(|c| c.appearance.theme_mode = mode);
                self.apply_appearance(&ui);
            }
            "default_zoom" => {
                let zoom = usize::try_from(value).ok().and_then(|i| ZOOM_LEVELS.get(i)).copied().unwrap_or(1.0);
                self.update_config(|c| c.appearance.default_zoom = zoom);
                self.reapply_engine_options();
                self.sync_tabs(&ui);
            }
            other => eprintln!("prism: unknown integer setting {other:?}"),
        }
    }

    pub(super) fn settings_set_string(&self, key: &str, value: &str) {
        let Some(ui) = self.ui.upgrade() else { return };
        let trimmed = value.trim();
        match key {
            "homepage_url" => {
                let url = if trimmed.is_empty() { String::new() } else { self.engine.borrow().normalize(trimmed) };
                // Store what the user typed if it is already a URL; otherwise the normalised form.
                let stored = if url::Url::parse(trimmed).is_ok() || trimmed.is_empty() { trimmed.to_string() } else { url };
                self.update_config(|c| c.general.homepage_url = stored);
            }
            "search_engine_url" => {
                if valid_search_template(trimmed) {
                    self.update_config(|c| {
                        c.general.search_engine_name = "Custom".into();
                        c.general.search_engine_url = trimmed.to_string();
                    });
                    self.reapply_engine_options();
                }
            }
            "accent_hex" => {
                if parse_hex_color(trimmed).is_some() {
                    let hex = if trimmed.starts_with('#') { trimmed.to_uppercase() } else { format!("#{}", trimmed.to_uppercase()) };
                    ui.global::<SettingsState>().set_accent_hex(hex.clone().into());
                    self.update_config(|c| c.appearance.accent_hex = hex);
                    self.apply_appearance(&ui);
                }
            }
            "custom_container_binary" => {
                let value = (!trimmed.is_empty()).then(|| trimmed.to_string());
                self.update_config(|c| c.hybrid.custom_container_binary = value);
                self.apply_hybrid_config();
            }
            "user_agent" => {
                let value = (!trimmed.is_empty()).then(|| trimmed.to_string());
                self.update_config(|c| c.engine.custom_user_agent = value);
                self.reapply_engine_options();
            }
            other => eprintln!("prism: unknown text setting {other:?}"),
        }
    }

    fn reapply_engine_options(&self) {
        let options = self.current_engine_options();
        self.engine.borrow_mut().apply_options(options);
    }

    fn apply_download_policy(&self) {
        let config = self.config.borrow();
        self.downloads.borrow().set_policy(config.downloads.download_dir.clone(), config.downloads.ask_where_to_save);
    }

    /// Domains, prompt mode and the runtime binary take effect immediately.
    fn apply_hybrid_config(&self) {
        let hybrid = self.config.borrow().hybrid.clone();
        self.router.borrow_mut().apply_config(&hybrid);
        self.flags.prompt_handoff.set(hybrid.prompt_before_handoff);
        let available = self.router.borrow().runtime().is_some();
        self.flags.runtime_available.set(available);
        if let Some(ui) = self.ui.upgrade() {
            ui.set_container_available(available);
            ui.global::<SettingsState>().set_domains(string_model(hybrid.auto_redirect_domains.iter().cloned()));
            self.refresh_runtime_label(&ui);
        }
    }

    pub(super) fn add_domain(&self, input: &str) {
        let domain = clean_domain(input);
        let Some(ui) = self.ui.upgrade() else { return };
        let s = ui.global::<SettingsState>();
        if domain.is_empty() || !domain.contains('.') || domain.contains(char::is_whitespace) {
            s.set_container_status("Enter a domain such as example.com.".into());
            return;
        }
        if self.config.borrow().hybrid.auto_redirect_domains.contains(&domain) {
            s.set_new_domain(SharedString::new());
            return;
        }
        self.update_config(|c| c.hybrid.auto_redirect_domains.push(domain));
        s.set_new_domain(SharedString::new());
        s.set_container_status(SharedString::new());
        self.apply_hybrid_config();
    }

    pub(super) fn remove_domain(&self, domain: &str) {
        self.update_config(|c| c.hybrid.auto_redirect_domains.retain(|d| d != domain));
        self.apply_hybrid_config();
    }

    pub(super) fn reset_container_profile(&self) {
        let result = self.router.borrow_mut().reset_profile();
        let message = match result {
            Ok(path) => format!("Container profile reset ({}).", path.display()),
            Err(err) => format!("{err:#}"),
        };
        if let Some(ui) = self.ui.upgrade() {
            ui.global::<SettingsState>().set_container_status(message.into());
            self.sync_tabs(&ui);
        }
    }

    pub(super) fn make_default_browser(&self) {
        if let Some(ui) = self.ui.upgrade() {
            ui.global::<SettingsState>().set_default_browser_status("Registering…".into());
        }
        self.rt.spawn(async move {
            let result = tokio::task::spawn_blocking(|| {
                desktop::make_default_browser()?;
                Ok::<_, anyhow::Error>(desktop::is_default_browser())
            })
            .await;
            post(move |_, ui| match result {
                Ok(Ok(default)) => apply_default_browser(ui, default),
                Ok(Err(err)) => ui.global::<SettingsState>().set_default_browser_status(format!("{err:#}").into()),
                Err(err) => ui.global::<SettingsState>().set_default_browser_status(format!("{err}").into()),
            });
        });
    }

    pub(super) fn pick_download_dir(&self) {
        let current = self.config.borrow().downloads.download_dir.clone();
        self.rt.spawn(async move {
            let picked = rfd::AsyncFileDialog::new()
                .set_title("Choose the download folder")
                .set_directory(&current)
                .pick_folder()
                .await
                .map(|h| h.path().to_path_buf());
            post(move |app, ui| {
                let Some(dir) = picked else { return };
                app.set_download_dir(ui, dir);
            });
        });
    }

    fn set_download_dir(&self, ui: &AppWindow, dir: PathBuf) {
        ui.global::<SettingsState>().set_download_dir(dir.display().to_string().into());
        self.update_config(|c| c.downloads.download_dir = dir);
        self.apply_download_policy();
    }

    // ---------------- Clear browsing data ----------------

    pub(super) fn clear_browsing_data(&self) {
        let Some(ui) = self.ui.upgrade() else { return };
        let s = ui.global::<SettingsState>();
        let range = CLEAR_RANGES.get(usize::try_from(s.get_clear_range()).unwrap_or(4)).copied().unwrap_or(0);
        let since = if range == 0 { 0 } else { crate::storage::db::now() - range };
        let mut errors = Vec::new();
        if s.get_clear_history() {
            if let Err(err) = self.db.clear_history(since) {
                errors.push(format!("history: {err:#}"));
            }
        }
        if s.get_clear_downloads() {
            if let Err(err) = self.db.clear_downloads(since) {
                errors.push(format!("downloads: {err:#}"));
            }
            self.downloads.borrow_mut().reload(&self.db);
            self.sync_downloads();
        }
        self.refresh_library();
        if !s.get_clear_cookies() {
            finish_clear(&ui, errors);
            return;
        }
        s.set_clearing(true);
        s.set_clear_status("Clearing cookies and cached data…".into());
        self.engine.borrow().clear_all_site_data(range, move |result| {
            post(move |_, ui| {
                let mut errors = errors;
                if let Err(err) = result {
                    errors.push(format!("site data: {err}"));
                }
                finish_clear(ui, errors);
            });
        });
    }

    // ---------------- Dependency scanner / installer ----------------

    pub(super) fn start_dependency_scan(&self) {
        if let Some(ui) = self.ui.upgrade() {
            ui.global::<SettingsState>().set_deps_scanning(true);
        }
        self.rt.spawn(async move {
            let report = tokio::task::spawn_blocking(deps::scan).await;
            post(move |app, ui| match report {
                Ok(report) => app.apply_dep_report(ui, report),
                Err(err) => {
                    let s = ui.global::<SettingsState>();
                    s.set_deps_scanning(false);
                    s.set_install_status(format!("Dependency scan failed: {err}").into());
                }
            });
        });
    }

    fn apply_dep_report(&self, ui: &AppWindow, report: DepReport) {
        let s = ui.global::<SettingsState>();
        let rows: Vec<DepItem> = report
            .components
            .iter()
            .map(|c| DepItem {
                name: c.component.name().into(),
                detail: c.detail.clone().into(),
                packages: c.packages.join(" ").into(),
                required: c.component.required(),
                present: c.present,
            })
            .collect();
        s.set_deps(ModelRc::new(VecModel::from(rows)));
        s.set_distro_label(report.host.os.pretty_name.clone().into());
        s.set_pkg_manager_label(
            match &report.host.immutability {
                Some(kind) => format!("{} · immutable ({kind:?})", report.host.package_manager),
                None => report.host.package_manager.to_string(),
            }
            .into(),
        );
        let immutable = report.host.immutability.is_some() || report.host.sandboxed;
        s.set_immutable(immutable);
        let blocker = report.install_blocker();
        s.set_immutable_hint(if immutable { blocker.clone().unwrap_or_default() } else { String::new() }.into());
        match report.install_plan() {
            Ok(plan) => {
                s.set_install_command(plan.display.into());
                s.set_can_install(true);
                if !s.get_installing() {
                    s.set_install_status(format!("{} package(s) to install.", report.missing_packages().len()).into());
                }
            }
            Err(_) => {
                s.set_install_command(SharedString::new());
                s.set_can_install(false);
                if !s.get_installing() {
                    s.set_install_status(if immutable { String::new() } else { blocker.unwrap_or_default() }.into());
                }
            }
        }
        let health = report.health();
        ui.set_deps_status(match health {
            Health::Ok => 0,
            Health::RecommendedMissing => 1,
            Health::RequiredMissing => 2,
        });
        s.set_deps_scanning(false);

        // The container runtime may have just been installed.
        self.router.borrow_mut().refresh_runtime();
        let available = self.router.borrow().runtime().is_some();
        self.flags.runtime_available.set(available);
        ui.set_container_available(available);
        self.refresh_runtime_label(ui);

        if self.first_scan.replace(false) && health == Health::RequiredMissing {
            self.open_settings(ui, 5);
        }
        *self.deps_report.borrow_mut() = Some(report);
    }

    pub(super) fn install_dependencies(&self) {
        let Some(ui) = self.ui.upgrade() else { return };
        let s = ui.global::<SettingsState>();
        let plan = match self.deps_report.borrow().as_ref().map(|r| r.install_plan()) {
            Some(Ok(plan)) => plan,
            Some(Err(err)) => {
                s.set_install_status(format!("{err:#}").into());
                return;
            }
            None => return,
        };
        s.set_installing(true);
        s.set_install_progress(0.0);
        s.set_install_log(SharedString::new());
        s.set_install_status("Waiting for authentication…".into());

        self.rt.spawn(async move {
            let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<InstallEvent>();
            let job = tokio::spawn(deps::run_install(plan, tx));
            while let Some(event) = rx.recv().await {
                post(move |_, ui| {
                    let s = ui.global::<SettingsState>();
                    match event {
                        InstallEvent::Line(line) => {
                            append_log(ui, &line);
                            s.set_install_status("Installing…".into());
                        }
                        InstallEvent::Progress(p) => s.set_install_progress(p),
                    }
                });
            }
            let result = match job.await {
                Ok(r) => r,
                Err(join) => Err(anyhow::anyhow!("installer task crashed: {join}")),
            };
            let report = tokio::task::spawn_blocking(deps::scan).await.ok();
            post(move |app, ui| {
                let s = ui.global::<SettingsState>();
                s.set_installing(false);
                match result {
                    Ok(()) => {
                        s.set_install_progress(1.0);
                        s.set_install_status("Installation finished.".into());
                        append_log(ui, "✔ Done.");
                    }
                    Err(err) => {
                        s.set_install_progress(0.0);
                        s.set_install_status(format!("{err:#}").into());
                        append_log(ui, &format!("✘ {err:#}"));
                    }
                }
                if let Some(report) = report {
                    app.apply_dep_report(ui, report);
                }
            });
        });
    }

    // ---------------- Updater ----------------

    pub(super) fn set_update_status(&self, text: &str) {
        if let Some(ui) = self.ui.upgrade() {
            ui.global::<SettingsState>().set_update_status(text.into());
        }
    }

    pub(super) fn detect_install_kind_only(&self) {
        self.rt.spawn(async move {
            if let Ok(kind) = tokio::task::spawn_blocking(updater::detect_install_kind).await {
                post(move |app, ui| app.apply_install_kind(ui, kind));
            }
        });
    }

    fn apply_install_kind(&self, ui: &AppWindow, kind: InstallKind) {
        let s = ui.global::<SettingsState>();
        s.set_install_kind(kind.label().into());
        s.set_can_self_update(kind.can_self_update());
        s.set_update_note(kind.note().into());
        *self.install_kind.borrow_mut() = Some(kind);
    }

    pub(super) fn start_update_check(&self) {
        let Some(ui) = self.ui.upgrade() else { return };
        let s = ui.global::<SettingsState>();
        s.set_update_checking(true);
        s.set_update_status("Checking GitHub for a newer release…".into());
        self.rt.spawn(async move {
            if let Ok(kind) = tokio::task::spawn_blocking(updater::detect_install_kind).await {
                post(move |app, ui| app.apply_install_kind(ui, kind));
            }
            let result = match updater::http_client() {
                Ok(client) => updater::check_latest(&client).await,
                Err(err) => Err(err),
            };
            post(move |app, ui| {
                let s = ui.global::<SettingsState>();
                s.set_update_checking(false);
                match result {
                    Ok(release) => {
                        let newer = release.is_newer_than_current();
                        s.set_latest_version(format!("v{}", release.version).into());
                        s.set_changelog(release.notes.clone().into());
                        s.set_update_available(newer);
                        ui.set_update_available(newer);
                        s.set_update_status(
                            if newer { format!("{} is available.", release.title) } else { "Prism is up to date.".to_string() }
                                .into(),
                        );
                        *app.release.borrow_mut() = Some(release);
                    }
                    Err(err) => {
                        s.set_update_available(false);
                        ui.set_update_available(false);
                        s.set_update_status(format!("{err:#}").into());
                    }
                }
            });
        });
    }

    pub(super) fn start_update(self: &Rc<Self>) {
        let Some(ui) = self.ui.upgrade() else { return };
        let s = ui.global::<SettingsState>();
        let (Some(kind), Some(release)) = (self.install_kind.borrow().clone(), self.release.borrow().clone()) else {
            s.set_update_status("Check for updates first.".into());
            return;
        };
        s.set_updating(true);
        s.set_update_progress(0.0);
        s.set_update_status("Preparing update…".into());

        self.rt.spawn(async move {
            let progress = |p: UpdateProgress| {
                post(move |_, ui| {
                    let s = ui.global::<SettingsState>();
                    match p {
                        UpdateProgress::Stage(stage) => s.set_update_status(stage.into()),
                        UpdateProgress::Download(f) => s.set_update_progress(f),
                        UpdateProgress::Log(line) => eprintln!("prism-update: {line}"),
                    }
                });
            };
            let result = updater::perform_update(kind, release, progress).await;
            post(move |_, ui| {
                let s = ui.global::<SettingsState>();
                match result {
                    Ok(UpdateOutcome::Restart(path)) => {
                        s.set_update_status("Update installed. Restarting…".into());
                        s.set_update_progress(1.0);
                        match updater::relaunch(&path) {
                            Ok(()) => {
                                let _ = slint::quit_event_loop();
                            }
                            Err(err) => {
                                s.set_updating(false);
                                s.set_update_status(
                                    format!("Updated, but restart failed: {err:#}. Please restart Prism.").into(),
                                );
                            }
                        }
                    }
                    Err(err) => {
                        s.set_updating(false);
                        s.set_update_progress(0.0);
                        s.set_update_status(format!("Update failed: {err:#}").into());
                    }
                }
            });
        });
    }

    pub(super) fn open_release_page(&self) {
        let url = self
            .release
            .borrow()
            .as_ref()
            .map(|r| r.html_url.clone())
            .unwrap_or_else(|| updater::RELEASES_PAGE.to_string());
        crate::system::open_external(&url);
    }
}

/// The WebKitGTK library actually loaded at runtime.
fn webkit_version() -> String {
    // SAFETY: plain getters without arguments or preconditions.
    let (major, minor, micro) = unsafe {
        (
            webkit2gtk::ffi::webkit_get_major_version(),
            webkit2gtk::ffi::webkit_get_minor_version(),
            webkit2gtk::ffi::webkit_get_micro_version(),
        )
    };
    format!("WebKitGTK {major}.{minor}.{micro}")
}

fn valid_search_template(template: &str) -> bool {
    template.contains("%s")
        && url::Url::parse(&template.replace("%s", "test")).is_ok_and(|u| matches!(u.scheme(), "http" | "https"))
}

fn apply_default_browser(ui: &AppWindow, default: Option<bool>) {
    let s = ui.global::<SettingsState>();
    s.set_is_default_browser(default == Some(true));
    s.set_default_browser_status(
        match default {
            Some(true) => "Prism is your default browser.",
            Some(false) => "Prism is not your default browser.",
            None => "Could not query xdg-settings.",
        }
        .into(),
    );
}

fn finish_clear(ui: &AppWindow, errors: Vec<String>) {
    let s = ui.global::<SettingsState>();
    s.set_clearing(false);
    if errors.is_empty() {
        s.set_clear_status("Browsing data cleared.".into());
        s.set_show_clear_dialog(false);
    } else {
        s.set_clear_status(format!("Some data could not be cleared: {}", errors.join("; ")).into());
    }
}

fn append_log(ui: &AppWindow, line: &str) {
    let s = ui.global::<SettingsState>();
    let current = s.get_install_log();
    let mut text = String::with_capacity(current.len() + line.len() + 1);
    text.push_str(current.as_str());
    if !text.is_empty() {
        text.push('\n');
    }
    text.push_str(line);
    let count = text.lines().count();
    if count > MAX_LOG_LINES {
        let skip = count - MAX_LOG_LINES;
        text = text.lines().skip(skip).collect::<Vec<_>>().join("\n");
    }
    s.set_install_log(text.into());
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn search_templates_need_a_placeholder_and_http() {
        assert!(valid_search_template("https://example.com/?q=%s"));
        assert!(!valid_search_template("https://example.com/?q="));
        assert!(!valid_search_template("javascript:alert(%s)"));
        assert!(!valid_search_template("%s"));
    }
}
