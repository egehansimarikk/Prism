//! Chrome, Chromium, Brave, Edge, Vivaldi and Opera profiles: `Bookmarks`,
//! `History`, `Login Data` and the session files.
//!
//! On Linux passwords are AES-128-CBC under a PBKDF2 key derived from a
//! constant (`v10`) or from a secret in the desktop keyring (`v11`).

use std::collections::{BTreeMap, HashMap};
use std::path::Path;

use aes::cipher::{BlockDecryptMut, KeyIvInit, block_padding::Pkcs7};
use anyhow::{Context, Result, bail};

use super::{Family, Harvest, Page, Source, Visit, Wanted, part, snapshot};
use crate::storage::db::BOOKMARKS_BAR;
use crate::vault::{Login, keyring};

/// `(folder under $HOME, name, keyring application)`.
const ROOTS: [(&str, &str, &str); 12] = [
    (".config/google-chrome", "Google Chrome", "chrome"),
    (".config/chromium", "Chromium", "chromium"),
    (".config/BraveSoftware/Brave-Browser", "Brave", "brave"),
    (".config/microsoft-edge", "Microsoft Edge", "chromium"),
    (".config/vivaldi", "Vivaldi", "chrome"),
    (".config/opera", "Opera", "chromium"),
    (".config/google-chrome-beta", "Chrome Beta", "chrome"),
    (".var/app/com.google.Chrome/config/google-chrome", "Chrome (Flatpak)", "chrome"),
    (".var/app/org.chromium.Chromium/config/chromium", "Chromium (Flatpak)", "chromium"),
    (".var/app/com.brave.Browser/config/BraveSoftware/Brave-Browser", "Brave (Flatpak)", "brave"),
    ("snap/chromium/common/chromium", "Chromium (Snap)", "chromium"),
    ("snap/brave/current/.config/BraveSoftware/Brave-Browser", "Brave (Snap)", "brave"),
];
/// Seconds between 1601-01-01 and 1970-01-01.
const EPOCH_SHIFT: i64 = 11_644_473_600;

pub fn detect(home: &Path) -> Vec<Source> {
    let mut found = Vec::new();
    for (root, browser, keyring) in ROOTS {
        let root = home.join(root);
        let names = profile_names(&root);
        let mut dirs: Vec<_> = std::fs::read_dir(&root)
            .into_iter()
            .flatten()
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.join("Preferences").exists() && (p.join("History").exists() || p.join("Bookmarks").exists()))
            .collect();
        // Opera keeps its only profile in the root folder itself.
        if dirs.is_empty() && root.join("Preferences").exists() && root.join("History").exists() {
            dirs.push(root.clone());
        }
        dirs.sort();
        for path in dirs {
            let folder = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
            if folder == "System Profile" || folder == "Guest Profile" {
                continue;
            }
            found.push(Source {
                id: String::new(),
                browser: browser.into(),
                profile: names.get(&folder).cloned().unwrap_or(folder),
                family: Family::Chromium,
                path,
                keyring: keyring.into(),
            });
        }
    }
    found
}

/// Folder → the name the user gave the profile.
fn profile_names(root: &Path) -> HashMap<String, String> {
    let state: serde_json::Value =
        std::fs::read(root.join("Local State")).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default();
    let cache = state["profile"]["info_cache"].as_object().cloned().unwrap_or_default();
    cache.into_iter().filter_map(|(k, v)| Some((k, v["name"].as_str()?.to_string()))).collect()
}

pub fn read(profile: &Path, application: &str, wanted: Wanted) -> Harvest {
    let mut harvest = Harvest::default();
    let notes = &mut harvest.notes;
    if wanted.bookmarks && profile.join("Bookmarks").exists() {
        harvest.bookmarks = part(notes, "Bookmarks", bookmarks(&profile.join("Bookmarks")));
    }
    if wanted.history && profile.join("History").exists() {
        harvest.history = part(notes, "History", history(profile));
    }
    if wanted.passwords && profile.join("Login Data").exists() {
        let application = application.to_string();
        let secret = move || keyring::find(HashMap::from([("application".to_string(), application)])).ok().flatten();
        (harvest.logins, harvest.unreadable) = part(notes, "Passwords", logins(profile, secret));
    }
    if wanted.tabs {
        harvest.tabs = open_tabs(profile).unwrap_or_default();
    }
    harvest
}

