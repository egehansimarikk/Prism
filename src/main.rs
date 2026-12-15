//! Prism: Chromium pages in a Slint window.

mod adblock;
mod app;
mod cef_engine;
mod config;
mod downloads;
mod extensions;
mod importer;
mod media;
mod palette;
mod profiles;
mod services;
mod sites;
mod storage;
mod system;
mod vault;

/// The compiled `ui/app.slint`.
mod ui {
    #![allow(clippy::all)]
    slint::include_modules!();
}

use std::path::Path;

use anyhow::{Context, Result};
use clap::Parser;
use slint::ComponentHandle;

use cef_engine::{Launch, Started};
use profiles::Profiles;

#[derive(Parser, Debug)]
#[command(name = "prism", version, about = "A Material You web browser for Linux, built on Chromium")]
struct Cli {
    /// Address or search terms to open.
    url: Vec<String>,
    /// Open this profile (its name or id) instead of the last used one.
    #[arg(long)]
    profile: Option<String>,
    /// Draw pages without the graphics card for this session.
    #[arg(long)]
    disable_gpu: bool,
}

fn main() -> std::process::ExitCode {
    // Chromium starts this program again for its own processes.
    if let Some(code) = cef_engine::run_subprocess() {
        return std::process::ExitCode::from(code.clamp(0, 255) as u8);
    }
    match run(Cli::parse()) {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("prism: {err:#}");
            std::process::ExitCode::FAILURE
        }
    }
}

/// Open the window system. Without a usable GPU (asked for, or OpenGL fails) the
/// chrome is drawn in software too, unless the user chose a backend themselves.
fn select_backend(disable_gpu: bool) -> Result<()> {
    let select = |renderer: &str| slint::BackendSelector::new().backend_name("winit".into()).renderer_name(renderer.into()).select();
    let user_choice = std::env::var_os("SLINT_BACKEND").is_some();
    if disable_gpu && !user_choice {
        return select("software").context("cannot open a window (is a Wayland or X11 session running?)");
    }
    match select("femtovg") {
        Ok(()) => Ok(()),
        Err(_) if !user_choice => select("software").context("cannot open a window (is a Wayland or X11 session running?)"),
        Err(err) => Err(err).context("cannot open a window (is a Wayland or X11 session running?)"),
    }
}

/// Install the desktop entry and icon if missing, off the start-up path.
fn services_integration() {
    std::thread::spawn(system::desktop::ensure_desktop_integration);
}

fn run(cli: Cli) -> Result<()> {
    // Chromium's DevTools pipe needs fds 3 and 4: before a window or file can take them.
    cef_engine::reserve_pipe()?;
    // Before any thread exists: it forks.
    let sandbox = cef_engine::sandbox_available();
    if !sandbox {
        eprintln!("prism: this system does not allow unprivileged user namespaces; pages run without Chromium's sandbox");
    }
    let profiles = Profiles::open(profiles::data_root());
    let profile = match &cli.profile {
        Some(wanted) => profiles
            .list()
            .into_iter()
            .find(|p| p.id == *wanted || p.name.eq_ignore_ascii_case(wanted))
            .with_context(|| format!("there is no profile named {wanted:?}"))?,
        None => profiles.last_used(),
    };
    let url = Some(cli.url.join(" ")).filter(|u| !u.trim().is_empty());

    // Wayland app_id / X11 class: matches prism.desktop, so the shell finds the icon.
    select_backend(cli.disable_gpu)?;
    slint::set_xdg_app_id(system::desktop::APP_ID).context("cannot set the application id")?;
    services_integration();

    let services = services::init(profiles, &profile)?;
    let _ = services.profiles.set_last_used(&profile.id);
    let config = services.config();
    let launch = Launch {
        hardware: config.engine.hardware_acceleration && !cli.disable_gpu,
        sandbox,
        user_agent: config.engine.custom_user_agent.clone(),
    };
    let chromium = services.dir.join("chromium");
    match cef_engine::start(&launch, &chromium)? {
        Started::HandedOver => return Ok(()),
        Started::Running => {}
    }
    services.sites.apply(&config);
    // The first start offers to bring data over from another browser.
    let first_run = services::db().setting("welcomed")?.is_none();
    if first_run {
        services::db().set_setting("welcomed", "1")?;
    }
    let url = url.or_else(|| first_run.then(|| "prism://welcome/".to_string()));
    system::clipboard::start();
    let result = run_window(services, url);
    if services.config().privacy.clear_on_exit {
        app::api::clear_cookies();
        let _ = services::db().clear_history(0);
    }
    services.save_counters();
    cef_engine::view::close_all();
    cef::shutdown();
    if services.config().privacy.clear_on_exit {
        clear_site_data(&chromium.join("Default"));
    }
    result
}

fn run_window(services: &'static services::Services, url: Option<String>) -> Result<()> {
    let window = app::create(services, url)?;
    services.runtime.spawn_blocking(|| {
        services::get().extensions.start();
        app::on_ui_thread(app::App::extensions_started);
    });
    services.start_maintenance();
    services.runtime.spawn(async {
        if let Err(err) = services::get().media.serve().await {
            eprintln!("prism: media keys and the desktop's player controls are not available: {err}");
        }
    });
    window.show()?;
    slint::run_event_loop_until_quit()?;
    Ok(())
}

/// What sites stored, except the storage of extensions. Chromium must not be running.
fn clear_site_data(profile: &Path) {
    for folder in ["Local Storage", "Session Storage", "Cache", "Code Cache", "File System", "shared_proto_db"] {
        let _ = std::fs::remove_dir_all(profile.join(folder));
    }
    for folder in ["IndexedDB", "Service Worker"] {
        for entry in std::fs::read_dir(profile.join(folder)).into_iter().flatten().flatten() {
            if !entry.file_name().to_string_lossy().starts_with("chrome-extension_") && folder == "IndexedDB" {
                let _ = std::fs::remove_dir_all(entry.path());
            }
        }
    }
}
