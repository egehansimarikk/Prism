//! Certificate authorities the user trusts, kept in the NSS database Chromium reads on Linux
//! (`~/.pki/nssdb`, shared with Chrome, Chromium and friends) and managed with `certutil`.
//!
//! Chromium consults that database for trust decisions, so a school or company proxy CA imported
//! here makes its sites verify. Chromium caches verification results, so a change may only show
//! after Prism restarts; the settings page says so.
//!
//! Nothing here is stored in the profile: the database is per user, not per Prism profile.

use std::ffi::OsStr;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use base64::Engine as _;
use serde::Serialize;

/// SSL: trusted CA. S/MIME and code signing stay untrusted.
pub const TRUST: &str = "C,,";
/// A certificate file bigger than this is not a certificate (a bundle of CAs is below 300 KB).
const MAX_FILE: u64 = 1 << 20;
const TIMEOUT: Duration = Duration::from_secs(20);

/// What the settings page shows for one certificate.
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct Certificate {
    pub nickname: String,
    pub subject: String,
    pub issuer: String,
    pub expires: String,
    /// SHA-256 of the DER encoding, as `AB:CD:…`.
    pub sha256: String,
}

#[derive(Debug, Serialize)]
pub struct Status {
    pub available: bool,
    /// Which package provides `certutil` on this system.
    pub package: String,
    pub database: String,
    /// Whether the page may offer to install the package through `pkexec`.
    pub installable: bool,
}

pub struct Nss {
    dir: PathBuf,
    certutil: Option<PathBuf>,
}

impl Nss {
    /// The current user's database, the one Chromium opens.
    pub fn user() -> Result<Nss> {
        let home = std::env::var_os("HOME").filter(|h| !h.is_empty()).map(PathBuf::from).context("HOME is not set")?;
        Ok(Nss::at(home.join(".pki/nssdb")))
    }

    pub fn at(dir: PathBuf) -> Nss {
        // `PRISM_CERTUTIL` lets the tests and unusual installs name the binary.
        let named = std::env::var_os("PRISM_CERTUTIL").map(PathBuf::from).filter(|p| p.is_file());
        Nss { dir, certutil: named.or_else(|| find_in_path("certutil")) }
    }

    pub fn status(&self) -> Status {
        Status { available: self.certutil.is_some(), package: install_package(), database: self.dir.display().to_string(), installable: install_command().is_some() }
    }

    fn db(&self) -> String {
        format!("sql:{}", self.dir.display())
    }

    fn run(&self, args: &[&OsStr], stdin: Option<&[u8]>) -> Result<String> {
        let Some(certutil) = &self.certutil else {
            bail!("Managing certificates needs the “certutil” tool. Install the package {} and try again.", install_package());
        };
        let mut child = Command::new(certutil)
            .args(args)
            .env("LC_ALL", "C")
            .stdin(if stdin.is_some() { Stdio::piped() } else { Stdio::null() })
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .context("certutil could not start")?;
        if let (Some(data), Some(mut pipe)) = (stdin, child.stdin.take()) {
            pipe.write_all(data).context("certutil closed its input")?;
        }
        let drain = |pipe: Option<Box<dyn Read + Send>>| {
            std::thread::spawn(move || {
                let mut out = Vec::new();
                if let Some(mut pipe) = pipe {
                    let _ = pipe.read_to_end(&mut out);
                }
                out
            })
        };
        let out = drain(child.stdout.take().map(|p| Box::new(p) as _));
        let err = drain(child.stderr.take().map(|p| Box::new(p) as _));
        let started = Instant::now();
        let status = loop {
            if let Some(status) = child.try_wait()? {
                break status;
            }
            if started.elapsed() > TIMEOUT {
                let _ = child.kill();
                let _ = child.wait();
                bail!("certutil did not answer. If the certificate database has a password, remove it first.");
            }
            std::thread::sleep(Duration::from_millis(20));
        };
        let out = String::from_utf8_lossy(&out.join().unwrap_or_default()).into_owned();
        let err = String::from_utf8_lossy(&err.join().unwrap_or_default()).trim().to_string();
        if !status.success() {
            bail!("{}", if err.is_empty() { "certutil failed.".to_string() } else { err });
        }
        Ok(out)
    }

