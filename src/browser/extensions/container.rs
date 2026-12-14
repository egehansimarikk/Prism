//! Layer 3: Chromium extensions in the compatibility container.
//!
//! WebKitGTK cannot run WebExtensions, but the container is a persistent
//! Chromium profile: anything installed there from the Chrome Web Store stays
//! installed. This module adds unpacked extensions: a folder is validated
//! ([`read_manifest`]), copied into Prism's own directory ([`copy_extension`],
//! so later edits or deletion of the original do not break the container),
//! and passed to the runtime with `--load-extension`.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, anyhow, bail};
use serde_json::Value;
use sha2::Digest;

/// Copies larger than this are refused (an unpacked extension is a few MB).
const MAX_COPY_BYTES: u64 = 256 << 20;
const MAX_COPY_FILES: usize = 20_000;

/// What the add dialog shows.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ManifestInfo {
    pub name: String,
    pub version: String,
    pub manifest_version: i64,
    pub description: String,
    pub permissions: Vec<String>,
    pub host_permissions: Vec<String>,
}

/// `__MSG_key__` → the default locale's message (keys are case-insensitive).
fn localize(text: &str, messages: &HashMap<String, String>) -> String {
    match text.strip_prefix("__MSG_").and_then(|t| t.strip_suffix("__")) {
        Some(key) => messages.get(&key.to_ascii_lowercase()).cloned().unwrap_or_else(|| text.to_string()),
        None => text.to_string(),
    }
}

fn messages(dir: &Path, manifest: &Value) -> HashMap<String, String> {
    let locale = manifest["default_locale"].as_str().unwrap_or("en");
    let path = dir.join("_locales").join(locale).join("messages.json");
    let Ok(text) = std::fs::read_to_string(path) else {
        return HashMap::new();
    };
    let Ok(Value::Object(map)) = serde_json::from_str::<Value>(text.trim_start_matches('\u{feff}')) else {
        return HashMap::new();
    };
    map.into_iter().filter_map(|(k, v)| Some((k.to_ascii_lowercase(), v["message"].as_str()?.to_string()))).collect()
}

fn strings(v: &Value) -> Vec<String> {
    v.as_array().map(|a| a.iter().filter_map(|x| x.as_str().map(str::to_string)).collect()).unwrap_or_default()
}

/// Validate `dir/manifest.json` (Manifest V2 or V3).
pub fn read_manifest(dir: &Path) -> Result<ManifestInfo> {
    let path = dir.join("manifest.json");
    let text = std::fs::read_to_string(&path).with_context(|| format!("{} has no manifest.json", dir.display()))?;
    let manifest: Value = serde_json::from_str(text.trim_start_matches('\u{feff}')).context("manifest.json is not valid JSON")?;
    let version_number = manifest["manifest_version"].as_i64().ok_or_else(|| anyhow!("manifest.json has no manifest_version"))?;
    if !matches!(version_number, 2 | 3) {
        bail!("Manifest version {version_number} is not supported.");
    }
    let messages = messages(dir, &manifest);
    let name = manifest["name"]
        .as_str()
        .map(|n| localize(n, &messages))
        .filter(|n| !n.trim().is_empty())
        .ok_or_else(|| anyhow!("manifest.json has no name"))?;
    let version = manifest["version"].as_str().filter(|v| !v.is_empty()).ok_or_else(|| anyhow!("manifest.json has no version"))?;
    let mut permissions = strings(&manifest["permissions"]);
    let mut host_permissions = strings(&manifest["host_permissions"]);
    if version_number == 2 {
        // MV2 mixes host patterns into `permissions`.
        let (hosts, apis): (Vec<String>, Vec<String>) = permissions.into_iter().partition(|p| p.contains("://") || p == "<all_urls>");
        permissions = apis;
        host_permissions.extend(hosts);
    }
    for script in manifest["content_scripts"].as_array().into_iter().flatten() {
        host_permissions.extend(strings(&script["matches"]));
    }
    host_permissions.sort();
    host_permissions.dedup();
    Ok(ManifestInfo {
        name: name.trim().to_string(),
        version: version.to_string(),
        manifest_version: version_number,
        description: manifest["description"].as_str().map(|d| localize(d, &messages)).unwrap_or_default(),
        permissions,
        host_permissions,
    })
}

