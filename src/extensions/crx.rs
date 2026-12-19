//! CRX3 packages: signature check, unpacking, and the small changes an
//! extension needs to work in Prism.

use std::io::{Cursor, Read};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use rsa::pkcs1v15::{Signature, VerifyingKey};
use rsa::pkcs8::DecodePublicKey;
use rsa::signature::Verifier;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

/// Limits against decompression bombs.
const MAX_UNPACKED: u64 = 1 << 30;
const MAX_FILES: usize = 50_000;

pub const SHIM: &str = "prism-shim.js";
const SHIM_SOURCE: &str = include_str!("shim.js");
/// How the shim's requests are named in a content security policy.
const BRIDGE_SOURCE: &str = "prism-bridge:";

pub struct Package<'a> {
    pub public_key: Vec<u8>,
    pub zip: &'a [u8],
}

/// Chromium's id for a public key: 16 bytes of its SHA-256, as letters a–p.
pub fn id_of(public_key: &[u8]) -> String {
    letters(&Sha256::digest(public_key)[..16])
}

fn letters(bytes: &[u8]) -> String {
    bytes.iter().flat_map(|b| [b >> 4, b & 15]).map(|n| char::from(b'a' + n)).collect()
}

pub fn valid_id(id: &str) -> bool {
    id.len() == 32 && id.bytes().all(|b| (b'a'..=b'p').contains(&b))
}

/// The length-delimited fields of a protobuf message.
fn fields(mut data: &[u8]) -> Result<Vec<(u64, &[u8])>> {
    fn varint(data: &mut &[u8]) -> Result<u64> {
        let mut value = 0u64;
        for shift in (0..64).step_by(7) {
            let (&byte, rest) = data.split_first().context("truncated header")?;
            *data = rest;
            value |= u64::from(byte & 0x7f) << shift;
            if byte & 0x80 == 0 {
                return Ok(value);
            }
        }
        bail!("damaged header")
    }
    let mut out = Vec::new();
    while !data.is_empty() {
        let key = varint(&mut data)?;
        match key & 7 {
            0 => drop(varint(&mut data)?),
            2 => {
                let length = usize::try_from(varint(&mut data)?)?;
                let (value, rest) = data.split_at_checked(length).context("truncated header")?;
                out.push((key >> 3, value));
                data = rest;
            }
            _ => bail!("unexpected header field"),
        }
    }
    Ok(out)
}

/// Check the package and return its contents. The id is proven by a signature
/// with the key it is derived from, so a download cannot pose as another extension.
pub fn open<'a>(file: &'a [u8], expected_id: &str) -> Result<Package<'a>> {
    let number = |at: usize| -> Result<usize> {
        let bytes = file.get(at..at + 4).context("the download is not an extension")?;
        Ok(u32::from_le_bytes(bytes.try_into()?) as usize)
    };
    if !file.starts_with(b"Cr24") || number(4)? != 3 {
        bail!("the download is not an extension package");
    }
    let end = 12usize.checked_add(number(8)?).context("damaged package")?;
    let header = fields(file.get(12..end).context("damaged package")?)?;
    let zip = &file[end..];
    let signed = header.iter().find(|(n, _)| *n == 10_000).map(|(_, v)| *v).context("the package is not signed")?;
    let id = fields(signed)?.iter().find(|(n, _)| *n == 1).map(|(_, v)| letters(v)).context("the package has no id")?;
    if id != expected_id {
        bail!("the store sent a different extension");
    }
    let mut message = b"CRX3 SignedData\0".to_vec();
    message.extend((signed.len() as u32).to_le_bytes());
    message.extend(signed);
    message.extend(zip);
    for (_, proof) in header.iter().filter(|(n, _)| *n == 2) {
        let proof = fields(proof)?;
        let part = |n: u64| proof.iter().find(|(f, _)| *f == n).map(|(_, v)| *v).unwrap_or_default();
        let (key, signature) = (part(1), part(2));
        if id_of(key) != id {
            continue; // The store's own signature comes with a different key.
        }
        let public = rsa::RsaPublicKey::from_public_key_der(key).context("unreadable key")?;
        VerifyingKey::<Sha256>::new(public)
            .verify(&message, &Signature::try_from(signature)?)
            .context("the package's signature is not valid")?;
        return Ok(Package { public_key: key.to_vec(), zip });
    }
    bail!("the package is not signed by its author")
}

