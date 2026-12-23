//! Keyrings other than the one that answers as `org.freedesktop.secrets`.
//!
//! Only one program can own that name, and which one does can change: GNOME
//! Keyring installed next to KWallet takes it at the next login, and what was
//! saved in KWallet is then no longer found there. Both also answer under a
//! name of their own, with the same interface. The `secret_service` crate has
//! the shared name built in, so this speaks to them directly.
//!
//! Only running keyrings are asked. Starting one could make it take the shared
//! name from the one in use.

use std::collections::HashMap;

use futures_util::StreamExt;
use zbus::Connection;
use zbus::zvariant::{OwnedObjectPath, OwnedValue, Value};
use zeroize::Zeroizing;

use super::keyring::{Error, attributes, on_thread};

type Result<T> = std::result::Result<T, Error>;

/// The shared name is here too, for items outside its default collection.
pub const KNOWN: [&str; 3] = ["org.freedesktop.secrets", "org.kde.secretservicecompat", "org.gnome.keyring"];

const PATH: &str = "/org/freedesktop/secrets";
const SERVICE: &str = "org.freedesktop.Secret.Service";
const ITEM: &str = "org.freedesktop.Secret.Item";
const PROMPT: &str = "org.freedesktop.Secret.Prompt";

/// The vault keys `provider` holds for this profile; none if it is not running.
pub fn find(provider: &str, profile: &str) -> Result<Vec<Zeroizing<Vec<u8>>>> {
    let (provider, attributes) = (provider.to_string(), attributes(profile));
    on_bus(async move |bus| Ok(copies(&bus, &provider, &attributes).await?.into_iter().map(|(_, secret)| secret).collect()))
}

/// Remove the copies of `key` from `provider`. Another key stored for the same
/// profile stays: it may be the only one that opens some older login.
pub fn delete(provider: &str, profile: &str, key: &[u8]) -> Result<()> {
    let (provider, attributes, key) = (provider.to_string(), attributes(profile), Zeroizing::new(key.to_vec()));
    on_bus(async move |bus| {
        for (item, _) in copies(&bus, &provider, &attributes).await?.into_iter().filter(|(_, secret)| *secret == key) {
            let prompt: OwnedObjectPath = call(&bus, &provider, item.as_str(), ITEM, "Delete", &()).await?;
            answer(&bus, &provider, &prompt).await?;
        }
        Ok(())
    })
}

fn on_bus<T: Send + 'static>(f: impl AsyncFnOnce(Connection) -> Result<T> + Send + 'static) -> Result<T> {
    on_thread(move || {
        let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().map_err(|e| Error::Other(e.to_string()))?;
        runtime.block_on(async { f(Connection::session().await.map_err(|e| Error::NoBus(e.to_string()))?).await })
    })
}

async fn call<R>(bus: &Connection, provider: &str, path: &str, interface: &str, method: &str, body: &(impl serde::Serialize + zbus::zvariant::DynamicType)) -> Result<R>
where
    R: serde::de::DeserializeOwned + zbus::zvariant::Type,
{
    let reply = bus.call_method(Some(provider), path, Some(interface), method, body).await;
    reply.and_then(|message| message.body().deserialize()).map_err(|e| Error::Other(e.to_string()))
}

async fn copies(bus: &Connection, provider: &str, attributes: &HashMap<String, String>) -> Result<Vec<(OwnedObjectPath, Zeroizing<Vec<u8>>)>> {
    let running: bool = call(bus, "org.freedesktop.DBus", "/org/freedesktop/DBus", "org.freedesktop.DBus", "NameHasOwner", &provider).await?;
    if !running {
        return Ok(Vec::new());
    }
    let (mut items, locked): (Vec<OwnedObjectPath>, Vec<OwnedObjectPath>) = call(bus, provider, PATH, SERVICE, "SearchItems", &(attributes,)).await?;
    if !locked.is_empty() {
        let (_, prompt): (Vec<OwnedObjectPath>, OwnedObjectPath) = call(bus, provider, PATH, SERVICE, "Unlock", &(&locked,)).await?;
        match answer(bus, provider, &prompt).await {
            Ok(()) => items.extend(locked),
            Err(err) if items.is_empty() => return Err(err),
            Err(_) => {}
        }
    }
    if items.is_empty() {
        return Ok(Vec::new());
    }
    // Unencrypted on the user's own bus, where any program that could listen could also ask.
    let (_, session): (OwnedValue, OwnedObjectPath) = call(bus, provider, PATH, SERVICE, "OpenSession", &("plain", Value::from(""))).await?;
    let mut found = Vec::new();
    for item in items {
        type Secret = (OwnedObjectPath, Vec<u8>, Vec<u8>, String);
        let ((_, _, secret, _),): (Secret,) = call(bus, provider, item.as_str(), ITEM, "GetSecret", &(&session,)).await?;
        found.push((item, Zeroizing::new(secret)));
    }
    Ok(found)
}

