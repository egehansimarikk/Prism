//! Connects every Slint callback to the controller.

use slint::ComponentHandle;
use slint::winit_030::winit::event::WindowEvent;
use slint::winit_030::{EventResult, WinitWindowAccessor};

use super::with_app;
use crate::{AppWindow, DownloadsState, ExtensionsState, LibraryState, PopoverWindow, SettingsState};

pub fn wire(ui: &AppWindow, popover: &PopoverWindow) {
    // ---- Main window lifecycle ----
    // Any keyboard-focus loss (Alt+Tab, another app, minimise) closes the
    // floating popover; `tick` acts on it.
    ui.window().on_winit_window_event(|_, event| {
        if matches!(event, WindowEvent::Focused(false)) {
            with_app(|app| app.window_blurred.set(true));
        }
        EventResult::Propagate
    });
    {
        // Slint quits when the last window hides: never leave the popover
        // window alone on screen after the main window is closed.
        let popover = popover.as_weak();
        ui.window().on_close_requested(move || {
            if let Some(popover) = popover.upgrade() {
                let _ = popover.hide();
            }
            slint::CloseRequestResponse::HideWindow
        });
    }

    // ---- Main window ----
    ui.on_navigate(|text| with_app(|app| app.navigate(&text)));
    ui.on_suggestion_chosen(|i| with_app(|app| app.suggestion_chosen(i)));
    ui.on_omnibox_edited(|text| with_app(|app| app.omnibox_edited(&text)));
    ui.on_go_back(|| with_app(|app| app.engine.borrow().go_back()));
    ui.on_go_forward(|| with_app(|app| app.engine.borrow().go_forward()));
    ui.on_reload(|| with_app(|app| app.engine.borrow().reload()));
    ui.on_go_home(|| with_app(|app| app.go_home()));
    ui.on_new_tab(|| with_app(|app| app.new_tab()));
    ui.on_close_tab(|id| with_app(|app| app.close_tab(id)));
    ui.on_select_tab(|id| with_app(|app| app.select_tab(id)));
    ui.on_toggle_container(|| with_app(|app| app.toggle_container()));
    ui.on_toggle_bookmark(|| with_app(|app| app.toggle_bookmark()));
    ui.on_open_url(|url| with_app(|app| app.open_url(&url)));
    {
        let weak = ui.as_weak();
        ui.on_shortcut(move |action| {
            if let Some(ui) = weak.upgrade() {
                with_app(|app| app.shortcut(&ui, &action));
            }
        });
    }
    ui.on_banner_action_clicked(|| with_app(|app| app.banner_action_clicked()));
    ui.on_find_changed(|text| with_app(|app| app.find(&text, false)));
    {
        let weak = ui.as_weak();
        ui.on_find_next(move || {
            if let Some(ui) = weak.upgrade() {
                with_app(|app| app.find(&ui.get_find_text(), false));
            }
        });
    }
    {
        let weak = ui.as_weak();
        ui.on_find_previous(move || {
            if let Some(ui) = weak.upgrade() {
                with_app(|app| app.find(&ui.get_find_text(), true));
            }
        });
    }
    ui.on_zoom_in(|| with_app(|app| app.zoom_step(1)));
    ui.on_zoom_out(|| with_app(|app| app.zoom_step(-1)));
    ui.on_zoom_reset(|| with_app(|app| app.zoom_step(0)));

    // ---- Floating popover window ----
    {
        let weak = ui.as_weak();
        popover.on_shortcut(move |action| {
            if let Some(ui) = weak.upgrade() {
                with_app(|app| app.shortcut(&ui, &action));
            }
        });
    }
    {
        let weak = ui.as_weak();
        popover.on_dismiss(move || {
            if let Some(ui) = weak.upgrade() {
                with_app(|app| app.close_popovers(&ui));
            }
        });
    }
    popover.on_zoom_in(|| with_app(|app| app.zoom_step(1)));
    popover.on_zoom_out(|| with_app(|app| app.zoom_step(-1)));
    popover.on_suggestion_chosen(|i| with_app(|app| app.suggestion_chosen(i)));
    popover.on_site_permission_changed(|key, value| with_app(|app| app.site_permission_changed(&key, value)));
    popover.on_clear_site_data(|| with_app(|app| app.clear_site_data()));
    popover.on_site_blocking_changed(|on| with_app(|app| app.site_blocking_changed(on)));
    popover.on_site_run_command(|ext, cmd| with_app(|app| app.site_run_command(ext, &cmd)));

    // ---- Downloads (popover window and Library page: one global per window) ----
    wire_downloads(ui, &ui.global::<DownloadsState>());
    wire_downloads(ui, &popover.global::<DownloadsState>());

    // ---- Library ----
    let library = ui.global::<LibraryState>();
    library.on_refresh(|| with_app(|app| app.refresh_library()));
    library.on_open(|url| with_app(|app| app.open_url(&url)));
    library.on_delete_history(|id| with_app(|app| app.delete_history(id)));
    library.on_delete_bookmark(|id| with_app(|app| app.delete_bookmark(id)));
    library.on_save_bookmark(|| with_app(|app| app.save_bookmark()));
    library.on_clear_browsing_data(|| with_app(|app| app.library_clear_browsing_data()));
    {
        let weak = ui.as_weak();
        library.on_close(move || {
            if let Some(ui) = weak.upgrade() {
                ui.set_show_library(false);
            }
        });
    }

    // ---- Extensions ----
    wire_extensions(ui);

    // ---- Settings ----
    let settings = ui.global::<SettingsState>();
    settings.on_set_bool(|key, value| with_app(|app| app.settings_set_bool(&key, value)));
    settings.on_set_int(|key, value| with_app(|app| app.settings_set_int(&key, value)));
    settings.on_set_string(|key, value| with_app(|app| app.settings_set_string(&key, &value)));
    settings.on_make_default_browser(|| with_app(|app| app.make_default_browser()));
    settings.on_pick_download_dir(|| with_app(|app| app.pick_download_dir()));
    settings.on_add_domain(|domain| with_app(|app| app.add_domain(&domain)));
    settings.on_remove_domain(|domain| with_app(|app| app.remove_domain(&domain)));
    settings.on_reset_container_profile(|| with_app(|app| app.reset_container_profile()));
    settings.on_clear_browsing_data(|| with_app(|app| app.clear_browsing_data()));
    settings.on_install_deps(|| with_app(|app| app.install_dependencies()));
    settings.on_rescan_deps(|| with_app(|app| app.start_dependency_scan()));
    settings.on_check_updates(|| with_app(|app| app.start_update_check()));
    settings.on_start_update(|| with_app(|app| app.start_update()));
    settings.on_open_release_page(|| with_app(|app| app.open_release_page()));
    {
        let weak = ui.as_weak();
        settings.on_open_filter_lists(move || {
            if let Some(ui) = weak.upgrade() {
                ui.global::<ExtensionsState>().set_section(2);
                with_app(|app| app.open_extensions(&ui));
            }
        });
    }
    {
        let weak = ui.as_weak();
        settings.on_close(move || {
            if let Some(ui) = weak.upgrade() {
                ui.set_show_settings(false);
            }
        });
    }
}

