//! Site icons for the New Tab shortcut tiles.
//!
//! Icons are fetched from the sites themselves (a host the user visited or
//! pinned: its home page, then `/favicon.ico`), never from a third-party
//! favicon service, and cached in `~/.cache/prism/favicons/<host>.<ext>`. A
//! `<host>.none` marker records a failure so it is retried only after a week.
//! Only public host names are fetched: IP addresses and `localhost` get the
//! letter badge, so a page cannot make Prism probe the local network.

use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use anyhow::{Result, anyhow, bail};
use base64::Engine as _;
use regex::Regex;

const PAGE_LIMIT: usize = 256 * 1024;
const ICON_LIMIT: usize = 128 * 1024;
const RETRY_AFTER: Duration = Duration::from_secs(7 * 24 * 3600);
const TIMEOUT: Duration = Duration::from_secs(8);
const EXTENSIONS: [&str; 6] = ["png", "ico", "svg", "jpg", "webp", "gif"];

pub fn cache_dir() -> PathBuf {
    dirs::cache_dir().unwrap_or_else(|| PathBuf::from(".cache")).join("prism").join("favicons")
}

/// Host names worth fetching an icon for: DNS names only, safe as a file name.
pub fn fetchable_host(host: &str) -> bool {
    let ok_chars = !host.is_empty()
        && host.len() <= 253
        && host.contains('.')
        && host.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'.');
    ok_chars
        && host.parse::<std::net::IpAddr>().is_err()
        && !host.starts_with('.')
        && !host.contains("..")
        && !host.ends_with(".local")
        && !host.ends_with(".localhost")
        && !host.ends_with(".internal")
}

/// `(MIME type, file extension)` of a supported icon image, from its bytes.
pub fn sniff(bytes: &[u8]) -> Option<(&'static str, &'static str)> {
    if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        Some(("image/png", "png"))
    } else if bytes.starts_with(&[0, 0, 1, 0]) {
        Some(("image/x-icon", "ico"))
    } else if bytes.starts_with(&[0xFF, 0xD8, 0xFF]) {
        Some(("image/jpeg", "jpg"))
    } else if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        Some(("image/gif", "gif"))
    } else if bytes.len() >= 12 && &bytes[..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        Some(("image/webp", "webp"))
    } else {
        let head = String::from_utf8_lossy(&bytes[..bytes.len().min(512)]).to_lowercase();
        (head.contains("<svg") && !head.contains("<html")).then_some(("image/svg+xml", "svg"))
    }
}

fn mime_of(ext: &str) -> &'static str {
    match ext {
        "png" => "image/png",
        "ico" => "image/x-icon",
        "svg" => "image/svg+xml",
        "jpg" => "image/jpeg",
        "webp" => "image/webp",
        _ => "image/gif",
    }
}

/// The cached icon of `host` as a `data:` URL.
pub fn cached(dir: &Path, host: &str) -> Option<String> {
    if !fetchable_host(host) {
        return None;
    }
    EXTENSIONS.iter().find_map(|ext| {
        let bytes = std::fs::read(dir.join(format!("{host}.{ext}"))).ok()?;
        Some(format!("data:{};base64,{}", mime_of(ext), base64::engine::general_purpose::STANDARD.encode(bytes)))
    })
}

/// Keep the icon Chromium already downloaded for an open page.
pub fn store(dir: &Path, host: &str, png: &[u8]) -> Result<()> {
    if !fetchable_host(host) || !png.starts_with(b"\x89PNG") || png.len() > ICON_LIMIT {
        return Ok(());
    }
    std::fs::create_dir_all(dir)?;
    let tmp = dir.join(format!(".{host}.{}.tmp", std::process::id()));
    std::fs::write(&tmp, png)?;
    std::fs::rename(&tmp, dir.join(format!("{host}.png")))?;
    Ok(())
}

/// The cached icon for Prism's own toolbar, in a format it can draw.
pub fn image(dir: &Path, host: &str) -> Option<slint::Image> {
    if !fetchable_host(host) {
        return None;
    }
    let path = ["png", "jpg", "svg"].iter().map(|e| dir.join(format!("{host}.{e}"))).find(|p| p.exists())?;
    slint::Image::load_from_path(&path).ok()
}

