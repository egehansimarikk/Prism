//! The WebHID device chooser.

use std::time::Duration;

use super::{App, later, model};
use crate::cef_engine::ViewId;
use crate::hid::bridge::{self, Caller};
use crate::hid::{self, Filter, Interface};
use crate::services::{self, db};
use crate::system::clipboard;
use crate::ui::{HidPicker, HidRow, MenuRow};

/// The chooser looks again this often: a device may be plugged in or unlocked.
const RESCAN: Duration = Duration::from_millis(1500);

pub struct Picking {
    caller: Caller,
    filters: Vec<Filter>,
    exclusions: Vec<Filter>,
    rows: Vec<Vec<Interface>>,
    /// Which chooser this is, for the rescan timer.
    number: u32,
}

/// What one row says about a device, and whether it can be opened.
fn describe(interfaces: &[Interface]) -> HidRow {
    let first = &interfaces[0];
    let blocked: Vec<&str> = interfaces.iter().filter(|i| !hid::accessible(&i.node)).map(|i| i.node.as_str()).collect();
    let nodes: Vec<String> = interfaces.iter().map(|i| format!("/dev/{}", i.node)).collect();
    HidRow {
        name: if first.name.is_empty() { "Unnamed device".into() } else { first.name.as_str().into() },
        ids: format!("{:04X}:{:04X}", first.vendor_id, first.product_id).into(),
        nodes: nodes.join(", ").into(),
        blocked: !blocked.is_empty(),
        chmod: blocked.iter().map(|n| format!("sudo chmod a+rw /dev/{n}")).collect::<Vec<_>>().join(" && ").into(),
        udev: hid::udev_command(first.vendor_id).into(),
    }
}

impl App {
    /// A page called `navigator.hid.requestDevice`.
    pub fn hid_request(&self, caller: Caller, filters: Vec<Filter>, exclusions: Vec<Filter>) {
        let view = caller.view.id;
        // Only a page in front may ask, one dialog at a time.
        if !self.is_shown(view) || self.modal() {
            return caller.chosen(&[]);
        }
        let number = self.dialog_number.get().wrapping_add(1);
        self.dialog_number.set(number);
        let site = caller.site.clone();
        *self.picker.borrow_mut() = Some(Picking { caller, filters, exclusions, rows: Vec::new(), number });
        self.close_popover();
        self.shell().set_hid_selected(0);
        self.shell().set_hid_picker(HidPicker {
            visible: true,
            site: site.strip_prefix("https://").unwrap_or(&site).into(),
            rows: Default::default(),
        });
        self.hid_scan(number);
    }

    fn hid_scan(&self, number: u32) {
        let shell = self.shell();
        let rows = {
            let mut picker = self.picker.borrow_mut();
            let Some(picking) = picker.as_mut().filter(|p| p.number == number) else { return };
            let found = hid::candidates(hid::enumerate(), &picking.filters, &picking.exclusions);
            // The choice stays on its device when the list moves.
            let chosen = usize::try_from(shell.get_hid_selected()).ok().and_then(|i| picking.rows.get(i)).map(|g| g[0].group.clone());
            picking.rows = found;
            let selected = chosen.and_then(|group| picking.rows.iter().position(|g| g[0].group == group)).unwrap_or(0);
            shell.set_hid_selected(selected as i32);
            picking.rows.iter().map(|g| describe(g)).collect::<Vec<_>>()
        };
        let mut view = shell.get_hid_picker();
        view.rows = model(rows);
        shell.set_hid_picker(view);
        later(RESCAN, move |app| app.hid_scan(number));
    }

    fn close_picker(&self) -> Option<Picking> {
        let picking = self.picker.borrow_mut().take()?;
        self.shell().set_hid_picker(HidPicker::default());
        self.ui.invoke_focus_page();
        Some(picking)
    }

    /// Connect to the selected device, or cancel.
    pub(super) fn hid_answer(&self, connect: bool) {
        let selected = usize::try_from(self.shell().get_hid_selected()).ok();
        // Connect without a usable device selected does nothing.
        let usable = selected.and_then(|i| {
            let picker = self.picker.borrow();
            let group = picker.as_ref()?.rows.get(i)?;
            group.iter().all(|x| hid::accessible(&x.node)).then_some(i)
        });
        if connect && usable.is_none() {
            return;
        }
        let Some(mut picking) = self.close_picker() else { return };
        match usable.filter(|_| connect) {
            Some(i) if i < picking.rows.len() => {
                let chosen = picking.rows.swap_remove(i);
                self.services.runtime.spawn_blocking(move || picking.caller.chosen(&chosen));
            }
            _ => picking.caller.chosen(&[]),
        }
    }

    pub(super) fn hid_copy(&self, text: &str) {
        clipboard::copy_text(text);
        self.toast("Command copied. Run it in a terminal; the list updates by itself.");
    }

    /// The tab of the asking page went to the back: the question goes with it.
    pub(super) fn check_picker(&self) {
        let hidden = self.picker.borrow().as_ref().is_some_and(|p| !self.is_shown(p.caller.view.id));
        if hidden && let Some(picking) = self.close_picker() {
            picking.caller.chosen(&[]);
        }
    }

    /// The asking document is gone; there is nobody to answer.
    pub fn hid_context_gone(&self, view: ViewId, context: Option<i64>) {
        let gone = self.picker.borrow().as_ref().is_some_and(|p| {
            let (v, c) = p.caller.context();
            v == view && context.is_none_or(|x| x == c)
        });
        if gone {
            self.close_picker();
        }
    }

    // ---------------- The site panel ----------------

    /// Devices the open site may use.
    pub(super) fn hid_grant_rows(&self, url: &str) -> Vec<MenuRow> {
        let Some(origin) = crate::system::tab_icons::origin_of(url) else { return Vec::new() };
        let icon = self.icons_global().get_usb();
        db().hid_grants(&origin)
            .unwrap_or_default()
            .into_iter()
            .map(|g| MenuRow {
                id: format!("{}:{}", g.vendor_id, g.product_id).into(),
                text: format!("{} ({:04X}:{:04X})", g.name, g.vendor_id, g.product_id).into(),
                icon: icon.clone(),
                trailing: "Forget".into(),
                enabled: true,
                ..Default::default()
            })
            .collect()
    }

    pub(super) fn hid_forget(&self, id: &str) {
        let url = self.strip.borrow().active_tab().map(|t| t.url.clone()).unwrap_or_default();
        let ids = id.split_once(':').and_then(|(v, p)| Some((v.parse().ok()?, p.parse().ok()?)));
        let (Some(origin), Some((vendor, product))) = (crate::system::tab_icons::origin_of(&url), ids) else { return };
        if let Err(err) = services::db().revoke_hid(&origin, vendor, product) {
            return self.error(&format!("The permission was not removed: {err:#}"));
        }
        if let Some(view) = self.active_view() {
            bridge::revoke(view.id);
        }
        self.refresh_site_panel();
    }
}
