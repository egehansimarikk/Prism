//! The segmented engine: parallel HTTP range requests written in place into
//! `<name>.prismpart`, with `<name>.prismpart.meta` saying how far each segment got.
//!
//! It knows nothing about the rest of Prism, so that `tests/segmented_download.rs`
//! can drive it against a local server.

use std::fs::{File, OpenOptions};
use std::io::{self, Write as _};
use std::os::unix::fs::{FileExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering::Relaxed};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use reqwest::header::{self, HeaderMap, HeaderName};
use reqwest::{Client, RequestBuilder, StatusCode, Url};
use serde::{Deserialize, Serialize};
use tokio::sync::{OwnedSemaphorePermit, Semaphore, watch};
use tokio::task::JoinSet;

/// Smaller files are not worth splitting.
pub const MIN_SIZE: u64 = 2 * 1024 * 1024;
pub const MAX_SEGMENTS: u32 = 16;
/// How much a segment collects before writing it.
const BUFFER: usize = 256 * 1024;

#[derive(Debug, Clone)]
pub struct Tuning {
    /// No segment is planned smaller than this.
    pub min_segment: u64,
    /// A connection that delivers nothing for this long is dropped and retried.
    pub idle_timeout: Duration,
    /// First pause before a retry; it doubles up to `retry_cap`.
    pub retry_base: Duration,
    pub retry_cap: Duration,
    /// Attempts in a row without any progress before giving up.
    pub max_retries: u32,
    /// How often progress is measured and written to disk.
    pub save_every: Duration,
}

impl Default for Tuning {
    fn default() -> Self {
        Self {
            min_segment: 1024 * 1024,
            idle_timeout: Duration::from_secs(30),
            retry_base: Duration::from_millis(500),
            retry_cap: Duration::from_secs(30),
            max_retries: 8,
            save_every: Duration::from_millis(500),
        }
    }
}

/// What the browser would have sent. Kept in memory only.
#[derive(Debug, Clone, Default)]
pub struct Access {
    pub user_agent: String,
    /// `Cookie` headers, each with the address it was collected for.
    pub cookies: Vec<(String, String)>,
}

impl Access {
    fn apply(&self, url: &Url, referer: &str, mut request: RequestBuilder) -> RequestBuilder {
        // Ranges are of the file as stored, so it must not be compressed on the way.
        request = request.header(header::ACCEPT_ENCODING, "identity");
        if !self.user_agent.is_empty() {
            request = request.header(header::USER_AGENT, &self.user_agent);
        }
        if !referer.is_empty() {
            request = request.header(header::REFERER, referer);
        }
        // The one collected for this very address, else for its origin: paths may matter.
        let same = |wanted: fn(&Url, &Url) -> bool| self.cookies.iter().find(|(from, _)| Url::parse(from).is_ok_and(|from| wanted(&from, url)));
        let cookie = same(|a, b| a == b).or_else(|| same(|a, b| a.origin() == b.origin()));
        match cookie {
            Some((_, cookie)) => request.header(header::COOKIE, cookie),
            None => request,
        }
    }
}

/// A server that serves byte ranges of a file.
#[derive(Debug, Clone, PartialEq)]
pub struct Probe {
    /// Where redirects ended.
    pub url: String,
    pub total: u64,
    pub etag: Option<String>,
    pub last_modified: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct Chunk {
    pub start: u64,
    /// The next byte to fetch; everything before it is in the file.
    pub current: u64,
    /// One past the last byte.
    pub end: u64,
}

/// `<name>.prismpart.meta`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Meta {
    /// The address before redirects: it can issue a fresh signed link.
    pub url: String,
    /// Where it last led.
    pub resolved: String,
    pub referer: String,
    /// The user chose this name, so an existing file is replaced.
    pub overwrite: bool,
    pub total: u64,
    pub etag: Option<String>,
    pub last_modified: Option<String>,
    pub chunks: Vec<Chunk>,
}

