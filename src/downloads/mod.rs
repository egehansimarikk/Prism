//! Downloads: where files go, progress, and pause / resume / cancel.
//!
//! Large files from servers that serve byte ranges are taken over from Chromium
//! by the [`segmented`] engine (see `native`); everything else is Chromium's.

mod native;
pub mod segmented;

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard};

use cef::*;
use serde::Serialize;

use crate::cef_engine::{EngineEvent, emit, text};
use crate::services;
use crate::storage::db::{DownloadRecord, DownloadState};

struct Active {
    record: i64,
    callback: Option<DownloadItemCallback>,
    received: u64,
    total: u64,
    speed: u64,
    paused: bool,
}

pub struct Downloads {
    /// Chromium's own transfers, by CEF's download id.
    active: Mutex<HashMap<u32, Active>>,
    native: native::Native,
}

/// One row of the download list.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Row {
    pub id: i64,
    pub name: String,
    pub url: String,
    pub path: PathBuf,
    /// `active`, `queued`, `paused`, `completed`, `failed` or `canceled`.
    pub state: &'static str,
    pub received: u64,
    pub total: u64,
    pub speed: u64,
    pub started_at: i64,
    pub exists: bool,
    /// Segments receiving right now; 0 for Chromium's own transfers.
    pub threads: u32,
    /// SHA-256 of the file, once asked for.
    pub sha256: String,
    /// `""`, `hashing`, `match`, `mismatch` or `error`.
    pub check: &'static str,
    /// Why it failed, if known.
    pub error: String,
}

impl Row {
    /// 0..=1, or -1 when the size is unknown.
    pub fn progress(&self) -> f32 {
        if self.total == 0 { -1.0 } else { (self.received as f64 / self.total as f64).min(1.0) as f32 }
    }

    pub fn detail(&self) -> String {
        match self.state {
            "active" => {
                let left = (self.total > self.received && self.speed > 0)
                    .then(|| format!(" · {} left", duration((self.total - self.received) / self.speed)));
                let size = if self.total > 0 { format!("{} of {}", bytes(self.received), bytes(self.total)) } else { bytes(self.received) };
                format!("{size} · {}/s{}", bytes(self.speed), left.unwrap_or_default())
            }
            "queued" => format!("Waiting for a free slot · {} of {}", bytes(self.received), bytes(self.total)),
            "paused" => format!("Paused · {} of {}", bytes(self.received), bytes(self.total)),
            "completed" if !self.exists => "Deleted or moved".into(),
            "completed" => bytes(self.total.max(self.received)),
            "canceled" => "Canceled".into(),
            _ if !self.error.is_empty() => format!("Failed · {}", self.error),
            _ => "Failed".into(),
        }
    }
}

pub fn bytes(n: u64) -> String {
    const UNITS: [&str; 5] = ["B", "kB", "MB", "GB", "TB"];
    let mut value = n as f64;
    let mut unit = 0;
    while value >= 1000.0 && unit < UNITS.len() - 1 {
        value /= 1000.0;
        unit += 1;
    }
    if unit == 0 { format!("{n} B") } else { format!("{value:.1} {}", UNITS[unit]) }
}

fn duration(seconds: u64) -> String {
    match seconds {
        s if s < 60 => format!("{s} s"),
        s if s < 3600 => format!("{} min", s.div_ceil(60)),
        s => format!("{} h {} min", s / 3600, s % 3600 / 60),
    }
}

/// A plain file name, whatever the server suggested.
pub fn safe_name(name: &str) -> String {
    let name: String = name.chars().map(|c| if c == '/' || c == '\\' || c.is_control() { '_' } else { c }).collect();
    let name = name.trim().trim_start_matches('.').trim();
    let mut out = String::new();
    for c in name.chars() {
        if out.len() + c.len_utf8() > 200 {
            break;
        }
        out.push(c);
    }
    if out.is_empty() { "download".into() } else { out }
}

/// `dir/name`, or `dir/name (2).ext` … if that exists or is being downloaded.
pub fn free_path(dir: &Path, name: &str) -> PathBuf {
    let name = safe_name(name);
    let (stem, extension) = match name.rfind('.') {
        // Keep double extensions such as .tar.gz together.
        Some(dot) => {
            let start = name[..dot].rfind(".tar").filter(|s| s + 4 == dot).unwrap_or(dot);
            name.split_at(start)
        }
        None => (name.as_str(), ""),
    };
    (1..).map(|n| dir.join(if n == 1 { name.clone() } else { format!("{stem} ({n}){extension}") }))
        .find(|p| !p.exists() && !segmented::part_path(p).exists())
        .unwrap_or_else(|| dir.join(&name))
}

