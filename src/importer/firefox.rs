//! Firefox profiles: `places.sqlite`, `logins.json` + `key4.db`, and the
//! session file.
//!
//! `key4.db` is NSS's key store. Its keys are wrapped with PBES2
//! (PBKDF2-HMAC-SHA256 + AES-256-CBC) under the primary password, which is
//! empty unless the user set one. `logins.json` is encrypted with the key
//! found there, using 3DES (old profiles) or AES-256 (new ones).

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use aes::cipher::{BlockDecryptMut, KeyIvInit, block_padding::Pkcs7};
use anyhow::{Context, Result, bail};
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use sha1::{Digest, Sha1};

use super::{Family, Harvest, Page, Source, Visit, Wanted, part, snapshot};
use crate::storage::db::BOOKMARKS_BAR;
use crate::vault::Login;

const ROOTS: [(&str, &str); 13] = [
    (".mozilla/firefox", "Firefox"),
    (".config/mozilla/firefox", "Firefox"),
    (".var/app/org.mozilla.firefox/.mozilla/firefox", "Firefox (Flatpak)"),
    // Newer Firefox follows the XDG layout, inside the sandbox too.
    (".var/app/org.mozilla.firefox/config/mozilla/firefox", "Firefox (Flatpak)"),
    ("snap/firefox/common/.mozilla/firefox", "Firefox (Snap)"),
    // Forks keep a `profiles.ini` of their own in a folder of their own.
    (".librewolf", "LibreWolf"),
    (".var/app/io.gitlab.librewolf-community/.librewolf", "LibreWolf (Flatpak)"),
    (".waterfox", "Waterfox"),
    (".var/app/net.waterfox.waterfox/.waterfox", "Waterfox (Flatpak)"),
    (".zen", "Zen Browser"),
    (".var/app/app.zen_browser.zen/.zen", "Zen Browser (Flatpak)"),
    (".floorp", "Floorp"),
    (".var/app/one.ablaze.floorp/.floorp", "Floorp (Flatpak)"),
];

pub fn detect(home: &Path) -> Vec<Source> {
    let mut found: Vec<Source> = Vec::new();
    for (root, browser) in ROOTS {
        let root = home.join(root);
        let Ok(ini) = std::fs::read_to_string(root.join("profiles.ini")) else { continue };
        for (name, path) in profiles(&ini, &root) {
            if path.join("places.sqlite").exists() && !found.iter().any(|f| f.path == path) {
                found.push(Source {
                    id: String::new(), browser: browser.into(), profile: name, family: Family::Firefox, path, keyring: String::new(),
                });
            }
        }
    }
    found
}

/// `(name, folder)` of the `[Profile…]` sections.
fn profiles(ini: &str, root: &Path) -> Vec<(String, PathBuf)> {
    let mut out = Vec::new();
    let mut section: Option<HashMap<&str, &str>> = None;
    let mut finish = |section: Option<HashMap<&str, &str>>| {
        let Some(s) = section else { return };
        let Some(path) = s.get("Path") else { return };
        let path = if s.get("IsRelative") == Some(&"0") { PathBuf::from(path) } else { root.join(path) };
        out.push((s.get("Name").unwrap_or(&"default").to_string(), path));
    };
    for line in ini.lines().map(str::trim) {
        if line.starts_with('[') {
            finish(section.take());
            section = line.starts_with("[Profile").then(HashMap::new);
        } else if let (Some(s), Some((k, v))) = (section.as_mut(), line.split_once('=')) {
            s.insert(k.trim(), v.trim());
        }
    }
    finish(section.take());
    out
}

