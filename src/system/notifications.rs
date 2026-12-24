//! Clicks on desktop notifications, seen on the session bus.
//!
//! Chromium shows web notifications itself and tells the page about a click, but when the page then
//! asks for its window, CEF drops the request. Prism carries it out, if a notification was clicked
//! just now: otherwise any page could push itself to the front. The server announces every click to
//! everyone, together with the token that lets the clicked application take the focus on Wayland.
//! Whose notification it was is not said, which is why the page has to ask as well.

use std::sync::Mutex;
use std::time::{Duration, Instant};

const INTERFACE: &str = "org.freedesktop.Notifications";
/// How long after a click the page may ask for its window.
const FRESH: Duration = Duration::from_secs(2);
/// How far the page's request can be ahead of the click here: they come by different ways.
const LATE: Duration = Duration::from_millis(300);

struct Click {
    at: Instant,
    token: Option<String>,
}

static CLICK: Mutex<Option<Click>> = Mutex::new(None);

/// Put the signals of one server together.
#[derive(Default)]
struct Signals {
    /// The token comes first, for the same notification.
    token: Option<(u32, String)>,
}

impl Signals {
    /// The token of a click on a notification itself, not on one of its buttons.
    fn received(&mut self, member: &str, id: u32, text: String) -> Option<Option<String>> {
        match member {
            "ActivationToken" => self.token = Some((id, text)),
            "ActionInvoked" if text == "default" => return Some(self.token.take().filter(|(of, _)| *of == id).map(|(_, token)| token)),
            _ => {}
        }
        None
    }
}

/// Follow the clicks for as long as there is a session bus.
pub async fn watch() -> zbus::Result<()> {
    use futures_util::StreamExt;
    let bus = zbus::Connection::session().await?;
    let rule = zbus::MatchRule::builder().msg_type(zbus::message::Type::Signal).sender(INTERFACE)?.interface(INTERFACE)?.build();
    let mut messages = zbus::MessageStream::for_match_rule(rule, &bus, Some(16)).await?;
    let mut signals = Signals::default();
    while let Some(Ok(message)) = messages.next().await {
        let header = message.header();
        let Some(member) = header.member() else { continue };
        // `NotificationClosed` has other arguments.
        let Ok((id, text)) = message.body().deserialize::<(u32, String)>() else { continue };
        if let Some(token) = signals.received(member.as_str(), id, text) {
            *CLICK.lock().unwrap_or_else(|e| e.into_inner()) = Some(Click { at: Instant::now(), token });
        }
    }
    Ok(())
}

fn take_fresh(click: &mut Option<Click>) -> Option<Option<String>> {
    click.take().filter(|c| c.at.elapsed() < FRESH).map(|c| c.token)
}

/// Use up the click that just happened, if one did: its activation token, where the server gives one.
pub async fn take_click() -> Option<Option<String>> {
    let take = || take_fresh(&mut CLICK.lock().unwrap_or_else(|e| e.into_inner()));
    if let Some(click) = take() {
        return Some(click);
    }
    tokio::time::sleep(LATE).await;
    take()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_click_carries_the_token_of_its_own_notification() {
        let mut signals = Signals::default();
        assert_eq!(signals.received("ActivationToken", 1, "kwin-1".into()), None);
        assert_eq!(signals.received("ActionInvoked", 1, "default".into()), Some(Some("kwin-1".into())));
        assert_eq!(signals.received("ActionInvoked", 1, "default".into()), Some(None));
        signals.received("ActivationToken", 2, "kwin-2".into());
        assert_eq!(signals.received("ActionInvoked", 3, "default".into()), Some(None));
        assert_eq!(signals.received("ActionInvoked", 4, "settings".into()), None);
    }

    #[test]
    fn a_click_counts_once_and_not_for_long() {
        let mut click = Some(Click { at: Instant::now(), token: Some("t".into()) });
        assert_eq!(take_fresh(&mut click), Some(Some("t".into())));
        assert_eq!(take_fresh(&mut click), None);
        let mut old = Instant::now().checked_sub(FRESH).map(|at| Click { at, token: None });
        assert_eq!(take_fresh(&mut old), None);
    }
}