/// Should a fetch for `host` be started? Not when it is cached or failed recently.
pub fn needs_fetch(dir: &Path, host: &str) -> bool {
    if !fetchable_host(host) {
        return false;
    }
    if EXTENSIONS.iter().any(|ext| dir.join(format!("{host}.{ext}")).exists()) {
        return false;
    }
    let marker = dir.join(format!("{host}.none"));
    match std::fs::metadata(&marker).and_then(|m| m.modified()) {
        Ok(at) => SystemTime::now().duration_since(at).map(|age| age > RETRY_AFTER).unwrap_or(false),
        Err(_) => true,
    }
}

fn largest_dimension(sizes: &str) -> u32 {
    if sizes.trim().eq_ignore_ascii_case("any") {
        return 64;
    }
    sizes
        .split_whitespace()
        .filter_map(|s| s.to_ascii_lowercase().split_once('x').and_then(|(w, h)| Some(w.parse::<u32>().ok()?.max(h.parse::<u32>().ok()?))))
        .max()
        .unwrap_or(0)
}

/// Icon URLs a page declares, best first. Tiles show 32px, so sizes up to 256
/// are preferred, the largest of them first.
pub fn icon_candidates(html: &str, base: &url::Url) -> Vec<url::Url> {
    let tag = Regex::new(r"(?is)<link\b[^>]*>").expect("valid regex");
    let attr = Regex::new(r#"(?is)([a-z][a-z0-9-]*)\s*=\s*(?:"([^"]*)"|'([^']*)'|([^\s>]+))"#).expect("valid regex");
    let mut found: Vec<(u32, usize, url::Url)> = Vec::new();
    for (order, m) in tag.find_iter(html).enumerate() {
        let (mut rel, mut href, mut sizes) = (String::new(), String::new(), String::new());
        for cap in attr.captures_iter(m.as_str()) {
            let value = cap.get(2).or(cap.get(3)).or(cap.get(4)).map_or("", |v| v.as_str()).to_string();
            match cap[1].to_ascii_lowercase().as_str() {
                "rel" => rel = value.to_ascii_lowercase(),
                "href" => href = value,
                "sizes" => sizes = value,
                _ => {}
            }
        }
        let is_icon = rel.split_whitespace().any(|r| r == "icon" || r == "apple-touch-icon");
        if !is_icon || href.trim().is_empty() {
            continue;
        }
        let Ok(url) = base.join(href.trim()) else { continue };
        if !matches!(url.scheme(), "http" | "https") {
            continue;
        }
        let size = largest_dimension(&sizes);
        let score = if size == 0 { 16 } else if size > 256 { 1 } else { size };
        found.push((score, order, url));
    }
    found.sort_by(|a, b| b.0.cmp(&a.0).then(a.1.cmp(&b.1)));
    let mut urls: Vec<url::Url> = Vec::new();
    for (_, _, url) in found {
        if !urls.contains(&url) {
            urls.push(url);
        }
    }
    urls
}

async fn read_limited(mut response: reqwest::Response, limit: usize) -> Result<Vec<u8>> {
    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await? {
        body.extend_from_slice(&chunk);
        if body.len() > limit {
            body.truncate(limit);
            break;
        }
    }
    Ok(body)
}

/// Download the icon of `host` into `dir` (or record that there is none).
pub async fn fetch(dir: &Path, host: &str) -> Result<()> {
    if !fetchable_host(host) {
        bail!("not a public host name");
    }
    let _ = std::fs::create_dir_all(dir);
    let result = download(host).await;
    match &result {
        Ok((ext, bytes)) => {
            let _ = std::fs::remove_file(dir.join(format!("{host}.none")));
            let tmp = dir.join(format!(".{host}.tmp"));
            std::fs::write(&tmp, bytes)?;
            std::fs::rename(&tmp, dir.join(format!("{host}.{ext}")))?;
        }
        Err(_) => {
            let _ = std::fs::write(dir.join(format!("{host}.none")), b"");
        }
    }
    result.map(|_| ())
}

async fn download(host: &str) -> Result<(&'static str, Vec<u8>)> {
    let client = super::plain_client(TIMEOUT)?;
    let home = url::Url::parse(&format!("https://{host}/"))?;
    let mut candidates = Vec::new();
    if let Ok(response) = client.get(home.clone()).send().await
        && response.status().is_success() {
            let base = response.url().clone();
            if let Ok(bytes) = read_limited(response, PAGE_LIMIT).await {
                candidates = icon_candidates(&String::from_utf8_lossy(&bytes), &base);
            }
        }
    candidates.push(home.join("/favicon.ico")?);
    for url in candidates.into_iter().take(4) {
        let Ok(response) = client.get(url).send().await else { continue };
        if !response.status().is_success() || response.content_length().is_some_and(|n| n as usize > ICON_LIMIT) {
            continue;
        }
        let Ok(bytes) = read_limited(response, ICON_LIMIT + 1).await else { continue };
        if bytes.len() > ICON_LIMIT {
            continue;
        }
        if let Some((_, ext)) = sniff(&bytes) {
            return Ok((ext, bytes));
        }
    }
    Err(anyhow!("{host} has no usable icon"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn base() -> url::Url {
        url::Url::parse("https://example.com/app/index.html").unwrap()
    }

    #[test]
    fn declared_icons_are_ranked_and_resolved() {
        let html = r#"<head><link rel="stylesheet" href="/s.css">
            <LINK REL="shortcut icon" HREF="/favicon-16.png" sizes="16x16">
            <link rel='icon' href='icons/32.png' sizes='32x32'>
            <link rel="apple-touch-icon" href="//cdn.example.com/touch.png" sizes="180x180">
            <link rel="icon" href="/huge.png" sizes="512x512">
            <link rel="mask-icon" href="/mask.svg">
            <link rel="icon" href="data:image/png;base64,AAAA">
            <link rel="icon" href="/plain.ico"></head>"#;
        let urls: Vec<String> = icon_candidates(html, &base()).iter().map(|u| u.to_string()).collect();
        assert_eq!(
            urls,
            [
                "https://cdn.example.com/touch.png",
                "https://example.com/app/icons/32.png",
                "https://example.com/favicon-16.png",
                "https://example.com/plain.ico",
                "https://example.com/huge.png",
            ]
        );
        assert!(icon_candidates("<p>no links</p>", &base()).is_empty());
    }

    #[test]
    fn icon_bytes_are_sniffed() {
        assert_eq!(sniff(b"\x89PNG\r\n\x1a\n....").unwrap().1, "png");
        assert_eq!(sniff(&[0, 0, 1, 0, 1, 0]).unwrap().1, "ico");
        assert_eq!(sniff(&[0xFF, 0xD8, 0xFF, 0xE0]).unwrap().1, "jpg");
        assert_eq!(sniff(b"GIF89a....").unwrap().1, "gif");
        assert_eq!(sniff(b"RIFF\x10\0\0\0WEBPVP8 ").unwrap().1, "webp");
        assert_eq!(sniff(b"<?xml version=\"1.0\"?><svg xmlns=\"http://www.w3.org/2000/svg\"/>").unwrap().1, "svg");
        assert_eq!(sniff(b"<html><body>not found <svg></body>"), None, "an HTML error page is not an icon");
        assert_eq!(sniff(b"hello"), None);
    }

    #[test]
    fn only_public_dns_names_are_fetched() {
        assert!(fetchable_host("github.com"));
        assert!(fetchable_host("xn--bcher-kva.example"));
        for bad in ["localhost", "127.0.0.1", "192.168.1.1", "a/b.com", "a..com", "", "printer.local", "nas.internal", "../etc"] {
            assert!(!fetchable_host(bad), "{bad}");
        }
    }

    #[test]
    fn cache_lookup_and_retry_rules() {
        let dir = tempfile::tempdir().unwrap();
        let d = dir.path();
        assert!(needs_fetch(d, "a.test"));
        assert_eq!(cached(d, "a.test"), None);

        std::fs::write(d.join("a.test.png"), b"\x89PNG\r\n\x1a\n").unwrap();
        assert!(!needs_fetch(d, "a.test"));
        assert!(cached(d, "a.test").unwrap().starts_with("data:image/png;base64,"));

        std::fs::write(d.join("b.test.none"), b"").unwrap();
        assert!(!needs_fetch(d, "b.test"), "a recent failure is not retried");
        let old = SystemTime::now() - Duration::from_secs(8 * 24 * 3600);
        std::fs::File::options().write(true).open(d.join("b.test.none")).unwrap().set_modified(old).unwrap();
        assert!(needs_fetch(d, "b.test"), "a week-old failure is retried");
    }

    #[test]
    fn size_limits_use_the_largest_declared_edge() {
        assert_eq!(largest_dimension("16x16 32x32"), 32);
        assert_eq!(largest_dimension("any"), 64);
        assert_eq!(largest_dimension("bogus"), 0);
    }
}