impl Meta {
    pub fn new(url: &str, referer: &str, overwrite: bool, probe: &Probe, segments: u32, min_segment: u64) -> Self {
        Self {
            url: url.into(),
            resolved: probe.url.clone(),
            referer: referer.into(),
            overwrite,
            total: probe.total,
            etag: probe.etag.clone(),
            last_modified: probe.last_modified.clone(),
            chunks: plan(probe.total, segments, min_segment),
        }
    }

    pub fn received(&self) -> u64 {
        self.chunks.iter().map(|c| c.current.saturating_sub(c.start)).sum()
    }

    fn same_file(&self, probe: &Probe) -> bool {
        let differs = |a: &Option<String>, b: &Option<String>| matches!((a, b), (Some(a), Some(b)) if a != b);
        self.total == probe.total
            && if self.etag.is_some() && probe.etag.is_some() {
                !differs(&self.etag, &probe.etag)
            } else {
                !differs(&self.last_modified, &probe.last_modified)
            }
    }

    /// What `If-Range` may carry: a weak `ETag` is not allowed there.
    fn validator(&self) -> Option<String> {
        self.etag.clone().filter(|e| !e.starts_with("W/")).or_else(|| self.last_modified.clone())
    }

    fn consistent(&self) -> bool {
        let mut next = 0;
        self.chunks.iter().all(|c| {
            let ok = c.start == next && c.start <= c.current && c.current <= c.end;
            next = c.end;
            ok
        }) && next == self.total
    }
}

fn plan(total: u64, segments: u32, min_segment: u64) -> Vec<Chunk> {
    let count = u64::from(segments.clamp(1, MAX_SEGMENTS)).min(total.div_ceil(min_segment.max(1))).max(1);
    let size = total / count;
    (0..count)
        .map(|i| {
            let start = i * size;
            Chunk { start, current: start, end: if i + 1 == count { total } else { start + size } }
        })
        .collect()
}

fn with_suffix(target: &Path, suffix: &str) -> PathBuf {
    let mut name = target.as_os_str().to_owned();
    name.push(suffix);
    PathBuf::from(name)
}

pub fn part_path(target: &Path) -> PathBuf {
    with_suffix(target, ".prismpart")
}

pub fn meta_path(target: &Path) -> PathBuf {
    with_suffix(target, ".prismpart.meta")
}

pub fn load(target: &Path) -> Result<Meta> {
    let meta: Meta = serde_json::from_slice(&std::fs::read(meta_path(target))?)?;
    if !meta.consistent() {
        bail!("the resume information is damaged");
    }
    Ok(meta)
}

/// Replaced in one step, so a crash leaves the old or the new one.
fn save(target: &Path, meta: &Meta) -> io::Result<()> {
    let temporary = with_suffix(target, ".prismpart.meta~");
    // Signed links are credentials.
    let mut file = OpenOptions::new().write(true).create(true).truncate(true).mode(0o600).open(&temporary)?;
    file.write_all(&serde_json::to_vec(meta).map_err(io::Error::other)?)?;
    file.sync_data()?;
    std::fs::rename(temporary, meta_path(target))
}

/// Claim `target`: create its partial file and resume information. Fails if a
/// download of that name is already under way.
pub fn reserve(target: &Path, meta: &Meta) -> io::Result<()> {
    let part = part_path(target);
    let file = OpenOptions::new().write(true).create_new(true).open(&part)?;
    let done = file.set_len(meta.total).and_then(|()| save(target, meta));
    if done.is_err() {
        discard(target);
    }
    done
}

