//! Download manager.
//!
//! Destination choice and completion come from wry's
//! `with_download_started_handler` / `with_download_completed_handler`
//! (registered once on the shared WebKit context, see `engine.rs`). WebKit's
//! own `Download` object, captured from the context's `download-started`
//! signal, is kept alongside each item for live byte counts and cancellation.
//!
//! "Ask where to save": the synchronous wry callback cannot wait for a dialog,
//! so it cancels the request, Prism shows an `rfd` save dialog, records the
//! chosen path in [`DownloadPolicy::approved`] and restarts the download with
//! `webkit_web_view_download_uri`; the second callback then finds the path.
//!
//! Transfer speed: every [`DownloadManager::poll`] (4 Hz) feeds the received
//! byte count into a per-download [`Throughput`] meter, which reports the
//! average rate over the last [`RATE_WINDOW`]; the ETA follows from it.

use std::cell::RefCell;
use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::time::{Duration, Instant};

use webkit2gtk::{DownloadExt, URIRequestExt, URIResponseExt};

use crate::storage::db::{Database, DownloadRecord, DownloadState};
use crate::system::desktop;

/// Shared between the wry callback (UI thread) and the manager.
#[derive(Debug, Default)]
pub struct DownloadPolicy {
    pub dir: PathBuf,
    pub ask: bool,
    /// URL → destination picked in the save dialog for a restarted download.
    pub approved: HashMap<String, PathBuf>,
}

pub type SharedPolicy = Rc<RefCell<DownloadPolicy>>;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Decision {
    Save(PathBuf),
    Ask { filename: String },
}

impl DownloadPolicy {
    /// Decide where `url` goes. `suggested` is wry's default path; only its file name is used.
    pub fn decide(&mut self, url: &str, suggested: &Path) -> Decision {
        if let Some(path) = self.approved.remove(url) {
            return Decision::Save(path);
        }
        let filename = sanitize_filename(&suggested.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default());
        if self.ask {
            return Decision::Ask { filename };
        }
        let _ = std::fs::create_dir_all(&self.dir);
        Decision::Save(unique_path(&self.dir, &filename))
    }
}

/// Strip path separators and control characters from a server-suggested name.
pub fn sanitize_filename(name: &str) -> String {
    let cleaned: String = name
        .chars()
        .map(|c| if c == '/' || c == '\\' || c.is_control() { '_' } else { c })
        .collect();
    let cleaned = cleaned.trim().trim_start_matches('.').to_string();
    if cleaned.is_empty() { "download".into() } else { cleaned }
}

/// `dir/name`, or `dir/name (1).ext`, `(2)`… if taken. Multi-part extensions
/// (`.tar.gz`) stay intact.
pub fn unique_path(dir: &Path, filename: &str) -> PathBuf {
    let first = dir.join(filename);
    if !first.exists() {
        return first;
    }
    let (stem, ext) = match filename.find('.') {
        Some(i) if i > 0 => (&filename[..i], &filename[i..]),
        _ => (filename, ""),
    };
    (1..)
        .map(|n| dir.join(format!("{stem} ({n}){ext}")))
        .find(|p| !p.exists())
        .expect("unbounded counter always finds a free name")
}

/// Rate is averaged over this much history (smooths bursty network reads).
pub const RATE_WINDOW: Duration = Duration::from_secs(2);
/// Below this much history the rate is not shown ("Calculating speed…").
const RATE_MIN_SPAN: Duration = Duration::from_millis(900);

/// Rolling byte-throughput meter: (time, cumulative bytes) samples covering
/// [`RATE_WINDOW`], plus the newest sample older than it as the baseline.
#[derive(Debug, Default, Clone)]
pub struct Throughput {
    samples: VecDeque<(Instant, u64)>,
}

