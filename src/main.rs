//! Prism entry point: CLI flags, display setup, and start-up of the UI-thread
//! controller in [`app`].

mod app;
mod browser;
mod config;
mod storage;
mod system;

use std::time::Duration;

use anyhow::{Context, Result};
use clap::Parser;

use storage::db::Database;
use system::deps;

slint::include_modules!();

#[derive(Parser, Debug)]
#[command(name = "prism", version, about = "A lightweight Material You web browser for Linux")]
pub struct Cli {
    /// URL or search terms to open in the first tab.
    url: Option<String>,
    /// Skip the GitHub release check at startup.
    #[arg(long)]
    no_update_check: bool,
    /// Print the runtime dependency report and exit.
    #[arg(long)]
    check_deps: bool,
    /// Disable WebKit GPU compositing for this session (overrides Settings).
    #[arg(long)]
    disable_gpu: bool,
    /// Disable the built-in content filter for this session (overrides Settings).
    #[arg(long)]
    no_content_filter: bool,
    /// Start in the light theme (overrides the saved preference).
    #[arg(long, conflicts_with = "dark")]
    light: bool,
    /// Start in the dark theme (overrides the saved preference).
    #[arg(long)]
    dark: bool,
}

const TICK: Duration = Duration::from_millis(16);
/// GTK/WebKit are serviced on their own, faster timer with a time budget, so
/// WebKit's frame hand-offs are not quantised to the 16 ms housekeeping tick
/// and a busy page cannot starve Slint's own frames.
const GTK_PUMP: Duration = Duration::from_millis(4);
const GTK_PUMP_BUDGET: Duration = Duration::from_millis(3);

fn main() -> Result<()> {
    let cli = Cli::parse();

    if cli.check_deps {
        print!("{}", deps::render_report(&deps::scan()));
        return Ok(());
    }

    // Must run before any thread exists (tokio, GTK, winit): it edits the environment.
    prepare_display_env()?;

    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .thread_name("prism-io")
        .enable_all()
        .build()
        .context("failed to start the tokio runtime")?;

    gtk::init().context("failed to initialise GTK (is an X11/XWayland display available?)")?;
    browser::x11_errors::install();
    select_x11_backend()?;

    let db_path = Database::default_path();
    let db = Database::open(&db_path).with_context(|| format!("cannot open the profile database {}", db_path.display()))?;

    let ui = AppWindow::new().context("failed to create the main window")?;
    let popover = app::popover::create().context("failed to create the popover window")?;
    app::wire(&ui, &popover);
    let controller = app::App::new(&ui, popover, &cli, runtime.handle().clone(), db);
    app::install(controller.clone());
    controller.initialise(&ui, &cli);
    drop(controller);

    let pump = slint::Timer::default();
    pump.start(slint::TimerMode::Repeated, GTK_PUMP, || app::pump_gtk(GTK_PUMP_BUDGET));
    let tick = slint::Timer::default();
    tick.start(slint::TimerMode::Repeated, TICK, || app::with_app(|app| app.tick()));

    ui.run().context("event loop failed")?;

    // Tear down on the UI thread: persist state, close containers and
    // webviews before GTK goes away.
    drop(tick);
    drop(pump);
    if let Some(app) = app::uninstall() {
        app.shutdown();
    }
    runtime.shutdown_timeout(Duration::from_secs(2));
    Ok(())
}

/// wry attaches WebKitGTK as an X11 child window, so both Slint (pinned to
/// winit's X11 backend in [`select_x11_backend`]) and GDK must talk to the same X server. On Wayland
/// sessions that is XWayland; `GDK_BACKEND` is removed again for child processes.
fn prepare_display_env() -> Result<()> {
    let has_x = std::env::var_os("DISPLAY").is_some_and(|d| !d.is_empty());
    if !has_x {
        anyhow::bail!(
            "Prism needs an X11 display. On Wayland, enable XWayland (DISPLAY is unset); \
             WebKitGTK child surfaces cannot be embedded into a native Wayland toplevel by wry."
        );
    }
    // SAFETY: called at the top of main before any other thread is spawned.
    unsafe {
        std::env::set_var("GDK_BACKEND", "x11");
    }
    Ok(())
}

/// Pin Slint's winit backend to X11 so its window can parent the WebKitGTK surface.
/// The renderer is still chosen automatically (femtovg, falling back to software)
/// and `SLINT_BACKEND` can still override the renderer, e.g. `winit-software`.
fn select_x11_backend() -> Result<()> {
    use slint::winit_030::winit::event_loop::EventLoop;
    use slint::winit_030::winit::platform::x11::EventLoopBuilderExtX11;

    let mut event_loop = EventLoop::<slint::winit_030::SlintEvent>::with_user_event();
    event_loop.with_x11();
    let renderer = std::env::var("SLINT_BACKEND")
        .ok()
        .and_then(|b| b.strip_prefix("winit-").map(str::to_string));
    let mut selector = slint::BackendSelector::new().backend_name("winit".into());
    if let Some(renderer) = renderer {
        selector = selector.renderer_name(renderer);
    }
    selector
        .with_winit_event_loop_builder(event_loop)
        // Turns the floating popover window into an override-redirect dropdown.
        .with_winit_window_attributes_hook(app::popover::window_attributes)
        .select()
        .context("failed to initialise the Slint winit/X11 backend")
}
