//! Saved logins.
//!
//! Passwords are sealed with AES-256-GCM under a random key per profile; site
//! and user name are authenticated with it, so a row cannot be moved to
//! another site. The key lives in the desktop keyring (Secret Service:
//! KWallet, GNOME Keyring, KeePassXC). Without one it is kept in a file only
//! the user can read. With a master password the key is stored wrapped, and
//! the vault stays locked until the password is entered.
//!
//! The keyring is first touched when a login is saved or needed, so a profile
//! that never uses this feature never sees a keyring prompt.

use std::collections::HashMap;
use std::io::{Read, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use aes_gcm::aead::{Aead, Payload};
use aes_gcm::{Aes256Gcm, KeyInit, Nonce};
use anyhow::{Context, Result, anyhow, bail};
use argon2::{Algorithm, Argon2, Params, Version};
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use serde::{Deserialize, Serialize};

use crate::storage::db::Database;

type Key = [u8; 32];
const WRAPPED: &str = "vault.wrapped";

pub fn random<const N: usize>() -> Result<[u8; N]> {
    let mut bytes = [0u8; N];
    std::fs::File::open("/dev/urandom").and_then(|mut f| f.read_exact(&mut bytes)).context("cannot read /dev/urandom")?;
    Ok(bytes)
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Login {
    pub origin: String,
    pub username: String,
    pub password: String,
}

/// A saved login without its password.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Account {
    pub id: i64,
    pub origin: String,
    pub username: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Store {
    Keyring,
    File,
}

pub struct Vault {
    profile: String,
    key_file: PathBuf,
    store: Store,
    key: Mutex<Option<Key>>,
}

#[derive(Debug, PartialEq, Eq)]
pub struct Locked;

impl std::fmt::Display for Locked {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("The password vault is locked.")
    }
}
impl std::error::Error for Locked {}

/// `scheme://host[:port]` of an http(s) address.
pub fn origin_of(url: &str) -> Option<String> {
    let url = url::Url::parse(url).ok()?;
    matches!(url.scheme(), "http" | "https").then(|| url.origin().ascii_serialization())
}

fn seal(key: &Key, plain: &[u8], context: &str) -> Result<Vec<u8>> {
    let nonce = random::<12>()?;
    let sealed = Aes256Gcm::new(key.into())
        .encrypt(Nonce::from_slice(&nonce), Payload { msg: plain, aad: context.as_bytes() })
        .map_err(|_| anyhow!("encryption failed"))?;
    Ok([nonce.as_slice(), &sealed].concat())
}

fn unseal(key: &Key, sealed: &[u8], context: &str) -> Result<Vec<u8>> {
    let (nonce, body) = sealed.split_at_checked(12).context("a saved password is damaged")?;
    Aes256Gcm::new(key.into())
        .decrypt(Nonce::from_slice(nonce), Payload { msg: body, aad: context.as_bytes() })
        .map_err(|_| anyhow!("a saved password cannot be decrypted"))
}

fn stretch(password: &str, salt: &[u8]) -> Result<Key> {
    let params = Params::new(64 * 1024, 3, 1, Some(32)).map_err(|e| anyhow!("{e}"))?;
    let mut key = [0u8; 32];
    Argon2::new(Algorithm::Argon2id, Version::V0x13, params)
        .hash_password_into(password.as_bytes(), salt, &mut key)
        .map_err(|e| anyhow!("{e}"))?;
    Ok(key)
}

fn context(origin: &str, username: &str) -> String {
    format!("{origin}\n{username}")
}

impl Vault {
    pub fn new(profile: &str, dir: &Path, _db: &Database) -> Self {
        let store = if cfg!(test) { Store::File } else { Store::Keyring };
        Self { profile: profile.into(), key_file: dir.join("vault.key"), store, key: Mutex::default() }
    }

    #[cfg(test)]
    pub fn in_file(dir: &Path, db: &Database) -> Self {
        Self::new("test", dir, db)
    }

    pub fn has_master_password(&self, db: &Database) -> bool {
        db.setting(WRAPPED).ok().flatten().is_some()
    }

    pub fn is_locked(&self, db: &Database) -> bool {
        self.has_master_password(db) && self.key.lock().is_ok_and(|k| k.is_none())
    }

    /// The vault key, created on first use. May wait for a keyring prompt.
    fn key(&self, db: &Database) -> Result<Key> {
        let mut slot = self.key.lock().map_err(|_| anyhow!("vault lock"))?;
        if let Some(key) = *slot {
            return Ok(key);
        }
        if self.has_master_password(db) {
            return Err(Locked.into());
        }
        let key = match self.load_key()? {
            Some(key) => key,
            None => {
                if !db.credentials(None)?.is_empty() {
                    bail!("The key of your saved passwords is missing from the keyring.");
                }
                let key = random::<32>()?;
                self.store_key(&key)?;
                key
            }
        };
        *slot = Some(key);
        Ok(key)
    }

    fn load_key(&self) -> Result<Option<Key>> {
        if let Ok(text) = std::fs::read(&self.key_file) {
            return Ok(Some(text.try_into().map_err(|_| anyhow!("{} is damaged", self.key_file.display()))?));
        }
        if self.store == Store::Keyring {
            match keyring::get(&self.profile) {
                Ok(found) => return found.map(|k| k.try_into().map_err(|_| anyhow!("the keyring entry is damaged"))).transpose(),
                Err(err) => eprintln!("prism: no usable keyring ({err:#}); the vault key is kept in a private file"),
            }
        }
        Ok(None)
    }

    fn store_key(&self, key: &Key) -> Result<()> {
        if self.store == Store::Keyring && keyring::set(&self.profile, key).is_ok() {
            return Ok(());
        }
        let _ = std::fs::remove_file(&self.key_file);
        std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&self.key_file)
            .and_then(|mut f| f.write_all(key))
            .with_context(|| format!("cannot write {}", self.key_file.display()))
    }

    /// Protect the vault with a password, or (with `None`) go back to the keyring.
    pub fn set_master_password(&self, db: &Database, password: Option<&str>) -> Result<()> {
        let key = self.key(db)?;
        match password {
            Some(password) => {
                if password.chars().count() < 8 {
                    bail!("Use a master password with at least 8 characters.");
                }
                let salt = random::<16>()?;
                let wrapped = seal(&stretch(password, &salt)?, &key, "prism-vault")?;
                db.set_setting(WRAPPED, &STANDARD.encode([salt.as_slice(), &wrapped].concat()))?;
                let _ = std::fs::remove_file(&self.key_file);
                if self.store == Store::Keyring {
                    let _ = keyring::delete(&self.profile);
                }
            }
            None => {
                self.store_key(&key)?;
                db.remove_setting(WRAPPED)?;
            }
        }
        Ok(())
    }

    pub fn unlock(&self, db: &Database, password: &str) -> Result<()> {
        let stored = db.setting(WRAPPED)?.context("no master password is set")?;
        let bytes = STANDARD.decode(stored).context("the vault header is damaged")?;
        let (salt, wrapped) = bytes.split_at_checked(16).context("the vault header is damaged")?;
        let key = unseal(&stretch(password, salt)?, wrapped, "prism-vault").map_err(|_| anyhow!("Wrong master password."))?;
        *self.key.lock().map_err(|_| anyhow!("vault lock"))? = Some(key.try_into().map_err(|_| anyhow!("the vault header is damaged"))?);
        Ok(())
    }

    /// Forget the key until the master password is entered again.
    pub fn lock(&self, db: &Database) {
        if self.has_master_password(db)
            && let Ok(mut key) = self.key.lock()
        {
            *key = None;
        }
    }

    pub fn save(&self, db: &Database, origin: &str, username: &str, password: &str) -> Result<()> {
        let sealed = seal(&self.key(db)?, password.as_bytes(), &context(origin, username))?;
        db.put_credential(origin, username, &sealed)
    }

    pub fn accounts(&self, db: &Database, origin: Option<&str>) -> Result<Vec<Account>> {
        Ok(db.credentials(origin)?.into_iter().map(|c| Account { id: c.id, origin: c.origin, username: c.username }).collect())
    }

    /// The password of one login, for filling it into `origin` (checked) or showing it.
    pub fn reveal(&self, db: &Database, id: i64, origin: Option<&str>) -> Result<Login> {
        let record = db.credentials(None)?.into_iter().find(|c| c.id == id).context("The login no longer exists.")?;
        if origin.is_some_and(|o| o != record.origin) {
            bail!("This login belongs to another site.");
        }
        let password = unseal(&self.key(db)?, &record.secret, &context(&record.origin, &record.username))?;
        db.touch_credential(id)?;
        Ok(Login { origin: record.origin, username: record.username, password: String::from_utf8(password)? })
    }

    /// Whether this exact login is already stored.
    pub fn knows(&self, db: &Database, login: &Login) -> Result<bool> {
        let key = self.key(db)?;
        Ok(db.credentials(Some(&login.origin))?.iter().any(|c| {
            c.username == login.username
                && unseal(&key, &c.secret, &context(&c.origin, &c.username)).is_ok_and(|p| p == login.password.as_bytes())
        }))
    }

    pub fn export(&self, db: &Database) -> Result<Vec<Login>> {
        let records = db.credentials(None)?;
        if records.is_empty() {
            return Ok(Vec::new());
        }
        let key = self.key(db)?;
        records
            .into_iter()
            .map(|c| {
                let password = unseal(&key, &c.secret, &context(&c.origin, &c.username))?;
                Ok(Login { origin: c.origin, username: c.username, password: String::from_utf8(password)? })
            })
            .collect()
    }

    /// Add logins that are not stored yet; existing ones are left alone.
    pub fn import(&self, db: &Database, logins: &[Login]) -> Result<usize> {
        if logins.is_empty() {
            return Ok(0);
        }
        let key = self.key(db)?;
        let known: std::collections::HashSet<(String, String)> =
            db.credentials(None)?.into_iter().map(|c| (c.origin, c.username)).collect();
        db.transaction(|db| {
            let mut added = 0;
            for login in logins.iter().filter(|l| !known.contains(&(l.origin.clone(), l.username.clone()))) {
                db.put_credential(&login.origin, &login.username, &seal(&key, login.password.as_bytes(), &context(&login.origin, &login.username))?)?;
                added += 1;
            }
            Ok(added)
        })
    }
}