pub fn read(profile: &Path, wanted: Wanted) -> Harvest {
    let mut harvest = Harvest::default();
    let notes = &mut harvest.notes;
    if wanted.bookmarks || wanted.history {
        let result = places(profile, notes);
        let (bookmarks, history) = part(notes, "Bookmarks and history", result);
        if wanted.bookmarks {
            harvest.bookmarks = bookmarks;
        }
        if wanted.history {
            harvest.history = history;
        }
    }
    if wanted.passwords && profile.join("logins.json").exists() {
        let result = logins(profile, notes);
        (harvest.logins, harvest.unreadable) = part(notes, "Passwords", result);
    }
    if wanted.tabs {
        harvest.tabs = open_tabs(profile).unwrap_or_default();
    }
    harvest
}

fn places(profile: &Path, notes: &mut Vec<String>) -> Result<(Vec<Page>, Vec<Visit>)> {
    let db = snapshot(&profile.join("places.sqlite"), notes)?;
    let mut stmt = db.conn.prepare(
        "SELECT p.url, COALESCE(p.title, ''), p.visit_count, p.last_visit_date / 1000000
         FROM moz_places p WHERE p.visit_count > 0 AND p.hidden = 0 AND p.last_visit_date IS NOT NULL",
    )?;
    let history = stmt
        .query_map([], |r| Ok(Visit { url: r.get(0)?, title: r.get(1)?, visits: r.get(2)?, last: r.get(3)? }))?
        .collect::<rusqlite::Result<_>>()?;
    let mut stmt = db.conn.prepare(
        "SELECT p.url, COALESCE(b.title, p.title, ''), COALESCE(f.title, ''), COALESCE(f.guid, '')
         FROM moz_bookmarks b JOIN moz_places p ON p.id = b.fk LEFT JOIN moz_bookmarks f ON f.id = b.parent
         WHERE b.type = 1 AND COALESCE(f.parent, 0) <> (SELECT COALESCE(MAX(id), -1) FROM moz_bookmarks WHERE guid = 'tags________')
         ORDER BY b.parent, b.position",
    )?;
    let bookmarks = stmt
        .query_map([], |r| {
            let (folder, guid): (String, String) = (r.get(2)?, r.get(3)?);
            let folder = match guid.as_str() {
                "toolbar_____" => BOOKMARKS_BAR.to_string(),
                "menu________" | "unfiled_____" | "mobile______" => "Other Bookmarks".to_string(),
                _ => folder,
            };
            Ok(Page { url: r.get(0)?, title: r.get(1)?, folder })
        })?
        .collect::<rusqlite::Result<_>>()?;
    Ok((bookmarks, history))
}

// ---------------- Passwords ----------------

/// Minimal DER reader: `(tag, content, rest)`.
fn der(data: &[u8]) -> Result<(u8, &[u8], &[u8])> {
    let (&tag, rest) = data.split_first().context("truncated DER")?;
    let (&first, rest) = rest.split_first().context("truncated DER")?;
    let (length, rest) = if first < 0x80 {
        (first as usize, rest)
    } else {
        let count = (first & 0x7f) as usize;
        if count == 0 || count > 4 || rest.len() < count {
            bail!("unsupported DER length");
        }
        (rest[..count].iter().fold(0usize, |n, b| n << 8 | *b as usize), &rest[count..])
    };
    if rest.len() < length {
        bail!("truncated DER");
    }
    Ok((tag, &rest[..length], &rest[length..]))
}

/// The children of a DER sequence.
fn children(mut data: &[u8]) -> Result<Vec<(u8, &[u8])>> {
    let mut out = Vec::new();
    while !data.is_empty() {
        let (tag, content, rest) = der(data)?;
        out.push((tag, content));
        data = rest;
    }
    Ok(out)
}

fn at<'a>(items: &[(u8, &'a [u8])], index: usize) -> Result<&'a [u8]> {
    items.get(index).map(|(_, c)| *c).context("unexpected DER structure")
}

const OID_PBES2: &[u8] = &[0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x01, 0x05, 0x0d];
const OID_AES256_CBC: &[u8] = &[0x60, 0x86, 0x48, 0x01, 0x65, 0x03, 0x04, 0x01, 0x2a];
const OID_3DES_CBC: &[u8] = &[0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x03, 0x07];