/// Unpack into `target` (which must not exist yet).
pub fn unpack(zip: &[u8], target: &Path) -> Result<()> {
    let mut archive = zip::ZipArchive::new(Cursor::new(zip)).context("the package is damaged")?;
    if archive.len() > MAX_FILES {
        bail!("the package has too many files");
    }
    std::fs::create_dir_all(target)?;
    let mut left = MAX_UNPACKED;
    for index in 0..archive.len() {
        let mut entry = archive.by_index(index)?;
        let Some(name) = entry.enclosed_name() else { bail!("the package contains an unsafe path") };
        // Store metadata; Chromium refuses to load a folder that has it.
        if name.starts_with("_metadata") || entry.is_symlink() {
            continue;
        }
        let path = target.join(name);
        if entry.is_dir() {
            std::fs::create_dir_all(&path)?;
            continue;
        }
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let mut out = std::fs::File::create(&path)?;
        let written = std::io::copy(&mut (&mut entry).take(left + 1), &mut out)?;
        left = left.checked_sub(written).context("the package is too large")?;
    }
    Ok(())
}

pub fn read_manifest(dir: &Path) -> Result<Value> {
    let text = std::fs::read_to_string(dir.join("manifest.json")).context("there is no manifest.json in this folder")?;
    // Chromium accepts comments here, so real extensions have them.
    serde_json::from_str(text.trim_start_matches('\u{feff}'))
        .or_else(|_| serde_json::from_str(&strip_comments(&text)))
        .context("manifest.json cannot be read")
}

fn strip_comments(text: &str) -> String {
    let (mut out, mut chars, mut quoted) = (String::new(), text.trim_start_matches('\u{feff}').chars().peekable(), false);
    while let Some(c) = chars.next() {
        match c {
            '\\' if quoted => {
                out.push(c);
                out.extend(chars.next());
            }
            '"' => {
                quoted = !quoted;
                out.push(c);
            }
            '/' if !quoted && chars.peek() == Some(&'/') => {
                for c in chars.by_ref() {
                    if c == '\n' {
                        break;
                    }
                }
            }
            '/' if !quoted && chars.peek() == Some(&'*') => {
                let mut last = ' ';
                chars.next();
                for c in chars.by_ref() {
                    if last == '*' && c == '/' {
                        break;
                    }
                    last = c;
                }
            }
            _ => out.push(c),
        }
    }
    out
}

/// Make the unpacked extension in `dir` ready for Prism: keep its id, and give
/// its background script and pages Prism's tabs (see `shim.js`).
pub fn adapt(dir: &Path, public_key: &[u8]) -> Result<()> {
    let mut manifest = read_manifest(dir)?;
    if manifest["manifest_version"].as_i64() != Some(3) {
        bail!("this extension was made for old browsers (Manifest V2); Chromium no longer runs those");
    }
    manifest["key"] = STANDARD.encode(public_key).into();
    allow_bridge(&mut manifest);
    // The helper's messages (tab events, button clicks) must be let in.
    if let Some(connectable) = manifest.get_mut("externally_connectable").and_then(Value::as_object_mut)
        && let Some(ids) = connectable.entry("ids").or_insert_with(|| json!([])).as_array_mut()
        && !ids.iter().any(|id| id == "*")
    {
        ids.push(super::manager::HELPER_ID.into());
    }
    std::fs::write(dir.join(SHIM), shim())?;
    if let Some(worker) = manifest.pointer("/background/service_worker").and_then(Value::as_str).map(String::from) {
        let relative = worker.trim_start_matches(['/', '.']);
        let original = Path::new(relative);
        let name = original.file_name().context("the background script has no name")?.to_string_lossy();
        // Next to the original, because it may load further files relative to itself.
        let wrapper = original.with_file_name("prism-worker.js");
        let module = manifest.pointer("/background/type").and_then(Value::as_str) == Some("module");
        let (shim, name) = (json!(format!("/{SHIM}")), json!(format!("./{name}")));
        let code = if module { format!("import {shim};\nimport {name};\n") } else { format!("importScripts({shim}, {name});\n") };
        std::fs::write(dir.join(&wrapper), code)?;
        manifest["background"]["service_worker"] = wrapper.to_string_lossy().into();
    }
    add_to_pages(dir)?;
    std::fs::write(dir.join("manifest.json"), serde_json::to_vec_pretty(&manifest)?)?;
    Ok(())
}