impl Downloads {
    pub fn new(max_active: u32) -> Self {
        Self { active: Mutex::default(), native: native::Native::new(max_active) }
    }

    /// What a page sent a download's request with (CEF's IO thread).
    pub fn saw_request(&self, url: &str, referer: String) {
        self.native.saw_request(url, referer);
    }

    /// A download that is not a plain `GET` cannot be asked for a second time.
    pub fn saw_method(&self, url: &str, method: &str) {
        self.native.saw_method(url, method);
    }

    /// The setting for how many files transfer at once changed.
    pub fn set_max_active(&self, limit: u32) {
        self.native.engine.set_max_active(limit);
    }

    /// CEF's UI thread: choose who transfers the file, and where to.
    pub fn begin(&'static self, item: &DownloadItem, suggested: &str, page: &str, callback: &BeforeDownloadCallback) {
        let offer = native::Offer {
            id: item.id(),
            url: text(item.url()),
            original_url: text(item.original_url()),
            total: item.total_bytes().max(0) as u64,
            name: suggested.to_string(),
        };
        if self.native.wants(&offer) {
            self.hand_off(offer, page, callback.clone());
        } else {
            self.chromium(offer, callback.clone(), None);
        }
    }

    /// Let Chromium transfer the file, asking where to first if the user wants that.
    fn chromium(&'static self, offer: native::Offer, callback: BeforeDownloadCallback, chosen: Option<PathBuf>) {
        let config = services::get().config();
        let ask = chosen.is_none() && config.downloads.ask_where_to_save;
        let target = chosen.unwrap_or_else(|| free_path(&config.downloads.download_dir, &offer.name));
        let start = move |target: PathBuf| {
            if let Some(dir) = target.parent() {
                let _ = std::fs::create_dir_all(dir);
            }
            let name = file_name(&target);
            match services::db().insert_download(&name, &offer.url, &target, offer.total) {
                Ok(record) => {
                    let entry = Active { record, callback: None, received: 0, total: offer.total, speed: 0, paused: false };
                    self.lock().insert(offer.id, entry);
                }
                Err(err) => eprintln!("prism: a download is missing from the list: {err:#}"),
            }
            self.native.kept(offer.id);
            callback.cont(Some(&target.to_string_lossy().as_ref().into()), 0);
            emit(EngineEvent::DownloadsChanged);
        };
        if !ask {
            start(target);
            return;
        }
        services::get().runtime.spawn(async move {
            // Dropping the callback without an answer cancels the download.
            if let Some(file) = ask_where(&target).await {
                start(file);
            }
        });
    }

