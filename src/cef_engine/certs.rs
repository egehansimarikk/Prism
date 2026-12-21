//! TLS certificates: what to show about one, and what happens when Chromium refuses one.
//!
//! A refused certificate is never accepted on the spot. `on_certificate_error` cancels the load and
//! remembers what it saw here; `on_load_error` then opens `prism://certerror/?id=…`, whose page asks
//! for the details and, if the user insists, for [`allow`]. That adds the pair *site + certificate
//! fingerprint* to a list that lives as long as the process, and the page loads the address again.
//! Chromium's own checks stay on for everything else, and a different certificate on the same site
//! is refused again.

use std::collections::{HashMap, HashSet};
use std::sync::{LazyLock, Mutex, MutexGuard};

use cef::*;
use serde::Serialize;
use sha2::{Digest, Sha256};

use super::view::ViewId;
use super::text;

/// What the viewer shows about a certificate.
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct Details {
    pub subject: String,
    /// Names the certificate is valid for (DNS names and IP addresses).
    pub names: Vec<String>,
    pub issuer: String,
    /// Unix seconds.
    pub valid_from: i64,
    pub valid_until: i64,
    pub serial: String,
    pub signature: String,
    pub key: String,
    /// SHA-256 of the DER encoding, as `AB:CD:…`.
    pub sha256: String,
}

/// Microseconds since 1601 → Unix seconds.
fn unix(time: Basetime) -> i64 {
    time.val / 1_000_000 - 11_644_473_600
}

fn principal(p: Option<X509CertPrincipal>) -> String {
    let Some(p) = p else { return String::new() };
    let mut organisations = CefStringList::default();
    p.organization_names(Some(&mut organisations));
    let organisation = organisations.into_iter().map(|n| n.to_string()).find(|n| !n.is_empty()).unwrap_or_default();
    join_name(&organisation, &text(p.common_name()), &text(p.display_name()))
}

/// "Organisation (common name)", or whichever of them exists.
fn join_name(organisation: &str, common: &str, display: &str) -> String {
    match (organisation.is_empty(), common.is_empty()) {
        (false, false) if organisation != common => format!("{organisation} ({common})"),
        (false, _) => organisation.to_string(),
        (true, false) => common.to_string(),
        (true, true) => display.to_string(),
    }
}

fn bytes(value: Option<BinaryValue>) -> Vec<u8> {
    let Some(value) = value else { return Vec::new() };
    let mut out = vec![0; value.size()];
    let read = value.data(Some(&mut out), 0);
    out.truncate(read);
    out
}

fn hex(data: &[u8]) -> String {
    data.iter().map(|b| format!("{b:02X}")).collect::<Vec<_>>().join(":")
}

pub fn fingerprint(der: &[u8]) -> String {
    hex(&Sha256::digest(der))
}

/// Everything the viewer shows, read from Chromium's certificate.
pub fn describe(certificate: &X509Certificate) -> Details {
    let der = bytes(certificate.derencoded());
    let parsed = parse(&der).unwrap_or_default();
    Details {
        subject: principal(certificate.subject()),
        names: parsed.names,
        issuer: principal(certificate.issuer()),
        valid_from: unix(certificate.valid_start()),
        valid_until: unix(certificate.valid_expiry()),
        serial: hex(&bytes(certificate.serial_number())),
        signature: parsed.signature,
        key: parsed.key,
        sha256: if der.is_empty() { String::new() } else { fingerprint(&der) },
    }
}

// ---------------- DER ----------------

#[derive(Debug, Default, PartialEq)]
pub(super) struct Parsed {
    signature: String,
    key: String,
    names: Vec<String>,
}

/// One tag-length-value at a time, from the front.
struct Der<'a>(&'a [u8]);

impl<'a> Der<'a> {
    fn next(&mut self) -> Option<(u8, &'a [u8])> {
        let (&tag, rest) = self.0.split_first()?;
        // Tag numbers above 30 do not occur in certificates.
        if tag & 0x1f == 0x1f {
            return None;
        }
        let (&first, rest) = rest.split_first()?;
        let (length, rest) = if first < 0x80 {
            (usize::from(first), rest)
        } else {
            let count = usize::from(first & 0x7f);
            if count == 0 || count > 4 || rest.len() < count {
                return None;
            }
            (rest[..count].iter().fold(0usize, |n, b| n << 8 | usize::from(*b)), &rest[count..])
        };
        if rest.len() < length {
            return None;
        }
        self.0 = &rest[length..];
        Some((tag, &rest[..length]))
    }

