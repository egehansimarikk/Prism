//! `.prism-backup`: one password-protected file with everything worth keeping.
//!
//! Layout: `PRISMBK1` · salt (16) · nonce (12) · AES-256-GCM ciphertext. The
//! key is Argon2id(password, salt) and the header is authenticated. Inside is
//! a ZIP with a database copy, the saved logins, and the userscript files.
//! Logins are stored apart from the database because there they are sealed
//! with a key that never leaves this computer's keyring.

use std::io::{Cursor, Read, Write};
use std::path::Path;

use aes_gcm::aead::{Aead, Payload};
use aes_gcm::{Aes256Gcm, KeyInit, Nonce};
use anyhow::{Context, Result, anyhow, bail};
use argon2::{Algorithm, Argon2, Params, Version};
use serde::{Deserialize, Serialize};

use super::{Profile, Profiles, write_atomic};
use crate::storage::db::Database;
use crate::vault::{Login, Vault, random};

const MAGIC: &[u8; 8] = b"PRISMBK1";
const SALT: usize = 16;
const NONCE: usize = 12;
const HEADER: usize = MAGIC.len() + SALT + NONCE;
/// Refuse to unpack more than this (a damaged or hostile file).
const MAX_UNPACKED: u64 = 2 << 30;

#[derive(Serialize, Deserialize)]
struct Manifest {
    version: u32,
    prism: String,
    created_at: i64,
    name: String,
    avatar: String,
    color: String,
}

fn derive(password: &str, salt: &[u8]) -> Result<[u8; 32]> {
    let params = Params::new(64 * 1024, 3, 1, Some(32)).map_err(|e| anyhow!("{e}"))?;
    let mut key = [0u8; 32];
    Argon2::new(Algorithm::Argon2id, Version::V0x13, params)
        .hash_password_into(password.as_bytes(), salt, &mut key)
        .map_err(|e| anyhow!("{e}"))?;
    Ok(key)
}

pub fn seal(password: &str, plain: &[u8]) -> Result<Vec<u8>> {
    if password.chars().count() < 8 {
        bail!("Use a password with at least 8 characters.");
    }
    let mut out = MAGIC.to_vec();
    out.extend(random::<SALT>()?);
    out.extend(random::<NONCE>()?);
    let key = derive(password, &out[MAGIC.len()..MAGIC.len() + SALT])?;
    let cipher = Aes256Gcm::new(&key.into());
    let sealed = cipher
        .encrypt(Nonce::from_slice(&out[MAGIC.len() + SALT..HEADER]), Payload { msg: plain, aad: &out[..HEADER] })
        .map_err(|_| anyhow!("encryption failed"))?;
    out.extend(sealed);
    Ok(out)
}

pub fn unseal(password: &str, file: &[u8]) -> Result<Vec<u8>> {
    if file.len() < HEADER || &file[..MAGIC.len()] != MAGIC {
        bail!("This is not a Prism backup.");
    }
    let key = derive(password, &file[MAGIC.len()..MAGIC.len() + SALT])?;
    Aes256Gcm::new(&key.into())
        .decrypt(Nonce::from_slice(&file[MAGIC.len() + SALT..HEADER]), Payload { msg: &file[HEADER..], aad: &file[..HEADER] })
        .map_err(|_| anyhow!("The password is wrong, or the file is damaged."))
}

