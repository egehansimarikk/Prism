//! Extensions as the window shows them: buttons, pop-ups and the install question.

use std::time::Duration;

use slint::Model;

use super::prompts::Spec;
use super::{App, initial, later, model, on_ui_thread};
use crate::cef_engine::view::{Geometry, ViewKind};
use crate::cef_engine::{View, ViewId};
use crate::extensions::crx::{self, Info};
use crate::ui::{ExtensionButton, Frame, Popover};
use slint::ComponentHandle;

/// Ask before an extension is added or gets new permissions.
pub async fn confirm_extension(info: &Info) -> bool {
    let (tx, rx) = tokio::sync::oneshot::channel();
    let spec = Spec {
        title: format!("Add “{}”?", info.name),
        message: "It can:".into(),
        lines: crx::describe(info),
        accept: "Add extension".into(),
        reject: "Cancel".into(),
        ..Default::default()
    };
    on_ui_thread(move |app| app.prompt(None, spec, move |_, answer| {
            let _ = tx.send(answer.is_some());
        }));
    rx.await.unwrap_or(false)
}

impl App {
    pub fn extensions_changed(&self) {
        let entries = self.services.extensions.entries();
        let rows = entries
            .iter()
            .filter(|e| e.record.enabled && e.loaded)
            .map(|e| {
                let icon = e.info.icon.as_ref().and_then(|path| {
                    let key = path.to_string_lossy().into_owned();
                    if let Some(icon) = self.extension_icons.borrow().get(&key) {
                        return Some(icon.clone());
                    }
                    let icon = slint::Image::load_from_path(path).ok()?;
                    self.extension_icons.borrow_mut().insert(key, icon.clone());
                    Some(icon)
                });
                ExtensionButton {
                    id: e.record.id.as_str().into(),
                    name: e.record.name.as_str().into(),
                    has_icon: icon.is_some(),
                    icon: icon.unwrap_or_default(),
                    initial: initial(&e.record.name),
                    badge: e.badge.as_str().into(),
                    pinned: e.record.pinned,
                }
            })
            .collect::<Vec<_>>();
        self.shell().set_extensions(model(rows));
    }

    /// A toolbar button: show the extension's pop-up, or tell it that it was clicked.
    pub fn extension_button(&self, id: &str) {
        let Some(entry) = self.services.extensions.get(id).filter(|e| e.loaded) else { return };
        let was_open = self.popup.borrow().as_ref().is_some_and(|p| p.current_url().contains(id));
        self.close_popover();
        if was_open {
            return;
        }
        match entry.popup_url() {
            Some(url) => {
                let geometry = Geometry { width: 360, height: 200, scale: self.ui.window().scale_factor() };
                let view = View::open(ViewKind::ExtensionPopup, &url, geometry, self.id);
                *self.popup.borrow_mut() = Some(view);
                self.popup_size(360, 200);
                self.shell().set_popover(Popover::Extension);
                self.ui.invoke_focus_page();
                self.measure_popup();
            }
            None => self.services.extensions.click(id),
        }
    }

    fn popup_size(&self, width: i32, height: i32) {
        let (width, height) = (width.clamp(80, 800), height.clamp(40, 600));
        let shell = self.shell();
        shell.set_extension_width(width as f32);
        shell.set_extension_height(height as f32);
        let mut sizes = self.sizes.get();
        sizes[2] = (width as f32, height as f32);
        self.sizes.set(sizes);
        if let Some(popup) = self.popup.borrow().as_ref() {
            popup.set_geometry(Geometry { width, height, scale: self.ui.window().scale_factor() });
        }
    }

    pub(super) fn popup_resized(&self, view: ViewId, width: i32, height: i32) {
        if self.popup.borrow().as_ref().is_some_and(|p| p.id == view) {
            self.popup_size(width, height);
        }
    }

    /// Fit the pop-up to its content, again and again while it is open:
    /// many fill themselves only after loading.
    fn measure_popup(&self) {
        later(Duration::from_millis(250), |app| {
            let Some(popup) = app.popup.borrow().clone() else { return };
            const SIZE: &str = "(() => { const h = document.documentElement, b = document.body; if (!b) return null; \
                const old = h.style.width; h.style.width = 'max-content'; const w = Math.ceil(Math.max(b.offsetWidth, b.scrollWidth)); \
                h.style.width = old; return [w, Math.ceil(Math.max(b.offsetHeight, b.scrollHeight))]; })()";
            let id = popup.id;
            let params = serde_json::json!({ "expression": SIZE, "returnByValue": true });
            crate::cef_engine::cdp::call(&popup, None, "Runtime.evaluate", params, move |reply| {
                let size = reply.ok().and_then(|r| {
                    let value = r.pointer("/result/value")?.as_array()?.clone();
                    Some((value.first()?.as_i64()? as i32, value.get(1)?.as_i64()? as i32))
                });
                on_ui_thread(move |app| {
                    let (shown_width, shown_height) = app.sizes.get()[2];
                    if let Some((width, height)) = size.filter(|(w, h)| *w > 0 && *h > 0)
                        && (width != shown_width as i32 || height != shown_height as i32)
                    {
                        app.popup_resized(id, width, height);
                    }
                    app.measure_popup();
                });
            });
        });
    }

    pub(super) fn close_extension_popup(&self) {
        let popup = self.popup.borrow_mut().take();
        if let Some(popup) = popup {
            popup.close();
            self.frames.set_row_data(2, Frame::default());
            self.ui.invoke_focus_page();
        }
    }
}