    /// The next element, if it has this tag.
    fn expect(&mut self, tag: u8) -> Option<&'a [u8]> {
        let (found, content) = self.next()?;
        (found == tag).then_some(content)
    }
}

const SEQUENCE: u8 = 0x30;
const INTEGER: u8 = 0x02;
const OID: u8 = 0x06;
const BIT_STRING: u8 = 0x03;
const OCTET_STRING: u8 = 0x04;

fn oid(content: &[u8]) -> String {
    let mut out = String::new();
    let mut value = 0u64;
    for byte in content {
        value = value << 7 | u64::from(byte & 0x7f);
        if byte & 0x80 != 0 {
            continue;
        }
        if out.is_empty() {
            let first = (value / 40).min(2);
            out = format!("{first}.{}", value - first * 40);
        } else {
            out += &format!(".{value}");
        }
        value = 0;
    }
    out
}

fn algorithm(identifier: &[u8]) -> (String, Option<String>) {
    let mut reader = Der(identifier);
    let name = reader.expect(OID).map(oid).unwrap_or_default();
    let parameter = reader.next().filter(|(tag, _)| *tag == OID).map(|(_, content)| oid(content));
    (name, parameter)
}

fn signature_name(id: &str) -> String {
    match id {
        "1.2.840.113549.1.1.5" => "RSA with SHA-1",
        "1.2.840.113549.1.1.4" => "RSA with MD5",
        "1.2.840.113549.1.1.11" => "RSA with SHA-256",
        "1.2.840.113549.1.1.12" => "RSA with SHA-384",
        "1.2.840.113549.1.1.13" => "RSA with SHA-512",
        "1.2.840.113549.1.1.10" => "RSA-PSS",
        "1.2.840.10045.4.1" => "ECDSA with SHA-1",
        "1.2.840.10045.4.3.2" => "ECDSA with SHA-256",
        "1.2.840.10045.4.3.3" => "ECDSA with SHA-384",
        "1.2.840.10045.4.3.4" => "ECDSA with SHA-512",
        "1.3.101.112" => "Ed25519",
        "1.3.101.113" => "Ed448",
        other => return format!("Unknown ({other})"),
    }
    .to_string()
}

/// Size in bits of an RSA modulus: `RSAPublicKey ::= SEQUENCE { modulus INTEGER, … }`.
fn rsa_bits(key: &[u8]) -> Option<usize> {
    // A BIT STRING starts with the number of unused bits.
    let mut outer = Der(key.get(1..)?);
    let mut inner = Der(outer.expect(SEQUENCE)?);
    let modulus = inner.expect(INTEGER)?;
    let digits = modulus.iter().skip_while(|b| **b == 0).copied().collect::<Vec<_>>();
    let first = *digits.first()?;
    Some(digits.len() * 8 - first.leading_zeros() as usize)
}

fn key_name(identifier: &[u8], key: &[u8]) -> String {
    match algorithm(identifier) {
        (id, _) if id == "1.2.840.113549.1.1.1" => rsa_bits(key).map_or("RSA".to_string(), |bits| format!("RSA, {bits} bits")),
        (id, curve) if id == "1.2.840.10045.2.1" => match curve.as_deref() {
            Some("1.2.840.10045.3.1.7") => "ECDSA, P-256".to_string(),
            Some("1.3.132.0.34") => "ECDSA, P-384".to_string(),
            Some("1.3.132.0.35") => "ECDSA, P-521".to_string(),
            _ => "ECDSA".to_string(),
        },
        (id, _) if id == "1.3.101.112" => "Ed25519".to_string(),
        (id, _) if id == "1.3.101.113" => "Ed448".to_string(),
        (id, _) => format!("Unknown ({id})"),
    }
}