/// Decryption ran but the padding did not fit, which is what a wrong key (a
/// primary password that is not empty) looks like.
#[derive(Debug)]
struct WrongKey;
impl std::fmt::Display for WrongKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("wrong key")
    }
}
impl std::error::Error for WrongKey {}

pub(super) fn aes256_cbc(key: &[u8], iv: &[u8], data: &[u8]) -> Result<Vec<u8>> {
    cbc::Decryptor::<aes::Aes256>::new_from_slices(key, iv)
        .map_err(|_| anyhow::anyhow!("bad key size"))?
        .decrypt_padded_vec_mut::<Pkcs7>(data)
        .map_err(|_| anyhow::Error::new(WrongKey))
}

fn triple_des_cbc(key: &[u8], iv: &[u8], data: &[u8]) -> Result<Vec<u8>> {
    cbc::Decryptor::<des::TdesEde3>::new_from_slices(key, iv)
        .map_err(|_| anyhow::anyhow!("bad key size"))?
        .decrypt_padded_vec_mut::<Pkcs7>(data)
        .map_err(|_| anyhow::anyhow!("wrong key"))
}

/// Decrypt an NSS `SEQUENCE { AlgorithmIdentifier(PBES2), OCTET STRING }`.
fn unwrap_pbes2(blob: &[u8], global_salt: &[u8], password: &[u8]) -> Result<Vec<u8>> {
    let outer = children(der(blob)?.1)?;
    let algorithm = children(at(&outer, 0)?)?;
    if at(&algorithm, 0)? != OID_PBES2 {
        bail!("unsupported key protection");
    }
    let parameters = children(at(&algorithm, 1)?)?;
    let kdf = children(at(&children(at(&parameters, 0)?)?, 1)?)?;
    let salt = at(&kdf, 0)?;
    let rounds = at(&kdf, 1)?.iter().fold(0u32, |n, b| n << 8 | u32::from(*b));
    if rounds == 0 || rounds > 10_000_000 {
        bail!("implausible key derivation");
    }
    let cipher = children(at(&parameters, 1)?)?;
    if at(&cipher, 0)? != OID_AES256_CBC {
        bail!("unsupported key cipher");
    }
    // NSS stores the IV without its DER header (04 0e) and expects it back.
    let iv = [&[0x04, 0x0e], at(&cipher, 1)?].concat();
    let mut seed = Sha1::new();
    seed.update(global_salt);
    seed.update(password);
    let mut key = [0u8; 32];
    pbkdf2::pbkdf2_hmac::<sha2::Sha256>(&seed.finalize(), salt, rounds, &mut key);
    aes256_cbc(&key, &iv, at(&outer, 1)?)
}

/// The key that protects `logins.json`.
fn login_keys(profile: &Path, notes: &mut Vec<String>) -> Result<Vec<Vec<u8>>> {
    let db = snapshot(&profile.join("key4.db"), notes)?;
    let (salt, check): (Vec<u8>, Vec<u8>) = db
        .conn
        .query_row("SELECT item1, item2 FROM metadata WHERE id = 'password'", [], |r| Ok((r.get(0)?, r.get(1)?)))
        .context("key4.db has no password check entry")?;
    // Only a key that does not fit means a primary password; a format this
    // code does not know is a different problem and keeps its own message.
    match unwrap_pbes2(&check, &salt, b"") {
        Ok(text) if text == b"password-check" => {}
        Ok(_) => bail!("the profile has a primary password"),
        Err(err) if err.is::<WrongKey>() => bail!("the profile has a primary password"),
        Err(err) => return Err(err.context("key4.db is in a format Prism cannot read")),
    }
    let mut stmt = db.conn.prepare("SELECT a11 FROM nssPrivate WHERE a11 IS NOT NULL")?;
    let wrapped: Vec<Vec<u8>> = stmt.query_map([], |r| r.get(0))?.collect::<rusqlite::Result<_>>()?;
    let keys: Vec<Vec<u8>> = wrapped.iter().filter_map(|w| unwrap_pbes2(w, &salt, b"").ok()).collect();
    if keys.is_empty() { bail!("no usable key") } else { Ok(keys) }
}

