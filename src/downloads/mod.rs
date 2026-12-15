//! Downloads: where files go, progress, and pause / resume / cancel.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use cef::*;
use serde::Serialize;

use crate::cef_engine::{EngineEvent, emit, text};
use crate::services;
use crate::storage::db::DownloadState;

struct Active {
    record: i64,
    callback: Option<DownloadItemCallback>,
    received: u64,
    total: u64,
    speed: u64,
    paused: bool,
}

#[derive(Default)]
pub struct Downloads {
    /// By CEF's download id.
    active: Mutex<HashMap<u32, Active>>,
}

/// One row of the download list.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Row {
    pub id: i64,
    pub name: String,
    pub url: String,
    pub path: PathBuf,
    /// `active`, `paused`, `completed`, `failed` or `canceled`.
    pub state: &'static str,
    pub received: u64,
    pub total: u64,
    pub speed: u64,
    pub started_at: i64,
    pub exists: bool,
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
            "paused" => format!("Paused · {} of {}", bytes(self.received), bytes(self.total)),
            "completed" if !self.exists => "Deleted or moved".into(),
            "completed" => bytes(self.total.max(self.received)),
            "canceled" => "Canceled".into(),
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

/// `dir/name`, or `dir/name (2).ext` … if that exists.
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
        .find(|p| !p.exists())
        .unwrap_or_else(|| dir.join(&name))
}

impl Downloads {
    /// CEF's UI thread: choose the target and let the transfer start.
    pub fn begin(&self, item: &DownloadItem, suggested: &str, callback: &BeforeDownloadCallback) {
        let config = services::get().config();
        let (id, url, total) = (item.id(), text(item.url()), item.total_bytes().max(0) as u64);
        let target = free_path(&config.downloads.download_dir, suggested);
        let callback = callback.clone();
        let start = move |target: PathBuf| {
            if let Some(dir) = target.parent() {
                let _ = std::fs::create_dir_all(dir);
            }
            let name = target.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
            match services::db().insert_download(&name, &url, &target, total) {
                Ok(record) => {
                    let entry = Active { record, callback: None, received: 0, total, speed: 0, paused: false };
                    services::get().downloads.lock().insert(id, entry);
                }
                Err(err) => eprintln!("prism: a download is missing from the list: {err:#}"),
            }
            callback.cont(Some(&target.to_string_lossy().as_ref().into()), 0);
            emit(EngineEvent::DownloadsChanged);
        };
        if !config.downloads.ask_where_to_save {
            start(target);
            return;
        }
        services::get().runtime.spawn(async move {
            let mut dialog = rfd::AsyncFileDialog::new().set_title("Save file");
            if let Some(dir) = target.parent() {
                dialog = dialog.set_directory(dir);
            }
            if let Some(name) = target.file_name() {
                dialog = dialog.set_file_name(name.to_string_lossy());
            }
            // Dropping the callback without an answer cancels the download.
            if let Some(file) = dialog.save_file().await {
                start(file.path().to_path_buf());
            }
        });
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<u32, Active>> {
        self.active.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn updated(&self, item: &DownloadItem, callback: &DownloadItemCallback) {
        let id = item.id();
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
        self.with(record, |c| c.pause());
    }

    pub fn resume(&self, record: i64) {
        self.with(record, |c| c.resume());
    }

    pub fn cancel(&self, record: i64) {
        self.with(record, |c| c.cancel());
    }

    /// Newest first, live numbers included.
    pub fn rows(&self, limit: usize) -> Vec<Row> {
        let records = services::db().list_downloads(limit).unwrap_or_default();
        let active = self.lock();
        records
            .into_iter()
            .map(|r| {
                let live = active.values().find(|a| a.record == r.id);
                let state = match (live, r.state) {
                    (Some(a), _) if a.paused => "paused",
                    (Some(_), _) => "active",
                    (None, DownloadState::Completed) => "completed",
                    (None, DownloadState::Canceled) => "canceled",
                    (None, _) => "failed",
                };
                Row {
                    id: r.id,
                    name: r.filename,
                    url: r.url,
                    exists: r.save_path.exists(),
                    path: r.save_path,
                    state,
                    received: live.map_or(r.received_bytes, |a| a.received),
                    total: live.map_or(r.total_bytes, |a| a.total),
                    speed: live.map_or(0, |a| a.speed),
                    started_at: r.started_at,
                }
            })
            .collect()
    }

    /// `(running, overall progress)` for the toolbar button.
    pub fn summary(&self) -> (usize, f32) {
        let active = self.lock();
        let (received, total) = active.values().fold((0, 0), |(r, t), a| (r + a.received, t + a.total));
        (active.len(), if total == 0 { -1.0 } else { received as f32 / total as f32 })
    }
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
