//! The segmented engine inside Prism: taking a download over from Chromium,
//! keeping the list and the database in step with the jobs, and checksums.

use std::collections::{HashMap, HashSet, VecDeque};
use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering::Relaxed;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use anyhow::{Context, Result};
use cef::{BeforeDownloadCallback, DownloadItemCallback, ImplDownloadItemCallback};
use sha2::{Digest, Sha256};
use tokio::sync::watch;

use super::segmented::{self, Access, Command, Engine, MIN_SIZE, Meta, Outcome, Probe, Stats, Tuning};
use super::{Downloads, Row, ask_where, file_name, free_path, lock};
use crate::cef_engine::{EngineEvent, cookies, emit};
use crate::services;
use crate::storage::db::DownloadState;

/// What Chromium asks to have decided.
pub(super) struct Offer {
    /// CEF's download id.
    pub id: u32,
    /// After redirects.
    pub url: String,
    pub original_url: String,
    pub total: u64,
    pub name: String,
}

struct Job {
    command: watch::Sender<Command>,
    stats: Arc<Stats>,
}

struct Check {
    expected: String,
    /// Size and modification time the hash was made of.
    of: (u64, Option<SystemTime>),
    /// `None` while hashing; an empty hash if the file cannot be read.
    sha256: Option<String>,
}

/// Downloads Chromium is told to forget.
#[derive(Default)]
struct Handoff {
    deciding: HashSet<u32>,
    dropped: HashSet<u32>,
    /// The way to cancel, kept until it is known whether to.
    callbacks: HashMap<u32, DownloadItemCallback>,
}

#[derive(Default)]
struct Seen {
    referers: VecDeque<(String, String)>,
    not_get: VecDeque<String>,
}

pub(super) struct Native {
    pub engine: Arc<Engine>,
    /// Running and waiting jobs, by database record.
    jobs: Mutex<HashMap<i64, Job>>,
    handoff: Mutex<Handoff>,
    seen: Mutex<Seen>,
    errors: Mutex<HashMap<i64, String>>,
    checks: Mutex<HashMap<i64, Check>>,
    /// Held while a file name is chosen and claimed.
    names: Mutex<()>,
}

impl Native {
    pub fn new(max_active: u32) -> Self {
        Self {
            engine: Arc::new(Engine::new(max_active, Tuning::default())),
            jobs: Mutex::default(),
            handoff: Mutex::default(),
            seen: Mutex::default(),
            errors: Mutex::default(),
            checks: Mutex::default(),
            names: Mutex::default(),
        }
    }

    pub fn saw_request(&self, url: &str, referer: String) {
        let mut seen = lock(&self.seen);
        seen.referers.push_front((url.to_string(), referer));
        seen.referers.truncate(64);
    }

    pub fn saw_method(&self, url: &str, method: &str) {
        let mut seen = lock(&self.seen);
        seen.not_get.retain(|u| u != url);
        if !method.eq_ignore_ascii_case("GET") {
            seen.not_get.push_front(url.to_string());
            seen.not_get.truncate(32);
        }
    }

    /// Whether it is worth asking the server for ranges.
    pub fn wants(&self, offer: &Offer) -> bool {
        let web = |u: &str| u.starts_with("https://") || u.starts_with("http://");
        let seen = lock(&self.seen);
        web(&offer.url)
            && (offer.total == 0 || offer.total >= MIN_SIZE)
            && !seen.not_get.iter().any(|u| *u == offer.url || *u == offer.original_url)
    }

    /// The `Referer` for `url`: the one Chromium sent, else what the default
    /// policy would make of the page.
    fn referer(&self, url: &str, page: &str) -> String {
        let seen = lock(&self.seen).referers.iter().find(|(u, _)| u == url).map(|(_, r)| r.clone());
        seen.unwrap_or_else(|| default_referer(page, url))
    }

    /// An update from Chromium about a download that is not (or not yet) its own.
    pub fn intercepted(&self, id: u32, callback: &DownloadItemCallback, running: bool) -> bool {
        let mut handoff = lock(&self.handoff);
        if handoff.dropped.contains(&id) {
            drop(handoff);
            callback.cancel();
            return true;
        }
        if running {
            handoff.callbacks.insert(id, callback.clone());
        } else {
            handoff.callbacks.remove(&id);
        }
        handoff.deciding.contains(&id)
    }

    /// Chromium transfers this one after all.
    pub fn kept(&self, id: u32) {
        let mut handoff = lock(&self.handoff);
        handoff.deciding.remove(&id);
        handoff.callbacks.remove(&id);
    }