    fn lock(&self) -> MutexGuard<'_, HashMap<u32, Active>> {
        lock(&self.active)
    }

    pub fn updated(&self, item: &DownloadItem, callback: &DownloadItemCallback) {
        let id = item.id();
        let tracked = self.lock().contains_key(&id);
        if !tracked && self.native.intercepted(id, callback, item.is_in_progress() == 1) {
            return;
        }
        let mut active = self.lock();
        let Some(entry) = active.get_mut(&id) else { return };
        entry.received = item.received_bytes().max(0) as u64;
        entry.total = item.total_bytes().max(0) as u64;
        entry.speed = item.current_speed().max(0) as u64;
        entry.paused = item.is_paused() == 1;
        entry.callback = Some(callback.clone());
        let state = if item.is_complete() == 1 {
            DownloadState::Completed
        } else if item.is_canceled() == 1 {
            DownloadState::Canceled
        } else if item.is_in_progress() != 1 {
            DownloadState::Failed
        } else {
            return;
        };
        let (record, received, total) = (entry.record, entry.received, entry.total.max(entry.received));
        active.remove(&id);
        drop(active);
        let _ = services::db().update_download(record, received, total, state);
    }

    fn with(&self, record: i64, f: impl FnOnce(&DownloadItemCallback)) {
        // Cloned out of the lock: CEF may call `updated` before returning.
        let callback = self.lock().values().find(|a| a.record == record).and_then(|a| a.callback.clone());
        if let Some(callback) = callback {
            f(&callback);
        }
    }

    pub fn pause(&self, record: i64) {
        if !self.native.pause(record) {
            self.with(record, |c| c.pause());
        }
    }

    pub fn resume(&'static self, record: i64) {
        if !self.resume_native(record) {
            self.with(record, |c| c.resume());
        }
    }

    pub fn cancel(&self, record: i64) {
        if !self.cancel_native(record) {
            self.with(record, |c| c.cancel());
        }
    }

    /// Continue a failed download from its partial file. `false`: there is none,
    /// so it has to be downloaded again.
    pub fn retry(&'static self, record: i64) -> bool {
        self.resume_native(record)
    }

    /// The address a download came from.
    pub fn url(&self, record: i64) -> Option<String> {
        services::db().download(record).ok().flatten().map(|r| r.url)
    }

    /// Newest first, live numbers included.
    pub fn rows(&self, limit: usize) -> Vec<Row> {
        let records = services::db().list_downloads(limit).unwrap_or_default();
        records.into_iter().map(|r| self.row(r)).collect()
    }

    pub fn find(&self, record: i64) -> Option<Row> {
        // Not while the database is held: a job that finishes takes the two locks the other way round.
        let found = services::db().download(record);
        found.ok().flatten().map(|r| self.row(r))
    }

    fn row(&self, r: DownloadRecord) -> Row {
        let mut row = Row {
            id: r.id,
            exists: r.save_path.exists(),
            name: r.filename,
            url: r.url,
            path: r.save_path,
            state: match r.state {
                DownloadState::Completed => "completed",
                DownloadState::Canceled => "canceled",
                _ => "failed",
            },
            received: r.received_bytes,
            total: r.total_bytes,
            speed: 0,
            started_at: r.started_at,
            threads: 0,
            sha256: String::new(),
            check: "",
            error: String::new(),
        };
        let chromium = self.lock().values().find(|a| a.record == r.id).map(|a| (a.paused, a.received, a.total, a.speed));
        if let Some((paused, received, total, speed)) = chromium {
            row.state = if paused { "paused" } else { "active" };
            (row.received, row.total, row.speed) = (received, total, speed);
        } else {
            self.native.fill(&mut row, r.state);
        }
        row
    }

    /// `(running, overall progress, bytes per second)` for the toolbar and the popover.
    pub fn summary(&self) -> (usize, f32, u64) {
        let mut sum = self.native.summary();
        for a in self.lock().values() {
            sum.0 += 1;
            sum.1 += a.received;
            sum.2 += a.total;
            sum.3 += if a.paused { 0 } else { a.speed };
        }
        let (running, received, total, speed) = sum;
        (running, if total == 0 { -1.0 } else { received as f32 / total as f32 }, speed)
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|e| e.into_inner())
}

fn file_name(path: &Path) -> String {
    path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default()
}

/// The "Save file" dialog. `None`: the user gave up.
async fn ask_where(suggested: &Path) -> Option<PathBuf> {
    let mut dialog = rfd::AsyncFileDialog::new().set_title("Save file");
    if let Some(dir) = suggested.parent() {
        dialog = dialog.set_directory(dir);
    }
    if let Some(name) = suggested.file_name() {
        dialog = dialog.set_file_name(name.to_string_lossy());
    }
    dialog.save_file().await.map(|file| file.path().to_path_buf())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_are_safe_and_unique() {
        assert_eq!(safe_name("../../etc/passwd"), "_.._etc_passwd");
        assert_eq!(safe_name(" .bashrc "), "bashrc");
        assert_eq!(safe_name(""), "download");
        assert!(safe_name(&"ü".repeat(300)).len() <= 200);
        let dir = tempfile::tempdir().unwrap();
        for expected in ["a.tar.gz", "a (2).tar.gz", "a (3).tar.gz"] {
            let path = free_path(dir.path(), "a.tar.gz");
            assert_eq!(path.file_name().unwrap(), expected);
            std::fs::write(path, "").unwrap();
        }
        assert_eq!(free_path(dir.path(), "b").file_name().unwrap(), "b");
    }

    #[test]
    fn rows_describe_themselves() {
        let mut row = Row {
            id: 1, name: "a".into(), url: String::new(), path: PathBuf::new(), state: "active",
            received: 1_500_000, total: 3_000_000, speed: 500_000, started_at: 0, exists: true,
            threads: 0, sha256: String::new(), check: "", error: String::new(),
        };
        assert_eq!(row.detail(), "1.5 MB of 3.0 MB · 500.0 kB/s · 3 s left");
        assert_eq!(row.progress(), 0.5);
        row.total = 0;
        assert_eq!(row.progress(), -1.0);
        row.state = "completed";
        row.exists = false;
        assert_eq!(row.detail(), "Deleted or moved");
        assert_eq!(duration(3700), "1 h 1 min");
    }
}