/// `GeneralNames` of a `subjectAltName`: DNS names and IP addresses.
fn alternative_names(extension: &[u8]) -> Vec<String> {
    let mut names = Vec::new();
    let mut outer = Der(extension);
    let Some(list) = outer.expect(SEQUENCE) else { return names };
    let mut list = Der(list);
    while let Some((tag, content)) = list.next() {
        match (tag, content.len()) {
            (0x82, _) => names.push(String::from_utf8_lossy(content).into_owned()),
            (0x87, 4) => names.push(std::net::Ipv4Addr::new(content[0], content[1], content[2], content[3]).to_string()),
            (0x87, 16) => {
                let octets: [u8; 16] = content.try_into().unwrap_or_default();
                names.push(std::net::Ipv6Addr::from(octets).to_string());
            }
            _ => {}
        }
    }
    names
}

pub(super) fn parse(der: &[u8]) -> Option<Parsed> {
    let mut file = Der(der);
    let mut certificate = Der(file.expect(SEQUENCE)?);
    let mut tbs = Der(certificate.expect(SEQUENCE)?);
    let (outer_algorithm, _) = algorithm(certificate.expect(SEQUENCE)?);
    let mut parsed = Parsed { signature: signature_name(&outer_algorithm), ..Parsed::default() };

    // The version is optional; the serial number follows it.
    if tbs.next()?.0 == 0xa0 {
        tbs.next()?;
    }
    // signature, issuer, validity, subject
    for _ in 0..4 {
        tbs.next()?;
    }
    let mut key = Der(tbs.expect(SEQUENCE)?);
    let identifier = key.expect(SEQUENCE)?;
    let bits = key.expect(BIT_STRING)?;
    parsed.key = key_name(identifier, bits);
    while let Some((tag, content)) = tbs.next() {
        if tag != 0xa3 {
            continue;
        }
        let mut extensions = Der(Der(content).expect(SEQUENCE)?);
        while let Some((SEQUENCE, extension)) = extensions.next() {
            let mut fields = Der(extension);
            let id = fields.expect(OID).map(oid).unwrap_or_default();
            let mut value = fields.next();
            // The optional `critical` flag sits in between.
            if value.is_some_and(|(tag, _)| tag == 0x01) {
                value = fields.next();
            }
            if let (true, Some((OCTET_STRING, value))) = (id == "2.5.29.17", value) {
                parsed.names = alternative_names(value);
            }
        }
    }
    Some(parsed)
}

// ---------------- Errors ----------------

/// Whether a load failed because of the server's certificate.
pub fn is_certificate_error(code: i32) -> bool {
    (-219..=-200).contains(&code) || code == -150
}

/// Chromium's name for the error, as shown under "Advanced".
pub fn code_name(code: i32) -> String {
    match code {
        -150 => "ERR_SSL_PINNED_KEY_NOT_IN_CERT_CHAIN",
        -200 => "ERR_CERT_COMMON_NAME_INVALID",
        -201 => "ERR_CERT_DATE_INVALID",
        -202 => "ERR_CERT_AUTHORITY_INVALID",
        -203 => "ERR_CERT_CONTAINS_ERRORS",
        -204 => "ERR_CERT_NO_REVOCATION_MECHANISM",
        -205 => "ERR_CERT_UNABLE_TO_CHECK_REVOCATION",
        -206 => "ERR_CERT_REVOKED",
        -207 => "ERR_CERT_INVALID",
        -208 => "ERR_CERT_WEAK_SIGNATURE_ALGORITHM",
        -210 => "ERR_CERT_NON_UNIQUE_NAME",
        -211 => "ERR_CERT_WEAK_KEY",
        -212 => "ERR_CERT_NAME_CONSTRAINT_VIOLATION",
        -213 => "ERR_CERT_VALIDITY_TOO_LONG",
        -214 => "ERR_CERTIFICATE_TRANSPARENCY_REQUIRED",
        -217 => "ERR_CERT_KNOWN_INTERCEPTION_BLOCKED",
        -219 => "ERR_CERT_SELF_SIGNED_LOCAL_NETWORK",
        other => return format!("ERR_CERT ({other})"),
    }
    .to_string()
}

