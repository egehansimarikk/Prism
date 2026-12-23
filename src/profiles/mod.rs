//! Profiles: separate people or purposes, each with its own folder under
//! `~/.local/share/prism/profiles/<id>/` (database, Chromium data,
//! userscripts, extensions, filter cache).
//!
//! A profile window is its own process started with `--profile <id>`, so
//! several can be open side by side without sharing anything.

pub mod avatar;
pub mod backup;

use std::path::{Path, PathBuf};

use anyhow::{Context, Result, anyhow, bail};
use serde::{Deserialize, Serialize};

pub const DEFAULT_ID: &str = "default";
pub const COLORS: [&str; 8] = ["#6750A4", "#0061A4", "#006A6A", "#006E1C", "#8B5000", "#BA1A1A", "#B4006A", "#5D5D6B"];
pub const AVATARS: [&str; 12] = ["🦊", "🐼", "🦉", "🐙", "🦁", "🐧", "🚀", "🎧", "📚", "💼", "🎮", "🌿"];

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Profile {
    pub id: String,
    pub name: String,
    pub avatar: String,
    pub color: String,
    /// File name of the uploaded picture inside the profile folder, when one is set.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub custom_avatar: Option<String>,
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct Registry {
    profiles: Vec<Profile>,
    #[serde(default)]
    last_used: String,
}

/// The profile folders and their registry (`profiles.json`).
#[derive(Debug, Clone)]
pub struct Profiles {
    root: PathBuf,
}

pub fn data_root() -> PathBuf {
    dirs::data_dir().unwrap_or_else(|| PathBuf::from(".local/share")).join("prism")
}

/// Write via a temporary file and `rename(2)`.
pub fn write_atomic(path: &Path, bytes: &[u8]) -> Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).with_context(|| format!("cannot create {}", dir.display()))?;
    }
    let tmp = path.with_extension("tmp");
    std::fs::write(&tmp, bytes).with_context(|| format!("cannot write {}", tmp.display()))?;
    std::fs::rename(&tmp, path).with_context(|| format!("cannot replace {}", path.display()))
}

fn clean_name(name: &str) -> Result<String> {
    let name: String = name.trim().chars().filter(|c| !c.is_control()).take(40).collect();
    if name.is_empty() { bail!("A profile needs a name.") } else { Ok(name) }
}

impl Profiles {
    pub fn open(root: PathBuf) -> Self {
        Self { root }
    }

    fn registry_path(&self) -> PathBuf {
        self.root.join("profiles.json")
    }

    fn registry(&self) -> Registry {
        let mut registry: Registry =
            std::fs::read(self.registry_path()).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default();
        registry.profiles.retain(|p| valid_id(&p.id));
        if !registry.profiles.iter().any(|p| p.id == DEFAULT_ID) {
            registry.profiles.insert(
                0,
                Profile { id: DEFAULT_ID.into(), name: "Personal".into(), avatar: AVATARS[0].into(), color: COLORS[0].into(), custom_avatar: None },
            );
        }
        // A picture that is gone from disk is no picture.
        for profile in &mut registry.profiles {
            if profile.custom_avatar.is_some() && !self.avatar_path(&profile.id).is_file() {
                profile.custom_avatar = None;
            }
        }
        registry
    }

    fn save(&self, registry: &Registry) -> Result<()> {
        write_atomic(&self.registry_path(), &serde_json::to_vec_pretty(registry)?)
    }

    pub fn list(&self) -> Vec<Profile> {
        self.registry().profiles
    }

    pub fn get(&self, id: &str) -> Option<Profile> {
        self.list().into_iter().find(|p| p.id == id)
    }

    /// The profile to open when none is named.
    pub fn last_used(&self) -> Profile {
        let registry = self.registry();
        let wanted = registry.profiles.iter().position(|p| p.id == registry.last_used).unwrap_or(0);
        registry.profiles.into_iter().nth(wanted).expect("the default profile always exists")
    }

    pub fn set_last_used(&self, id: &str) -> Result<()> {
        let mut registry = self.registry();
        registry.last_used = id.into();
        self.save(&registry)
    }

    pub fn dir(&self, id: &str) -> PathBuf {
        self.root.join(id)
    }

    pub fn create(&self, name: &str, avatar: &str, color: &str) -> Result<Profile> {
        let name = clean_name(name)?;
        let mut registry = self.registry();
        let mut base: String = name.to_lowercase().chars().filter(char::is_ascii_alphanumeric).take(20).collect();
        if base.is_empty() {
            base = "profile".into();
        }
        let id = (1..)
            .map(|n| if n == 1 { base.clone() } else { format!("{base}-{n}") })
            .find(|id| !registry.profiles.iter().any(|p| p.id == *id) && !self.dir(id).exists())
            .ok_or_else(|| anyhow!("no free profile id"))?;
        let profile = Profile { id, name, avatar: pick(avatar, &AVATARS), color: pick(color, &COLORS), custom_avatar: None };
        std::fs::create_dir_all(self.dir(&profile.id))?;
        registry.profiles.push(profile.clone());
        self.save(&registry)?;
        Ok(profile)
    }

    pub fn update(&self, id: &str, name: &str, avatar: &str, color: &str) -> Result<()> {
        let name = clean_name(name)?;
        let mut registry = self.registry();
        let profile = registry.profiles.iter_mut().find(|p| p.id == id).ok_or_else(|| anyhow!("The profile no longer exists."))?;
        (profile.name, profile.avatar, profile.color) = (name, pick(avatar, &AVATARS), pick(color, &COLORS));
        self.save(&registry)
    }