fn shim() -> String {
    SHIM_SOURCE.replace("__HELPER__", super::manager::HELPER_ID)
}

/// Let the shim's requests through the extension's content security policy.
/// True if the manifest changed.
fn allow_bridge(manifest: &mut Value) -> bool {
    let Some(csp) = manifest.pointer_mut("/content_security_policy/extension_pages") else { return false };
    let Some(text) = csp.as_str().filter(|t| !t.contains(BRIDGE_SOURCE)) else { return false };
    let directive = |name: &str| {
        text.split(';').map(str::trim).find_map(|d| d.strip_prefix(name).filter(|v| v.is_empty() || v.starts_with(' ')))
    };
    let allowed = if directive("connect-src").is_some() {
        text.replacen("connect-src", &format!("connect-src {BRIDGE_SOURCE}"), 1)
    } else if let Some(fallback) = directive("default-src") {
        // Without `connect-src`, requests follow `default-src`.
        let sources: String = fallback.split_whitespace().filter(|s| *s != "'none'").map(|s| format!(" {s}")).collect();
        format!("{}; connect-src{sources} {BRIDGE_SOURCE}", text.trim_end_matches([';', ' ']))
    } else {
        return false;
    };
    *csp = allowed.into();
    true
}

/// Bring the changes [`adapt`] once made to an installed extension up to date,
/// so that a newer Prism's shim reaches it. True if a file changed.
pub fn refresh(dir: &Path) -> Result<bool> {
    let path = dir.join(SHIM);
    let Ok(old) = std::fs::read_to_string(&path) else { return Ok(false) };
    let new = shim();
    let stale = old != new;
    if stale {
        std::fs::write(&path, new)?;
    }
    let mut manifest = read_manifest(dir)?;
    let blocked = allow_bridge(&mut manifest);
    if blocked {
        std::fs::write(dir.join("manifest.json"), serde_json::to_vec_pretty(&manifest)?)?;
    }
    Ok(stale || blocked)
}

fn add_to_pages(dir: &Path) -> Result<()> {
    for entry in std::fs::read_dir(dir)?.flatten() {
        let path = entry.path();
        if entry.file_type()?.is_dir() {
            add_to_pages(&path)?;
        } else if path.extension().is_some_and(|e| e == "html" || e == "htm")
            && entry.metadata()?.len() < 4 << 20
            && let Ok(text) = std::fs::read_to_string(&path)
            && !text.contains(SHIM)
        {
            std::fs::write(&path, with_shim(&text))?;
        }
    }
    Ok(())
}

fn with_shim(html: &str) -> String {
    let lower = html.to_ascii_lowercase();
    let after = |tag: &str| {
        let start = lower.find(tag)?;
        // `<head` must not match `<header`.
        let next = lower.as_bytes().get(start + tag.len())?;
        (*next == b'>' || next.is_ascii_whitespace()).then(|| lower[start..].find('>').map(|e| start + e + 1)).flatten()
    };
    let at = after("<head").or_else(|| after("<html")).or_else(|| after("<!doctype")).unwrap_or(0);
    format!("{}<script src=\"/{SHIM}\"></script>{}", &html[..at], &html[at..])
}

/// What the UI needs to know about an unpacked extension.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Info {
    pub name: String,
    pub version: String,
    pub description: String,
    pub icon: Option<PathBuf>,
    /// Page of the toolbar pop-up.
    pub popup: Option<String>,
    pub options: Option<String>,
    pub permissions: Vec<String>,
    /// Address patterns it may read and change.
    pub hosts: Vec<String>,
}

