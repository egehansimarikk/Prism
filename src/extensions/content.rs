//! The Rust side of `content.js`. [`received`] runs on CEF's UI thread, so
//! anything slow moves to the runtime.

use std::sync::OnceLock;

use serde::Deserialize;
use serde_json::{Value, json};

use crate::cef_engine::View;
use crate::cef_engine::cdp::{self, Origin};
use crate::media::State;
use crate::services::{self, db, host_of};
use crate::vault::{Login, origin_of};

/// Page and content script talk over DOM events; their name is different in every session.
fn event_name() -> &'static str {
    static NAME: OnceLock<String> = OnceLock::new();
    NAME.get_or_init(|| {
        let bytes = crate::vault::random::<8>().unwrap_or_default();
        format!("m{}", bytes.iter().map(|b| format!("{b:02x}")).collect::<String>())
    })
}

pub fn media_hook() -> &'static str {
    static SCRIPT: OnceLock<String> = OnceLock::new();
    SCRIPT.get_or_init(|| include_str!("media_hook.js").replace("__MEDIA_EVENT__", event_name()))
}

pub fn script() -> &'static str {
    static SCRIPT: OnceLock<String> = OnceLock::new();
    SCRIPT.get_or_init(|| include_str!("content.js").replace("__MEDIA_EVENT__", event_name()))
}

#[derive(Deserialize)]
#[serde(tag = "t", rename_all = "kebab-case")]
enum Message {
    Hello,
    Names { classes: Vec<String>, ids: Vec<String>, exceptions: Vec<String> },
    Rejected,
    LoginForm,
    LoginFocus { rect: [f32; 4] },
    LoginBlur,
    LoginUser { username: String },
    LoginSubmit { username: String, password: String },
    Media { state: State },
    Store,
    StoreInstall { id: String },
    StoreRemove { id: String },
}

pub fn received(view: &View, origin: Origin, body: Value) {
    let top = body["top"].as_bool() == Some(true) && origin.session.is_none();
    let page = view.current_url();
    let url = if top { page.clone() } else { body["url"].as_str().unwrap_or_default().to_string() };
    let Ok(message) = serde_json::from_value::<Message>(body) else { return };
    let services = services::get();
    let view = view.clone();
    match message {
        Message::Hello => {
            services.runtime.spawn_blocking(move || {
                let config = services.config();
                // The address bar may not have caught up with a navigation that just started.
                let page = if top { &url } else { &page };
                let answer = json!({
                    "t": "hello",
                    "cosmetic": services.adblock.cosmetic(&url, page),
                    "reject": config.privacy.reject_cookie_banners && services.sites.shield_on(page),
                    "autofill": config.passwords.autofill || config.passwords.offer_to_save,
                });
                cdp::reply(&view, &origin, &answer);
            });
        }
        Message::Names { classes, ids, exceptions } => {
            services.runtime.spawn_blocking(move || {
                let selectors = services.adblock.generic(&classes, &ids, &exceptions);
                if !selectors.is_empty() {
                    cdp::reply(&view, &origin, &json!({ "t": "hide", "selectors": selectors }));
                }
            });
        }
        Message::Rejected => crate::app::on_ui_thread(move |app| app.cookies_rejected(view.id)),
        Message::LoginForm | Message::LoginFocus { .. } => {
            let rect = match message {
                Message::LoginFocus { rect } if top => Some(rect),
                _ => None,
            };
            let focused = matches!(message, Message::LoginFocus { .. });
            services.runtime.spawn_blocking(move || {
                let Some(site) = origin_of(&url).filter(|_| services.config().passwords.autofill) else { return };
                let accounts = services.vault.accounts(&db(), Some(&site)).unwrap_or_default();
                if !accounts.is_empty() {
                    crate::app::on_ui_thread(move |app| app.logins_available(view.id, origin, site, accounts, rect, focused));
                }
            });
        }
        Message::LoginBlur => crate::app::on_ui_thread(move |app| app.login_field_left(view.id)),
        Message::LoginUser { username } => {
            crate::app::on_ui_thread(move |app| app.login_user_seen(view.id, username));
        }
        Message::LoginSubmit { username, password } => {
            let Some(site) = origin_of(&url).filter(|_| services.config().passwords.offer_to_save) else { return };
            if services.sites.get(&host_of(&url), crate::sites::NO_PASSWORDS).is_some() {
                return;
            }
            let login = Login { origin: site, username, password };
            crate::app::on_ui_thread(move |app| app.login_submitted(view.id, login));
        }
        Message::Media { state } => services.media.update(&view, origin, state),
        Message::Store | Message::StoreInstall { .. } | Message::StoreRemove { .. } => {
            if !top || host_of(&page) != "chromewebstore.google.com" {
                return;
            }
            let manager = &services.extensions;
            services.runtime.spawn(async move {
                let result = match &message {
                    Message::StoreInstall { id } => manager.install(id).await,
                    Message::StoreRemove { id } => manager.remove(id).await,
                    _ => Ok(()),
                };
                if let Err(err) = result {
                    crate::app::notify_error(format!("The extension could not be changed: {err:#}"));
                }
                let ids: Vec<String> = manager.entries().into_iter().map(|e| e.record.id).collect();
                cdp::reply(&view, &origin, &json!({ "t": "installed", "ids": ids }));
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scripts_share_one_unguessable_event_name() {
        assert!(script().contains(event_name()) && media_hook().contains(event_name()));
        assert!(!script().contains("__MEDIA_EVENT__") && !media_hook().contains("__MEDIA_EVENT__"));
        assert!(event_name().len() > 12);
    }

    #[test]
    fn messages_are_understood() {
        let parse = |text: &str| serde_json::from_str::<Message>(text);
        assert!(matches!(parse(r#"{"t":"hello","top":true,"url":"x"}"#), Ok(Message::Hello)));
        assert!(matches!(parse(r#"{"t":"login-submit","username":"a","password":"b"}"#), Ok(Message::LoginSubmit { .. })));
        assert!(matches!(parse(r#"{"t":"login-focus","rect":[1,2.5,3,4]}"#), Ok(Message::LoginFocus { .. })));
        assert!(parse(r#"{"t":"format-disk"}"#).is_err());
    }
}