/// One encrypted field: `SEQUENCE { key id, { cipher, IV }, data }` in base64.
fn decrypt_field(keys: &[Vec<u8>], field: &str) -> Result<String> {
    let blob = STANDARD.decode(field)?;
    let outer = children(der(&blob)?.1)?;
    let algorithm = children(at(&outer, 1)?)?;
    let (oid, iv, data) = (at(&algorithm, 0)?, at(&algorithm, 1)?, at(&outer, 2)?);
    for key in keys {
        let plain = match oid {
            OID_3DES_CBC if key.len() >= 24 => triple_des_cbc(&key[..24], iv, data),
            OID_AES256_CBC if key.len() == 32 => aes256_cbc(key, iv, data),
            _ => continue,
        };
        if let Some(text) = plain.ok().and_then(|p| String::from_utf8(p).ok()) {
            return Ok(text);
        }
    }
    bail!("cannot decrypt")
}

fn logins(profile: &Path, notes: &mut Vec<String>) -> Result<(Vec<Login>, usize)> {
    let json: serde_json::Value = serde_json::from_slice(&std::fs::read(profile.join("logins.json"))?)?;
    let entries = json["logins"].as_array().cloned().unwrap_or_default();
    let entries: Vec<_> = entries.iter().filter(|e| e["hostname"].as_str().is_some_and(|h| h.starts_with("http"))).collect();
    if entries.is_empty() {
        return Ok((Vec::new(), 0));
    }
    let keys = login_keys(profile, notes)?;
    let mut out = Vec::new();
    for entry in &entries {
        let field = |name: &str| decrypt_field(&keys, entry[name].as_str().unwrap_or_default());
        if let (Some(origin), Ok(username), Ok(password)) =
            (entry["hostname"].as_str(), field("encryptedUsername"), field("encryptedPassword"))
        {
            out.push(Login { origin: origin.trim_end_matches('/').into(), username, password });
        }
    }
    let unreadable = entries.len() - out.len();
    Ok((out, unreadable))
}

// ---------------- Session ----------------

fn open_tabs(profile: &Path) -> Result<Vec<String>> {
    let backups = profile.join("sessionstore-backups");
    let candidates = [backups.join("recovery.jsonlz4"), profile.join("sessionstore.jsonlz4"), backups.join("previous.jsonlz4")];
    let file = candidates.iter().find(|p| p.exists()).context("no session file")?;
    tabs_of(&moz_lz4(&std::fs::read(file)?)?)
}

fn tabs_of(json: &[u8]) -> Result<Vec<String>> {
    let json: serde_json::Value = serde_json::from_slice(json)?;
    let mut urls = Vec::new();
    for tab in json["windows"].as_array().into_iter().flatten().flat_map(|w| w["tabs"].as_array().into_iter().flatten()) {
        let entries = tab["entries"].as_array().map(Vec::as_slice).unwrap_or_default();
        let current = tab["index"].as_u64().unwrap_or(1).saturating_sub(1) as usize;
        if let Some(url) = entries.get(current).or(entries.last()).and_then(|e| e["url"].as_str()) {
            urls.push(url.to_string());
        }
    }
    Ok(urls)
}