impl Throughput {
    pub fn record(&mut self, at: Instant, bytes: u64) {
        // A smaller count means the transfer restarted: old samples no longer apply.
        if self.samples.back().is_some_and(|&(_, last)| bytes < last) {
            self.samples.clear();
        }
        self.samples.push_back((at, bytes));
        while self.samples.len() > 2 && at.saturating_duration_since(self.samples[1].0) >= RATE_WINDOW {
            self.samples.pop_front();
        }
    }

    /// Average bytes per second over the window, or `None` until enough history exists.
    pub fn bytes_per_sec(&self) -> Option<f64> {
        let (&(t0, b0), &(t1, b1)) = (self.samples.front()?, self.samples.back()?);
        let span = t1.saturating_duration_since(t0);
        (span >= RATE_MIN_SPAN).then(|| b1.saturating_sub(b0) as f64 / span.as_secs_f64())
    }
}

pub struct DownloadItem {
    pub record: DownloadRecord,
    handle: Option<webkit2gtk::Download>,
    rate: Throughput,
}

impl DownloadItem {
    /// 0..1, or -1 when the size is unknown.
    pub fn progress(&self) -> f32 {
        let r = &self.record;
        match r.state {
            DownloadState::Completed => 1.0,
            _ if r.total_bytes > 0 => (r.received_bytes as f32 / r.total_bytes as f32).clamp(0.0, 1.0),
            DownloadState::InProgress => -1.0,
            _ => 0.0,
        }
    }

    /// Status line under the progress bar, e.g. `527.3 MB / 5.4 GB • 18.4 MB/s • 4m 32s left`.
    pub fn detail(&self) -> String {
        status_line(&self.record, self.rate.bytes_per_sec())
    }

    /// Host the file came from (empty for `data:`/`blob:` URLs).
    pub fn source(&self) -> String {
        host_of(&self.record.url)
    }
}

fn status_line(r: &DownloadRecord, rate: Option<f64>) -> String {
    match r.state {
        DownloadState::InProgress => {
            let size = if r.total_bytes > 0 {
                format!("{} / {}", human_bytes(r.received_bytes), human_bytes(r.total_bytes))
            } else {
                human_bytes(r.received_bytes)
            };
            match rate {
                None => format!("{size} • Calculating speed…"),
                Some(bps) if bps < 1.0 => format!("{size} • Stalled"),
                Some(bps) => {
                    let speed = format!("{}/s", human_bytes(bps as u64));
                    match r.total_bytes.checked_sub(r.received_bytes).filter(|_| r.total_bytes > 0) {
                        Some(left) => format!("{size} • {speed} • {} left", format_eta((left as f64 / bps).ceil() as u64)),
                        None => format!("{size} • {speed}"),
                    }
                }
            }
        }
        DownloadState::Completed => format!("{} • Completed", human_bytes(r.total_bytes.max(r.received_bytes))),
        DownloadState::Failed => "Failed".into(),
        DownloadState::Canceled => "Canceled".into(),
    }
}

/// `45s`, `4m 32s`, `2h 05m`.
pub fn format_eta(secs: u64) -> String {
    match secs {
        s if s < 60 => format!("{s}s"),
        s if s < 3600 => format!("{}m {}s", s / 60, s % 60),
        s => format!("{}h {:02}m", s / 3600, (s % 3600) / 60),
    }
}

pub struct DownloadManager {
    items: Vec<DownloadItem>,
    /// WebKit downloads seen on `download-started` but not yet given a path.
    unclaimed: Vec<webkit2gtk::Download>,
    pub policy: SharedPolicy,
}

impl DownloadManager {
    pub fn new(db: &Database, dir: PathBuf, ask: bool) -> Self {
        let items = db
            .list_downloads(50)
            .unwrap_or_default()
            .into_iter()
            .map(|record| DownloadItem { record, handle: None, rate: Throughput::default() })
            .collect();
        Self {
            items,
            unclaimed: Vec::new(),
            policy: Rc::new(RefCell::new(DownloadPolicy { dir, ask, approved: HashMap::new() })),
        }
    }

    pub fn items(&self) -> &[DownloadItem] {
        &self.items
    }