    /// Creates the database when it does not exist yet. Chromium creates it the same way.
    fn ensure(&self) -> Result<()> {
        if self.dir.join("cert9.db").exists() {
            return Ok(());
        }
        std::fs::create_dir_all(&self.dir).with_context(|| format!("cannot create {}", self.dir.display()))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&self.dir, std::fs::Permissions::from_mode(0o700));
        }
        self.run(&["-N".as_ref(), "-d".as_ref(), self.db().as_ref(), "--empty-password".as_ref()], None)
            .context("The certificate database could not be created")?;
        Ok(())
    }

    /// Every nickname with its trust flags, personal certificates (flag `u`) included.
    fn entries(&self) -> Result<Vec<(String, String)>> {
        if !self.dir.join("cert9.db").exists() {
            return Ok(Vec::new());
        }
        let out = self.run(&["-L".as_ref(), "-d".as_ref(), self.db().as_ref()], None)?;
        Ok(parse_list(&out))
    }

    /// The certificate authorities in the database, with what is known about each.
    pub fn list(&self) -> Result<Vec<Certificate>> {
        let mut found = Vec::new();
        for (nickname, flags) in self.entries()? {
            if flags.contains('u') {
                continue;
            }
            found.push(self.describe(nickname)?);
        }
        found.sort_by_key(|c| c.nickname.to_lowercase());
        Ok(found)
    }

    fn describe(&self, nickname: String) -> Result<Certificate> {
        let db = self.db();
        let text = self.run(&["-L".as_ref(), "-d".as_ref(), db.as_ref(), "-n".as_ref(), nickname.as_ref()], None)?;
        let pem = self.run(&["-L".as_ref(), "-d".as_ref(), db.as_ref(), "-n".as_ref(), nickname.as_ref(), "-a".as_ref()], None)?;
        let sha256 = pem_blocks(&pem).into_iter().next().map(|der| super::certs::fingerprint(&der)).unwrap_or_default();
        let mut c = Certificate { nickname, sha256, ..Certificate::default() };
        for line in text.lines().map(str::trim) {
            if let Some(v) = line.strip_prefix("Subject:") {
                c.subject = v.trim().trim_matches('"').to_string();
            } else if let Some(v) = line.strip_prefix("Issuer:") {
                c.issuer = v.trim().trim_matches('"').to_string();
            } else if let Some(v) = line.strip_prefix("Not After :") {
                c.expires = v.trim().to_string();
            }
        }
        Ok(c)
    }

    /// Reads a `.crt`, `.pem` or `.cer` file (PEM or DER, one certificate or a bundle), checks that
    /// every certificate in it is well formed and trusts them as authorities for websites.
    /// Returns the nicknames that were added.
    pub fn import(&self, file: &Path) -> Result<Vec<String>> {
        let size = std::fs::metadata(file).with_context(|| format!("cannot read {}", file.display()))?.len();
        if size > MAX_FILE {
            bail!("This file is too big to be a certificate.");
        }
        let data = std::fs::read(file).with_context(|| format!("cannot read {}", file.display()))?;
        let certificates = decode(&data)?;
        // Check everything before the first change, so that a bundle is added whole or not at all.
        self.ensure()?;
        let taken: Vec<String> = self.entries()?.into_iter().map(|(n, _)| n).collect();
        let stem = file.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
        let base = nickname_from(&stem);
        let mut added = Vec::new();
        for (index, der) in certificates.iter().enumerate() {
            let wanted = if certificates.len() > 1 { format!("{base} ({})", index + 1) } else { base.clone() };
            let nickname = unique(&wanted, taken.iter().chain(added.iter()));
            let pem = to_pem(der);
            let result = self.run(
                &["-A".as_ref(), "-d".as_ref(), self.db().as_ref(), "-n".as_ref(), nickname.as_ref(), "-t".as_ref(), TRUST.as_ref(), "-a".as_ref()],
                Some(pem.as_bytes()),
            );
            if let Err(error) = result {
                for done in &added {
                    let _ = self.remove(done);
                }
                return Err(error.context("The certificate could not be added"));
            }
            added.push(nickname);
        }
        Ok(added)
    }

    /// Deletes one authority. Personal certificates and anything not listed are left alone.
    pub fn remove(&self, nickname: &str) -> Result<()> {
        let known = self.entries()?.into_iter().any(|(n, flags)| n == nickname && !flags.contains('u'));
        if !known {
            bail!("This certificate is no longer in the database.");
        }
        self.run(&["-D".as_ref(), "-d".as_ref(), self.db().as_ref(), "-n".as_ref(), nickname.as_ref()], None)?;
        Ok(())
    }
}

