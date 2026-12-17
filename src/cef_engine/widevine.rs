//! Widevine, the module that decrypts protected video and music.
//!
//! CEF ships without it and has neither a setting nor a switch to name one.
//! What it does have is Chromium's own Linux mechanism: before the sandbox
//! closes, a hint file in the user data folder says which `WidevineCdm` folder
//! to load. Chromium's component updater writes that file after downloading the
//! module, some minutes into a run, so it only works from the second start on.
//! Writing it before `initialize` with a copy that is already on disk makes
//! protected media work from the first one. Nothing is copied: Widevine may not
//! be redistributed, and a distribution's copy stays current by itself.
//!
//! Only the codecs of the CEF build can be played. The stock one has VP9, AV1,
//! Opus, FLAC and MP3; H.264 and AAC need `scripts/build-cef-proprietary.sh`.

use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use serde::Serialize;

use crate::profiles;

/// Chromium's name of the hint file, in `<user data>/WidevineCdm/`.
const HINT: &str = "latest-component-updated-widevine-cdm";

const PLATFORM: &str = if cfg!(target_arch = "aarch64") { "linux_arm64" } else { "linux_x64" };

/// Where browsers and packages put the module.
const SYSTEM: [&str; 10] = [
    "/opt/google/chrome/WidevineCdm",
    "/opt/google/chrome-beta/WidevineCdm",
    "/opt/brave.com/brave/WidevineCdm",
    "/opt/brave-bin/WidevineCdm",
    "/opt/microsoft/msedge/WidevineCdm",
    "/opt/vivaldi/WidevineCdm",
    "/usr/lib/chromium/WidevineCdm",
    "/usr/lib64/chromium-browser/WidevineCdm",
    "/usr/lib/chromium-browser/WidevineCdm",
    "/var/lib/widevine/WidevineCdm",
];

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Cdm {
    pub path: PathBuf,
    pub version: String,
}

static REGISTERED: OnceLock<Option<Cdm>> = OnceLock::new();

/// The module in `dir`, if it is a complete one for this machine.
pub fn read(dir: &Path) -> Option<Cdm> {
    let manifest = std::fs::read(dir.join("manifest.json")).ok()?;
    let manifest: serde_json::Value = serde_json::from_slice(&manifest).ok()?;
    let version = manifest.get("version")?.as_str()?.to_string();
    let library = dir.join("_platform_specific").join(PLATFORM).join("libwidevinecdm.so");
    library.is_file().then(|| Cdm { path: dir.to_path_buf(), version })
}

/// A folder that is the module, or holds one folder per version of it.
fn read_all(dir: &Path) -> Vec<Cdm> {
    let versions = std::fs::read_dir(dir).into_iter().flatten().flatten().map(|entry| entry.path());
    std::iter::once(dir.to_path_buf()).chain(versions).filter_map(|path| read(&path)).collect()
}

fn newest(found: impl IntoIterator<Item = Cdm>) -> Option<Cdm> {
    found.into_iter().max_by_key(|cdm| cdm.version.split('.').map(|part| part.parse().unwrap_or(0)).collect::<Vec<u32>>())
}

/// The user's choice if it is a module, otherwise the newest one on this
/// machine. `user_data` is Chromium's, where its component updater downloads to.
pub fn find(custom: &str, user_data: &Path) -> Option<Cdm> {
    let chosen = (!custom.is_empty()).then(|| newest(read_all(Path::new(custom)))).flatten();
    chosen.or_else(|| {
        let own = [profiles::data_root().join("WidevineCdm"), user_data.join("WidevineCdm")];
        newest(SYSTEM.iter().map(PathBuf::from).chain(own).flat_map(|dir| read_all(&dir)))
    })
}

fn write_hint(cdm: &Cdm, user_data: &Path) -> anyhow::Result<()> {
    let hint = serde_json::to_vec(&serde_json::json!({ "Path": cdm.path }))?;
    profiles::write_atomic(&user_data.join("WidevineCdm").join(HINT), &hint)
}

/// Point Chromium at a module, if there is one. Before `initialize`.
pub fn register(custom: &str, user_data: &Path) {
    let cdm = find(custom, user_data).filter(|cdm| {
        write_hint(cdm, user_data).inspect_err(|err| eprintln!("prism: cannot set up Widevine: {err:#}")).is_ok()
    });
    let _ = REGISTERED.set(cdm);
}

/// The module Chromium was given at this start.
pub fn registered() -> Option<&'static Cdm> {
    REGISTERED.get().and_then(Option::as_ref)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn install(dir: &Path, version: &str) {
        let library = dir.join("_platform_specific").join(PLATFORM);
        std::fs::create_dir_all(&library).unwrap();
        std::fs::write(library.join("libwidevinecdm.so"), b"").unwrap();
        std::fs::write(dir.join("manifest.json"), format!(r#"{{"version":"{version}"}}"#)).unwrap();
    }

    #[test]
    fn incomplete_folders_are_not_modules() {
        let temp = tempfile::tempdir().unwrap();
        assert_eq!(read(temp.path()), None);
        std::fs::write(temp.path().join("manifest.json"), r#"{"version":"1.0"}"#).unwrap();
        assert_eq!(read(temp.path()), None);
        install(temp.path(), "4.10.1.0");
        assert_eq!(read(temp.path()).unwrap().version, "4.10.1.0");
    }

    #[test]
    fn versions_are_compared_as_numbers() {
        let temp = tempfile::tempdir().unwrap();
        install(&temp.path().join("4.9.0.0"), "4.9.0.0");
        install(&temp.path().join("4.10.0.0"), "4.10.0.0");
        assert_eq!(newest(read_all(temp.path())).unwrap().version, "4.10.0.0");
    }

    #[test]
    fn the_users_folder_wins_and_is_written_to_the_hint_file() {
        let temp = tempfile::tempdir().unwrap();
        let chosen = temp.path().join("mine \"quoted\"");
        install(&chosen, "1.0");
        let cdm = find(chosen.to_str().unwrap(), temp.path()).unwrap();
        assert_eq!(cdm.path, chosen);
        write_hint(&cdm, temp.path()).unwrap();
        let hint: serde_json::Value = serde_json::from_slice(&std::fs::read(temp.path().join("WidevineCdm").join(HINT)).unwrap()).unwrap();
        assert_eq!(hint["Path"].as_str(), chosen.to_str());
    }
}