pub fn info(dir: &Path) -> Result<Info> {
    let manifest = read_manifest(dir)?;
    let messages = |locale: &str| -> Option<Value> {
        let text = std::fs::read_to_string(dir.join("_locales").join(locale).join("messages.json")).ok()?;
        serde_json::from_str(text.trim_start_matches('\u{feff}')).or_else(|_| serde_json::from_str(&strip_comments(&text))).ok()
    };
    let language = std::env::var("LANG").unwrap_or_default();
    let language = language.split('.').next().unwrap_or_default();
    let locales: Vec<Value> = [language, language.split('_').next().unwrap_or_default(), manifest["default_locale"].as_str().unwrap_or("en")]
        .iter()
        .filter(|l| !l.is_empty() && !l.contains(['/', '.']))
        .filter_map(|l| messages(l))
        .collect();
    let localised = |value: &Value| -> String {
        let text = value.as_str().unwrap_or_default();
        let Some(key) = text.strip_prefix("__MSG_").and_then(|t| t.strip_suffix("__")) else { return text.to_string() };
        locales
            .iter()
            .filter_map(Value::as_object)
            .find_map(|m| m.iter().find(|(k, _)| k.eq_ignore_ascii_case(key)).and_then(|(_, v)| v["message"].as_str()))
            .unwrap_or_default()
            .to_string()
    };
    let strings = |key: &str| -> Vec<String> {
        manifest[key].as_array().into_iter().flatten().filter_map(|v| v.as_str().map(String::from)).collect()
    };
    // The smallest icon that still looks sharp in a toolbar.
    let pick = |icons: &Value| -> Option<String> {
        if let Some(one) = icons.as_str() {
            return Some(one.to_string());
        }
        let mut sizes: Vec<(u32, &str)> =
            icons.as_object()?.iter().filter_map(|(size, path)| Some((size.parse().ok()?, path.as_str()?))).collect();
        sizes.sort();
        sizes.iter().find(|(s, _)| *s >= 48).or(sizes.last()).map(|(_, p)| p.to_string())
    };
    let inside = |path: String| {
        let path = path.trim_start_matches('/').to_string();
        (!path.split('/').any(|p| p == "..")).then_some(path)
    };
    let mut hosts = strings("host_permissions");
    for script in manifest["content_scripts"].as_array().into_iter().flatten() {
        hosts.extend(script["matches"].as_array().into_iter().flatten().filter_map(|m| m.as_str().map(String::from)));
    }
    hosts.sort();
    hosts.dedup();
    let name = localised(&manifest["name"]);
    Ok(Info {
        name: if name.is_empty() { "Unnamed extension".into() } else { name },
        version: manifest["version"].as_str().unwrap_or_default().into(),
        description: localised(&manifest["description"]),
        icon: pick(&manifest["icons"])
            .or_else(|| pick(&manifest["action"]["default_icon"]))
            .and_then(inside)
            .map(|p| dir.join(p))
            .filter(|p| p.exists()),
        popup: manifest["action"]["default_popup"].as_str().map(String::from).filter(|p| !p.is_empty()).and_then(inside),
        options: manifest["options_ui"]["page"]
            .as_str()
            .or(manifest["options_page"].as_str())
            .map(String::from)
            .and_then(inside),
        permissions: strings("permissions"),
        hosts,
    })
}