/// Let the keyring ask the user, if it wants to (`/` = no question).
async fn answer(bus: &Connection, provider: &str, prompt: &OwnedObjectPath) -> Result<()> {
    if prompt.as_str() == "/" {
        return Ok(());
    }
    let failed = |e: zbus::Error| Error::Locked(e.to_string());
    let proxy = zbus::Proxy::new(bus, provider, prompt.as_str(), PROMPT).await.map_err(failed)?;
    let mut completed = proxy.receive_signal("Completed").await.map_err(failed)?;
    proxy.call_method("Prompt", &("",)).await.map_err(failed)?;
    let message = completed.next().await.ok_or_else(|| Error::Locked("the keyring went away".into()))?;
    let (dismissed, _): (bool, OwnedValue) = message.body().deserialize().map_err(failed)?;
    if dismissed { Err(Error::Locked("the question was dismissed".into())) } else { Ok(()) }
}

/// A keyring for tests, on the session bus under a name of its own.
#[cfg(test)]
pub mod fake {
    use super::*;
    use std::sync::{Arc, Mutex};

    /// The stored secrets; a deleted one is `None`.
    pub type Items = Arc<Mutex<Vec<Option<Vec<u8>>>>>;

    #[derive(Clone, Copy, PartialEq)]
    pub enum Lock {
        Open,
        Unlocks,
        Dismissed,
    }

    struct Service(Items, Lock);
    struct Item(Items, usize);
    struct Prompt(bool);

    fn path(text: &str) -> OwnedObjectPath {
        OwnedObjectPath::try_from(text).unwrap()
    }

    #[zbus::interface(name = "org.freedesktop.Secret.Service")]
    impl Service {
        fn open_session(&self, algorithm: String, _input: OwnedValue) -> (OwnedValue, OwnedObjectPath) {
            assert_eq!(algorithm, "plain");
            (Value::from("").try_into().unwrap(), path("/session"))
        }

        fn search_items(&self, attributes: HashMap<String, String>) -> (Vec<OwnedObjectPath>, Vec<OwnedObjectPath>) {
            assert_eq!(attributes, super::attributes("test"));
            let items = self.0.lock().unwrap().iter().enumerate().filter(|(_, i)| i.is_some()).map(|(n, _)| path(&format!("/item/{n}"))).collect();
            if self.1 == Lock::Open { (items, Vec::new()) } else { (Vec::new(), items) }
        }

        fn unlock(&self, _items: Vec<OwnedObjectPath>) -> (Vec<OwnedObjectPath>, OwnedObjectPath) {
            (Vec::new(), path("/prompt"))
        }
    }

    #[zbus::interface(name = "org.freedesktop.Secret.Item")]
    impl Item {
        fn get_secret(&self, session: OwnedObjectPath) -> ((OwnedObjectPath, Vec<u8>, Vec<u8>, String),) {
            ((session, Vec::new(), self.0.lock().unwrap()[self.1].clone().unwrap(), "application/octet-stream".into()),)
        }

        fn delete(&self) -> OwnedObjectPath {
            self.0.lock().unwrap()[self.1] = None;
            path("/")
        }
    }

    #[zbus::interface(name = "org.freedesktop.Secret.Prompt")]
    impl Prompt {
        async fn prompt(&self, _window: String, #[zbus(signal_emitter)] emitter: zbus::object_server::SignalEmitter<'_>) {
            Self::completed(&emitter, self.0, Value::from("")).await.unwrap();
        }

        #[zbus(signal)]
        async fn completed(emitter: &zbus::object_server::SignalEmitter<'_>, dismissed: bool, result: Value<'_>) -> zbus::Result<()>;
    }

    /// `None` without a bus, as in the MPRIS tests. It runs while the connection is held.
    pub async fn serve(name: &str, lock: Lock, secrets: Vec<Vec<u8>>) -> Option<(Connection, Items)> {
        let _bus = crate::media::test_session_bus().await?;
        let items: Items = Arc::new(Mutex::new(secrets.into_iter().map(Some).collect()));
        let count = items.lock().unwrap().len();
        let mut server = zbus::connection::Builder::session().unwrap();
        for n in 0..count {
            server = server.serve_at(format!("/item/{n}"), Item(items.clone(), n)).unwrap();
        }
        let server = server.serve_at("/prompt", Prompt(lock == Lock::Dismissed)).unwrap();
        let server = server.serve_at(PATH, Service(items.clone(), lock)).unwrap().name(name.to_string()).unwrap();
        Some((server.build().await.unwrap(), items))
    }
}