    /// Stop Chromium's transfer: not answering `before` is not enough once it runs.
    fn take_from_chromium(&self, id: u32, before: BeforeDownloadCallback) {
        let callback = {
            let mut handoff = lock(&self.handoff);
            handoff.deciding.remove(&id);
            handoff.dropped.insert(id);
            handoff.callbacks.remove(&id)
        };
        if let Some(callback) = callback {
            callback.cancel();
        }
        drop(before);
    }

    pub fn pause(&self, record: i64) -> bool {
        lock(&self.jobs).get(&record).map(|job| job.command.send_replace(Command::Pause)).is_some()
    }

    /// Complete a row that Chromium does not transfer.
    pub fn fill(&self, row: &mut Row, state: DownloadState) {
        if let Some(job) = lock(&self.jobs).get(&row.id) {
            row.state = match *job.command.borrow() {
                Command::Run if job.stats.queued.load(Relaxed) => "queued",
                Command::Run => "active",
                _ => "paused",
            };
            row.total = job.stats.total.load(Relaxed);
            row.received = job.stats.received.load(Relaxed);
            row.speed = job.stats.speed.load(Relaxed);
            row.threads = job.stats.connections.load(Relaxed);
        } else if state == DownloadState::InProgress
            && let Ok(meta) = segmented::load(&row.path)
        {
            // Paused, possibly by closing Prism.
            row.state = "paused";
            (row.received, row.total) = (meta.received(), meta.total);
        }
        if row.state == "failed" {
            row.error = lock(&self.errors).get(&row.id).cloned().unwrap_or_default();
        }
        if let Some(check) = lock(&self.checks).get(&row.id) {
            row.sha256 = check.sha256.clone().unwrap_or_default();
            row.check = match &check.sha256 {
                None => "hashing",
                Some(hash) if hash.is_empty() => "error",
                Some(_) if check.expected.is_empty() => "",
                Some(hash) if *hash == check.expected => "match",
                Some(_) => "mismatch",
            };
        }
    }

    /// `(jobs, received, total, speed)` of the jobs under way.
    pub fn summary(&self) -> (usize, u64, u64, u64) {
        lock(&self.jobs).values().fold((0, 0, 0, 0), |(n, received, total, speed), job| {
            let s = &job.stats;
            (n + 1, received + s.received.load(Relaxed), total + s.total.load(Relaxed), speed + s.speed.load(Relaxed))
        })
    }
}

fn default_referer(page: &str, url: &str) -> String {
    let (Ok(mut page), Ok(url)) = (url::Url::parse(page), url::Url::parse(url)) else { return String::new() };
    if !matches!(page.scheme(), "http" | "https") || (page.scheme() == "https" && url.scheme() == "http") {
        return String::new();
    }
    if page.origin() != url.origin() {
        return format!("{}/", page.origin().ascii_serialization());
    }
    page.set_fragment(None);
    let _ = page.set_username("");
    let _ = page.set_password(None);
    page.into()
}

/// Chromium's own `User-Agent`, unless the settings name another.
fn user_agent() -> String {
    services::get().config().engine.custom_user_agent.clone().unwrap_or_else(|| {
        format!(
            "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/{}.0.0.0 Safari/537.36",
            cef::sys::CHROME_VERSION_MAJOR
        )
    })
}

async fn access(urls: &[&str]) -> Access {
    let mut access = Access { user_agent: user_agent(), cookies: Vec::new() };
    for url in urls {
        if let Some(cookie) = cookies::header_for(url).await {
            access.cookies.push((url.to_string(), cookie));
        }
    }
    access
}

fn changed() {
    emit(EngineEvent::DownloadsChanged);
}

/// Another name next to `target`, for when it was taken during the transfer.
fn free_sibling(target: &Path) -> PathBuf {
    free_path(target.parent().unwrap_or(Path::new(".")), &file_name(target))
}

fn hash(path: &Path) -> Result<String> {
    let mut file = std::fs::File::open(path)?;
    let (mut digest, mut block) = (Sha256::new(), vec![0; 1 << 20]);
    loop {
        match file.read(&mut block)? {
            0 => break,
            n => digest.update(&block[..n]),
        }
    }
    Ok(digest.finalize().iter().map(|b| format!("{b:02x}")).collect())
}