/// Delete what an unfinished download left behind.
pub fn discard(target: &Path) {
    let _ = std::fs::remove_file(part_path(target));
    let _ = std::fs::remove_file(meta_path(target));
    let _ = std::fs::remove_file(with_suffix(target, ".prismpart.meta~"));
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Command {
    Run,
    Pause,
    Cancel,
}

/// Live numbers of one job.
#[derive(Debug, Default)]
pub struct Stats {
    pub total: AtomicU64,
    pub received: AtomicU64,
    /// Bytes per second.
    pub speed: AtomicU64,
    /// Segments that are receiving right now.
    pub connections: AtomicU32,
    /// Waiting for a free slot.
    pub queued: std::sync::atomic::AtomicBool,
}

#[derive(Debug, PartialEq)]
pub enum Outcome {
    /// Where the file ended up.
    Completed(PathBuf),
    Paused,
    Canceled,
    /// The partial file is kept; running the job again continues it.
    Failed(String),
}

/// At most `limit` jobs transfer at once, the others wait in line.
struct Scheduler {
    permits: Arc<Semaphore>,
    /// `(limit, permits still to be taken back)`.
    size: Arc<Mutex<(u32, u32)>>,
}

struct Slot {
    permit: Option<OwnedSemaphorePermit>,
    size: Arc<Mutex<(u32, u32)>>,
}

impl Drop for Slot {
    fn drop(&mut self) {
        let mut size = self.size.lock().unwrap_or_else(|e| e.into_inner());
        if size.1 > 0
            && let Some(permit) = self.permit.take()
        {
            size.1 -= 1;
            permit.forget();
        }
    }
}

impl Scheduler {
    fn new(limit: u32) -> Self {
        let limit = limit.max(1);
        Self { permits: Arc::new(Semaphore::new(limit as usize)), size: Arc::new(Mutex::new((limit, 0))) }
    }

    fn set_limit(&self, new: u32) {
        let new = new.max(1);
        let mut size = self.size.lock().unwrap_or_else(|e| e.into_inner());
        let (limit, debt) = *size;
        *size = if new >= limit {
            let repaid = debt.min(new - limit);
            self.permits.add_permits((new - limit - repaid) as usize);
            (new, debt - repaid)
        } else {
            let taken = self.permits.forget_permits((limit - new) as usize) as u32;
            (new, debt + (limit - new - taken))
        };
    }

    async fn acquire(&self) -> Slot {
        // The semaphore is never closed.
        let permit = self.permits.clone().acquire_owned().await.ok();
        Slot { permit, size: self.size.clone() }
    }
}

/// Why a segment stopped.
enum Fault {
    /// Worth trying again, not before the given time.
    Transient(String, Option<Duration>),
    /// The link or the file is no longer what it was: resolve it again.
    Stale(String),
    Fatal(String),
}

struct Segment {
    current: AtomicU64,
    start: u64,
    end: u64,
}

struct Transfer {
    file: Arc<File>,
    segments: Vec<Segment>,
    url: Url,
    referer: String,
    validator: Option<String>,
    total: u64,
    access: Access,
    stats: Arc<Stats>,
    tuning: Tuning,
}

impl Transfer {
    fn snapshot(&self, meta: &mut Meta) {
        for (chunk, segment) in meta.chunks.iter_mut().zip(&self.segments) {
            chunk.current = segment.current.load(Relaxed);
        }
    }
}

pub struct Engine {
    /// One connection pool per segment slot: on HTTP/2 a single pool would send
    /// every segment over the same TCP connection.
    clients: [OnceLock<Client>; MAX_SEGMENTS as usize],
    scheduler: Scheduler,
    pub tuning: Tuning,
}

impl Engine {
    pub fn new(max_active: u32, tuning: Tuning) -> Self {
        Self { clients: Default::default(), scheduler: Scheduler::new(max_active), tuning }
    }

    pub fn set_max_active(&self, limit: u32) {
        self.scheduler.set_limit(limit);
    }

    fn client(&self, slot: usize) -> Result<&Client> {
        let cell = &self.clients[slot % self.clients.len()];
        if cell.get().is_none() {
            let client = Client::builder()
                .no_gzip()
                // The referrer is the page's, not the address redirected from.
                .referer(false)
                .connect_timeout(Duration::from_secs(15))
                .read_timeout(self.tuning.idle_timeout)
                .tcp_keepalive(Duration::from_secs(30))
                .http2_adaptive_window(true)
                .build()
                .context("the download engine cannot start")?;
            let _ = cell.set(client);
        }
        cell.get().context("the download engine cannot start")
    }

    /// Ask for one byte. `None`: the server does not serve ranges.
    pub async fn probe(&self, url: &str, referer: &str, access: &Access) -> Result<Option<Probe>> {
        let parsed = Url::parse(url)?;
        let request = self.client(0)?.get(parsed.clone()).header(header::RANGE, "bytes=0-0");
        let response = access.apply(&parsed, referer, request).send().await.map_err(|e| anyhow!(describe(&e)))?;
        let status = response.status();
        if is_transient(status) {
            bail!("the server is busy (HTTP {})", status.as_u16());
        }
        if status != StatusCode::PARTIAL_CONTENT {
            if status.is_client_error() || status.is_server_error() {
                bail!("the server refused the link (HTTP {})", status.as_u16());
            }
            return Ok(None);
        }
        let headers = response.headers();
        let total = content_range(headers).map(|(_, total)| total);
        let encoded = text(headers, header::CONTENT_ENCODING).is_some_and(|e| e != "identity");
        let probe = total.filter(|_| !encoded).map(|total| Probe {
            url: response.url().to_string(),
            total,
            etag: text(headers, header::ETAG),
            last_modified: text(headers, header::LAST_MODIFIED),
        });
        // Read the byte so that the connection can be used again.
        let _ = response.bytes().await;
        Ok(probe)
    }

    /// The file `meta` describes, from the original address or else the last one.
    async fn resolve(&self, meta: &Meta, access: &Access) -> Result<Probe> {
        let mut attempt = 0;
        loop {
            let mut problem = None;
            let mut other = None;
            for url in [&meta.url, &meta.resolved] {
                match self.probe(url, &meta.referer, access).await {
                    Ok(Some(probe)) if meta.same_file(&probe) => return Ok(probe),
                    Ok(Some(probe)) => other = other.or(Some(probe)),
                    Ok(None) => problem = Some(anyhow!("the server no longer supports resuming")),
                    Err(err) => problem = Some(err),
                }
                if meta.url == meta.resolved {
                    break;
                }
            }
            if let Some(changed) = other {
                return Ok(changed);
            }
            attempt += 1;
            if attempt > self.tuning.max_retries {
                return Err(problem.unwrap_or_else(|| anyhow!("the server did not answer")));
            }
            tokio::time::sleep(self.backoff(attempt, None)).await;
        }
    }

    fn backoff(&self, attempt: u32, asked: Option<Duration>) -> Duration {
        let doubled = self.tuning.retry_base.saturating_mul(1 << (attempt.saturating_sub(1)).min(16));
        doubled.max(asked.unwrap_or_default()).min(self.tuning.retry_cap)
    }

    /// Run the job reserved at `target` until it finishes, fails or is told to stop.
    /// `rename` picks another name if `target` was taken in the meantime.
    pub async fn run(
        self: &Arc<Self>, target: &Path, access: &Access, stats: &Arc<Stats>, command: &mut watch::Receiver<Command>,
        rename: fn(&Path) -> PathBuf, on_change: &(dyn Fn() + Send + Sync),
    ) -> Outcome {
        stats.queued.store(true, Relaxed);
        on_change();
        let outcome = tokio::select! {
            biased;
            stop = stopped(command) => stop,
            _slot = async {
                let slot = self.scheduler.acquire().await;
                stats.queued.store(false, Relaxed);
                slot
            } => match self.transfer(target, access, stats, command, rename, on_change).await {
                Ok(outcome) => outcome,
                Err(err) => Outcome::Failed(format!("{err:#}")),
            },
        };
        stats.queued.store(false, Relaxed);
        stats.speed.store(0, Relaxed);
        if outcome == Outcome::Canceled {
            discard(target);
        }
        outcome
    }

    async fn transfer(
        self: &Arc<Self>, target: &Path, access: &Access, stats: &Arc<Stats>, command: &mut watch::Receiver<Command>,
        rename: fn(&Path) -> PathBuf, on_change: &(dyn Fn() + Send + Sync),
    ) -> Result<Outcome> {
        let mut meta = load(target).context("the download cannot be resumed")?;
        stats.total.store(meta.total, Relaxed);
        stats.received.store(meta.received(), Relaxed);
        on_change();
        // Progress at the last time the link went stale: without any since, give up.
        let mut stale_at = None;
        loop {
            let probe = tokio::select! {
                biased;
                stop = stopped(command) => return Ok(stop),
                probe = self.resolve(&meta, access) => probe?,
            };
            if meta.same_file(&probe) {
                meta.resolved = probe.url;
            } else {
                // Old and new bytes must not mix: start again in a new file.
                let segments = meta.chunks.len() as u32;
                meta = Meta::new(&meta.url, &meta.referer, meta.overwrite, &probe, segments, self.tuning.min_segment);
                discard(target);
                reserve(target, &meta).context("cannot restart the changed file")?;
                stats.total.store(meta.total, Relaxed);
                stats.received.store(0, Relaxed);
            }
            let file = OpenOptions::new().write(true).open(part_path(target)).context("the partial file is gone")?;
            if file.metadata()?.len() != meta.total {
                // Someone else touched it: nothing in it can be trusted.
                meta.chunks.iter_mut().for_each(|c| c.current = c.start);
                stats.received.store(0, Relaxed);
                file.set_len(meta.total)?;
            }
            let transfer = Arc::new(Transfer {
                file: Arc::new(file),
                segments: meta.chunks.iter().map(|c| Segment { current: c.current.into(), start: c.start, end: c.end }).collect(),
                url: Url::parse(&meta.resolved)?,
                referer: meta.referer.clone(),
                validator: meta.validator(),
                total: meta.total,
                access: access.clone(),
                stats: stats.clone(),
                tuning: self.tuning.clone(),
            });
            let mut workers = JoinSet::new();
            for (index, segment) in transfer.segments.iter().enumerate() {
                if segment.current.load(Relaxed) < segment.end {
                    let (engine, transfer) = (self.clone(), transfer.clone());
                    workers.spawn(async move { engine.segment(&transfer, index).await });
                }
            }

            let every = self.tuning.save_every;
            let mut ticker = tokio::time::interval_at(tokio::time::Instant::now() + every, every);
            let mut measured = (Instant::now(), stats.received.load(Relaxed));
            let fault = loop {
                tokio::select! {
                    biased;
                    stop = stopped(command) => {
                        halt(&mut workers).await;
                        transfer.snapshot(&mut meta);
                        if stop == Outcome::Paused {
                            checkpoint(target, &transfer.file, &meta).await?;
                        }
                        return Ok(stop);
                    }
                    _ = ticker.tick() => {
                        let now = (Instant::now(), stats.received.load(Relaxed));
                        let rate = now.1.saturating_sub(measured.1) as f64 / now.0.duration_since(measured.0).as_secs_f64().max(0.001);
                        let before = stats.speed.load(Relaxed) as f64;
                        stats.speed.store(if before == 0.0 { rate } else { rate * 0.6 + before * 0.4 } as u64, Relaxed);
                        measured = now;
                        transfer.snapshot(&mut meta);
                        checkpoint(target, &transfer.file, &meta).await?;
                        on_change();
                    }
                    finished = workers.join_next() => match finished {
                        None => break None,
                        Some(Ok(Ok(()))) => {}
                        Some(Ok(Err(fault))) => break Some(fault),
                        Some(Err(err)) => break Some(Fault::Fatal(format!("a segment stopped unexpectedly: {err}"))),
                    },
                }
            };
            halt(&mut workers).await;
            transfer.snapshot(&mut meta);
            checkpoint(target, &transfer.file, &meta).await?;
            match fault {
                None => break,
                Some(Fault::Stale(why)) => {
                    let received = Some(meta.received());
                    if stale_at == received {
                        bail!(why);
                    }
                    stale_at = received;
                }
                Some(Fault::Fatal(why) | Fault::Transient(why, _)) => bail!(why),
            }
        }

        if meta.received() != meta.total {
            bail!("the download ended early");
        }
        let part = part_path(target);
        let done = File::open(&part)?;
        tokio::task::spawn_blocking(move || done.sync_all()).await??;
        let name = if !meta.overwrite && target.exists() { rename(target) } else { target.to_path_buf() };
        std::fs::rename(&part, &name).with_context(|| format!("cannot name the file {}", name.display()))?;
        let _ = std::fs::remove_file(meta_path(target));
        Ok(Outcome::Completed(name))
    }

    /// Fetch one segment to its end, retrying what is worth retrying.
    async fn segment(&self, transfer: &Transfer, index: usize) -> Result<(), Fault> {
        let segment = &transfer.segments[index];
        let mut attempt = 0;
        let mut seen = transfer.stats.received.load(Relaxed);
        while segment.current.load(Relaxed) < segment.end {
            let client = self.client(index).map_err(|e| Fault::Fatal(format!("{e:#}")))?;
            match request(client, transfer, segment).await {
                Ok(()) => {}
                Err(Fault::Transient(why, asked)) => {
                    // While any segment of this file advances, a refusing server is only
                    // limiting connections: wait for a turn instead of giving up.
                    let received = transfer.stats.received.load(Relaxed);
                    if received > seen {
                        (seen, attempt) = (received, 0);
                    }
                    attempt += 1;
                    if attempt > transfer.tuning.max_retries {
                        return Err(Fault::Fatal(format!("the connection kept failing: {why}")));
                    }
                    tokio::time::sleep(self.backoff(attempt, asked)).await;
                }
                Err(fault) => return Err(fault),
            }
        }
        Ok(())
    }
}

/// Counts a connection for as long as it receives.
struct Receiving<'a>(&'a AtomicU32);