    pub fn set_policy(&self, dir: PathBuf, ask: bool) {
        let mut p = self.policy.borrow_mut();
        p.dir = dir;
        p.ask = ask;
    }

    pub fn webkit_started(&mut self, download: webkit2gtk::Download) {
        self.unclaimed.retain(|d| d.destination().is_none() && d.response().is_none());
        self.unclaimed.push(download);
    }

    /// wry accepted `url` into `path`.
    pub fn started(&mut self, db: &Database, url: &str, path: &Path) {
        let handle = self
            .unclaimed
            .iter()
            .position(|d| d.request().and_then(|r| r.uri()).is_some_and(|u| u == url))
            .map(|i| self.unclaimed.remove(i));
        let filename = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| "download".into());
        let total = handle.as_ref().and_then(|d| d.response()).map(|r| r.content_length()).unwrap_or(0);
        let id = db.insert_download(&filename, url, path, total).unwrap_or(-1);
        let mut rate = Throughput::default();
        rate.record(Instant::now(), 0);
        self.items.insert(
            0,
            DownloadItem {
                record: DownloadRecord {
                    id,
                    filename,
                    url: url.to_string(),
                    save_path: path.to_path_buf(),
                    total_bytes: total,
                    received_bytes: 0,
                    state: DownloadState::InProgress,
                    started_at: crate::storage::db::now(),
                },
                handle,
                rate,
            },
        );
    }

    /// wry reported completion. Returns the finished file name on success.
    pub fn completed(&mut self, db: &Database, url: &str, path: Option<&Path>, success: bool) -> Option<String> {
        self.unclaimed.retain(|d| d.request().and_then(|r| r.uri()).is_none_or(|u| u != url));
        let item = self.items.iter_mut().find(|i| {
            i.record.state == DownloadState::InProgress
                && i.record.url == url
                && path.is_none_or(|p| p == i.record.save_path)
        })?;
        if let Some(h) = item.handle.take() {
            item.record.received_bytes = h.received_data_length();
            if let Some(len) = h.response().map(|r| r.content_length()).filter(|l| *l > 0) {
                item.record.total_bytes = len;
            }
        }
        item.record.state = if success { DownloadState::Completed } else { DownloadState::Failed };
        if success && item.record.total_bytes == 0 {
            item.record.total_bytes = item.record.received_bytes;
        }
        let r = &item.record;
        let _ = db.update_download(r.id, r.received_bytes, r.total_bytes, r.state);
        success.then(|| r.filename.clone())
    }

    /// Refresh byte counters from WebKit and feed the speed meters. Returns
    /// true while anything is running (the speed/ETA text moves even when the
    /// byte count stalls).
    pub fn poll(&mut self, db: &Database) -> bool {
        let now = Instant::now();
        let mut active = false;
        for item in self.items.iter_mut().filter(|i| i.record.state == DownloadState::InProgress) {
            active = true;
            let Some(h) = &item.handle else { continue };
            let received = h.received_data_length();
            let total = h.response().map(|r| r.content_length()).unwrap_or(item.record.total_bytes);
            item.rate.record(now, received);
            if received != item.record.received_bytes || total != item.record.total_bytes {
                item.record.received_bytes = received;
                item.record.total_bytes = total;
                let _ = db.update_download(item.record.id, received, total, DownloadState::InProgress);
            }
        }
        active
    }

    /// Abort a running download: WebKit stops the transfer, the partial file
    /// is removed and the entry shows "Canceled".
    pub fn cancel(&mut self, db: &Database, id: i64) {
        let Some(index) = self.items.iter().position(|i| i.record.id == id && i.record.state == DownloadState::InProgress) else {
            return;
        };
        // The handle is normally claimed in `started`; if that match failed,
        // the WebKit download is still among the unclaimed ones.
        let url = self.items[index].record.url.clone();
        let stray = self
            .unclaimed
            .iter()
            .position(|d| d.request().and_then(|r| r.uri()).is_some_and(|u| u == url))
            .map(|i| self.unclaimed.remove(i));
        let item = &mut self.items[index];
        {
            // Mark first: WebKit reports the cancellation as a failed completion.
            item.record.state = DownloadState::Canceled;
            if let Some(h) = item.handle.take().or(stray) {
                h.cancel();
            }
            let _ = std::fs::remove_file(&item.record.save_path);
            let r = &item.record;
            let _ = db.update_download(r.id, r.received_bytes, r.total_bytes, r.state);
        }
    }

    pub fn open(&self, id: i64) {
        if let Some(item) = self.find(id) {
            desktop::open_path(&item.record.save_path);
        }
    }

    pub fn show_in_folder(&self, id: i64) {
        if let Some(item) = self.find(id) {
            desktop::show_in_folder(&item.record.save_path);
        }
    }

    /// Forget one finished entry (the file stays on disk).
    pub fn remove(&mut self, db: &Database, id: i64) {
        if self.items.iter().any(|i| i.record.id == id && i.record.state != DownloadState::InProgress) {
            let _ = db.delete_download(id);
            self.items.retain(|i| i.record.id != id);
        }
    }

    /// Drop every finished entry from the list (files stay on disk).
    pub fn clear_list(&mut self, db: &Database) {
        let _ = db.clear_finished_downloads();
        self.items.retain(|i| i.record.state == DownloadState::InProgress);
    }

    /// Reload from the database (after "Clear browsing data").
    pub fn reload(&mut self, db: &Database) {
        let active: Vec<DownloadItem> = self.items.drain(..).filter(|i| i.record.state == DownloadState::InProgress).collect();
        let ids: Vec<i64> = active.iter().map(|i| i.record.id).collect();
        self.items = active;
        self.items.extend(
            db.list_downloads(50)
                .unwrap_or_default()
                .into_iter()
                .filter(|r| !ids.contains(&r.id))
                .map(|record| DownloadItem { record, handle: None, rate: Throughput::default() }),
        );
    }

    fn find(&self, id: i64) -> Option<&DownloadItem> {
        self.items.iter().find(|i| i.record.id == id)
    }

    pub fn active_count(&self) -> usize {
        self.items.iter().filter(|i| i.record.state == DownloadState::InProgress).count()
    }

    /// Combined progress of running downloads with a known size (-1 if none).
    pub fn overall_progress(&self) -> f32 {
        let (got, total) = self
            .items
            .iter()
            .filter(|i| i.record.state == DownloadState::InProgress && i.record.total_bytes > 0)
            .fold((0u64, 0u64), |(g, t), i| (g + i.record.received_bytes, t + i.record.total_bytes));
        if total == 0 { -1.0 } else { (got as f32 / total as f32).clamp(0.0, 1.0) }
    }

    /// Cancel every running download and remove its partial file (used at shutdown).
    pub fn cancel_all(&mut self, db: &Database) {
        let ids: Vec<i64> = self.items.iter().filter(|i| i.record.state == DownloadState::InProgress).map(|i| i.record.id).collect();
        for id in ids {
            self.cancel(db, id);
        }
    }
}