fn bookmarks(path: &Path) -> Result<Vec<Page>> {
    fn walk(node: &serde_json::Value, folder: &str, out: &mut Vec<Page>) {
        for child in node["children"].as_array().into_iter().flatten() {
            let name = child["name"].as_str().unwrap_or_default();
            match child["type"].as_str() {
                Some("url") => out.push(Page {
                    title: name.into(), url: child["url"].as_str().unwrap_or_default().into(), folder: folder.into(),
                }),
                Some("folder") => walk(child, name, out),
                _ => {}
            }
        }
    }
    let json: serde_json::Value = serde_json::from_slice(&std::fs::read(path)?)?;
    let mut out = Vec::new();
    walk(&json["roots"]["bookmark_bar"], BOOKMARKS_BAR, &mut out);
    walk(&json["roots"]["other"], "Other Bookmarks", &mut out);
    walk(&json["roots"]["synced"], "Other Bookmarks", &mut out);
    Ok(out)
}

fn history(profile: &Path) -> Result<Vec<Visit>> {
    let db = snapshot(&profile.join("History"))?;
    let mut stmt = db.conn.prepare("SELECT url, title, visit_count, last_visit_time FROM urls WHERE hidden = 0 AND last_visit_time > 0")?;
    let rows = stmt.query_map([], |r| {
        Ok(Visit { url: r.get(0)?, title: r.get(1)?, visits: r.get(2)?, last: r.get::<_, i64>(3)? / 1_000_000 - EPOCH_SHIFT })
    })?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

fn derive(secret: &[u8]) -> [u8; 16] {
    let mut key = [0u8; 16];
    pbkdf2::pbkdf2_hmac::<sha1::Sha1>(secret, b"saltysalt", 1, &mut key);
    key
}

fn decrypt(key: &[u8; 16], data: &[u8]) -> Option<String> {
    let plain = cbc::Decryptor::<aes::Aes128>::new(key.into(), &[b' '; 16].into()).decrypt_padded_vec_mut::<Pkcs7>(data).ok()?;
    String::from_utf8(plain).ok()
}

fn logins(profile: &Path, secret: impl FnOnce() -> Option<Vec<u8>>) -> Result<(Vec<Login>, usize)> {
    let db = snapshot(&profile.join("Login Data"))?;
    let mut stmt = db.conn.prepare(
        "SELECT origin_url, username_value, password_value FROM logins WHERE blacklisted_by_user = 0 AND length(password_value) > 0",
    )?;
    let rows: Vec<(String, String, Vec<u8>)> =
        stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?.collect::<rusqlite::Result<_>>()?;
    // Only ask the keyring if something needs it.
    let keyring_key = rows.iter().any(|r| r.2.starts_with(b"v11")).then(secret).flatten().map(|s| derive(&s));
    let fixed = [derive(b"peanuts"), derive(b"")];
    let (mut out, mut unreadable) = (Vec::new(), 0);
    for (url, username, sealed) in rows {
        let Some(origin) = crate::vault::origin_of(&url) else { continue };
        let password = match sealed.get(..3) {
            Some(b"v10") => fixed.iter().find_map(|k| decrypt(k, &sealed[3..])),
            Some(b"v11") => keyring_key.iter().chain(&fixed).find_map(|k| decrypt(k, &sealed[3..])),
            _ => String::from_utf8(sealed).ok(),
        };
        match password {
            Some(password) => out.push(Login { origin, username, password }),
            None => unreadable += 1,
        }
    }
    Ok((out, unreadable))
}

// ---------------- Session ----------------

fn open_tabs(profile: &Path) -> Result<Vec<String>> {
    let mut files: Vec<_> = std::fs::read_dir(profile.join("Sessions"))?
        .flatten()
        .filter(|e| e.file_name().to_string_lossy().starts_with("Session_"))
        .filter_map(|e| Some((e.metadata().ok()?.modified().ok()?, e.path())))
        .collect();
    files.sort();
    // The newest file may be an empty one of a browser that was just closed.
    for (_, path) in files.iter().rev().take(2) {
        let tabs = session_tabs(&std::fs::read(path)?)?;
        if !tabs.is_empty() {
            return Ok(tabs);
        }
    }
    bail!("no open tabs")
}

/// Read an `SNSS` command log: `u16 size, u8 command, payload`.
fn session_tabs(file: &[u8]) -> Result<Vec<String>> {
    const NAVIGATION: u8 = 6;
    const SELECTED: u8 = 7;
    const TAB_CLOSED: u8 = 16;
    const WINDOW_CLOSED: u8 = 17;
    const SET_WINDOW: u8 = 0;
    let int = |b: &[u8], at: usize| b.get(at..at + 4).map(|b| i32::from_le_bytes([b[0], b[1], b[2], b[3]]));
    let mut data = file.strip_prefix(b"SNSS").and_then(|d| d.get(4..)).context("not a session file")?;
    #[derive(Default)]
    struct Tab {
        window: i32,
        selected: i32,
        pages: BTreeMap<i32, String>,
    }
    let mut tabs: BTreeMap<i32, Tab> = BTreeMap::new();
    while let Some((size, rest)) = data.split_at_checked(2) {
        let size = u16::from_le_bytes([size[0], size[1]]) as usize;
        let Some((command, rest)) = rest.split_at_checked(size) else { break };
        data = rest;
        let Some((&id, payload)) = command.split_first() else { continue };
        match id {
            SET_WINDOW => {
                if let (Some(window), Some(tab)) = (int(payload, 0), int(payload, 4)) {
                    tabs.entry(tab).or_default().window = window;
                }
            }
            NAVIGATION => {
                // A pickle: payload size, tab id, index, URL length, URL.
                let (Some(tab), Some(index), Some(length)) = (int(payload, 4), int(payload, 8), int(payload, 12)) else { continue };
                let url = usize::try_from(length).ok().and_then(|l| payload.get(16..16 + l)).map(String::from_utf8_lossy);
                if let Some(url) = url {
                    tabs.entry(tab).or_default().pages.insert(index, url.into_owned());
                }
            }
            SELECTED => {
                if let (Some(tab), Some(index)) = (int(payload, 0), int(payload, 4)) {
                    tabs.entry(tab).or_default().selected = index;
                }
            }
            TAB_CLOSED => {
                if let Some(tab) = int(payload, 0) {
                    tabs.remove(&tab);
                }
            }
            WINDOW_CLOSED => {
                if let Some(window) = int(payload, 0) {
                    tabs.retain(|_, t| t.window != window);
                }
            }
            _ => {}
        }
    }
    Ok(tabs.into_values().filter_map(|t| t.pages.get(&t.selected).or(t.pages.values().last()).cloned()).collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use aes::cipher::BlockEncryptMut;

    fn encrypt(prefix: &[u8], secret: &[u8], text: &str) -> Vec<u8> {
        let data = cbc::Encryptor::<aes::Aes128>::new(&derive(secret).into(), &[b' '; 16].into())
            .encrypt_padded_vec_mut::<Pkcs7>(text.as_bytes());
        [prefix, &data].concat()
    }

    fn command(id: u8, payload: &[u8]) -> Vec<u8> {
        let mut out = ((payload.len() + 1) as u16).to_le_bytes().to_vec();
        out.push(id);
        out.extend(payload);
        out
    }

    fn navigation(tab: i32, index: i32, url: &str) -> Vec<u8> {
        let mut p = 0i32.to_le_bytes().to_vec();
        p.extend(tab.to_le_bytes());
        p.extend(index.to_le_bytes());
        p.extend((url.len() as i32).to_le_bytes());
        p.extend(url.as_bytes());
        command(6, &p)
    }

    #[test]
    fn a_whole_profile_is_read() {
        let home = tempfile::tempdir().unwrap();
        let root = home.path().join(".config/BraveSoftware/Brave-Browser");
        let dir = root.join("Default");
        std::fs::create_dir_all(dir.join("Sessions")).unwrap();
        std::fs::write(dir.join("Preferences"), "{}").unwrap();
        std::fs::write(root.join("Local State"), r#"{"profile":{"info_cache":{"Default":{"name":"Ada"}}}}"#).unwrap();
        std::fs::write(
            dir.join("Bookmarks"),
            r#"{"roots":{"bookmark_bar":{"children":[{"type":"url","name":"A","url":"https://a.test/"},
                {"type":"folder","name":"F","children":[{"type":"url","name":"B","url":"https://b.test/"}]}]},"other":{},"synced":{}}}"#,
        )
        .unwrap();
        let db = rusqlite::Connection::open(dir.join("History")).unwrap();
        db.execute_batch("CREATE TABLE urls (url TEXT, title TEXT, visit_count INTEGER, last_visit_time INTEGER, hidden INTEGER);").unwrap();
        db.execute("INSERT INTO urls VALUES ('https://a.test/','A',2,?1,0)", [(1_700_000_000 + EPOCH_SHIFT) * 1_000_000]).unwrap();
        let db = rusqlite::Connection::open(dir.join("Login Data")).unwrap();
        db.execute_batch("CREATE TABLE logins (origin_url TEXT, username_value TEXT, password_value BLOB, blacklisted_by_user INTEGER);").unwrap();
        for (user, blob) in [("v10", encrypt(b"v10", b"peanuts", "one")), ("v11", encrypt(b"v11", b"keyring", "two"))] {
            db.execute("INSERT INTO logins VALUES ('https://a.test/login', ?1, ?2, 0)", rusqlite::params![user, blob]).unwrap();
        }
        let mut session = b"SNSS\x03\0\0\0".to_vec();
        session.extend(navigation(1, 0, "https://a.test/first"));
        session.extend(navigation(1, 1, "https://a.test/second"));
        session.extend(command(7, &[1i32.to_le_bytes(), 1i32.to_le_bytes()].concat()));
        session.extend(navigation(2, 0, "https://closed.test/"));
        session.extend(command(16, &2i32.to_le_bytes()));
        std::fs::write(dir.join("Sessions/Session_1"), session).unwrap();

        let found = detect(home.path());
        assert_eq!((found.len(), found[0].browser.as_str(), found[0].profile.as_str()), (1, "Brave", "Ada"));
        let h = read(&dir, "brave", Wanted { passwords: false, ..Wanted::default() });
        assert_eq!(h.bookmarks.iter().map(|b| b.folder.as_str()).collect::<Vec<_>>(), [BOOKMARKS_BAR, "F"]);
        assert_eq!(h.history[0].last, 1_700_000_000);
        assert_eq!(h.tabs, ["https://a.test/second"]);

        let (with_keyring, bad) = logins(&dir, || Some(b"keyring".to_vec())).unwrap();
        assert_eq!((with_keyring.len(), bad), (2, 0));
        assert_eq!(with_keyring[1].password, "two");
        let (without, bad) = logins(&dir, || None).unwrap();
        assert_eq!((without.len(), bad), (1, 1));
    }

    #[test]
    fn damaged_sessions_do_not_panic() {
        assert!(session_tabs(b"nope").is_err());
        assert!(session_tabs(b"SNSS\x03\0\0\0\xff\xff\x06").unwrap().is_empty());
        assert!(session_tabs(&[b"SNSS\x03\0\0\0".as_slice(), &command(6, &[1, 2, 3])].concat()).unwrap().is_empty());
    }
}