impl Drop for Receiving<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Relaxed);
    }
}

/// One range request for what a segment still lacks.
async fn request(client: &Client, transfer: &Transfer, segment: &Segment) -> Result<(), Fault> {
    let from = segment.current.load(Relaxed);
    let mut request = client.get(transfer.url.clone()).header(header::RANGE, format!("bytes={from}-{}", segment.end - 1));
    if let Some(validator) = &transfer.validator {
        request = request.header(header::IF_RANGE, validator);
    }
    let mut response = transfer
        .access
        .apply(&transfer.url, &transfer.referer, request)
        .send()
        .await
        .map_err(|e| Fault::Transient(describe(&e), None))?;
    let status = response.status();
    match status {
        StatusCode::PARTIAL_CONTENT => {}
        status if is_transient(status) => {
            return Err(Fault::Transient(format!("the server is busy (HTTP {})", status.as_u16()), retry_after(response.headers())));
        }
        StatusCode::OK | StatusCode::RANGE_NOT_SATISFIABLE => return Err(Fault::Stale("the file changed on the server".into())),
        status => return Err(Fault::Stale(format!("the server refused the link (HTTP {})", status.as_u16()))),
    }
    if content_range(response.headers()) != Some((from, transfer.total)) {
        return Err(Fault::Stale("the server sent a different range than asked for".into()));
    }

    transfer.stats.connections.fetch_add(1, Relaxed);
    let _receiving = Receiving(&transfer.stats.connections);
    let mut buffer = Vec::with_capacity(BUFFER);
    let mut flushed = Instant::now();
    let mut left = (segment.end - from) as usize;
    loop {
        let next = response.chunk().await;
        let (data, over) = match &next {
            Ok(Some(data)) => (&data[..data.len().min(left)], false),
            _ => (&[][..], true),
        };
        buffer.extend_from_slice(data);
        left -= data.len();
        // Also by time, so that a slow connection shows progress.
        if !buffer.is_empty() && (over || left == 0 || buffer.len() >= BUFFER || flushed.elapsed() > Duration::from_millis(250)) {
            buffer = write(transfer, segment, buffer).await?;
            flushed = Instant::now();
        }
        if left == 0 {
            return Ok(());
        }
        match next {
            Ok(Some(_)) => {}
            Ok(None) => return Err(Fault::Transient("the server closed the connection early".into(), None)),
            Err(err) => return Err(Fault::Transient(describe(&err), None)),
        }
    }
}