/// The permissions in the words of an install prompt, most far-reaching first.
pub fn describe(info: &Info) -> Vec<String> {
    let mut out = Vec::new();
    if info.hosts.iter().any(|h| h == "<all_urls>" || h.contains("://*/")) {
        out.push("Read and change all your data on all websites".to_string());
    } else if !info.hosts.is_empty() {
        out.push(format!("Read and change your data on {}", super::userscripts::matcher::site_summary(&info.hosts)));
    }
    let known = [
        ("debugger", "Control other pages with developer tools"),
        ("nativeMessaging", "Talk to programs on this computer"),
        ("proxy", "Decide how you connect to the internet"),
        ("history", "Read and change your browsing history"),
        ("tabs", "See the addresses of your open tabs"),
        ("webNavigation", "See the addresses you visit"),
        ("cookies", "Read and change cookies"),
        ("bookmarks", "Read and change bookmarks"),
        ("downloads", "Manage your downloads"),
        ("clipboardRead", "Read the clipboard"),
        ("management", "Manage your extensions"),
        ("geolocation", "Know your location"),
        ("declarativeNetRequest", "Block content on any page"),
        ("notifications", "Show notifications"),
    ];
    out.extend(known.iter().filter(|(key, _)| info.permissions.iter().any(|p| p == key)).map(|(_, text)| text.to_string()));
    if out.is_empty() {
        out.push("No special permissions".into());
    }
    out
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use rsa::pkcs1v15::SigningKey;
    use rsa::pkcs8::EncodePublicKey;
    use rsa::signature::{SignatureEncoding, Signer};
    use std::io::Write;

    fn field(number: u64, value: &[u8]) -> Vec<u8> {
        let varint = |mut n: u64| {
            let mut out = Vec::new();
            loop {
                let byte = (n & 0x7f) as u8;
                n >>= 7;
                out.push(if n > 0 { byte | 0x80 } else { byte });
                if n == 0 {
                    return out;
                }
            }
        };
        [varint(number << 3 | 2), varint(value.len() as u64), value.to_vec()].concat()
    }

    fn zip_of(files: &[(&str, &str)]) -> Vec<u8> {
        let mut zip = zip::ZipWriter::new(Cursor::new(Vec::new()));
        for (name, body) in files {
            zip.start_file(*name, zip::write::SimpleFileOptions::default()).unwrap();
            zip.write_all(body.as_bytes()).unwrap();
        }
        zip.finish().unwrap().into_inner()
    }

    /// `(id, package)` signed with a fresh key.
    pub(in crate::extensions) fn package(files: &[(&str, &str)]) -> (String, Vec<u8>) {
        let key = rsa::RsaPrivateKey::new(&mut rsa::rand_core::OsRng, 1024).unwrap();
        let public = key.to_public_key().to_public_key_der().unwrap().into_vec();
        let zip = zip_of(files);
        let signed = field(1, &Sha256::digest(&public)[..16]);
        let mut message = b"CRX3 SignedData\0".to_vec();
        message.extend((signed.len() as u32).to_le_bytes());
        message.extend(&signed);
        message.extend(&zip);
        let signature = SigningKey::<Sha256>::new(key).sign(&message).to_vec();
        let header = [field(2, &[field(1, &public), field(2, &signature)].concat()), field(10_000, &signed)].concat();
        let mut file = b"Cr24\x03\0\0\0".to_vec();
        file.extend((header.len() as u32).to_le_bytes());
        file.extend(header);
        file.extend(zip);
        (id_of(&public), file)
    }

    #[test]
    fn packages_are_verified_unpacked_and_adapted() {
        let manifest = r#"{ // a comment
            "manifest_version": 3, "name": "__MSG_appName__", "version": "1.2", "default_locale": "en",
            "background": {"service_worker": "bg/main.js", "type": "module"},
            "content_security_policy": {"extension_pages": "script-src 'self'; connect-src https://api.test"},
            "action": {"default_popup": "popup.html"}, "icons": {"16": "i16.png", "128": "i128.png"},
            "permissions": ["tabs", "storage"], "host_permissions": ["*://*.video.test/*"] }"#;
        let (id, file) = package(&[
            ("manifest.json", manifest),
            ("bg/main.js", "1"),
            ("popup.html", "<!doctype html><html><header>x</header></html>"),
            ("i128.png", ""),
            ("_metadata/verified_contents.json", "{}"),
            ("_locales/en/messages.json", r#"{"appname":{"message":"My App"}}"#),
        ]);
        assert!(valid_id(&id));
        let package = open(&file, &id).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("x");
        unpack(package.zip, &target).unwrap();
        adapt(&target, &package.public_key).unwrap();
        assert!(!target.join("_metadata").exists());
        let changed = read_manifest(&target).unwrap();
        assert_eq!(id_of(&STANDARD.decode(changed["key"].as_str().unwrap()).unwrap()), id);
        assert_eq!(changed["background"]["service_worker"], "bg/prism-worker.js");
        assert_eq!(std::fs::read_to_string(target.join("bg/prism-worker.js")).unwrap(), "import \"/prism-shim.js\";\nimport \"./main.js\";\n");
        assert!(changed["content_security_policy"]["extension_pages"].as_str().unwrap().contains("connect-src prism-bridge: https://api.test"));
        let popup = std::fs::read_to_string(target.join("popup.html")).unwrap();
        assert!(popup.starts_with("<!doctype html><html><script src=\"/prism-shim.js\"></script><header>"), "{popup}");
        let info = info(&target).unwrap();
        assert_eq!((info.name.as_str(), info.version.as_str(), info.popup.as_deref()), ("My App", "1.2", Some("popup.html")));
        assert!(info.icon.unwrap().ends_with("i128.png"));
    }

    #[test]
    fn the_policy_lets_the_shim_through() {
        let patched = |csp: &str| {
            let mut manifest = json!({ "content_security_policy": { "extension_pages": csp } });
            let changed = allow_bridge(&mut manifest);
            (changed, manifest["content_security_policy"]["extension_pages"].as_str().unwrap().to_string())
        };
        assert_eq!(patched("connect-src *").1, "connect-src prism-bridge: *");
        assert_eq!(patched("default-src 'none'; script-src 'self';").1, "default-src 'none'; script-src 'self'; connect-src prism-bridge:");
        assert_eq!(patched("default-src 'self'").1, "default-src 'self'; connect-src 'self' prism-bridge:");
        assert!(!patched("script-src 'self'").0, "nothing restricts requests");
        assert!(!patched("connect-src prism-bridge: *").0, "already done");
    }

    #[test]
    fn an_installed_extension_gets_the_newer_shim() {
        let dir = tempfile::tempdir().unwrap();
        let manifest = r#"{"content_security_policy":{"extension_pages":"connect-src prism: *"}}"#;
        std::fs::write(dir.path().join("manifest.json"), manifest).unwrap();
        assert!(!refresh(dir.path()).unwrap());
        assert!(!dir.path().join(SHIM).exists(), "a folder Prism did not adapt is left alone");
        std::fs::write(dir.path().join(SHIM), "old").unwrap();
        assert!(refresh(dir.path()).unwrap());
        assert!(!refresh(dir.path()).unwrap(), "nothing left to change");
        assert_eq!(std::fs::read_to_string(dir.path().join(SHIM)).unwrap(), shim());
        let csp = read_manifest(dir.path()).unwrap()["content_security_policy"]["extension_pages"].clone();
        assert_eq!(csp, "connect-src prism-bridge: prism: *");
    }

    #[test]
    fn tampered_or_foreign_packages_are_refused() {
        let (id, file) = package(&[("manifest.json", "{}")]);
        let mut changed = file.clone();
        *changed.last_mut().unwrap() ^= 1;
        assert!(open(&changed, &id).is_err());
        assert!(open(&file, &"a".repeat(32)).is_err());
        assert!(open(b"Cr24\x03\0\0\0\xff\xff\xff\xff", &id).is_err());
        assert!(open(b"<html>", &id).is_err());
    }

    #[test]
    fn paths_cannot_leave_the_folder_and_v2_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        assert!(unpack(&zip_of(&[("../evil", "x")]), &dir.path().join("a")).is_err());
        assert!(!dir.path().join("evil").exists());
        std::fs::write(dir.path().join("manifest.json"), r#"{"manifest_version":2,"name":"old"}"#).unwrap();
        assert!(adapt(dir.path(), b"k").unwrap_err().to_string().contains("Manifest V2"));
    }

    #[test]
    fn permissions_read_like_a_prompt() {
        let info = Info { hosts: vec!["<all_urls>".into()], permissions: vec!["storage".into(), "tabs".into()], ..Info::default() };
        assert_eq!(describe(&info), ["Read and change all your data on all websites", "See the addresses of your open tabs"]);
        assert_eq!(describe(&Info::default()), ["No special permissions"]);
    }
}