/// Write a backup of the open profile to `target`.
pub fn export(profile: &Profile, dir: &Path, db: &Database, vault: &Vault, password: &str, target: &Path) -> Result<()> {
    let copy = dir.join(".backup.db");
    let _ = std::fs::remove_file(&copy);
    db.copy_to(&copy)?;
    let database = (|| {
        Database::open(&copy)?.strip_secrets()?;
        Ok::<_, anyhow::Error>(std::fs::read(&copy)?)
    })();
    for suffix in ["", "-wal", "-shm"] {
        let _ = std::fs::remove_file(dir.join(format!(".backup.db{suffix}")));
    }
    let manifest = Manifest {
        version: 1,
        prism: env!("CARGO_PKG_VERSION").into(),
        created_at: crate::storage::db::now(),
        name: profile.name.clone(),
        avatar: profile.avatar.clone(),
        color: profile.color.clone(),
    };
    let mut zip = zip::ZipWriter::new(Cursor::new(Vec::new()));
    let options = zip::write::SimpleFileOptions::default();
    let mut add = |name: &str, bytes: &[u8]| -> Result<()> {
        zip.start_file(name, options)?;
        zip.write_all(bytes)?;
        Ok(())
    };
    add("manifest.json", &serde_json::to_vec(&manifest)?)?;
    add("prism.db", &database?)?;
    add("logins.json", &serde_json::to_vec(&vault.export(db)?)?)?;
    let mut files = Vec::new();
    collect(&dir.join("userscripts"), "userscripts", &mut files)?;
    collect(&dir.join("wallpaper"), "wallpaper", &mut files)?; // the layout before 0.3
    for ext in ["png", "jpg", "webp"] {
        let name = format!("wallpaper.{ext}");
        if dir.join(&name).is_file() {
            files.push((name.clone(), dir.join(name)));
        }
    }
    if profile.custom_avatar.is_some() && dir.join(super::avatar::FILE).is_file() {
        files.push((super::avatar::FILE.into(), dir.join(super::avatar::FILE)));
    }
    for (name, path) in files {
        add(&name, &std::fs::read(path)?)?;
    }
    let plain = zip.finish()?.into_inner();
    write_atomic(target, &seal(password, &plain)?)
}

/// `wallpaper.<png|jpg|webp>` at the top of the profile.
fn is_wallpaper_file(path: &Path) -> bool {
    path.components().count() == 1 && path.file_stem().is_some_and(|s| s == "wallpaper")
        && path.extension().is_some_and(|e| ["png", "jpg", "webp"].iter().any(|x| e == *x))
}

fn collect(dir: &Path, prefix: &str, out: &mut Vec<(String, std::path::PathBuf)>) -> Result<()> {
    let Ok(entries) = std::fs::read_dir(dir) else { return Ok(()) };
    for entry in entries.flatten() {
        let name = format!("{prefix}/{}", entry.file_name().to_string_lossy());
        if entry.file_type()?.is_dir() {
            collect(&entry.path(), &name, out)?;
        } else {
            out.push((name, entry.path()));
        }
    }
    Ok(())
}