/// Write at the segment's position; only then does the position move.
async fn write(transfer: &Transfer, segment: &Segment, mut buffer: Vec<u8>) -> Result<Vec<u8>, Fault> {
    let (file, at) = (transfer.file.clone(), segment.current.load(Relaxed));
    debug_assert!(at >= segment.start && at + buffer.len() as u64 <= segment.end);
    let written = tokio::task::spawn_blocking(move || file.write_all_at(&buffer, at).map(|()| buffer)).await;
    buffer = written
        .map_err(|e| Fault::Fatal(format!("cannot write the file: {e}")))?
        .map_err(|e| Fault::Fatal(format!("cannot write the file: {e}")))?;
    let length = buffer.len() as u64;
    segment.current.store(at + length, Relaxed);
    transfer.stats.received.fetch_add(length, Relaxed);
    buffer.clear();
    Ok(buffer)
}

/// Data first, then the note that it is there.
async fn checkpoint(target: &Path, file: &Arc<File>, meta: &Meta) -> Result<()> {
    let (target, file, meta) = (target.to_path_buf(), file.clone(), meta.clone());
    tokio::task::spawn_blocking(move || file.sync_data().and_then(|()| save(&target, &meta)))
        .await?
        .context("cannot save the progress")
}

async fn halt(workers: &mut JoinSet<Result<(), Fault>>) {
    workers.abort_all();
    while workers.join_next().await.is_some() {}
}