/// `mozLz40\0` + little-endian size + one raw LZ4 block.
fn moz_lz4(file: &[u8]) -> Result<Vec<u8>> {
    let body = file.strip_prefix(b"mozLz40\0").context("not a mozLz4 file")?;
    let (size, mut input) = body.split_at_checked(4).context("truncated")?;
    let size = u32::from_le_bytes(size.try_into()?) as usize;
    if size > 256 << 20 {
        bail!("implausible size");
    }
    let mut out = Vec::with_capacity(size);
    let length = |input: &mut &[u8], nibble: u8| -> Result<usize> {
        let mut n = nibble as usize;
        if nibble == 15 {
            loop {
                let (&b, rest) = input.split_first().context("truncated")?;
                *input = rest;
                n += b as usize;
                if b != 255 {
                    break;
                }
            }
        }
        Ok(n)
    };
    while let Some((&token, rest)) = input.split_first() {
        input = rest;
        let literals = length(&mut input, token >> 4)?;
        let (bytes, rest) = input.split_at_checked(literals).context("truncated")?;
        out.extend_from_slice(bytes);
        input = rest;
        if input.is_empty() {
            break;
        }
        let (offset, rest) = input.split_at_checked(2).context("truncated")?;
        let offset = u16::from_le_bytes(offset.try_into()?) as usize;
        input = rest;
        let count = length(&mut input, token & 15)? + 4;
        if offset == 0 || offset > out.len() || out.len() + count > size {
            bail!("damaged LZ4 data");
        }
        let start = out.len() - offset;
        for i in 0..count {
            out.push(out[start + i]);
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use aes::cipher::BlockEncryptMut;

    fn tlv(tag: u8, content: &[u8]) -> Vec<u8> {
        let mut out = vec![tag];
        if content.len() < 128 {
            out.push(content.len() as u8);
        } else {
            out.extend([0x82, (content.len() >> 8) as u8, content.len() as u8]);
        }
        out.extend(content);
        out
    }

    fn seq(parts: &[Vec<u8>]) -> Vec<u8> {
        tlv(0x30, &parts.concat())
    }

    /// Wrap `plain` the way NSS does with an empty primary password.
    fn nss_wrap(plain: &[u8], global_salt: &[u8]) -> Vec<u8> {
        let (salt, iv_tail) = ([7u8; 32], [9u8; 14]);
        let mut key = [0u8; 32];
        pbkdf2::pbkdf2_hmac::<sha2::Sha256>(&Sha1::digest(global_salt), &salt, 1000, &mut key);
        let iv = [&[0x04, 0x0e][..], &iv_tail].concat();
        let data = cbc::Encryptor::<aes::Aes256>::new_from_slices(&key, &iv).unwrap().encrypt_padded_vec_mut::<Pkcs7>(plain);
        let kdf = seq(&[tlv(6, &[1]), seq(&[tlv(4, &salt), tlv(2, &[3, 0xe8])])]);
        let cipher = seq(&[tlv(6, OID_AES256_CBC), tlv(4, &iv_tail)]);
        seq(&[seq(&[tlv(6, OID_PBES2), seq(&[kdf, cipher])]), tlv(4, &data)])
    }

    fn encrypt_login(text: &str, key: &[u8]) -> String {
        let iv = [5u8; 8];
        let data = cbc::Encryptor::<des::TdesEde3>::new_from_slices(key, &iv).unwrap().encrypt_padded_vec_mut::<Pkcs7>(text.as_bytes());
        STANDARD.encode(seq(&[tlv(4, &[0xf8; 16]), seq(&[tlv(6, OID_3DES_CBC), tlv(4, &iv)]), tlv(4, &data)]))
    }

    fn fake_profile(home: &Path) -> PathBuf {
        let root = home.join(".mozilla/firefox");
        let dir = root.join("abc.default");
        std::fs::create_dir_all(dir.join("sessionstore-backups")).unwrap();
        std::fs::write(root.join("profiles.ini"), "[General]\nVersion=2\n[Profile0]\nName=default\nIsRelative=1\nPath=abc.default\n").unwrap();
        let db = rusqlite::Connection::open(dir.join("places.sqlite")).unwrap();
        db.execute_batch(
            "CREATE TABLE moz_places (id INTEGER, url TEXT, title TEXT, visit_count INTEGER, hidden INTEGER, last_visit_date INTEGER);
             CREATE TABLE moz_bookmarks (id INTEGER, type INTEGER, fk INTEGER, parent INTEGER, position INTEGER, title TEXT, guid TEXT);
             INSERT INTO moz_places VALUES (1,'https://a.test/','A',4,0,1700000000000000),(2,'https://b.test/','B',0,0,NULL);
             INSERT INTO moz_bookmarks VALUES (1,2,NULL,0,0,'','root________'),(3,2,NULL,1,0,'toolbar','toolbar_____'),
               (4,2,NULL,1,1,'tags','tags________'),(5,2,NULL,4,0,'mytag','x'),(6,1,1,3,0,'A!','y'),(7,1,2,5,0,NULL,'z'),
               (8,2,NULL,3,1,'Work','w'),(9,1,2,8,0,'Bee','v');",
        )
        .unwrap();
        let (salt, key) = (b"global-salt".to_vec(), (0u8..24).collect::<Vec<_>>());
        let db = rusqlite::Connection::open(dir.join("key4.db")).unwrap();
        db.execute_batch("CREATE TABLE metadata (id TEXT, item1 BLOB, item2 BLOB); CREATE TABLE nssPrivate (a11 BLOB, a102 BLOB);").unwrap();
        db.execute("INSERT INTO metadata VALUES ('password', ?1, ?2)", rusqlite::params![salt, nss_wrap(b"password-check", &salt)]).unwrap();
        db.execute("INSERT INTO nssPrivate VALUES (?1, x'f8')", rusqlite::params![nss_wrap(&key, &salt)]).unwrap();
        let logins = serde_json::json!({ "logins": [
            { "hostname": "https://a.test", "encryptedUsername": encrypt_login("me", &key), "encryptedPassword": encrypt_login("pä55", &key) },
            { "hostname": "https://b.test", "encryptedUsername": "AAAA", "encryptedPassword": "AAAA" },
            { "hostname": "chrome://x", "encryptedUsername": "", "encryptedPassword": "" } ] });
        std::fs::write(dir.join("logins.json"), logins.to_string()).unwrap();
        // One literal run: token 15<<4, extended length, bytes.
        let session = br#"{"windows":[{"tabs":[{"index":2,"entries":[{"url":"https://old.test/"},{"url":"https://a.test/x"}]}]}]}"#;
        let mut file = b"mozLz40\0".to_vec();
        file.extend((session.len() as u32).to_le_bytes());
        file.push(0xf0);
        file.push((session.len() - 15) as u8);
        file.extend(session);
        std::fs::write(dir.join("sessionstore-backups/recovery.jsonlz4"), file).unwrap();
        dir
    }

    #[test]
    fn a_whole_profile_is_read() {
        let home = tempfile::tempdir().unwrap();
        let dir = fake_profile(home.path());
        let found = detect(home.path());
        assert_eq!((found.len(), found[0].path.clone(), found[0].profile.as_str()), (1, dir.clone(), "default"));
        let h = read(&dir, Wanted::default());
        assert_eq!(h.history.len(), 1);
        assert_eq!((h.history[0].visits, h.history[0].last), (4, 1_700_000_000));
        let folders: Vec<_> = h.bookmarks.iter().map(|b| (b.title.as_str(), b.folder.as_str())).collect();
        assert_eq!(folders, [("A!", BOOKMARKS_BAR), ("Bee", "Work")], "tags are not bookmarks");
        assert_eq!(h.logins, [Login { origin: "https://a.test".into(), username: "me".into(), password: "pä55".into() }]);
        assert_eq!(h.unreadable, 1);
        assert_eq!(h.tabs, ["https://a.test/x"]);
        assert!(h.notes.is_empty(), "{:?}", h.notes);
    }

    #[test]
    fn a_primary_password_and_an_unknown_format_are_told_apart() {
        let home = tempfile::tempdir().unwrap();
        let dir = fake_profile(home.path());
        let key4 = || rusqlite::Connection::open(dir.join("key4.db")).unwrap();
        // A different global salt gives a key that does not fit: what a primary password does.
        key4().execute("UPDATE metadata SET item1 = x'0102'", []).unwrap();
        let h = read(&dir, Wanted::default());
        assert!(h.logins.is_empty());
        assert!(h.notes.iter().any(|n| n.contains("primary password")), "{:?}", h.notes);
        // A check value that is not NSS data at all is not blamed on a password.
        key4().execute("UPDATE metadata SET item2 = x'00'", []).unwrap();
        let h = read(&dir, Wanted::default());
        assert!(h.notes.iter().all(|n| !n.contains("primary password")), "{:?}", h.notes);
        assert!(h.notes.iter().any(|n| n.contains("format")), "{:?}", h.notes);
        // key4.db missing: the file is named.
        std::fs::remove_file(dir.join("key4.db")).unwrap();
        let h = read(&dir, Wanted::default());
        assert!(h.notes.iter().any(|n| n.contains("key4.db")), "{:?}", h.notes);
    }

    #[test]
    fn forks_with_their_own_profiles_ini_are_found() {
        let home = tempfile::tempdir().unwrap();
        let forks = [
            (".librewolf", "LibreWolf"),
            (".var/app/io.gitlab.librewolf-community/.librewolf", "LibreWolf (Flatpak)"),
            (".waterfox", "Waterfox"),
            (".var/app/net.waterfox.waterfox/.waterfox", "Waterfox (Flatpak)"),
            (".zen", "Zen Browser"),
            (".var/app/app.zen_browser.zen/.zen", "Zen Browser (Flatpak)"),
            (".floorp", "Floorp"),
            (".var/app/one.ablaze.floorp/.floorp", "Floorp (Flatpak)"),
        ];
        for (root, _) in forks {
            let root = home.path().join(root);
            std::fs::create_dir_all(root.join("x.default")).unwrap();
            std::fs::write(root.join("profiles.ini"), "[Profile0]\nName=default\nIsRelative=1\nPath=x.default\n").unwrap();
            std::fs::write(root.join("x.default/places.sqlite"), "").unwrap();
        }
        let found = detect(home.path());
        assert_eq!(found.len(), forks.len(), "{found:?}");
        for (_, label) in forks {
            assert!(found.iter().any(|s| s.browser == label && s.family == Family::Firefox), "{label} not found");
        }
    }

    #[test]
    fn the_flatpak_xdg_layout_is_found() {
        let home = tempfile::tempdir().unwrap();
        let root = home.path().join(".var/app/org.mozilla.firefox/config/mozilla/firefox");
        std::fs::create_dir_all(root.join("x.default")).unwrap();
        std::fs::write(root.join("profiles.ini"), "[Profile0]\nName=default\nIsRelative=1\nPath=x.default\n").unwrap();
        std::fs::write(root.join("x.default/places.sqlite"), "").unwrap();
        let found = detect(home.path());
        assert_eq!((found.len(), found[0].browser.as_str()), (1, "Firefox (Flatpak)"));
    }

    #[test]
    fn lz4_back_references_and_damage() {
        // "abcabcabcabc": literals "abc", then a match of 9 at offset 3.
        let mut file = b"mozLz40\0".to_vec();
        file.extend(12u32.to_le_bytes());
        file.extend([0x35, b'a', b'b', b'c', 3, 0]);
        assert_eq!(moz_lz4(&file).unwrap(), b"abcabcabcabc");
        let last = file.len() - 2;
        file[last] = 9;
        assert!(moz_lz4(&file).is_err());
        assert!(moz_lz4(b"nope").is_err());
        assert!(der(&[0x30, 0x85]).is_err());
    }
}