/// What went wrong, in the words the interstitial and the viewer pick their text by.
pub fn kind(code: i32, details: Option<&Details>, now: i64) -> &'static str {
    match code {
        -201 => match details {
            Some(d) if d.valid_until != 0 && now > d.valid_until => "expired",
            Some(d) if d.valid_from != 0 && now < d.valid_from => "not-yet-valid",
            _ => "date",
        },
        -202 | -219 => match details {
            Some(d) if !d.subject.is_empty() && d.subject == d.issuer => "self-signed",
            _ => "untrusted",
        },
        -200 => "name",
        -206 => "revoked",
        -150 => "pinned",
        -217 => "interception",
        -208 | -211 => "weak",
        -205 | -204 => "revocation",
        _ => "invalid",
    }
}

/// A short label for the site panel.
pub fn problem(kind: &str) -> &'static str {
    match kind {
        "expired" => "The certificate has expired",
        "not-yet-valid" => "The certificate is not valid yet",
        "date" => "The certificate dates do not fit",
        "self-signed" => "The certificate signed itself",
        "untrusted" => "The issuer is not trusted",
        "name" => "The certificate is for another site",
        "revoked" => "The certificate was revoked",
        "pinned" => "The certificate is not the one expected",
        "interception" => "The connection is being intercepted",
        "weak" => "The certificate is too weak",
        "revocation" => "Revocation could not be checked",
        _ => "The certificate is not valid",
    }
}

/// Some errors may not be overridden: the site has asked never to be shown insecurely, or
/// the certificate is known to be bad.
fn overridable(code: i32) -> bool {
    !matches!(code, -150 | -206 | -217)
}

// ---------------- Refused certificates ----------------

#[derive(Debug, Clone, Serialize)]
pub struct Refused {
    pub url: String,
    pub host: String,
    pub code: String,
    pub kind: &'static str,
    /// Past its last day as well, which Chromium does not name when something else is wrong too.
    pub expired: bool,
    pub details: Option<Details>,
    /// The user may continue anyway.
    pub can_continue: bool,
    #[serde(skip)]
    view: ViewId,
    #[serde(skip)]
    fingerprint: String,
    #[serde(skip)]
    site: String,
}

#[derive(Default)]
struct Store {
    next: u64,
    refused: HashMap<u64, Refused>,
    /// Sites and certificates the user chose to continue to, until Prism ends.
    allowed: HashSet<(String, String)>,
}

// Numbers start somewhere new in every run, so that a restored tab's old warning page finds nothing.
static STORE: LazyLock<Mutex<Store>> = LazyLock::new(|| {
    let start = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(1, |d| d.as_millis() as u64);
    Mutex::new(Store { next: start, ..Store::default() })
});
/// Subresources can fail too; nobody comes to read those.
const KEPT: usize = 32;

fn store() -> MutexGuard<'static, Store> {
    STORE.lock().unwrap_or_else(|e| e.into_inner())
}

/// `host:port` of an address: the unit a user's decision covers.
pub fn site_of(url: &str) -> String {
    url::Url::parse(url)
        .ok()
        .and_then(|u| Some(format!("{}:{}", u.host_str()?.to_ascii_lowercase(), u.port_or_known_default()?)))
        .unwrap_or_default()
}

/// The user chose to continue to this site with exactly this certificate.
pub fn is_allowed(url: &str, fingerprint: &str) -> bool {
    !fingerprint.is_empty() && store().allowed.contains(&(site_of(url), fingerprint.to_string()))
}

/// Remember a refused certificate. Returns the number the interstitial page asks by.
pub fn refuse(view: ViewId, url: &str, code: i32, details: Option<Details>, fingerprint: String, now: i64) -> u64 {
    let mut store = store();
    if let Some((id, _)) = store.refused.iter().find(|(_, r)| r.view == view && r.url == url) {
        return *id;
    }
    if let Some(oldest) = store.refused.keys().min().copied().filter(|_| store.refused.len() >= KEPT) {
        store.refused.remove(&oldest);
    }
    let id = store.next;
    store.next += 1;
    let refused = Refused {
        url: url.to_string(),
        host: crate::services::host_of(url),
        code: code_name(code),
        kind: kind(code, details.as_ref(), now),
        expired: details.as_ref().is_some_and(|d| d.valid_until != 0 && now > d.valid_until),
        can_continue: overridable(code) && !fingerprint.is_empty(),
        details,
        view,
        site: site_of(url),
        fingerprint,
    };
    store.refused.insert(id, refused);
    id
}

