//! `prism-bridge://bridge/…`: what `shim.js` inside an extension asks for.
//!
//! `origin` is the requesting origin as Chromium reports it to CEF, so a caller
//! cannot choose it; only installed and enabled extensions are answered.

use serde_json::{Value, json};

use crate::cef_engine::ViewId;
use crate::cef_engine::pages::Response;
use crate::services;

pub fn answer(origin: &str, call: &str, body: &[u8]) -> Response {
    let Some(id) = origin.strip_prefix("chrome-extension://") else { return Response::error(403, "not allowed") };
    let body = serde_json::from_slice(body).unwrap_or(Value::Null);
    let mut response = Response::json(&match handle(id, call, &body) {
        Ok(result) => json!({ "result": result }),
        Err(err) => json!({ "error": err }),
    });
    response.allow_origin = Some(origin.to_string());
    response
}

fn handle(id: &str, call: &str, body: &Value) -> Result<Value, String> {
    let manager = &services::get().extensions;
    let entry = manager.get(id).filter(|e| e.record.enabled).ok_or("unknown extension")?;
    let tab = |value: &Value| -> Result<ViewId, String> {
        let number = value.as_i64().ok_or("no tab given")?;
        manager.view_of(number).ok_or_else(|| format!("No tab with id: {number}."))
    };
    match call {
        "tabs" => Ok(manager.tabs_for(&entry).into()),
        "create" => {
            let url = match body["url"].as_str() {
                Some(url) => address(id, url)?,
                None => "prism://newtab/".into(),
            };
            let active = body["active"].as_bool().unwrap_or(true);
            let shown = url.clone();
            crate::app::on_ui_thread(move |app| app.open_tab(&url, active));
            Ok(json!({ "id": -1, "index": 0, "windowId": 1, "active": active, "pendingUrl": shown, "mutedInfo": { "muted": false } }))
        }
        "update" => {
            let view = tab(&body["id"])?;
            let change = &body["change"];
            let url = change["url"].as_str().map(|u| address(id, u)).transpose()?;
            let (active, muted, pinned) = (change["active"].as_bool(), change["muted"].as_bool(), change["pinned"].as_bool());
            crate::app::on_ui_thread(move |app| app.change_tab(view, url, active, muted, pinned));
            let number = &body["id"];
            Ok(manager.tabs_for(&entry).into_iter().find(|t| t["id"] == *number).unwrap_or(Value::Null))
        }
        "remove" => {
            let views = body["ids"].as_array().into_iter().flatten().map(&tab).collect::<Result<Vec<_>, _>>()?;
            crate::app::on_ui_thread(move |app| views.into_iter().for_each(|v| app.close_view(v)));
            Ok(Value::Null)
        }
        "reload" => {
            let view = tab(&body["id"])?;
            crate::app::on_ui_thread(move |app| app.reload_view(view));
            Ok(Value::Null)
        }
        "duplicate" => {
            let view = tab(&body["id"])?;
            crate::app::on_ui_thread(move |app| app.duplicate_view(view));
            Ok(Value::Null)
        }
        "options" => {
            let url = entry.info.options.as_ref().map(|p| entry.url(p)).ok_or("there is no options page")?;
            crate::app::on_ui_thread(move |app| app.open_tab(&url, true));
            Ok(Value::Null)
        }
        "popup" => {
            let id = id.to_string();
            crate::app::on_ui_thread(move |app| app.extension_button(&id));
            Ok(Value::Null)
        }
        "listen" => {
            manager.listen(id, body["event"].as_str().unwrap_or_default());
            Ok(Value::Null)
        }
        "action" => {
            manager.set_action(id, body["name"].as_str().unwrap_or_default(), &body["details"]);
            Ok(Value::Null)
        }
        _ => Err("unknown call".into()),
    }
}

/// Extensions may open web pages and their own pages, nothing else.
fn address(id: &str, url: &str) -> Result<String, String> {
    let own = format!("chrome-extension://{id}/");
    if url.starts_with("http://") || url.starts_with("https://") || url.starts_with(&own) || url == "about:blank" {
        Ok(url.to_string())
    } else if url.contains(':') {
        Err(format!("Prism does not open {url} for extensions."))
    } else {
        Ok(format!("{own}{}", url.trim_start_matches('/')))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extensions_cannot_open_internal_or_foreign_pages() {
        assert_eq!(address("x", "options.html").as_deref(), Ok("chrome-extension://x/options.html"));
        assert_eq!(address("x", "/a/b.html").as_deref(), Ok("chrome-extension://x/a/b.html"));
        assert!(address("x", "https://a.test/").is_ok());
        for url in ["prism://settings/", "file:///etc/passwd", "javascript:alert(1)", "chrome-extension://y/z.html"] {
            assert!(address("x", url).is_err(), "{url}");
        }
    }

    #[test]
    fn only_extensions_are_answered() {
        assert_eq!(answer("https://a.test", "tabs", b"").status, 403);
        assert_eq!(answer("", "tabs", b"").status, 403);
    }
}