/// Secret Service access; every call runs on its own thread so it can be used
/// from any context, and gives up when the keyring does not answer.
pub mod keyring {
    use super::*;
    use secret_service::EncryptionType;
    use secret_service::blocking::{Collection, SecretService};
    use std::time::Duration;

    /// Why the keyring could not be used; the text is meant for the user.
    #[derive(Debug, Clone, PartialEq, Eq)]
    pub enum Error {
        /// No Secret Service answers on the session bus (or there is no bus).
        NoBus(String),
        /// The keyring is locked and was not unlocked, or access was denied.
        Locked(String),
        /// Nothing is stored with the given attributes.
        NoItem,
        /// The keyring did not answer in time.
        Timeout,
        /// Anything else the service reported.
        Other(String),
    }

    impl std::fmt::Display for Error {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            match self {
                Error::NoBus(why) => write!(f, "no keyring service is reachable ({why})"),
                Error::Locked(why) => write!(f, "the keyring is locked or access was denied ({why})"),
                Error::NoItem => f.write_str("no matching item was found in the keyring"),
                Error::Timeout => f.write_str("the keyring did not answer in time"),
                Error::Other(why) => write!(f, "the keyring failed ({why})"),
            }
        }
    }

    impl std::error::Error for Error {}

    type Result<T> = std::result::Result<T, Error>;

    fn classify(err: secret_service::Error) -> Error {
        use secret_service::Error as E;
        let why = err.to_string();
        match err {
            E::Locked | E::Prompt | E::PromptDisconnected => Error::Locked(why),
            E::Unavailable => Error::NoBus(why),
            E::NoResult => Error::NoItem,
            _ => Error::Other(why),
        }
    }

    fn attributes(profile: &str) -> HashMap<String, String> {
        HashMap::from([("application".into(), "prism-browser".into()), ("profile".into(), profile.into())])
    }

    fn run<T: Send + 'static>(f: impl FnOnce(&Collection) -> Result<T> + Send + 'static) -> Result<T> {
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::Builder::new()
            .name("prism-keyring".into())
            .spawn(move || {
                let result = (|| {
                    let service = SecretService::connect(EncryptionType::Dh).map_err(|e| match classify(e) {
                        Error::Other(why) => Error::NoBus(why),
                        other => other,
                    })?;
                    let collection = service.get_default_collection().map_err(|e| match classify(e) {
                        Error::NoItem => Error::Other("there is no default keyring collection".into()),
                        other => other,
                    })?;
                    if collection.is_locked().map_err(classify)? {
                        // Whatever stops the unlock (dismissed prompt, denied, bus error) leaves it locked.
                        collection.unlock().map_err(|e| Error::Locked(e.to_string()))?;
                    }
                    f(&collection)
                })();
                let _ = tx.send(result);
            })
            .map_err(|e| Error::Other(format!("cannot start the keyring thread: {e}")))?;
        // Long enough to type a keyring password.
        rx.recv_timeout(Duration::from_secs(120)).map_err(|_| Error::Timeout)?
    }

    fn borrowed(map: &HashMap<String, String>) -> HashMap<&str, &str> {
        map.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect()
    }

    /// The secret of this profile's vault key, if there is one.
    pub fn get(profile: &str) -> Result<Option<Vec<u8>>> {
        match find(attributes(profile)) {
            Ok(secrets) => Ok(secrets.into_iter().next()),
            Err(Error::NoItem) => Ok(None),
            Err(err) => Err(err),
        }
    }

    /// The secrets of every item stored with these attributes (also used by
    /// the importer, where several browsers can share one `application`).
    /// [`Error::NoItem`] when there are none; items that cannot be read are
    /// skipped unless that leaves nothing.
    pub fn find(attributes: HashMap<String, String>) -> Result<Vec<Vec<u8>>> {
        run(move |c| {
            let (mut secrets, mut failure) = (Vec::new(), None);
            for item in c.search_items(borrowed(&attributes)).map_err(classify)? {
                match item.get_secret() {
                    Ok(secret) => secrets.push(secret),
                    Err(err) => failure = Some(classify(err)),
                }
            }
            match (secrets.is_empty(), failure) {
                (false, _) => Ok(secrets),
                (true, Some(err)) => Err(err),
                (true, None) => Err(Error::NoItem),
            }
        })
    }

    pub fn set(profile: &str, key: &[u8]) -> Result<()> {
        let (attributes, key) = (attributes(profile), key.to_vec());
        run(move |c| {
            c.create_item("Prism password vault", borrowed(&attributes), &key, true, "application/octet-stream").map_err(classify)?;
            Ok(())
        })
    }

    pub fn delete(profile: &str) -> Result<()> {
        let attributes = attributes(profile);
        run(move |c| {
            for item in c.search_items(borrowed(&attributes)).map_err(classify)? {
                item.delete().map_err(classify)?;
            }
            Ok(())
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture() -> (tempfile::TempDir, Database, Vault) {
        let dir = tempfile::tempdir().unwrap();
        let db = Database::open_in_memory().unwrap();
        let vault = Vault::in_file(dir.path(), &db);
        (dir, db, vault)
    }

    #[test]
    fn passwords_are_sealed_and_bound_to_their_site() {
        let (dir, db, vault) = fixture();
        vault.save(&db, "https://a.test", "me", "hunter2").unwrap();
        let record = &db.credentials(None).unwrap()[0];
        assert!(!record.secret.windows(7).any(|w| w == b"hunter2"));
        assert_eq!(vault.reveal(&db, record.id, Some("https://a.test")).unwrap().password, "hunter2");
        assert!(vault.reveal(&db, record.id, Some("https://evil.test")).is_err());
        // A row copied to another site does not decrypt.
        db.put_credential("https://evil.test", "me", &record.secret).unwrap();
        assert!(vault.export(&db).is_err());
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(std::fs::metadata(dir.path().join("vault.key")).unwrap().permissions().mode() & 0o777, 0o600);
    }

    #[test]
    fn the_key_survives_a_restart_and_its_loss_is_not_hidden() {
        let (dir, db, vault) = fixture();
        vault.save(&db, "https://a.test", "me", "pw").unwrap();
        assert_eq!(Vault::in_file(dir.path(), &db).export(&db).unwrap()[0].password, "pw");
        std::fs::remove_file(dir.path().join("vault.key")).unwrap();
        assert!(Vault::in_file(dir.path(), &db).save(&db, "https://b.test", "me", "x").is_err());
    }

    #[test]
    fn master_password_locks_and_unlocks() {
        let (dir, db, vault) = fixture();
        vault.save(&db, "https://a.test", "me", "pw").unwrap();
        assert!(vault.set_master_password(&db, Some("short")).is_err());
        vault.set_master_password(&db, Some("a long phrase")).unwrap();
        assert!(!dir.path().join("vault.key").exists());
        let again = Vault::in_file(dir.path(), &db);
        assert!(again.is_locked(&db));
        assert!(again.export(&db).unwrap_err().is::<Locked>());
        assert!(again.unlock(&db, "wrong phrase").is_err());
        again.unlock(&db, "a long phrase").unwrap();
        assert_eq!(again.export(&db).unwrap()[0].password, "pw");
        again.lock(&db);
        assert!(again.is_locked(&db));
        again.unlock(&db, "a long phrase").unwrap();
        again.set_master_password(&db, None).unwrap();
        assert!(!Vault::in_file(dir.path(), &db).is_locked(&db));
    }

    #[test]
    fn imports_do_not_overwrite() {
        let (_dir, db, vault) = fixture();
        vault.save(&db, "https://a.test", "me", "mine").unwrap();
        let login = |o: &str, p: &str| Login { origin: o.into(), username: "me".into(), password: p.into() };
        assert_eq!(vault.import(&db, &[login("https://a.test", "theirs"), login("https://b.test", "new")]).unwrap(), 1);
        assert!(vault.knows(&db, &login("https://a.test", "mine")).unwrap());
        assert!(vault.knows(&db, &login("https://b.test", "new")).unwrap());
        assert!(!vault.knows(&db, &login("https://b.test", "old")).unwrap());
    }

    #[test]
    fn origins() {
        assert_eq!(origin_of("https://a.test:8443/x?y").as_deref(), Some("https://a.test:8443"));
        assert_eq!(origin_of("file:///x"), None);
    }
}