/// The refusal with this number, if it is about this address.
pub fn refused(id: u64, url: &str) -> Option<Refused> {
    store().refused.get(&id).filter(|r| r.url == url).cloned()
}

/// The refusal that `view` just had for `url`, if any.
pub fn refused_for(view: ViewId, url: &str) -> Option<u64> {
    store().refused.iter().find(|(_, r)| r.view == view && r.url == url).map(|(id, _)| *id)
}

/// The user insists. Returns the address to load again.
pub fn allow(id: u64, url: &str) -> Option<String> {
    let mut store = store();
    let refused = store.refused.get(&id).filter(|r| r.can_continue && r.url == url)?.clone();
    store.allowed.insert((refused.site, refused.fingerprint));
    Some(refused.url)
}

/// The error page's address, `prism://certerror/?id=…`; the original address rides along so that
/// the page can offer a retry after a restart, when the number is gone.
pub fn page_address(id: u64, url: &str) -> String {
    let query = url::form_urlencoded::Serializer::new(String::new()).append_pair("id", &id.to_string()).append_pair("url", url).finish();
    format!("prism://certerror/?{query}")
}

/// The refused number and address in a `prism://certerror/` address.
pub fn parse_page_address(address: &str) -> Option<(Option<u64>, String)> {
    let rest = address.strip_prefix("prism://certerror/")?;
    let query = rest.strip_prefix('?').unwrap_or_default().split('#').next().unwrap_or_default();
    let (mut id, mut url) = (None, String::new());
    for (key, value) in url::form_urlencoded::parse(query.as_bytes()) {
        match &*key {
            "id" => id = value.parse().ok(),
            "url" => url = value.into_owned(),
            _ => {}
        }
    }
    Some((id, url))
}

#[cfg(test)]
mod tests {
    use super::*;

    // A self-signed ECDSA P-256 certificate for test.example, *.test.example and 127.0.0.1.
    const EC: &str = "308201bb30820161a00302010202146147b1b548df483ef4514e6bdb9728786696b88b300a06082a8648ce3d040302302c3115301306035504030c0c746573742e6578616d706c6531133011060355040a0c0a507269736d2054657374301e170d3236313232313037303531385a170d3237303332313037303531385a302c3115301306035504030c0c746573742e6578616d706c6531133011060355040a0c0a507269736d20546573743059301306072a8648ce3d020106082a8648ce3d03010703420004598f896d81c773e752bc5ea7478b2635ca6b2fe4cefe858ced44b65e59eb944fce9e5bc6144b74b55f9d7ee8d99cf31b0c6c0141157a613985cc8da39835a949a361305f301d0603551d0e041604142fce6be3938bd63952f34618368f8ed268fd3a2b300f0603551d130101ff040530030101ff302d0603551d1104263024820c746573742e6578616d706c65820e2a2e746573742e6578616d706c6587047f000001300a06082a8648ce3d04030203480030450220304945\
1f8f2ceb7a0e4973eb5ed5ffbef31fe0fb2d096c3c6736fdd85433f928022100d0630feed520082216da34e8f7f2ff8808ba8c9169cb3d9141e2575796d0f966";

    fn unhex(text: &str) -> Vec<u8> {
        (0..text.len()).step_by(2).map(|i| u8::from_str_radix(&text[i..i + 2], 16).unwrap()).collect()
    }

    #[test]
    fn a_certificate_is_read() {
        let der = unhex(EC);
        let parsed = parse(&der).unwrap();
        assert_eq!(parsed.signature, "ECDSA with SHA-256");
        assert_eq!(parsed.key, "ECDSA, P-256");
        assert_eq!(parsed.names, ["test.example", "*.test.example", "127.0.0.1"]);
        assert_eq!(fingerprint(&der).len(), 95);
    }