async fn stopped(command: &mut watch::Receiver<Command>) -> Outcome {
    let command = command.wait_for(|c| *c != Command::Run).await.map(|c| *c);
    match command {
        Ok(Command::Cancel) => Outcome::Canceled,
        _ => Outcome::Paused,
    }
}

fn is_transient(status: StatusCode) -> bool {
    matches!(status.as_u16(), 408 | 425 | 429 | 500 | 502 | 503 | 504)
}

fn text(headers: &HeaderMap, name: HeaderName) -> Option<String> {
    headers.get(name)?.to_str().ok().map(str::to_string)
}

/// `bytes 5-9/10` → `(5, 10)`.
fn content_range(headers: &HeaderMap) -> Option<(u64, u64)> {
    let value = text(headers, header::CONTENT_RANGE)?;
    let (range, total) = value.strip_prefix("bytes ")?.split_once('/')?;
    Some((range.split_once('-')?.0.trim().parse().ok()?, total.trim().parse().ok()?))
}

/// Only the delay form; a date is left to the backoff.
fn retry_after(headers: &HeaderMap) -> Option<Duration> {
    text(headers, header::RETRY_AFTER)?.trim().parse().ok().map(Duration::from_secs)
}

/// The cause without the address, which may carry a signature.
fn describe(error: &reqwest::Error) -> String {
    if error.is_timeout() {
        "the connection timed out".into()
    } else if error.is_connect() {
        "the server cannot be reached".into()
    } else {
        "the connection was lost".into()
    }
}