/// Lines for the add dialog: what the extension may access.
pub fn describe_permissions(info: &ManifestInfo) -> Vec<(String, u8)> {
    let mut out = Vec::new();
    let broad = info.host_permissions.iter().any(|h| matches!(h.as_str(), "<all_urls>" | "*://*/*" | "http://*/*" | "https://*/*"));
    if broad {
        out.push(("Can read and change all your data on all websites (in the container)".to_string(), 2));
    } else if !info.host_permissions.is_empty() {
        let mut hosts: Vec<String> = info.host_permissions.iter().take(4).cloned().collect();
        if info.host_permissions.len() > 4 {
            hosts.push(format!("+{} more", info.host_permissions.len() - 4));
        }
        out.push((format!("Can read and change data on {}", hosts.join(", ")), 1));
    }
    const SENSITIVE: &[(&str, &str)] = &[
        ("cookies", "Can read cookies"),
        ("history", "Can read your browsing history in the container"),
        ("tabs", "Can see the open tabs and their addresses"),
        ("webRequest", "Can watch network requests"),
        ("declarativeNetRequest", "Can block or change network requests"),
        ("nativeMessaging", "Can talk to programs on your computer"),
        ("downloads", "Can manage downloads"),
        ("clipboardRead", "Can read the clipboard"),
        ("debugger", "Can debug pages (full access)"),
        ("proxy", "Can change the proxy"),
        ("management", "Can manage other extensions"),
    ];
    for (perm, text) in SENSITIVE {
        if info.permissions.iter().any(|p| p == perm) {
            let level = if matches!(*perm, "nativeMessaging" | "debugger" | "proxy" | "management") { 2 } else { 1 };
            out.push((text.to_string(), level));
        }
    }
    if out.is_empty() {
        out.push(("Asks for no special permissions".to_string(), 0));
    }
    out.push((format!("Manifest V{}", info.manifest_version), 0));
    out
}

/// A filesystem-safe folder name for `name` from `source`.
pub fn dir_name(name: &str, source: &Path) -> String {
    let slug: String = name
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c.to_ascii_lowercase() } else { '-' })
        .collect::<String>()
        .split('-')
        .filter(|s| !s.is_empty())
        .take(6)
        .collect::<Vec<_>>()
        .join("-");
    let hash = sha2::Sha256::digest(source.to_string_lossy().as_bytes());
    let short: String = hash.iter().take(4).map(|b| format!("{b:02x}")).collect();
    format!("{}-{short}", if slug.is_empty() { "extension" } else { &slug })
}

/// Copy the extension folder `src` to `root/name` (symlinks are not followed;
/// an existing copy is replaced only once the new one is complete).
pub fn copy_extension(src: &Path, root: &Path, name: &str) -> Result<PathBuf> {
    std::fs::create_dir_all(root).with_context(|| format!("cannot create {}", root.display()))?;
    let dest = root.join(name);
    let tmp = root.join(format!(".{name}.partial"));
    let _ = std::fs::remove_dir_all(&tmp);
    let mut bytes = 0u64;
    let mut files = 0usize;
    let result = copy_tree(src, &tmp, &mut bytes, &mut files);
    if let Err(err) = result {
        let _ = std::fs::remove_dir_all(&tmp);
        return Err(err);
    }
    if dest.exists() {
        std::fs::remove_dir_all(&dest).with_context(|| format!("cannot replace {}", dest.display()))?;
    }
    std::fs::rename(&tmp, &dest).with_context(|| format!("cannot move into {}", dest.display()))?;
    Ok(dest)
}

fn copy_tree(src: &Path, dest: &Path, bytes: &mut u64, files: &mut usize) -> Result<()> {
    std::fs::create_dir_all(dest)?;
    for entry in std::fs::read_dir(src).with_context(|| format!("cannot read {}", src.display()))? {
        let entry = entry?;
        let kind = entry.file_type()?;
        let name = entry.file_name();
        if name == ".git" || name == "node_modules" {
            continue;
        }
        let target = dest.join(&name);
        if kind.is_symlink() {
            continue;
        } else if kind.is_dir() {
            copy_tree(&entry.path(), &target, bytes, files)?;
        } else if kind.is_file() {
            *files += 1;
            *bytes += entry.metadata()?.len();
            if *files > MAX_COPY_FILES || *bytes > MAX_COPY_BYTES {
                bail!("The folder is too large for an extension (over {} MB or {} files).", MAX_COPY_BYTES >> 20, MAX_COPY_FILES);
            }
            std::fs::copy(entry.path(), &target).with_context(|| format!("cannot copy {}", entry.path().display()))?;
        }
    }
    Ok(())
}