    #[test]
    fn damaged_certificates_do_not_panic() {
        let der = unhex(EC);
        for cut in [0, 1, 4, 30, 200, der.len() - 1] {
            let _ = parse(&der[..cut]);
        }
        assert!(parse(&[]).is_none());
        assert!(parse(&[0x30, 0x84, 0xff, 0xff, 0xff, 0xff]).is_none());
    }

    #[test]
    fn object_identifiers_are_spelled_out() {
        assert_eq!(oid(&[0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x01, 0x01, 0x0b]), "1.2.840.113549.1.1.11");
        assert_eq!(oid(&[0x55, 0x1d, 0x11]), "2.5.29.17");
        assert_eq!(oid(&[0x2b, 0x65, 0x70]), "1.3.101.112");
    }

    #[test]
    fn rsa_sizes_ignore_leading_zeros() {
        // BIT STRING (0 unused bits) { SEQUENCE { INTEGER 00 80 00, INTEGER 03 } }: a 16-bit modulus.
        assert_eq!(rsa_bits(&[0, 0x30, 0x08, 0x02, 0x03, 0x00, 0x80, 0x00, 0x02, 0x01, 0x03]), Some(16));
        assert_eq!(rsa_bits(&[0, 0x30, 0x07, 0x02, 0x03, 0x00, 0x40, 0x00, 0x02, 0x00]), Some(15));
    }

    #[test]
    fn errors_are_sorted() {
        let mut d = Details { valid_from: 100, valid_until: 200, subject: "a".into(), issuer: "a".into(), ..Details::default() };
        assert_eq!(kind(-201, Some(&d), 300), "expired");
        assert_eq!(kind(-201, Some(&d), 50), "not-yet-valid");
        assert_eq!(kind(-201, None, 50), "date");
        assert_eq!(kind(-202, Some(&d), 150), "self-signed");
        d.issuer = "b".into();
        assert_eq!(kind(-202, Some(&d), 150), "untrusted");
        assert_eq!(kind(-200, None, 0), "name");
        assert!(is_certificate_error(-201) && is_certificate_error(-150));
        assert!(!is_certificate_error(-105) && !is_certificate_error(-220) && !is_certificate_error(-2));
        assert_eq!(code_name(-201), "ERR_CERT_DATE_INVALID");
    }

    #[test]
    fn a_decision_covers_one_site_and_one_certificate() {
        let url = "https://bad.test:8443/a?b";
        let id = refuse(7, url, -202, None, "AA:BB".into(), 0);
        assert_eq!(refuse(7, url, -202, None, "AA:BB".into(), 0), id, "the same refusal is not stored twice");
        assert_eq!(refused_for(7, url), Some(id));
        assert_eq!(refused_for(8, url), None);
        assert!(!is_allowed(url, "AA:BB"));
        assert_eq!(allow(id, "https://elsewhere.test/"), None, "a number only counts for its own address");
        assert_eq!(allow(id, url).as_deref(), Some(url));
        assert!(is_allowed("https://bad.test:8443/other", "AA:BB"));
        assert!(!is_allowed("https://bad.test:8443/other", "CC:DD"), "another certificate is refused again");
        assert!(!is_allowed("https://bad.test/", "AA:BB"), "another port is another site");
        assert!(!is_allowed("https://other.test:8443/", "AA:BB"));
    }

    #[test]
    fn some_errors_cannot_be_overridden() {
        let revoked = refuse(9, "https://revoked.test/", -206, None, "EE".into(), 0);
        assert!(!refused(revoked, "https://revoked.test/").unwrap().can_continue);
        assert_eq!(allow(revoked, "https://revoked.test/"), None);
        let unknown = refuse(9, "https://nofingerprint.test/", -202, None, String::new(), 0);
        assert!(!refused(unknown, "https://nofingerprint.test/").unwrap().can_continue, "without a certificate there is nothing to remember");
        assert_eq!(allow(unknown, "https://nofingerprint.test/"), None);
    }

    #[test]
    fn the_error_page_address_round_trips() {
        let address = page_address(5, "https://x.test/a?b=c&d");
        assert_eq!(parse_page_address(&address), Some((Some(5), "https://x.test/a?b=c&d".to_string())));
        assert_eq!(parse_page_address("prism://settings/"), None);
        assert_eq!(parse_page_address("prism://certerror/"), Some((None, String::new())));
    }
}
