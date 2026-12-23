//! Filling saved passwords and offering to save new ones.

use std::time::{Duration, Instant};

use serde_json::json;

use super::prompts::Spec;
use super::{App, later, model, on_ui_thread};
use crate::cef_engine::cdp::{self, Origin};
use crate::cef_engine::{View, ViewId};
use crate::services::{self, db};
use crate::ui::{AccountRow, Popover};
use crate::vault::auth::Refused;
use crate::vault::{Account, Locked, Login};

/// Saved accounts that fit the sign-in form of a page.
pub struct Offer {
    origin: Origin,
    site: String,
    accounts: Vec<Account>,
}

/// The login behind the open "Save password?" question.
pub struct ToSave {
    login: Login,
}

impl App {
    pub fn logins_available(&self, view: ViewId, origin: Origin, site: String, accounts: Vec<Account>, rect: Option<[f32; 4]>, focused: bool) {
        self.logins.borrow_mut().insert(view, Offer { origin, site, accounts });
        self.sync_page();
        let in_front = self.active_view().is_some_and(|v| v.id == view) && self.ui.get_page_focused();
        if let Some([x, y, _, height]) = rect.filter(|_| focused && in_front)
            && [Popover::None, Popover::Logins].contains(&self.shell().get_popover())
        {
            let zoom = self.shell().get_zoom() as f32 / 100.0;
            let (left, top) = self.page_origin();
            self.shell().set_anchor_x(left + x * zoom);
            self.shell().set_anchor_y(top + (y + height) * zoom + 4.0);
            self.list_logins(view);
        }
    }

    fn list_logins(&self, view: ViewId) {
        let rows: Vec<AccountRow> = match self.logins.borrow().get(&view) {
            Some(offer) => offer
                .accounts
                .iter()
                .map(|a| AccountRow { id: a.id as i32, username: a.username.as_str().into(), site: services::host_of(&a.origin).into() })
                .collect(),
            None => return,
        };
        self.shell().set_accounts(model(rows));
        self.open_popover(Popover::Logins);
    }

    /// The key button in the address bar.
    pub(super) fn show_logins(&self) {
        let Some(view) = self.active_view() else { return };
        if self.shell().get_popover() == Popover::Logins {
            return self.close_popover();
        }
        self.anchor_at_pointer();
        self.shell().set_anchor_y(self.ui.get_bar_bottom());
        self.list_logins(view.id);
    }

    pub fn login_field_left(&self, _view: ViewId) {
        // Not at once: a click on the list also takes the focus from the field.
        later(Duration::from_millis(250), |app| {
            if app.shell().get_popover() == Popover::Logins {
                app.shell().set_popover(Popover::None);
            }
        });
    }

    pub(super) fn fill_login(&self, id: i64) {
        self.shell().set_popover(Popover::None);
        let Some(view) = self.active_view() else { return };
        let Some((origin, site)) = self.logins.borrow().get(&view.id).map(|o| (o.origin.clone(), o.site.clone())) else { return };
        self.services.runtime.spawn_blocking(move || {
            let login = services::get().vault.reveal(&db(), id, Some(&site));
            match login {
                Ok(login) => {
                    cdp::reply(&view, &origin, &json!({ "t": "fill", "username": login.username, "password": login.password }));
                }
                Err(err) if err.is::<Locked>() => on_ui_thread(move |app| app.ask_master_password(move |app| app.fill_login(id))),
                Err(err) => super::notify_error(format!("The password could not be filled in: {err:#}")),
            }
        });
        self.ui.invoke_focus_page();
    }