pub fn human_bytes(n: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    let mut v = n as f64;
    let mut unit = 0;
    while v >= 1024.0 && unit < UNITS.len() - 1 {
        v /= 1024.0;
        unit += 1;
    }
    if unit == 0 { format!("{n} B") } else { format!("{v:.1} {}", UNITS[unit]) }
}

fn host_of(url: &str) -> String {
    url::Url::parse(url).ok().and_then(|u| u.host_str().map(str::to_string)).unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dedupes_names() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(unique_path(dir.path(), "a.tar.gz"), dir.path().join("a.tar.gz"));
        std::fs::write(dir.path().join("a.tar.gz"), "").unwrap();
        assert_eq!(unique_path(dir.path(), "a.tar.gz"), dir.path().join("a (1).tar.gz"));
        std::fs::write(dir.path().join("a (1).tar.gz"), "").unwrap();
        assert_eq!(unique_path(dir.path(), "a.tar.gz"), dir.path().join("a (2).tar.gz"));
        std::fs::write(dir.path().join("README"), "").unwrap();
        assert_eq!(unique_path(dir.path(), "README"), dir.path().join("README (1)"));
    }

    #[test]
    fn policy_and_names() {
        let dir = tempfile::tempdir().unwrap();
        let mut p = DownloadPolicy { dir: dir.path().into(), ask: false, approved: HashMap::new() };
        assert_eq!(p.decide("u", Path::new("/x/../evil/f.pdf")), Decision::Save(dir.path().join("f.pdf")));
        p.ask = true;
        assert_eq!(p.decide("u", Path::new("/x/f.pdf")), Decision::Ask { filename: "f.pdf".into() });
        p.approved.insert("u".into(), "/chosen/f.pdf".into());
        assert_eq!(p.decide("u", Path::new("/x/f.pdf")), Decision::Save("/chosen/f.pdf".into()));
        assert_eq!(sanitize_filename("../../.bashrc"), "_.._.bashrc");
        assert_eq!(sanitize_filename(""), "download");
        assert_eq!(human_bytes(1536), "1.5 KB");
    }

    #[test]
    fn throughput_averages_over_the_window() {
        let t0 = Instant::now();
        let mut meter = Throughput::default();
        meter.record(t0, 0);
        meter.record(t0 + Duration::from_millis(500), 500_000);
        assert_eq!(meter.bytes_per_sec(), None, "too little history to show a speed");
        // 1 MB/s for 3 s, sampled at 4 Hz like `poll`.
        for step in 3..=12u64 {
            meter.record(t0 + Duration::from_millis(250 * step), 250_000 * step);
        }
        assert!((meter.bytes_per_sec().unwrap() - 1_000_000.0).abs() < 1.0);
        // The window forgets the start: a stall shows up within RATE_WINDOW.
        let stalled = t0 + Duration::from_millis(3000) + RATE_WINDOW;
        meter.record(stalled, 3_000_000);
        assert_eq!(meter.bytes_per_sec(), Some(0.0));
        // A restart (fewer bytes) resets the history.
        meter.record(stalled + Duration::from_millis(250), 10);
        assert_eq!(meter.bytes_per_sec(), None);
    }

    #[test]
    fn status_lines() {
        let mut r = DownloadRecord {
            id: 1,
            filename: "big.iso".into(),
            url: "https://mirror.test/big.iso".into(),
            save_path: "/tmp/big.iso".into(),
            total_bytes: 5_798_205_849, // 5.4 GB
            received_bytes: 552_913_715, // 527.3 MB
            state: DownloadState::InProgress,
            started_at: 0,
        };
        assert_eq!(status_line(&r, None), "527.3 MB / 5.4 GB • Calculating speed…");
        assert_eq!(status_line(&r, Some(0.0)), "527.3 MB / 5.4 GB • Stalled");
        let mbps = 18.4 * 1024.0 * 1024.0;
        assert_eq!(status_line(&r, Some(mbps)), "527.3 MB / 5.4 GB • 18.4 MB/s • 4m 32s left");
        r.total_bytes = 0;
        assert_eq!(status_line(&r, Some(mbps)), "527.3 MB • 18.4 MB/s");
        r.state = DownloadState::Completed;
        r.total_bytes = 5_798_205_849;
        assert_eq!(status_line(&r, None), "5.4 GB • Completed");
        r.state = DownloadState::Canceled;
        assert_eq!(status_line(&r, Some(mbps)), "Canceled");
        r.state = DownloadState::Failed;
        assert_eq!(status_line(&r, None), "Failed");
        assert_eq!(format_eta(9), "9s");
        assert_eq!(format_eta(272), "4m 32s");
        assert_eq!(format_eta(7500), "2h 05m");
    }
}