fn wire_extensions(ui: &AppWindow) {
    let ext = ui.global::<ExtensionsState>();
    {
        let weak = ui.as_weak();
        ext.on_close(move || {
            if let Some(ui) = weak.upgrade() {
                with_app(|app| app.close_extensions(&ui));
            }
        });
    }
    ext.on_set_master(|key, on| with_app(|app| app.extensions_set_master(&key, on)));
    ext.on_toggle(|id, on| with_app(|app| app.extensions_toggle(id, on)));
    ext.on_install_file(|| with_app(|app| app.extensions_install_file()));
    ext.on_install_url(|url| with_app(|app| app.extensions_install_url(&url)));
    ext.on_confirm_install(|| with_app(|app| app.extensions_confirm_install()));
    ext.on_cancel_install(|| with_app(|app| app.cancel_install()));
    ext.on_new_item(|section| with_app(|app| app.extensions_new_item(section)));
    ext.on_edit(|id| with_app(|app| app.extensions_edit(id)));
    ext.on_save_editor(|| with_app(|app| app.extensions_save_editor()));
    ext.on_close_editor(|| with_app(|app| app.extensions_close_editor()));
    ext.on_editor_external(|| with_app(|app| app.extensions_editor_external()));
    ext.on_editor_reload(|| with_app(|app| app.extensions_editor_reload()));
    ext.on_open_detail(|id| with_app(|app| app.extensions_open_detail(id)));
    ext.on_add_user_match(|site| with_app(|app| app.extensions_add_site(false, &site)));
    ext.on_remove_user_match(|site| with_app(|app| app.extensions_remove_site(false, &site)));
    ext.on_add_user_exclude(|site| with_app(|app| app.extensions_add_site(true, &site)));
    ext.on_remove_user_exclude(|site| with_app(|app| app.extensions_remove_site(true, &site)));
    ext.on_set_run_at(|i| with_app(|app| app.extensions_set_run_at(i)));
    ext.on_set_inject_into(|i| with_app(|app| app.extensions_set_inject_into(i)));
    ext.on_remove_approved(|host| with_app(|app| app.extensions_remove_approved(&host)));
    ext.on_delete_value(|key| with_app(|app| app.extensions_delete_value(Some(&key))));
    ext.on_clear_values(|| with_app(|app| app.extensions_delete_value(None)));
    ext.on_set_var(|name, value| with_app(|app| app.extensions_set_var(&name, &value)));
    ext.on_set_var_index(|name, i| with_app(|app| app.extensions_set_var_index(&name, i)));
    ext.on_ask_remove(|id| with_app(|app| app.extensions_ask_remove(id)));
    ext.on_confirm_remove(|| with_app(|app| app.extensions_confirm_remove()));
    ext.on_open_link(|url| with_app(|app| app.extensions_open_link(&url)));
    ext.on_check_updates(|id| with_app(|app| app.extensions_check_updates((id >= 0).then_some(id as i64))));
    ext.on_install_update(|id| with_app(|app| app.extensions_install_update(id)));

    // Filter lists
    ext.on_set_filters_enabled(|on| with_app(|app| app.set_adblock(on)));
    ext.on_filter_toggle(|id, on| with_app(|app| app.filter_toggle(id, on)));
    ext.on_filter_update(|id| with_app(|app| app.filter_update(id as i64)));
    ext.on_filter_update_all(|| with_app(|app| app.filter_update_all()));
    ext.on_filter_remove(|id| with_app(|app| app.filter_remove(id)));
    {
        let weak = ui.as_weak();
        ext.on_filter_edit(move |id| {
            if let Some(ui) = weak.upgrade() {
                with_app(|app| app.filter_edit(&ui, id));
            }
        });
    }
    ext.on_filter_add_preset(|name| with_app(|app| app.filter_add_preset(&name)));
    ext.on_filter_import_file(|| with_app(|app| app.filter_import_file()));

    // Container extensions
    ext.on_container_open(|which| with_app(|app| app.container_open(&which)));
    ext.on_container_load_unpacked(|| with_app(|app| app.container_load_unpacked()));
    ext.on_container_confirm_add(|| with_app(|app| app.container_confirm_add()));
    ext.on_container_cancel_add(|| with_app(|app| app.container_cancel_add()));
    ext.on_container_toggle(|id, on| with_app(|app| app.container_toggle(id, on)));
    ext.on_container_remove(|id| with_app(|app| app.container_remove(id)));
    ext.on_container_restart(|| with_app(|app| app.container_restart()));
}

fn wire_downloads(ui: &AppWindow, downloads: &DownloadsState) {
    downloads.on_open(|id| with_app(|app| app.download_open(id)));
    downloads.on_show_in_folder(|id| with_app(|app| app.download_show_in_folder(id)));
    downloads.on_cancel(|id| with_app(|app| app.download_cancel(id)));
    downloads.on_remove(|id| with_app(|app| app.download_remove(id)));
    downloads.on_clear_list(|| with_app(|app| app.downloads_clear_list()));
    downloads.on_open_folder(|| with_app(|app| app.downloads_open_folder()));
    let weak = ui.as_weak();
    downloads.on_show_all(move || {
        if let Some(ui) = weak.upgrade() {
            with_app(|app| app.shortcut(&ui, "downloads"));
        }
    });
}