impl Downloads {
    /// Ask for ranges while Chromium waits for its target, then decide.
    pub(super) fn hand_off(&'static self, offer: Offer, page: &str, callback: BeforeDownloadCallback) {
        let first = if offer.original_url.starts_with("http") { offer.original_url.clone() } else { offer.url.clone() };
        let referer = self.native.referer(&first, page);
        lock(&self.native.handoff).deciding.insert(offer.id);
        services::get().runtime.spawn(async move {
            let access = access(&[&first, &offer.url]).await;
            let probe = tokio::time::timeout(Duration::from_secs(8), self.native.engine.probe(&offer.url, &referer, &access)).await;
            let probe = probe
                .ok()
                .and_then(Result::ok)
                .flatten()
                .filter(|p| p.total >= MIN_SIZE && (offer.total == 0 || offer.total == p.total));
            let Some(probe) = probe else { return self.chromium(offer, callback, None) };

            let config = services::get().config();
            let chosen = if config.downloads.ask_where_to_save {
                let Some(file) = ask_where(&free_path(&config.downloads.download_dir, &offer.name)).await else {
                    return self.native.take_from_chromium(offer.id, callback);
                };
                Some(file)
            } else {
                None
            };
            match self.reserve(&offer, &first, &referer, &probe, chosen.clone()) {
                Ok((record, target)) => {
                    self.native.take_from_chromium(offer.id, callback);
                    self.start(record, target, Some(access));
                    changed();
                }
                Err(err) => {
                    eprintln!("prism: the download is left to Chromium: {err:#}");
                    self.chromium(offer, callback, chosen);
                }
            }
        });
    }

    /// Claim a file name and enter the download in the list.
    fn reserve(&self, offer: &Offer, url: &str, referer: &str, probe: &Probe, chosen: Option<PathBuf>) -> Result<(i64, PathBuf)> {
        let config = services::get().config();
        let _names = lock(&self.native.names);
        let overwrite = chosen.is_some();
        let target = chosen.unwrap_or_else(|| free_path(&config.downloads.download_dir, &offer.name));
        if let Some(dir) = target.parent() {
            std::fs::create_dir_all(dir)?;
        }
        // The dialog confirmed replacing it; leftovers of a failed attempt go too.
        if overwrite && !services::db().download_under_way(&target, -1)? {
            segmented::discard(&target);
        }
        let meta = Meta::new(url, referer, overwrite, probe, config.downloads.segments, self.native.engine.tuning.min_segment);
        segmented::reserve(&target, &meta).context("the partial file cannot be created")?;
        let record = services::db().insert_download(&file_name(&target), url, &target, probe.total);
        if record.is_err() {
            segmented::discard(&target);
        }
        Ok((record?, target))
    }

    /// Run the job reserved at `target`, or wake it if it is winding down.
    fn start(&'static self, record: i64, target: PathBuf, known: Option<Access>) {
        let Ok(meta) = segmented::load(&target) else { return };
        let (command, mut commands) = watch::channel(Command::Run);
        let stats = Arc::new(Stats::default());
        stats.queued.store(true, Relaxed);
        stats.total.store(meta.total, Relaxed);
        stats.received.store(meta.received(), Relaxed);
        {
            let mut jobs = lock(&self.native.jobs);
            if let Some(job) = jobs.get(&record) {
                job.command.send_replace(Command::Run);
                return;
            }
            jobs.insert(record, Job { command, stats: stats.clone() });
        }
        lock(&self.native.errors).remove(&record);
        services::get().runtime.spawn(async move {
            let access = match known {
                Some(access) => access,
                None => access(&[&meta.url, &meta.resolved]).await,
            };
            loop {
                let outcome = self.native.engine.run(&target, &access, &stats, &mut commands, free_sibling, &changed).await;
                let mut jobs = lock(&self.native.jobs);
                // Resumed while it was still stopping.
                if outcome == Outcome::Paused && *commands.borrow() == Command::Run {
                    continue;
                }
                self.settle(record, &stats, outcome);
                jobs.remove(&record);
                break;
            }
            changed();
        });
    }

    fn settle(&self, record: i64, stats: &Stats, outcome: Outcome) {
        let (received, total) = (stats.received.load(Relaxed), stats.total.load(Relaxed));
        let db = services::db();
        let saved = match outcome {
            Outcome::Completed(path) => db.finish_download(record, &file_name(&path), &path, total),
            Outcome::Paused => db.update_download(record, received, total, DownloadState::InProgress),
            Outcome::Canceled => db.update_download(record, received, total, DownloadState::Canceled),
            Outcome::Failed(why) => {
                eprintln!("prism: a download failed: {why}");
                lock(&self.native.errors).insert(record, why);
                db.update_download(record, received, total, DownloadState::Failed)
            }
        };
        if let Err(err) = saved {
            eprintln!("prism: the download list was not updated: {err:#}");
        }
    }