    fn ask_master_password(&self, then: impl FnOnce(&App) + Send + 'static) {
        let spec = Spec {
            title: "Unlock your passwords".into(),
            // Still open, so that a login on its way to be saved is not lost.
            message: self.services.gate.master_wait(Instant::now()).map(|left| Refused::LockedOut(left).to_string()).unwrap_or_default(),
            secret: Some("Master password".into()),
            accept: "Unlock".into(),
            reject: "Cancel".into(),
            ..Default::default()
        };
        self.prompt(None, spec, move |app, answer| {
            let Some(answer) = answer else { return };
            app.services.runtime.spawn_blocking(move || match super::passwords::unlock_vault(&answer.secret) {
                Ok(()) => on_ui_thread(then),
                Err(err) => super::notify_error(format!("{err:#}")),
            });
        });
    }

    // ---------------- Saving ----------------

    pub fn login_user_seen(&self, view: ViewId, username: String) {
        if let Some(tab) = self.strip.borrow_mut().by_view(view) {
            tab.login_user = username;
        }
    }

    /// A password form was sent. Wait until the sign-in has worked out: a form
    /// that is still there means the password was wrong.
    pub fn login_submitted(&self, view: ViewId, mut login: Login) {
        if login.password.is_empty() {
            return;
        }
        if login.username.is_empty() {
            login.username = self.strip.borrow_mut().by_view(view).map(|t| std::mem::take(&mut t.login_user)).unwrap_or_default();
        }
        if let Some(view) = self.views().into_iter().find(|v| v.id == view) {
            wait_for_success(view, login, 0);
        }
    }

    fn offer_to_save(&self, login: Login) {
        self.services.runtime.spawn_blocking(move || {
            let vault = &services::get().vault;
            let existing = vault.accounts(&db(), Some(&login.origin)).unwrap_or_default();
            match vault.knows(&db(), &login) {
                Ok(true) => return,
                Ok(false) => {}
                // Locked: saving will ask for the master password.
                Err(err) if err.is::<Locked>() => {}
                Err(err) => return eprintln!("prism: the password vault cannot be used: {err:#}"),
            }
            let update = existing.iter().any(|a| a.username == login.username);
            on_ui_thread(move |app| {
                let shell = app.shell();
                shell.set_offer_site(services::host_of(&login.origin).into());
                shell.set_offer_user(login.username.as_str().into());
                shell.set_offer_update(update);
                shell.set_offer_save(true);
                *app.to_save.borrow_mut() = Some(ToSave { login });
            });
        });
    }

    pub(super) fn save_login(&self) {
        self.shell().set_offer_save(false);
        let Some(ToSave { login }) = self.to_save.borrow_mut().take() else { return };
        self.store_login(login);
    }

    fn store_login(&self, login: Login) {
        self.services.runtime.spawn_blocking(move || {
            let saved = services::get().vault.save(&db(), &login.origin, &login.username, &login.password);
            match saved {
                Ok(()) => {
                    super::passwords::changed();
                    on_ui_thread(|app| app.toast("The password was saved."));
                }
                Err(err) if err.is::<Locked>() => {
                    on_ui_thread(move |app| app.ask_master_password(move |app| app.store_login(login)));
                }
                Err(err) => super::notify_error(format!("The password was not saved: {err:#}")),
            }
        });
    }

    pub(super) fn dismiss_login(&self, never: bool) {
        self.shell().set_offer_save(false);
        if let Some(ToSave { login }) = self.to_save.borrow_mut().take()
            && never
        {
            self.services.sites.set(&services::host_of(&login.origin), crate::sites::NO_PASSWORDS, Some("on"));
        }
    }
}

fn wait_for_success(view: View, login: Login, attempt: usize) {
    const DELAYS: [u64; 3] = [1500, 1500, 3000];
    let Some(delay) = DELAYS.get(attempt) else { return };
    later(Duration::from_millis(*delay), move |_| {
        let page = view.clone();
        view.eval_isolated("!!(globalThis.__prism && globalThis.__prism.hasLogin())".into(), move |still_there| {
            on_ui_thread(move |app| match still_there {
                Some(serde_json::Value::Bool(false)) => app.offer_to_save(login),
                // Still there, or the next page is loading.
                _ => wait_for_success(page, login, attempt + 1),
            });
        });
    });
}
