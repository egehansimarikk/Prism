//! `prism://passwords`: the saved logins, and the question in front of them.

use std::cell::RefCell;
use std::collections::HashSet;
use std::time::Instant;

use anyhow::{Context, Result, anyhow, bail};
use cef::{ImplBrowser, ImplFrame};
use serde_json::{Value, json};

use super::api::{id, text, wait, web_address};
use super::{on_every_window, on_ui_thread};
use crate::cef_engine::ViewId;
use crate::services::{self, db};
use crate::system::{clipboard, polkit};
use crate::vault::auth::{Reauth, Refused, Status, SystemCheck, decide};
use crate::vault::origin_of;

/// Answer `prism://<page>/api/passwords…`. Every answer says how the lock stands now.
pub fn handle(call: &str, body: &Value) -> Result<Value> {
    let mut value = act(call, body)?;
    value["gate"] = gate();
    Ok(value)
}

fn gate() -> Value {
    let services = services::get();
    let (unlocked, left) = match services.gate.status(Instant::now()) {
        Status::Locked => (false, None),
        Status::For(left) => (true, Some(left.as_millis() as u64)),
        Status::UntilTabCloses => (true, None),
    };
    json!({ "unlocked": unlocked, "left": left, "every_time": services.config().passwords.reauth_timeout == Reauth::EveryTime })
}

fn act(call: &str, body: &Value) -> Result<Value> {
    let services = services::get();
    let vault = &services.vault;
    match call {
        // ---------------- Free to use ----------------
        "passwords" => {
            let db = db();
            return Ok(json!({ "locked": vault.is_locked(&db), "master": vault.has_master_password(&db), "accounts": vault.accounts(&db, None)? }));
        }
        // In the tab that already shows it, if there is one.
        "passwords/manage" => on_ui_thread(|app| app.open_page("passwords")),
        "passwords/settings" => on_ui_thread(|app| app.open_page("settings/#passwords")),
        "passwords/copy-username" => {
            let id = id(body)?;
            let account = vault.accounts(&db(), None)?.into_iter().find(|a| a.id == id).context("The login no longer exists.")?;
            clipboard::copy_text(&account.username);
        }
        "passwords/add" => {
            let (origin, password) = (site(body)?, text(body, "password"));
            if password.is_empty() {
                bail!("Enter a password.");
            }
            open_vault(body)?;
            let id = vault.add(&db(), &origin, text(body, "username"), password)?;
            return Ok(json!({ "id": id }));
        }
        "passwords/lock" => {
            // The user asked: also forget the key, if a master password can bring it back.
            vault.lock(&db());
            lock();
        }

        // ---------------- Only for the user ----------------
        "passwords/reveal" => {
            require(body)?;
            return Ok(json!({ "password": vault.reveal(&db(), id(body)?, None)?.password }));
        }
        "passwords/copy" => {
            require(body)?;
            let login = vault.reveal(&db(), id(body)?, None)?;
            clipboard::copy_secret(&login.password);
            return Ok(json!({ "seconds": clipboard::SECRET_TIME.as_secs() }));
        }
        "passwords/edit" => {
            require(body)?;
            let id = id(body)?;
            let login = vault.reveal(&db(), id, None)?;
            if services.config().passwords.reauth_timeout == Reauth::EveryTime {
                services.gate.start_edit(id, Instant::now());
            }
            return Ok(json!({ "password": login.password }));
        }
        "passwords/save" => {
            let (id, origin, password) = (id(body)?, site(body)?, body["password"].as_str());
            if password == Some("") {
                bail!("Enter a password.");
            }
            if !services.gate.is_editing(id, Instant::now()) {
                require(body)?;
            }
            vault.update(&db(), id, &origin, text(body, "username"), password)?;
            services.gate.end_edit();
        }
        "passwords/delete" => {
            require(body)?;
            db().delete_credential(id(body)?)?;
        }
        "passwords/master" => {
            let password = text(body, "password");
            let first = !vault.has_master_password(&db());
            match require_once(body) {
                // Where nothing can ask who this is, the first master password is what makes it possible.
                Err(err) if first && err.downcast_ref() == Some(&Refused::NeedsSetup) => {}
                other => other?,
            }
            vault.set_master_password(&db(), (!password.is_empty()).then_some(password))?;
            changed();
        }
        _ => return Err(anyhow!("unknown call {call:?}")),
    }
    Ok(json!({}))
}