// ---------------- Parsing ----------------

/// `certutil -L`: a heading, then `nickname   flags` per line.
fn parse_list(out: &str) -> Vec<(String, String)> {
    out.lines()
        .filter_map(|line| {
            let line = line.trim_end();
            let (name, flags) = line.rsplit_once(char::is_whitespace)?;
            let name = name.trim();
            let valid = flags.matches(',').count() == 2 && flags.chars().all(|c| matches!(c, 'p' | 'P' | 'c' | 'C' | 'T' | 'u' | 'w' | 'i' | 'I' | ','));
            (valid && !name.is_empty()).then(|| (name.to_string(), flags.to_string()))
        })
        .collect()
}

/// The DER certificates in PEM text.
fn pem_blocks(text: &str) -> Vec<Vec<u8>> {
    const BEGIN: &str = "-----BEGIN CERTIFICATE-----";
    const END: &str = "-----END CERTIFICATE-----";
    let mut out = Vec::new();
    let mut rest = text;
    while let Some(start) = rest.find(BEGIN) {
        let after = &rest[start + BEGIN.len()..];
        let Some(end) = after.find(END) else { break };
        let body: String = after[..end].chars().filter(|c| !c.is_whitespace()).collect();
        if let Ok(der) = base64::engine::general_purpose::STANDARD.decode(body) {
            out.push(der);
        }
        rest = &after[end + END.len()..];
    }
    out
}

/// The certificates in a file: PEM (one or several) or a single DER certificate.
/// Fails with a sentence for the user when the file is not made of certificates.
pub fn decode(data: &[u8]) -> Result<Vec<Vec<u8>>> {
    let text = std::str::from_utf8(data).ok().filter(|t| t.contains("-----BEGIN"));
    let certificates = match text {
        Some(text) => {
            if text.contains("PRIVATE KEY") {
                bail!("This file contains a private key. Choose the certificate file instead.");
            }
            let found = pem_blocks(text);
            if found.is_empty() {
                bail!("No certificate was found in this file.");
            }
            found
        }
        None => vec![data.to_vec()],
    };
    for der in &certificates {
        if super::certs::parse(der).is_none() {
            bail!("This file is not a valid certificate.");
        }
    }
    Ok(certificates)
}

fn to_pem(der: &[u8]) -> String {
    let body = base64::engine::general_purpose::STANDARD.encode(der);
    let lines: Vec<&str> = body.as_bytes().chunks(64).map(|c| std::str::from_utf8(c).unwrap_or_default()).collect();
    format!("-----BEGIN CERTIFICATE-----\n{}\n-----END CERTIFICATE-----\n", lines.join("\n"))
}

/// A readable nickname from a file name: no control characters, not too long.
fn nickname_from(stem: &str) -> String {
    let clean: String = stem.chars().filter(|c| !c.is_control()).collect::<String>().trim().chars().take(64).collect();
    if clean.is_empty() { "Imported certificate".to_string() } else { clean }
}

fn unique<'a>(wanted: &str, taken: impl Iterator<Item = &'a String> + Clone) -> String {
    let exists = |name: &str| taken.clone().any(|t| t == name);
    if !exists(wanted) {
        return wanted.to_string();
    }
    (2..).map(|n| format!("{wanted} {n}")).find(|name| !exists(name)).unwrap_or_default()
}

// ---------------- The tool ----------------

fn find_in_path(name: &str) -> Option<PathBuf> {
    std::env::split_paths(&std::env::var_os("PATH")?).map(|dir| dir.join(name)).find(|p| p.is_file())
}

/// The package that provides `certutil` on this distribution.
fn install_package() -> String {
    let release = std::fs::read_to_string("/etc/os-release").unwrap_or_default();
    package_for(&release)
}