    /// The unfinished file of `record`, if it is this record's to continue.
    fn partial(&self, record: i64) -> Option<PathBuf> {
        let db = services::db();
        let r = db.download(record).ok().flatten()?;
        let open = matches!(r.state, DownloadState::InProgress | DownloadState::Failed);
        let ours = open && segmented::meta_path(&r.save_path).exists() && !db.download_under_way(&r.save_path, record).ok()?;
        ours.then_some(r.save_path)
    }

    pub(super) fn resume_native(&'static self, record: i64) -> bool {
        if let Some(job) = lock(&self.native.jobs).get(&record) {
            job.command.send_replace(Command::Run);
            return true;
        }
        let Some(target) = self.partial(record) else { return false };
        if let Ok(meta) = segmented::load(&target) {
            let saved = services::db().update_download(record, meta.received(), meta.total, DownloadState::InProgress);
            if saved.is_ok() {
                self.start(record, target, None);
                return true;
            }
        }
        // Damaged: nothing to continue from.
        segmented::discard(&target);
        false
    }

    pub(super) fn cancel_native(&self, record: i64) -> bool {
        if let Some(job) = lock(&self.native.jobs).get(&record) {
            job.command.send_replace(Command::Cancel);
            return true;
        }
        let Some(target) = self.partial(record) else { return false };
        segmented::discard(&target);
        let db = services::db();
        if let Ok(Some(r)) = db.download(record) {
            let _ = db.update_download(record, r.received_bytes, r.total_bytes, DownloadState::Canceled);
        }
        true
    }

    /// Forget one finished download. The file stays; an unfinished part does not.
    pub fn forget(&self, record: i64) -> Result<()> {
        let partial = self.partial(record);
        if services::db().delete_download(record)?
            && let Some(target) = partial
        {
            segmented::discard(&target);
        }
        Ok(())
    }

    /// Forget every finished download started at or after `since`.
    pub fn forget_since(&self, since: i64) -> Result<()> {
        let records = services::db().list_downloads(i64::MAX as usize)?;
        let failed = records.iter().filter(|r| r.started_at >= since && r.state == DownloadState::Failed);
        let partial: Vec<PathBuf> = failed.filter_map(|r| self.partial(r.id)).collect();
        services::db().clear_downloads(since)?;
        partial.iter().for_each(|target| segmented::discard(target));
        Ok(())
    }

    /// Hash a completed file and compare it with `expected` (may be empty).
    pub fn verify(&'static self, record: i64, expected: &str) {
        let Ok(Some(r)) = services::db().download(record) else { return };
        if r.state != DownloadState::Completed {
            return;
        }
        let expected = expected.trim().to_ascii_lowercase();
        let expected = expected.strip_prefix("sha256:").unwrap_or(&expected).trim().to_string();
        let of = std::fs::metadata(&r.save_path).map(|m| (m.len(), m.modified().ok())).unwrap_or_default();
        {
            let mut checks = lock(&self.native.checks);
            if let Some(check) = checks.get_mut(&record)
                && check.of == of
                && check.sha256.as_deref() != Some("")
            {
                check.expected = expected;
                drop(checks);
                return changed();
            }
            checks.insert(record, Check { expected, of, sha256: None });
        }
        changed();
        services::get().runtime.spawn_blocking(move || {
            let sha256 = hash(&r.save_path).unwrap_or_default();
            if let Some(check) = lock(&self.native.checks).get_mut(&record) {
                check.sha256 = Some(sha256);
            }
            changed();
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn referer_follows_the_default_policy() {
        let page = "https://a.test/x/y?q=1#top";
        assert_eq!(default_referer(page, "https://a.test/f.zip"), "https://a.test/x/y?q=1");
        assert_eq!(default_referer(page, "https://cdn.test/f.zip"), "https://a.test/");
        assert_eq!(default_referer(page, "http://a.test/f.zip"), "");
        assert_eq!(default_referer("prism://newtab/", "https://a.test/f.zip"), "");
    }

    #[test]
    fn only_large_plain_web_downloads_are_probed() {
        let native = Native::new(3);
        let offer = |url: &str, total| Offer { id: 1, url: url.into(), original_url: url.into(), total, name: String::new() };
        assert!(native.wants(&offer("https://a.test/f", MIN_SIZE)));
        assert!(native.wants(&offer("https://a.test/f", 0)), "an unknown size is asked for");
        assert!(!native.wants(&offer("https://a.test/f", MIN_SIZE - 1)));
        assert!(!native.wants(&offer("blob:https://a.test/f", MIN_SIZE)));
        native.saw_method("https://a.test/f", "POST");
        assert!(!native.wants(&offer("https://a.test/f", MIN_SIZE)));
        native.saw_method("https://a.test/f", "GET");
        assert!(native.wants(&offer("https://a.test/f", MIN_SIZE)));
    }
}