/// Restore a backup into a new profile and return it.
pub fn import(profiles: &Profiles, password: &str, file: &[u8]) -> Result<Profile> {
    let plain = unseal(password, file)?;
    let mut zip = zip::ZipArchive::new(Cursor::new(plain)).context("the backup is damaged")?;
    let total: u64 = (0..zip.len()).filter_map(|i| zip.by_index(i).ok().map(|f| f.size())).sum();
    if total > MAX_UNPACKED {
        bail!("The backup is implausibly large.");
    }
    let mut read = |name: &str| -> Result<Vec<u8>> {
        let mut out = Vec::new();
        zip.by_name(name).with_context(|| format!("the backup has no {name}"))?.read_to_end(&mut out)?;
        Ok(out)
    };
    let manifest: Manifest = serde_json::from_slice(&read("manifest.json")?)?;
    if manifest.version > 1 {
        bail!("This backup was made by a newer Prism.");
    }
    let database = read("prism.db")?;
    let avatar = read(super::avatar::FILE).ok();
    let logins: Vec<Login> = serde_json::from_slice(&read("logins.json")?)?;
    let profile = profiles.create(&manifest.name, &manifest.avatar, &manifest.color)?;
    let dir = profiles.dir(&profile.id);
    let restore = || -> Result<()> {
        std::fs::write(dir.join("prism.db"), database)?;
        for index in 0..zip.len() {
            let mut entry = zip.by_index(index)?;
            let Some(path) = entry.enclosed_name() else { continue };
            if !entry.is_file() || !(path.starts_with("userscripts") || path.starts_with("wallpaper") || is_wallpaper_file(&path)) {
                continue;
            }
            let target = dir.join(path);
            if let Some(parent) = target.parent() {
                std::fs::create_dir_all(parent)?;
            }
            std::io::copy(&mut entry, &mut std::fs::File::create(target)?)?;
        }
        if let Some(bytes) = &avatar {
            // Re-encoded on the way in, so a hostile file cannot end up as the picture.
            let _ = profiles.set_avatar_bytes(&profile.id, bytes);
        }
        let db = Database::open(&dir.join("prism.db"))?;
        let vault = Vault::new(&profile.id, &dir, &db);
        vault.import(&db, &logins)?;
        Ok(())
    };
    if let Err(err) = restore() {
        let _ = profiles.delete(&profile.id);
        return Err(err);
    }
    Ok(profiles.get(&profile.id).unwrap_or(profile))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sealing_needs_the_right_password_and_an_intact_file() {
        let sealed = seal("correct horse", b"secret data").unwrap();
        assert_eq!(unseal("correct horse", &sealed).unwrap(), b"secret data");
        assert!(unseal("wrong horse", &sealed).is_err());
        let mut damaged = sealed.clone();
        *damaged.last_mut().unwrap() ^= 1;
        assert!(unseal("correct horse", &damaged).is_err());
        assert!(unseal("correct horse", b"hello").is_err());
        assert!(seal("short", b"x").is_err());
        assert!(!sealed.windows(6).any(|w| w == b"secret"));
    }

    #[test]
    fn a_backup_without_a_picture_restores_without_one() {
        let root = tempfile::tempdir().unwrap();
        let profiles = Profiles::open(root.path().to_path_buf());
        let source = profiles.create("Plain", "", "").unwrap();
        let dir = profiles.dir(&source.id);
        let db = Database::open(&dir.join("prism.db")).unwrap();
        let vault = Vault::in_file(&dir, &db);
        let file = root.path().join("p.prism-backup");
        export(&source, &dir, &db, &vault, "correct horse", &file).unwrap();
        let restored = import(&profiles, "correct horse", &std::fs::read(&file).unwrap()).unwrap();
        assert!(restored.custom_avatar.is_none() && !profiles.avatar_path(&restored.id).exists());
    }

    #[test]
    fn a_backup_restores_into_a_new_profile() {
        let root = tempfile::tempdir().unwrap();
        let profiles = Profiles::open(root.path().to_path_buf());
        let source = profiles.create("Home", "", "").unwrap();
        let dir = profiles.dir(&source.id);
        let db = Database::open(&dir.join("prism.db")).unwrap();
        db.add_bookmark("B", "https://b.test/", "Bookmarks Bar").unwrap();
        db.set_setting("pinned", "[1]").unwrap();
        let vault = Vault::in_file(&dir, &db);
        vault.save(&db, "https://b.test", "me", "hunter2").unwrap();
        let mut picture = image::RgbaImage::from_pixel(120, 80, image::Rgba([10, 200, 30, 255]));
        picture.put_pixel(0, 0, image::Rgba([1, 2, 3, 255]));
        let mut encoded = Vec::new();
        picture.write_to(&mut Cursor::new(&mut encoded), image::ImageFormat::Png).unwrap();
        profiles.set_avatar_bytes(&source.id, &encoded).unwrap();
        let source = profiles.get(&source.id).unwrap();
        std::fs::create_dir_all(dir.join("userscripts/scripts")).unwrap();
        std::fs::write(dir.join("userscripts/scripts/a.user.js"), "1").unwrap();

        let file = root.path().join("x.prism-backup");
        export(&source, &dir, &db, &vault, "correct horse", &file).unwrap();
        let bytes = std::fs::read(&file).unwrap();
        assert!(import(&profiles, "wrong password", &bytes).is_err());
        assert_eq!(profiles.list().len(), 2, "a failed import leaves nothing behind");

        let restored = import(&profiles, "correct horse", &bytes).unwrap();
        assert_ne!(restored.id, source.id);
        let dir = profiles.dir(&restored.id);
        let db = Database::open(&dir.join("prism.db")).unwrap();
        assert_eq!(db.list_bookmarks("").unwrap()[0].url, "https://b.test/");
        assert_eq!(db.setting("pinned").unwrap().as_deref(), Some("[1]"));
        assert!(dir.join("userscripts/scripts/a.user.js").exists());
        assert_eq!(restored.custom_avatar.as_deref(), Some("avatar.png"));
        assert_eq!(std::fs::read(profiles.avatar_path(&restored.id)).unwrap(), std::fs::read(profiles.avatar_path(&source.id)).unwrap());
        assert_eq!(profiles.load_avatar(&restored.id).unwrap(), profiles.load_avatar(&source.id).unwrap());
        assert_eq!(profiles.get(&restored.id).unwrap().custom_avatar.as_deref(), Some("avatar.png"));
        let vault = Vault::new(&restored.id, &dir, &db);
        assert_eq!(vault.export(&db).unwrap()[0].password, "hunter2");
    }
}