fn package_for(os_release: &str) -> String {
    let ids: String = os_release
        .lines()
        .filter_map(|l| l.strip_prefix("ID=").or_else(|| l.strip_prefix("ID_LIKE=")))
        .map(|v| v.trim_matches('"').to_lowercase())
        .collect::<Vec<_>>()
        .join(" ");
    let has = |names: &[&str]| ids.split_whitespace().any(|id| names.contains(&id));
    if has(&["debian", "ubuntu"]) {
        "libnss3-tools".into()
    } else if has(&["suse", "opensuse"]) {
        "mozilla-nss-tools".into()
    } else if has(&["fedora", "rhel", "centos"]) {
        "nss-tools".into()
    } else if has(&["arch", "manjaro"]) {
        "nss".into()
    } else {
        "libnss3-tools (Debian, Ubuntu), nss-tools (Fedora, openSUSE) or nss (Arch)".into()
    }
}

/// The argv that installs `certutil` through the system's package manager, run as root by
/// `pkexec`. Fixed words only (no shell, nothing from the user); `None` when `pkexec` or a
/// supported package manager is missing, or the distribution is unknown.
fn install_command() -> Option<Vec<String>> {
    let release = std::fs::read_to_string("/etc/os-release").unwrap_or_default();
    install_argv(&release, |tool| find_in_path(tool).is_some())
}

fn install_argv(os_release: &str, have: impl Fn(&str) -> bool) -> Option<Vec<String>> {
    if !have("pkexec") {
        return None;
    }
    let package = package_for(os_release);
    let words: &[&str] = match package.as_str() {
        "libnss3-tools" if have("apt-get") => &["env", "DEBIAN_FRONTEND=noninteractive", "apt-get", "install", "-y", "libnss3-tools"],
        "nss-tools" if have("dnf") => &["dnf", "install", "-y", "nss-tools"],
        "mozilla-nss-tools" if have("zypper") => &["zypper", "--non-interactive", "install", "mozilla-nss-tools"],
        "nss" if have("pacman") => &["pacman", "-S", "--needed", "--noconfirm", "nss"],
        _ => return None,
    };
    Some(std::iter::once("pkexec").chain(words.iter().copied()).map(String::from).collect())
}