/// An extension installed inside the container profile (e.g. from the Web Store).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProfileExtension {
    pub id: String,
    pub name: String,
    pub version: String,
}

/// Read-only list of `<profile>/Default/Extensions/<id>/<version>/manifest.json`.
pub fn profile_extensions(profile: &Path) -> Vec<ProfileExtension> {
    let mut out = Vec::new();
    let Ok(ids) = std::fs::read_dir(profile.join("Default").join("Extensions")) else {
        return out;
    };
    for id_entry in ids.flatten() {
        let id = id_entry.file_name().to_string_lossy().into_owned();
        if id == "Temp" {
            continue;
        }
        let Ok(versions) = std::fs::read_dir(id_entry.path()) else {
            continue;
        };
        // The newest version folder wins.
        let mut dirs: Vec<PathBuf> = versions.flatten().map(|v| v.path()).filter(|p| p.join("manifest.json").is_file()).collect();
        dirs.sort();
        if let Some(info) = dirs.last().and_then(|d| read_manifest(d).ok()) {
            out.push(ProfileExtension { id, name: info.name, version: info.version });
        }
    }
    out.sort_by_key(|e| e.name.to_ascii_lowercase());
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write(dir: &Path, rel: &str, text: &str) {
        let p = dir.join(rel);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, text).unwrap();
    }

    #[test]
    fn manifest_copy_and_profile() {
        let tmp = tempfile::tempdir().unwrap();
        let src = tmp.path().join("src");
        write(
            &src,
            "manifest.json",
            r#"{"manifest_version":3,"name":"__MSG_appName__","version":"1.2","default_locale":"en",
            "permissions":["storage","cookies"],"host_permissions":["https://a.test/*"],
            "content_scripts":[{"matches":["https://b.test/*"],"js":["c.js"]}]}"#,
        );
        write(&src, "_locales/en/messages.json", r#"{"appName":{"message":"Dark Reader Test"}}"#);
        write(&src, "c.js", "console.log(1)");
        write(&src, ".git/HEAD", "x");
        std::os::unix::fs::symlink("/etc/passwd", src.join("link")).unwrap();

        let info = read_manifest(&src).unwrap();
        assert_eq!((info.name.as_str(), info.version.as_str(), info.manifest_version), ("Dark Reader Test", "1.2", 3));
        assert_eq!(info.host_permissions, vec!["https://a.test/*", "https://b.test/*"]);
        let lines = describe_permissions(&info);
        assert!(lines.iter().any(|(t, l)| t == "Can read cookies" && *l == 1));

        let name = dir_name(&info.name, &src);
        assert!(name.starts_with("dark-reader-test-"));
        let root = tmp.path().join("root");
        let dest = copy_extension(&src, &root, &name).unwrap();
        assert!(dest.join("c.js").is_file() && dest.join("_locales/en/messages.json").is_file());
        assert!(!dest.join("link").exists(), "symlinks are not copied");
        assert!(!dest.join(".git").exists());
        // Re-adding replaces the copy.
        write(&src, "c.js", "console.log(2)");
        copy_extension(&src, &root, &name).unwrap();
        assert_eq!(std::fs::read_to_string(dest.join("c.js")).unwrap(), "console.log(2)");

        write(&tmp.path().join("bad"), "manifest.json", r#"{"manifest_version":1,"name":"x","version":"1"}"#);
        assert!(read_manifest(&tmp.path().join("bad")).is_err());
        assert!(read_manifest(&tmp.path().join("none")).is_err());

        let profile = tmp.path().join("profile");
        write(
            &profile,
            "Default/Extensions/abcdef/1.0_0/manifest.json",
            r#"{"manifest_version":2,"name":"Old","version":"1.0","permissions":["<all_urls>"]}"#,
        );
        write(&profile, "Default/Extensions/abcdef/1.1_0/manifest.json", r#"{"manifest_version":2,"name":"uBlock Test","version":"1.1"}"#);
        let list = profile_extensions(&profile);
        assert_eq!(list, vec![ProfileExtension { id: "abcdef".into(), name: "uBlock Test".into(), version: "1.1".into() }]);
    }
}