    /// Delete a profile and everything in it. Refused while it is open.
    pub fn delete(&self, id: &str) -> Result<()> {
        if id == DEFAULT_ID {
            bail!("The first profile cannot be deleted.");
        }
        let mut registry = self.registry();
        if !registry.profiles.iter().any(|p| p.id == id) {
            bail!("The profile no longer exists.");
        }
        if self.in_use(id) {
            bail!("Close this profile's window first.");
        }
        registry.profiles.retain(|p| p.id != id);
        self.save(&registry)?;
        let dir = self.dir(id);
        if dir.exists() {
            std::fs::remove_dir_all(&dir).with_context(|| format!("cannot delete {}", dir.display()))?;
        }
        Ok(())
    }

    /// Chromium holds a `SingletonLock` symlink (`host-pid`) while a profile is open.
    pub fn in_use(&self, id: &str) -> bool {
        std::fs::read_link(self.dir(id).join("chromium").join("SingletonLock"))
            .ok()
            .and_then(|t| t.to_string_lossy().rsplit('-').next().and_then(|pid| pid.parse::<u32>().ok()))
            .is_some_and(|pid| Path::new(&format!("/proc/{pid}")).exists())
    }
}

fn valid_id(id: &str) -> bool {
    !id.is_empty() && id.len() <= 40 && id.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
}

fn pick(value: &str, allowed: &[&str]) -> String {
    allowed.iter().find(|a| **a == value).unwrap_or(&allowed[0]).to_string()
}

/// Open a profile in a window of its own.
pub fn launch(id: &str) -> Result<()> {
    let exe = crate::system::updater::current_exe_path().context("cannot find the Prism executable")?;
    std::process::Command::new(exe)
        .arg(format!("--profile={id}"))
        .stdin(std::process::Stdio::null())
        .spawn()
        .context("cannot start another Prism")?;
    Ok(())
}

/// Copy data of Prism versions without profiles into the default profile.
/// The old files stay where they are.
pub fn adopt_legacy_data(data: &Path, profile: &Path) -> Result<()> {
    let target = profile.join("prism.db");
    let old = data.join("prism.db");
    crate::storage::db::make_private(&old);
    if target.exists() || !old.exists() {
        return Ok(());
    }
    std::fs::create_dir_all(profile)?;
    crate::storage::db::Database::open(&old)?.copy_to(&target)?;
    for (from, to) in [("extensions/scripts", "userscripts/scripts"), ("extensions/styles", "userscripts/styles"),
        ("extensions/requires", "userscripts/requires"), ("extensions/resources", "userscripts/resources")]
    {
        copy_dir(&data.join(from), &profile.join(to))?;
    }
    Ok(())
}

pub fn copy_dir(from: &Path, to: &Path) -> Result<()> {
    let Ok(entries) = std::fs::read_dir(from) else { return Ok(()) };
    std::fs::create_dir_all(to)?;
    for entry in entries.flatten() {
        let target = to.join(entry.file_name());
        if entry.file_type()?.is_dir() {
            copy_dir(&entry.path(), &target)?;
        } else {
            std::fs::copy(entry.path(), target)?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn profiles_are_created_renamed_and_deleted() {
        let dir = tempfile::tempdir().unwrap();
        let p = Profiles::open(dir.path().to_path_buf());
        assert_eq!(p.list().len(), 1);
        let work = p.create(" Work ", "💼", COLORS[1]).unwrap();
        assert_eq!((work.id.as_str(), work.name.as_str()), ("work", "Work"));
        assert_eq!(p.create("Work", "bogus", "bogus").unwrap().id, "work-2");
        assert!(p.create("  ", "", "").is_err());
        p.update("work", "Job", AVATARS[2], COLORS[2]).unwrap();
        assert_eq!(p.get("work").unwrap().name, "Job");
        p.set_last_used("work").unwrap();
        assert_eq!(p.last_used().id, "work");
        p.delete("work").unwrap();
        assert!(!p.dir("work").exists());
        assert_eq!(p.last_used().id, DEFAULT_ID);
        assert!(p.delete(DEFAULT_ID).is_err());
    }

    #[test]
    fn what_an_older_version_left_is_made_private() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let (old, profile) = (dir.path().join("prism.db"), dir.path().join("default"));
        drop(crate::storage::db::Database::open(&old).unwrap());
        for already_adopted in [false, true] {
            std::fs::set_permissions(&old, std::fs::Permissions::from_mode(0o644)).unwrap();
            adopt_legacy_data(dir.path(), &profile).unwrap();
            for file in [&old, &profile.join("prism.db")] {
                assert_eq!(std::fs::metadata(file).unwrap().permissions().mode() & 0o777, 0o600, "{} {already_adopted}", file.display());
            }
        }
    }

    #[test]
    fn ids_cannot_leave_the_profiles_folder() {
        assert!(valid_id("work-2"));
        assert!(!valid_id("../x") && !valid_id("") && !valid_id("A"));
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("profiles.json"), r#"{"profiles":[{"id":"../../etc","name":"x","avatar":"","color":""}]}"#).unwrap();
        assert_eq!(Profiles::open(dir.path().into()).list().len(), 1);
    }

    #[test]
    fn a_dead_lock_does_not_block_deletion() {
        let dir = tempfile::tempdir().unwrap();
        let p = Profiles::open(dir.path().to_path_buf());
        let x = p.create("X", "", "").unwrap();
        let lock = p.dir(&x.id).join("chromium");
        std::fs::create_dir_all(&lock).unwrap();
        std::os::unix::fs::symlink(format!("host-{}", std::process::id()), lock.join("SingletonLock")).unwrap();
        assert!(p.delete(&x.id).is_err());
        std::fs::remove_file(lock.join("SingletonLock")).unwrap();
        std::os::unix::fs::symlink("host-4000000000", lock.join("SingletonLock")).unwrap();
        p.delete(&x.id).unwrap();
    }
}