/// Installs the package that provides `certutil`, after the desktop's own authentication prompt.
pub fn install_certutil() -> Result<()> {
    let argv = install_command().context("Prism cannot install this on your system. Install the package named on this page with your package manager.")?;
    let output = Command::new(&argv[0])
        .args(&argv[1..])
        .stdin(Stdio::null())
        .output()
        .context("pkexec could not start")?;
    match output.status.code() {
        Some(0) => {}
        // pkexec: 126 means the prompt was dismissed, 127 that authorization failed.
        Some(126) => bail!("Installation was canceled."),
        Some(127) => bail!("Authentication failed, so nothing was installed."),
        _ => {
            let err = String::from_utf8_lossy(&output.stderr);
            let last = err.lines().rev().find(|l| !l.trim().is_empty()).unwrap_or("the package manager failed");
            bail!("Installing {} failed: {}", install_package(), last.trim());
        }
    }
    if find_in_path("certutil").is_none() {
        bail!("{} was installed, but “certutil” is still not on the PATH.", install_package());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const LIST: &str = "\nCertificate Nickname                                         Trust Attributes\n                                                             SSL,S/MIME,JAR/XPI\n\nMEB Root CA                                                  C,,  \nmy personal cert                                             u,u,u\n";

    #[test]
    fn list_output_is_parsed() {
        assert_eq!(
            parse_list(LIST),
            vec![("MEB Root CA".to_string(), "C,,".to_string()), ("my personal cert".to_string(), "u,u,u".to_string())]
        );
    }

    #[test]
    fn nicknames_are_made_unique() {
        let taken = ["School".to_string(), "School 2".to_string()];
        assert_eq!(unique("School", taken.iter()), "School 3");
        assert_eq!(unique("Other", taken.iter()), "Other");
        assert_eq!(nickname_from("  \n"), "Imported certificate");
        assert_eq!(nickname_from(&"x".repeat(100)).len(), 64);
    }

    #[test]
    fn packages_follow_the_distribution() {
        assert_eq!(package_for("ID=pika\nID_LIKE=\"debian ubuntu\""), "libnss3-tools");
        assert_eq!(package_for("ID=fedora"), "nss-tools");
        assert_eq!(package_for("ID=arch"), "nss");
        assert_eq!(package_for("ID=opensuse-tumbleweed\nID_LIKE=\"opensuse suse\""), "mozilla-nss-tools");
    }

    #[test]
    fn install_command_is_fixed_and_needs_pkexec() {
        let all = |_: &str| true;
        let argv = install_argv("ID=fedora", all).unwrap();
        assert_eq!(argv, ["pkexec", "dnf", "install", "-y", "nss-tools"]);
        assert_eq!(install_argv("ID=arch", all).unwrap().last().unwrap(), "nss");
        assert!(install_argv("ID=ubuntu", all).unwrap().contains(&"apt-get".to_string()));
        assert!(install_argv("ID=fedora", |t| t != "pkexec").is_none());
        assert!(install_argv("ID=fedora", |t| t != "dnf").is_none());
        assert!(install_argv("ID=gentoo", all).is_none());
    }

    #[test]
    fn rejects_files_that_are_not_certificates() {
        assert!(decode(b"hello").is_err());
        assert!(decode(b"-----BEGIN CERTIFICATE-----\n!!!!\n-----END CERTIFICATE-----\n").is_err());
        assert!(decode(b"-----BEGIN CERTIFICATE-----\nAAAA\n-----END CERTIFICATE-----\n").is_err());
        let key = decode(b"-----BEGIN PRIVATE KEY-----\nAAAA\n-----END PRIVATE KEY-----\n").unwrap_err();
        assert!(key.to_string().contains("private key"));
    }

    #[test]
    fn missing_certutil_names_the_package() {
        let nss = Nss { dir: PathBuf::from("/nonexistent"), certutil: None };
        assert!(!nss.status().available);
        let error = nss.import_checked_for_test();
        assert!(error.contains("certutil") && error.contains("nss"), "{error}");
    }

    impl Nss {
        fn import_checked_for_test(&self) -> String {
            self.run(&[], None).unwrap_err().to_string()
        }
    }

    /// The whole cycle against a throw-away database; needs `certutil` and `openssl`.
    #[test]
    fn import_list_remove() {
        let home = tempfile::tempdir().unwrap();
        let nss = Nss::at(home.path().join("nssdb"));
        let have = |tool: &str| Command::new(tool).arg("version").output().is_ok();
        if nss.certutil.is_none() || !have("openssl") {
            eprintln!("skipped: certutil or openssl is missing");
            return;
        }
        let work = tempfile::tempdir().unwrap();
        let pem = work.path().join("School Proxy CA.crt");
        let key = work.path().join("key.pem");
        let made = Command::new("openssl")
            .args(["req", "-x509", "-newkey", "ec", "-pkeyopt", "ec_paramgen_curve:prime256v1", "-nodes", "-days", "30", "-subj", "/O=Test School/CN=Test Proxy CA"])
            .arg("-keyout")
            .arg(&key)
            .arg("-out")
            .arg(&pem)
            .output()
            .unwrap();
        assert!(made.status.success());

        assert!(nss.list().unwrap().is_empty(), "no database yet");
        assert_eq!(nss.import(&pem).unwrap(), vec!["School Proxy CA"]);
        // The same file under another name is a second nickname only if NSS allows it; it must not panic.
        let list = nss.list().unwrap();
        assert_eq!(list.len(), 1);
        assert!(list[0].subject.contains("Test Proxy CA"), "{:?}", list[0]);
        assert_eq!(list[0].sha256.len(), 95);
        assert!(!list[0].expires.is_empty());

        // DER works too.
        let der = work.path().join("other.cer");
        let converted = Command::new("openssl").args(["x509", "-outform", "DER", "-in"]).arg(&pem).arg("-out").arg(&der).output().unwrap();
        assert!(converted.status.success());
        assert_eq!(decode(&std::fs::read(&der).unwrap()).unwrap().len(), 1);

        // Rejects garbage and keys without touching the database.
        let junk = work.path().join("junk.crt");
        std::fs::write(&junk, b"not a certificate").unwrap();
        assert!(nss.import(&junk).is_err());
        assert!(nss.import(&key).unwrap_err().to_string().contains("private key"));
        assert_eq!(nss.list().unwrap().len(), 1);

        assert!(nss.remove("nope").is_err());
        nss.remove("School Proxy CA").unwrap();
        assert!(nss.list().unwrap().is_empty());
    }
}
