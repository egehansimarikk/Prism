//! Saved logins.
//!
//! Passwords are sealed with AES-256-GCM under a random key per profile; site
//! and user name are authenticated with it, so a row cannot be moved to
//! another site. The key lives in the desktop keyring (Secret Service:
//! KWallet, GNOME Keyring, KeePassXC). Without one it is kept in a file only
//! the user can read. With a master password the key is stored wrapped, and
//! the vault stays locked until the password is entered.
//!
//! Which keyring answers can change from one login to the next when several are
//! installed. So a key only counts if it opens the saved logins, and if the
//! usual keyring has none that does, the others are asked (`providers`).
//!
//! The keyring is first touched when a login is saved or needed, so a profile
//! that never uses this feature never sees a keyring prompt.
//!
//! Keys and unsealed passwords are wiped from memory as soon as they are no longer
//! needed; the tests search the whole process for them (`memory`).

pub mod auth;
#[cfg(test)]
pub mod memory;
mod providers;

use std::collections::HashMap;
use std::io::{Read, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use aes_gcm::aead::{Aead, Payload};
use aes_gcm::{Aes256Gcm, KeyInit, Nonce};
use anyhow::{Context, Result, anyhow, bail};
use argon2::{Algorithm, Argon2, Block, Params, Version};
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use serde::{Deserialize, Serialize};
use zeroize::{Zeroize, Zeroizing};

use crate::storage::browser_db::CredentialRecord;
use crate::storage::db::Database;

/// A key that is wiped when it is dropped. On the heap, so that moving it leaves no copy behind.
#[derive(Clone)]
struct Key(Box<[u8; 32]>);

impl Key {
    fn empty() -> Self {
        Self(Box::new([0; 32]))
    }

    fn random() -> Result<Self> {
        let mut key = Self::empty();
        fill_random(&mut *key.0)?;
        Ok(key)
    }

    fn from_slice(bytes: &[u8]) -> Option<Self> {
        let mut key = Self::empty();
        (bytes.len() == key.0.len()).then(|| key.0.copy_from_slice(bytes))?;
        Some(key)
    }

    fn cipher(&self) -> Aes256Gcm {
        Aes256Gcm::new((&*self.0).into())
    }
}

impl Drop for Key {
    fn drop(&mut self) {
        self.0.zeroize();
    }
}

const WRAPPED: &str = "vault.wrapped";

pub fn random<const N: usize>() -> Result<[u8; N]> {
    let mut bytes = [0u8; N];
    fill_random(&mut bytes)?;
    Ok(bytes)
}

fn fill_random(bytes: &mut [u8]) -> Result<()> {
    std::fs::File::open("/dev/urandom").and_then(|mut f| f.read_exact(bytes)).context("cannot read /dev/urandom")
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Login {
    pub origin: String,
    pub username: String,
    pub password: String,
}

impl Drop for Login {
    fn drop(&mut self) {
        self.password.zeroize();
    }
}

/// A saved login without its password.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Account {
    pub id: i64,
    pub origin: String,
    pub username: String,
    pub created_at: i64,
    /// 0 = never.
    pub used_at: i64,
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
    /// Bus names of the keyrings to ask when the usual one lacks the key.
    providers: Vec<String>,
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

/// Run `work` and wipe the stack it used. The ciphers move their state around, and
/// what they leave on the way holds the key, or the password it is made from.
fn leaving_no_trace<T>(work: impl FnOnce() -> T) -> T {
    #[inline(never)]
    fn run<T>(work: impl FnOnce() -> T) -> T {
        work()
    }
    #[inline(never)]
    fn wipe_stack() {
        // Several times what they need (about 8 KiB).
        std::hint::black_box(&mut [0u64; 8 * 1024]).zeroize();
    }
    let result = run(work);
    wipe_stack();
    result
}

fn seal(key: &Key, plain: &[u8], context: &str) -> Result<Vec<u8>> {
    let nonce = random::<12>()?;
    let sealed = leaving_no_trace(|| key.cipher().encrypt(Nonce::from_slice(&nonce), Payload { msg: plain, aad: context.as_bytes() }))
        .map_err(|_| anyhow!("encryption failed"))?;
    Ok([nonce.as_slice(), &sealed].concat())
}

fn unseal(key: &Key, sealed: &[u8], context: &str) -> Result<Zeroizing<Vec<u8>>> {
    let (nonce, body) = sealed.split_at_checked(12).context("a saved password is damaged")?;
    leaving_no_trace(|| key.cipher().decrypt(Nonce::from_slice(nonce), Payload { msg: body, aad: context.as_bytes() }))
        .map(Zeroizing::new)
        .map_err(|_| anyhow!("a saved password cannot be decrypted"))
}

fn stretch(password: &str, salt: &[u8]) -> Result<Key> {
    let params = Params::new(64 * 1024, 3, 1, Some(32)).map_err(|e| anyhow!("{e}"))?;
    // Its own memory is not wiped by the crate, whatever features it has.
    let mut blocks = Zeroizing::new(vec![Block::default(); params.block_count()]);
    let mut key = Key::empty();
    let argon = Argon2::new(Algorithm::Argon2id, Version::V0x13, params);
    leaving_no_trace(|| argon.hash_password_into_with_memory(password.as_bytes(), salt, &mut *key.0, &mut *blocks))
        .map_err(|e| anyhow!("{e}"))?;
    Ok(key)
}

fn password_text(mut plain: Zeroizing<Vec<u8>>) -> Result<String> {
    Ok(String::from_utf8(std::mem::take(&mut *plain))?)
}

fn context(origin: &str, username: &str) -> String {
    format!("{origin}\n{username}")
}

impl Vault {
    pub fn new(profile: &str, dir: &Path, _db: &Database) -> Self {
        let store = if cfg!(test) { Store::File } else { Store::Keyring };
        let providers = if cfg!(test) { Vec::new() } else { providers::KNOWN.map(String::from).to_vec() };
        Self { profile: profile.into(), key_file: dir.join("vault.key"), store, providers, key: Mutex::default() }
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
        if let Some(key) = &*slot {
            return Ok(key.clone());
        }
        if self.has_master_password(db) {
            return Err(Locked.into());
        }
        let records = db.credentials(None)?;
        let key = match self.load_key(&records)? {
            Some(key) => key,
            None => {
                if !records.is_empty() {
                    bail!("No running keyring has the key of your saved passwords. If it is in another one, such as KWallet or GNOME Keyring, start that one and try again. The passwords themselves are still saved.");
                }
                let key = Key::random()?;
                self.store_key(&key)?;
                key
            }
        };
        *slot = Some(key.clone());
        Ok(key)
    }

    /// The key that opens `records` (any key, if there are none yet).
    fn load_key(&self, records: &[CredentialRecord]) -> Result<Option<Key>> {
        let fits = |key: &Key| records.is_empty() || records.iter().any(|c| unseal(key, &c.secret, &context(&c.origin, &c.username)).is_ok());
        let pick = |found: Vec<Zeroizing<Vec<u8>>>| found.iter().filter_map(|k| Key::from_slice(k)).find(fits);

        if let Ok(bytes) = std::fs::read(&self.key_file).map(Zeroizing::new) {
            let key = Key::from_slice(&bytes).with_context(|| format!("{} is damaged", self.key_file.display()))?;
            if fits(&key) {
                return Ok(Some(key));
            }
        }
        let mut failure = None;
        if self.store == Store::Keyring {
            match keyring::find(keyring::attributes(&self.profile)) {
                Ok(found) => {
                    if let Some(key) = pick(found.into_iter().map(Zeroizing::new).collect()) {
                        return Ok(Some(key));
                    }
                }
                Err(keyring::Error::NoItem) => {}
                Err(err) => {
                    eprintln!("prism: the vault key cannot be read from the keyring: {err}");
                    failure = Some(err);
                }
            }
        }
        if records.is_empty() {
            return Ok(None);
        }
        for provider in &self.providers {
            match providers::find(provider, &self.profile) {
                Ok(found) => {
                    if let Some(key) = pick(found) {
                        eprintln!("prism: the vault key was found in the keyring {provider}");
                        return Ok(Some(key));
                    }
                }
                Err(err) => {
                    eprintln!("prism: the vault key cannot be read from {provider}: {err}");
                    failure = Some(err);
                }
            }
        }
        match failure {
            // The key may well be there: that is not the same as missing.
            Some(err @ (keyring::Error::Locked(_) | keyring::Error::Timeout)) => {
                bail!("The key of your saved passwords could not be read: {err}. Unlock the keyring and try again.")
            }
            _ => Ok(None),
        }
    }

    fn store_key(&self, key: &Key) -> Result<()> {
        if self.store == Store::Keyring {
            match keyring::set(&self.profile, &*key.0) {
                Ok(()) => return Ok(()),
                Err(err) => eprintln!("prism: no usable keyring ({err}); the vault key is kept in a private file"),
            }
        }
        let _ = std::fs::remove_file(&self.key_file);
        std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&self.key_file)
            .and_then(|mut f| f.write_all(&*key.0))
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
                let wrapped = seal(&stretch(password, &salt)?, &*key.0, "prism-vault")?;
                db.set_setting(WRAPPED, &STANDARD.encode([salt.as_slice(), &wrapped].concat()))?;
                let _ = std::fs::remove_file(&self.key_file);
                if self.store == Store::Keyring {
                    let _ = keyring::delete(&self.profile);
                }
                // A copy left in any keyring would open the vault without the password.
                for provider in &self.providers {
                    if let Err(err) = providers::delete(provider, &self.profile, &*key.0) {
                        eprintln!("prism: the vault key may still be in {provider}: {err}");
                    }
                }
            }
            None => {
                self.store_key(&key)?;
                db.remove_setting(WRAPPED)?;
            }
        }
        Ok(())
    }

    /// Call it through [`auth::AuthGate::try_master`], which limits the tries.
    pub fn unlock(&self, db: &Database, password: &str) -> Result<()> {
        let stored = db.setting(WRAPPED)?.context("no master password is set")?;
        let bytes = STANDARD.decode(stored).context("the vault header is damaged")?;
        let (salt, wrapped) = bytes.split_at_checked(16).context("the vault header is damaged")?;
        let key = unseal(&stretch(password, salt)?, wrapped, "prism-vault").map_err(|_| auth::Refused::WrongMaster)?;
        *self.key.lock().map_err(|_| anyhow!("vault lock"))? = Some(Key::from_slice(&key).context("the vault header is damaged")?);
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

    /// Save a login that is not there yet, and return its id. Unlike [`Vault::save`]
    /// it never replaces a password, so it needs no proof of who is asking.
    pub fn add(&self, db: &Database, origin: &str, username: &str, password: &str) -> Result<i64> {
        let there = || -> Result<Option<i64>> { Ok(db.credentials(Some(origin))?.into_iter().find(|c| c.username == username).map(|c| c.id)) };
        if there()?.is_some() {
            bail!("There already is a login with this user name for this site. Edit that one instead.");
        }
        self.save(db, origin, username, password)?;
        there()?.context("The login was not saved.")
    }

    /// Change a login in place. Without `password` the old one is kept.
    pub fn update(&self, db: &Database, id: i64, origin: &str, username: &str, password: Option<&str>) -> Result<()> {
        let records = db.credentials(None)?;
        let old = records.iter().find(|c| c.id == id).context("The login no longer exists.")?;
        if records.iter().any(|c| c.id != id && c.origin == origin && c.username == username) {
            bail!("There already is another login with this user name for this site.");
        }
        let key = self.key(db)?;
        // The site and name are sealed in, so the old password is sealed again too.
        let plain = match password {
            Some(password) => Zeroizing::new(password.as_bytes().to_vec()),
            None => unseal(&key, &old.secret, &context(&old.origin, &old.username))?,
        };
        if !db.update_credential(id, origin, username, &seal(&key, &plain, &context(origin, username))?)? {
            bail!("The login no longer exists.");
        }
        Ok(())
    }

    pub fn accounts(&self, db: &Database, origin: Option<&str>) -> Result<Vec<Account>> {
        Ok(db.credentials(origin)?.into_iter().map(|c| Account { id: c.id, origin: c.origin, username: c.username, created_at: c.created_at, used_at: c.used_at }).collect())
    }

    /// The password of one login, for filling it into `origin` (checked) or showing it.
    pub fn reveal(&self, db: &Database, id: i64, origin: Option<&str>) -> Result<Login> {
        let record = db.credentials(None)?.into_iter().find(|c| c.id == id).context("The login no longer exists.")?;
        if origin.is_some_and(|o| o != record.origin) {
            bail!("This login belongs to another site.");
        }
        let password = unseal(&self.key(db)?, &record.secret, &context(&record.origin, &record.username))?;
        db.touch_credential(id)?;
        Ok(Login { origin: record.origin, username: record.username, password: password_text(password)? })
    }

    /// Whether this exact login is already stored.
    pub fn knows(&self, db: &Database, login: &Login) -> Result<bool> {
        let key = self.key(db)?;
        Ok(db.credentials(Some(&login.origin))?.iter().any(|c| {
            c.username == login.username
                && unseal(&key, &c.secret, &context(&c.origin, &c.username)).is_ok_and(|p| *p == login.password.as_bytes())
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
                Ok(Login { origin: c.origin, username: c.username, password: password_text(password)? })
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

    pub(super) fn attributes(profile: &str) -> HashMap<String, String> {
        HashMap::from([("application".into(), "prism-browser".into()), ("profile".into(), profile.into())])
    }

    pub(super) fn on_thread<T: Send + 'static>(f: impl FnOnce() -> Result<T> + Send + 'static) -> Result<T> {
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::Builder::new()
            .name("prism-keyring".into())
            .spawn(move || {
                let _ = tx.send(f());
            })
            .map_err(|e| Error::Other(format!("cannot start the keyring thread: {e}")))?;
        // Long enough to type a keyring password.
        rx.recv_timeout(Duration::from_secs(120)).map_err(|_| Error::Timeout)?
    }

    fn run<T: Send + 'static>(f: impl FnOnce(&Collection) -> Result<T> + Send + 'static) -> Result<T> {
        on_thread(move || {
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
        })
    }

    fn borrowed(map: &HashMap<String, String>) -> HashMap<&str, &str> {
        map.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect()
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
        let (attributes, key) = (attributes(profile), Zeroizing::new(key.to_vec()));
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
    use super::providers::fake::{self, Lock};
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

    /// A saved login whose key is only in the keyring `name`, next to a wrong one.
    async fn stranded(name: &str, lock: Lock) -> Option<(tempfile::TempDir, Database, Vault, zbus::Connection, fake::Items)> {
        let (dir, db, vault) = fixture();
        vault.save(&db, "https://a.test", "me", "pw").unwrap();
        let key = std::fs::read(dir.path().join("vault.key")).unwrap();
        std::fs::remove_file(dir.path().join("vault.key")).unwrap();
        let (server, items) = fake::serve(name, lock, vec![vec![7; 32], key]).await?;
        let mut vault = Vault::in_file(dir.path(), &db);
        vault.providers = vec!["test.prism.NotRunning".into(), name.into()];
        Some((dir, db, vault, server, items))
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_key_in_another_keyring_is_found_and_removed_for_a_master_password() {
        let Some((_dir, db, vault, _server, items)) = stranded("test.prism.Open", Lock::Open).await else { return };
        assert_eq!(vault.export(&db).unwrap()[0].password, "pw");
        vault.set_master_password(&db, Some("a long phrase")).unwrap();
        // Only the vault's own key goes.
        assert_eq!(*items.lock().unwrap(), [Some(vec![7; 32]), None]);
        vault.lock(&db);
        vault.unlock(&db, "a long phrase").unwrap();
        assert_eq!(vault.export(&db).unwrap()[0].password, "pw");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_locked_keyring_is_not_a_missing_key() {
        let Some((_dir, db, vault, _server, _)) = stranded("test.prism.Unlocks", Lock::Unlocks).await else { return };
        assert_eq!(vault.export(&db).unwrap()[0].password, "pw");
        let Some((_dir, db, vault, _server, items)) = stranded("test.prism.Dismissed", Lock::Dismissed).await else { return };
        let err = vault.set_master_password(&db, Some("a long phrase")).unwrap_err().to_string();
        assert!(err.contains("Unlock the keyring"), "{err}");
        assert!(!vault.has_master_password(&db) && items.lock().unwrap().iter().all(Option::is_some));
    }

    #[test]
    fn a_key_that_opens_nothing_is_not_used() {
        let (dir, db, vault) = fixture();
        vault.save(&db, "https://a.test", "me", "pw").unwrap();
        std::fs::write(dir.path().join("vault.key"), [7; 32]).unwrap();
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
        assert_eq!(again.unlock(&db, "wrong phrase").unwrap_err().downcast_ref(), Some(&auth::Refused::WrongMaster));
        again.unlock(&db, "a long phrase").unwrap();
        assert_eq!(again.export(&db).unwrap()[0].password, "pw");
        again.lock(&db);
        assert!(again.is_locked(&db));
        again.unlock(&db, "a long phrase").unwrap();
        again.set_master_password(&db, None).unwrap();
        assert!(!Vault::in_file(dir.path(), &db).is_locked(&db));
    }

    #[test]
    fn a_locked_vault_leaves_no_key_in_memory() {
        let (dir, db, vault) = fixture();
        vault.save(&db, "https://a.test", "me", "the quite long password of the login").unwrap();
        let key = memory::Trace::of(&Zeroizing::new(std::fs::read(dir.path().join("vault.key")).unwrap()));
        let login = memory::Trace::of(&Zeroizing::new("THE QUITE LONG PASSWORD OF THE LOGIN".to_lowercase().into_bytes()));
        let phrase = Zeroizing::new("A LONG PHRASE THAT ONLY THE USER KNOWS".to_lowercase());
        let master = memory::Trace::of(phrase.as_bytes());
        vault.set_master_password(&db, Some(&phrase)).unwrap();
        vault.lock(&db);
        assert!(!key.is_in_memory(), "after setting the master password");

        vault.unlock(&db, &phrase).unwrap();
        assert!(key.is_in_memory(), "the search finds what is there");
        let salt = STANDARD.decode(db.setting(WRAPPED).unwrap().unwrap()).unwrap();
        let derived = memory::Trace::of(&*stretch(&phrase, &salt[..16]).unwrap().0);
        drop(phrase);
        assert!(!master.is_in_memory(), "the master password");
        assert!(!derived.is_in_memory(), "the derived key is only needed for a moment");
        let id = vault.accounts(&db, None).unwrap()[0].id;
        assert_eq!(vault.reveal(&db, id, None).unwrap().password.len(), 36);
        vault.update(&db, id, "https://b.test", "me", None).unwrap();
        vault.lock(&db);
        assert!(!key.is_in_memory(), "after using the vault");
        assert!(!login.is_in_memory(), "a password that was shown and sealed again");
    }

    #[test]
    fn adding_never_replaces_a_password() {
        let (_dir, db, vault) = fixture();
        let id = vault.add(&db, "https://a.test", "me", "first").unwrap();
        assert!(vault.add(&db, "https://a.test", "me", "second").is_err());
        assert_eq!(vault.reveal(&db, id, None).unwrap().password, "first");
        assert_ne!(vault.add(&db, "https://a.test", "you", "other").unwrap(), id);
    }

    #[test]
    fn editing_keeps_the_login_and_what_was_not_changed() {
        let (_dir, db, vault) = fixture();
        let id = vault.add(&db, "https://a.test", "me", "old").unwrap();
        let created = vault.accounts(&db, None).unwrap()[0].created_at;
        assert!(created > 0);
        // Another name and site: the password is sealed again for them.
        vault.update(&db, id, "https://b.test", "you", None).unwrap();
        let login = vault.reveal(&db, id, None).unwrap();
        assert_eq!((login.origin.as_str(), login.username.as_str(), login.password.as_str()), ("https://b.test", "you", "old"));
        vault.update(&db, id, "https://b.test", "you", Some("new")).unwrap();
        assert_eq!(vault.reveal(&db, id, None).unwrap().password, "new");
        let rows = vault.accounts(&db, None).unwrap();
        assert_eq!((rows.len(), rows[0].id, rows[0].created_at), (1, id, created));
        assert!(vault.update(&db, id + 1, "https://b.test", "x", Some("y")).is_err());
    }

    #[test]
    fn an_edit_does_not_swallow_another_login() {
        let (_dir, db, vault) = fixture();
        let a = vault.add(&db, "https://a.test", "me", "one").unwrap();
        let b = vault.add(&db, "https://a.test", "you", "two").unwrap();
        assert!(vault.update(&db, a, "https://a.test", "you", None).is_err());
        assert_eq!(vault.reveal(&db, a, None).unwrap().username, "me");
        assert_eq!(vault.reveal(&db, b, None).unwrap().password, "two");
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
