//! Asking the system who is at the keyboard: Polkit's `CheckAuthorization`.
//!
//! The question itself is shown by the desktop's authentication agent, so Prism
//! never sees the user's password. The action has to be known to Polkit: the
//! packages install `packaging/io.github.egehansimarikk.prism.policy` into
//! `/usr/share/polkit-1/actions`. Without it (a per-user install of the portable
//! tarball), and without an agent, the answer is that the system cannot ask,
//! and `vault::auth` falls back to the master password.

use std::collections::HashMap;
use std::time::Duration;

use zbus::Connection;
use zbus::zvariant::Value;

use crate::vault::auth::SystemCheck;

pub const ACTION: &str = "io.github.egehansimarikk.prism.unlock-passwords";

const SERVICE: &str = "org.freedesktop.PolicyKit1";
const PATH: &str = "/org/freedesktop/PolicyKit1/Authority";
const INTERFACE: &str = "org.freedesktop.PolicyKit1.Authority";
const ALLOW_USER_INTERACTION: u32 = 1;
const CANCELLATION: &str = "prism-passwords";
/// A question nobody answers must not keep the next one from being asked.
const PATIENCE: Duration = Duration::from_secs(5 * 60);

/// Ask the user to authenticate. `overtaken` calls the question off.
pub async fn check(overtaken: impl Future<Output = ()>) -> SystemCheck {
    match Connection::system().await {
        Ok(bus) => check_on(&bus, SERVICE, overtaken).await,
        Err(err) => SystemCheck::Unavailable(format!("no system bus: {err}")),
    }
}

async fn check_on(bus: &Connection, service: &str, overtaken: impl Future<Output = ()>) -> SystemCheck {
    // Named by its bus connection, a subject cannot be mistaken for another process.
    let name = bus.unique_name().map(|n| n.to_string()).unwrap_or_default();
    let subject = ("system-bus-name", HashMap::from([("name", Value::from(name))]));
    // Only root may pass details, such as another message; the text is in the policy file.
    let details: HashMap<&str, &str> = HashMap::new();
    let question = (subject, ACTION, details, ALLOW_USER_INTERACTION, CANCELLATION);
    let answer = tokio::select! {
        answer = bus.call_method(Some(service), PATH, Some(INTERFACE), "CheckAuthorization", &question) => answer,
        () = overtaken => return call_off(bus, service).await,
        () = tokio::time::sleep(PATIENCE) => return call_off(bus, service).await,
    };
    match answer.and_then(|message| message.body().deserialize::<((bool, bool, HashMap<String, String>),)>()) {
        Ok(((authorized, challenge, details),)) => verdict(authorized, challenge, &details),
        Err(zbus::Error::MethodError(name, ..)) if name.as_str() == "org.freedesktop.PolicyKit1.Error.Cancelled" => SystemCheck::Cancelled,
        Err(err) => SystemCheck::Unavailable(err.to_string()),
    }
}

/// Take the question off the screen.
async fn call_off(bus: &Connection, service: &str) -> SystemCheck {
    let _ = bus.call_method(Some(service), PATH, Some(INTERFACE), "CancelCheckAuthorization", &CANCELLATION).await;
    SystemCheck::Cancelled
}

/// What Polkit's `(is_authorized, is_challenge, details)` means.
fn verdict(authorized: bool, challenge: bool, details: &HashMap<String, String>) -> SystemCheck {
    if authorized {
        SystemCheck::Granted
    } else if details.contains_key("polkit.dismissed") {
        SystemCheck::Cancelled
    } else if challenge {
        SystemCheck::AgentMissing
    } else {
        SystemCheck::Denied
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};
    use zbus::zvariant::OwnedValue;

    type Answer = (bool, bool, HashMap<String, String>);

    /// Stands in for polkitd: `None` never answers, like a question left open.
    struct Authority {
        answer: zbus::fdo::Result<Option<Answer>>,
        cancelled: Arc<Mutex<Vec<String>>>,
        asked: Arc<tokio::sync::Notify>,
    }

    #[zbus::interface(name = "org.freedesktop.PolicyKit1.Authority")]
    impl Authority {
        async fn check_authorization(
            &self, subject: (String, HashMap<String, OwnedValue>), action: String, details: HashMap<String, String>, flags: u32, id: String,
        ) -> zbus::fdo::Result<(Answer,)> {
            assert_eq!((subject.0.as_str(), action.as_str(), flags), ("system-bus-name", ACTION, 1));
            // polkitd refuses details from anyone but root.
            assert!(subject.1.contains_key("name") && details.is_empty() && !id.is_empty());
            self.asked.notify_one();
            match self.answer.clone()? {
                Some(answer) => Ok((answer,)),
                None => std::future::pending().await,
            }
        }

        async fn cancel_check_authorization(&self, id: String) {
            self.cancelled.lock().unwrap().push(id);
        }
    }

    struct Fixture {
        bus: Connection,
        server: Connection,
        cancelled: Arc<Mutex<Vec<String>>>,
        asked: Arc<tokio::sync::Notify>,
    }

    /// On the session bus, without a well-known name: the user's own Polkit is never asked.
    /// `None` without a bus, as in the MPRIS tests.
    async fn polkit(answer: zbus::fdo::Result<Option<Answer>>) -> Option<Fixture> {
        let bus = crate::media::test_session_bus().await?;
        let (cancelled, asked) = <(Arc<Mutex<Vec<String>>>, Arc<tokio::sync::Notify>)>::default();
        let authority = Authority { answer, cancelled: cancelled.clone(), asked: asked.clone() };
        let server = zbus::connection::Builder::session().unwrap().serve_at(PATH, authority).unwrap().build().await.unwrap();
        Some(Fixture { bus, server, cancelled, asked })
    }

    impl Fixture {
        async fn check(&self, overtaken: impl Future<Output = ()>) -> SystemCheck {
            check_on(&self.bus, self.server.unique_name().unwrap(), overtaken).await
        }
    }

    fn dismissed() -> HashMap<String, String> {
        HashMap::from([("polkit.dismissed".into(), "true".into())])
    }

    #[tokio::test]
    async fn the_answers_are_told_apart() {
        for (answer, meaning) in [
            ((true, false, HashMap::new()), SystemCheck::Granted),
            ((false, false, dismissed()), SystemCheck::Cancelled),
            ((false, false, HashMap::new()), SystemCheck::Denied),
            // "Would have to ask" although asking was allowed: nobody can show the question.
            ((false, true, HashMap::new()), SystemCheck::AgentMissing),
        ] {
            let Some(polkit) = polkit(Ok(Some(answer))).await else { return };
            assert_eq!(polkit.check(std::future::pending()).await, meaning);
        }
    }

    #[tokio::test]
    async fn a_polkit_that_fails_is_not_a_refusal() {
        let unknown = zbus::fdo::Error::Failed(format!("Action {ACTION} is not registered"));
        let Some(polkit) = polkit(Err(unknown)).await else { return };
        assert!(matches!(polkit.check(std::future::pending()).await, SystemCheck::Unavailable(why) if why.contains("not registered")));
    }

    #[tokio::test]
    async fn locking_takes_the_question_off_the_screen() {
        let Some(fixture) = polkit(Ok(None)).await else { return };
        let asked = fixture.asked.clone();
        let check = fixture.check(async move { asked.notified().await });
        assert_eq!(tokio::time::timeout(Duration::from_secs(5), check).await, Ok(SystemCheck::Cancelled));
        assert_eq!(*fixture.cancelled.lock().unwrap(), [CANCELLATION]);
    }
}