fn site(body: &Value) -> Result<String> {
    origin_of(&web_address(text(body, "site"))?).context("Enter a web address, like https://example.com.")
}

/// Let the user through to a protected action, asking who it is unless that was
/// answered recently. The order of the questions is explained in `vault::auth`.
fn require(body: &Value) -> Result<()> {
    ask(body, services::get().config().passwords.reauth_timeout)
}

/// The same for actions outside `prism://passwords`: an answer given there counts,
/// but one given here leaves nothing open.
pub fn require_once(body: &Value) -> Result<()> {
    ask(body, Reauth::EveryTime)
}

fn ask(body: &Value, timeout: Reauth) -> Result<()> {
    let services = services::get();
    let (vault_locked, has_master) = {
        let db = db();
        (services.vault.is_locked(&db), services.vault.has_master_password(&db))
    };
    if !vault_locked && services.gate.allows(Instant::now()) {
        return Ok(());
    }
    let attempt = services.gate.begin()?;
    if !text(body, "master").is_empty() {
        unlock_vault(text(body, "master"))?;
    } else if vault_locked {
        return Err(Refused::NeedsMaster.into());
    } else {
        let check = wait(polkit::check(attempt.overtaken()));
        if let SystemCheck::Unavailable(why) = &check {
            eprintln!("prism: the system cannot ask for the user's password ({why})");
        }
        decide(&check, has_master)?;
    }
    Ok(attempt.succeed(timeout, Instant::now())?)
}

/// Adding a login needs the vault's key, but no proof of who is asking.
fn open_vault(body: &Value) -> Result<()> {
    let services = services::get();
    let locked = services.vault.is_locked(&db());
    match text(body, "master") {
        _ if !locked => Ok(()),
        "" => Err(Refused::NeedsMaster.into()),
        master => unlock_vault(master),
    }
}

/// The only way to the vault's key with a master password.
pub(super) fn unlock_vault(master: &str) -> Result<()> {
    let services = services::get();
    services.gate.try_master(Instant::now, || services.vault.unlock(&db(), master))
}

/// The milliseconds until the question for the master password is worth answering.
pub(super) fn master_wait(refused: Refused) -> Option<u64> {
    match refused {
        Refused::NeedsMaster | Refused::LockedOut(_) => services::get().gate.master_wait(Instant::now()).map(|left| left.as_millis() as u64),
        _ => None,
    }
}

/// Lock the passwords: the user is gone, or wants it.
pub fn lock() {
    services::get().gate.lock();
    changed();
}

/// Open pages ask again how things stand, and hide what they show if it is locked.
pub fn changed() {
    on_every_window(|app| {
        for view in app.views().iter().filter(|v| is_page(&v.current_url())) {
            view.with_host(|browser, _| {
                if let Some(frame) = browser.main_frame() {
                    frame.execute_java_script(Some(&"dispatchEvent(new Event('prism-passwords'))".into()), None, 0);
                }
            });
        }
    });
}

fn is_page(url: &str) -> bool {
    url.strip_prefix("prism://passwords").is_some_and(|rest| rest.is_empty() || rest.starts_with(['/', '?', '#']))
}

thread_local! {
    /// The pages showing `prism://passwords`, in any window. UI thread only.
    static PAGES: RefCell<HashSet<ViewId>> = RefCell::default();
}

/// `view` shows `url` now.
pub(super) fn page_shown(view: ViewId, url: &str) {
    if is_page(url) {
        PAGES.with_borrow_mut(|pages| pages.insert(view));
    } else {
        page_gone(view);
    }
}

/// `view` was closed, put to sleep or shows something else. After the last one the passwords are locked.
pub(super) fn page_gone(view: ViewId) {
    if PAGES.with_borrow_mut(|pages| pages.remove(&view) && pages.is_empty()) {
        services::get().gate.lock();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_passwords_page_keeps_them_unlocked() {
        for url in ["prism://passwords", "prism://passwords/", "prism://passwords/#7", "prism://passwords?x"] {
            assert!(is_page(url), "{url}");
        }
        for url in ["prism://passwordsx/", "prism://settings/#passwords", "https://a.test/prism://passwords", ""] {
            assert!(!is_page(url), "{url}");
        }
    }
}
