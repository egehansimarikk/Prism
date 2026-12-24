//! Prism: Chromium pages in a Slint window.

mod adblock;
mod app;
mod cef_engine;
mod config;
mod downloads;
mod extensions;
mod hid;
mod importer;
mod media;
mod palette;
mod profiles;
mod services;
mod sites;
mod storage;
mod system;
mod vault;
mod webapps;

/// The compiled `ui/app.slint`.
mod ui {
    #![allow(clippy::all)]
    slint::include_modules!();
}

use std::path::Path;

use anyhow::{Context, Result};
use clap::Parser;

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
    /// Open this address in a window of its own, as an installed app.
    #[arg(long, value_name = "URL", conflicts_with = "url")]
    app: Option<String>,
    /// Draw pages without the graphics card for this session.
    #[arg(long)]
    disable_gpu: bool,
}

fn main() -> std::process::ExitCode {
    // Chromium starts this program again for its own processes.
    if let Some(code) = cef_engine::run_subprocess() {
        return std::process::ExitCode::from(code.clamp(0, 255) as u8);
    }
    let cli = Cli::parse();
    // The opt-in Chromium runtime with H.264 and AAC: start again from it, if the user chose that.
    cef_engine::runtime::use_installed();
    let result = run(&cli);
    if cef_engine::runtime::restart_requested() {
        // Chromium is shut down: the same profile, started afresh.
        let mut args: Vec<std::ffi::OsString> = cli.profile.iter().flat_map(|p| ["--profile".into(), p.into()]).collect();
        args.extend(cli.disable_gpu.then(|| "--disable-gpu".into()));
        eprintln!("prism: could not restart: {}", cef_engine::runtime::relaunch(&args));
    }
    match result {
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

fn run(cli: &Cli) -> Result<()> {
    let app_url = cli.app.as_deref().map(webapps::app_url).transpose()?;
    // Chromium's DevTools pipe needs fds 3 and 4: before a window or file can take them.
    cef_engine::reserve_pipe()?;
    // Before any thread exists: it forks.
    let sandbox = cef_engine::sandbox_available();
    // Also before any thread: it changes the environment.
    cef_engine::branding::claim_desktop_entry();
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

    select_backend(cli.disable_gpu)?;
    services_integration();

    let services = services::init(profiles, &profile)?;
    let _ = services.profiles.set_last_used(&profile.id);
    let config = services.config();
    let launch = Launch {
        hardware: config.engine.hardware_acceleration && !cli.disable_gpu,
        sandbox,
        user_agent: config.engine.custom_user_agent.clone(),
        widevine: config.engine.widevine_path.clone(),
    };
    let chromium = services.dir.join("chromium");
    let started = cef_engine::start(&launch, &chromium).inspect_err(cef_engine::runtime::start_failed)?;
    // From a downloaded Chromium runtime: it works, so the next start may use it again.
    cef_engine::runtime::started();
    match started {
        Started::HandedOver => return Ok(()),
        Started::Running => {}
    }
    services.sites.apply(&config);
    // The first start offers to bring data over from another browser.
    let first_run = app_url.is_none() && services::db().setting("welcomed")?.is_none();
    if first_run {
        services::db().set_setting("welcomed", "1")?;
    }
    let url = url.or_else(|| first_run.then(|| "prism://welcome/".to_string()));
    system::clipboard::start();
    let start = match app_url {
        Some(url) => app::Start::App(url),
        None => app::Start::Browser(url),
    };
    let result = run_window(services, start);
    services.gate.lock();
    system::clipboard::clear_secret(None);
    if services.config().privacy.clear_on_exit {
        app::api::clear_cookies();
        let _ = services::db().clear_history(0);
    }
    services.save_counters();
    cef_engine::view::close_all();
    cef_engine::pages::release();
    cef::shutdown();
    if services.config().privacy.clear_on_exit {
        clear_site_data(&chromium.join("Default"));
    }
    result
}

fn run_window(services: &'static services::Services, start: app::Start) -> Result<()> {
    app::create(services, start)?;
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
    services.runtime.spawn(async {
        if let Err(err) = system::desktop::watch_absence(app::passwords::lock).await {
            eprintln!("prism: saved passwords are not locked when the computer sleeps: {err}");
        }
    });
    services.runtime.spawn(async {
        if let Err(err) = system::notifications::watch().await {
            eprintln!("prism: clicking a notification does not bring its page to the front: {err}");
        }
    });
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn app_windows_are_asked_for_on_the_command_line() {
        let cli = Cli::try_parse_from(["prism", "--app=https://hub.atk.pro/", "--profile=work"]).unwrap();
        assert_eq!((cli.app.as_deref(), cli.profile.as_deref()), (Some("https://hub.atk.pro/"), Some("work")));
        assert!(cli.url.is_empty());
        let apart = Cli::try_parse_from(["prism", "--app", "https://hub.atk.pro/"]).unwrap();
        assert_eq!(apart.app, cli.app);
        assert!(Cli::try_parse_from(["prism", "--app"]).is_err());
        assert!(Cli::try_parse_from(["prism", "--app=https://a.test/", "extra"]).is_err());
        assert!(webapps::app_url(cli.app.as_deref().unwrap()).is_ok());
    }
}
