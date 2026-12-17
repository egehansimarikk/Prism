//! The segmented engine against a local HTTP server that can be told to
//! misbehave. The engine is compiled into the test on its own: Prism is a
//! program, not a library.

// The test drives the engine, not every part the browser uses.
#[allow(dead_code)]
#[path = "../src/downloads/segmented.rs"]
mod segmented;

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering::Relaxed};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use segmented::{Access, Command, Engine, Meta, Outcome, Stats, Tuning, meta_path, part_path};
use sha2::{Digest, Sha256};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::watch;

const MIB: usize = 1024 * 1024;

#[derive(Default)]
struct Server {
    body: Mutex<Vec<u8>>,
    etag: Mutex<String>,
    /// Answer every request with the whole file and `200`.
    no_ranges: bool,
    /// Pause after every 16 KiB sent.
    delay_ms: AtomicU64,
    /// This many of the next transfers are cut off halfway.
    cuts: AtomicU32,
    /// This many of the next transfers are answered `503`.
    refusals: AtomicU32,
    /// Ranges asked for, the one-byte probes left out.
    ranges: Mutex<Vec<(u64, u64)>>,
    /// Body bytes sent for those ranges.
    sent: AtomicU64,
    open: AtomicU32,
    most_open: AtomicU32,
    cookies: Mutex<Vec<String>>,
}

fn pattern(length: usize, seed: u64) -> Vec<u8> {
    let mut x = seed | 1;
    (0..length)
        .map(|_| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x as u8
        })
        .collect()
}

fn take(counter: &AtomicU32) -> bool {
    counter.load(Relaxed) > 0 && counter.fetch_sub(1, Relaxed) > 0
}

async fn serve(server: Server) -> (Arc<Server>, String) {
    let server = Arc::new(server);
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/file.bin", listener.local_addr().unwrap());
    let accepted = server.clone();
    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            tokio::spawn(connection(accepted.clone(), stream));
        }
    });
    (server, url)
}

async fn connection(server: Arc<Server>, mut stream: TcpStream) {
    let mut head = Vec::new();
    loop {
        let mut byte = [0];
        while !head.ends_with(b"\r\n\r\n") {
            if stream.read(&mut byte).await.unwrap_or(0) == 0 {
                return;
            }
            head.push(byte[0]);
        }
        let request = String::from_utf8_lossy(&head).to_ascii_lowercase();
        head.clear();
        let header = |name: &str| request.lines().find_map(|l| l.strip_prefix(name)).map(|v| v.trim().to_string());
        if let Some(cookie) = header("cookie:") {
            server.cookies.lock().unwrap().push(cookie);
        }
        let body = server.body.lock().unwrap().clone();
        let etag = server.etag.lock().unwrap().clone();
        let range = header("range:").filter(|_| !server.no_ranges).and_then(|r| {
            let (from, to) = r.strip_prefix("bytes=")?.split_once('-')?;
            Some((from.parse::<u64>().ok()?, to.parse::<u64>().ok()?))
        });
        let fresh = header("if-range:").is_none_or(|v| v == etag);
        let Some((from, to)) = range.filter(|_| fresh) else {
            let answer = format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\nETag: {etag}\r\n\r\n", body.len());
            if stream.write_all(answer.as_bytes()).await.is_err() || stream.write_all(&body).await.is_err() {
                return;
            }
            continue;
        };
        let probe = (from, to) == (0, 0);
        if !probe {
            server.ranges.lock().unwrap().push((from, to));
            if take(&server.refusals) {
                let answer = b"HTTP/1.1 503 Busy\r\nRetry-After: 0\r\nContent-Length: 0\r\n\r\n";
                if stream.write_all(answer).await.is_err() {
                    return;
                }
                continue;
            }
        }
        let part = &body[from as usize..=to as usize];
        let answer = format!(
            "HTTP/1.1 206 Partial Content\r\nAccept-Ranges: bytes\r\nContent-Range: bytes {from}-{to}/{}\r\nContent-Length: {}\r\nETag: {etag}\r\n\r\n",
            body.len(),
            part.len()
        );
        if stream.write_all(answer.as_bytes()).await.is_err() {
            return;
        }
        if probe {
            let _ = stream.write_all(part).await;
            continue;
        }
        let cut = take(&server.cuts);
        let part = if cut { &part[..part.len() / 2] } else { part };
        server.most_open.fetch_max(server.open.fetch_add(1, Relaxed) + 1, Relaxed);
        let mut alive = true;
        for block in part.chunks(16 * 1024) {
            if stream.write_all(block).await.is_err() {
                alive = false;
                break;
            }
            server.sent.fetch_add(block.len() as u64, Relaxed);
            let delay = server.delay_ms.load(Relaxed);
            if delay > 0 {
                tokio::time::sleep(Duration::from_millis(delay)).await;
            }
        }
        server.open.fetch_sub(1, Relaxed);
        if cut || !alive {
            return;
        }
    }
}

fn server(length: usize) -> Server {
    Server { body: Mutex::new(pattern(length, 7)), etag: Mutex::new("\"one\"".into()), ..Server::default() }
}

fn engine(max_active: u32) -> Arc<Engine> {
    let tuning = Tuning {
        retry_base: Duration::from_millis(10),
        retry_cap: Duration::from_millis(50),
        save_every: Duration::from_millis(30),
        idle_timeout: Duration::from_secs(5),
        ..Tuning::default()
    };
    Arc::new(Engine::new(max_active, tuning))
}

/// Probe `url` and claim `dir/name`, as the browser does before starting a job.
async fn prepare(engine: &Engine, url: &str, dir: &Path, name: &str, segments: u32) -> PathBuf {
    let probe = engine.probe(url, "", &Access::default()).await.unwrap().expect("the server serves ranges");
    let target = dir.join(name);
    segmented::reserve(&target, &Meta::new(url, "", false, &probe, segments, engine.tuning.min_segment)).unwrap();
    target
}

struct Running {
    command: watch::Sender<Command>,
    stats: Arc<Stats>,
    outcome: tokio::task::JoinHandle<Outcome>,
}

fn start(engine: &Arc<Engine>, target: &Path, access: Access) -> Running {
    let (command, mut commands) = watch::channel(Command::Run);
    let stats = Arc::new(Stats::default());
    let (engine, target, shared) = (engine.clone(), target.to_path_buf(), stats.clone());
    let outcome = tokio::spawn(async move { engine.run(&target, &access, &shared, &mut commands, |p| p.with_extension("other"), &|| {}).await });
    Running { command, stats, outcome }
}

async fn until(what: &str, mut done: impl FnMut() -> bool) {
    for _ in 0..1000 {
        if done() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    panic!("timed out waiting until {what}");
}

fn sha256(bytes: &[u8]) -> Vec<u8> {
    Sha256::digest(bytes).to_vec()
}

fn assert_complete(server: &Server, target: &Path) {
    assert_eq!(sha256(&std::fs::read(target).unwrap()), sha256(&server.body.lock().unwrap()), "SHA-256 of the assembled file");
    assert!(!part_path(target).exists() && !meta_path(target).exists(), "nothing is left beside the file");
}

#[tokio::test(flavor = "multi_thread")]
async fn eight_segments_in_parallel_make_the_file() {
    let (server, url) = serve(server(8 * MIB + 123)).await;
    server.delay_ms.store(1, Relaxed);
    let (engine, dir) = (engine(3), tempfile::tempdir().unwrap());
    let target = prepare(&engine, &url, dir.path(), "a.bin", 8).await;
    let access = Access { user_agent: "test".into(), cookies: vec![(url.clone(), "session=1".into()), ("http://other.test/".into(), "no=1".into())] };
    let job = start(&engine, &target, access);
    assert_eq!(job.outcome.await.unwrap(), Outcome::Completed(target.clone()));
    assert_complete(&server, &target);
    assert_eq!(server.ranges.lock().unwrap().len(), 8);
    assert_eq!(server.most_open.load(Relaxed), 8, "all segments transfer at the same time");
    assert!(server.cookies.lock().unwrap().iter().all(|c| c == "session=1"), "only this origin's cookie is sent");
    assert_eq!(job.stats.received.load(Relaxed), job.stats.total.load(Relaxed));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_paused_download_continues_mid_segment_from_the_meta_file() {
    let (server, url) = serve(server(8 * MIB)).await;
    server.delay_ms.store(5, Relaxed);
    let (first, dir) = (engine(3), tempfile::tempdir().unwrap());
    let target = prepare(&first, &url, dir.path(), "a.bin", 4).await;
    let job = start(&first, &target, Access::default());
    until("a quarter arrived", || job.stats.received.load(Relaxed) > 2 * MIB as u64).await;
    job.command.send_replace(Command::Pause);
    assert_eq!(job.outcome.await.unwrap(), Outcome::Paused);

    let meta = segmented::load(&target).unwrap();
    let kept = meta.received();
    assert!(kept > 0 && kept < meta.total && part_path(&target).exists() && !target.exists());
    assert!(meta.chunks.iter().any(|c| c.current > c.start && c.current < c.end), "stopped inside a segment");
    assert_eq!(meta.etag.as_deref(), Some("\"one\""));

    // A new engine, as after restarting the browser.
    server.ranges.lock().unwrap().clear();
    server.delay_ms.store(0, Relaxed);
    let job = start(&engine(3), &target, Access::default());
    assert_eq!(job.outcome.await.unwrap(), Outcome::Completed(target.clone()));
    assert_complete(&server, &target);
    let asked: u64 = server.ranges.lock().unwrap().iter().map(|(from, to)| to - from + 1).sum();
    assert_eq!(asked, meta.total - kept, "only the missing bytes are asked for again");
}

#[tokio::test(flavor = "multi_thread")]
async fn dropped_connections_and_busy_answers_are_retried() {
    let (server, url) = serve(server(4 * MIB)).await;
    server.cuts.store(5, Relaxed);
    server.refusals.store(3, Relaxed);
    let (engine, dir) = (engine(3), tempfile::tempdir().unwrap());
    let target = prepare(&engine, &url, dir.path(), "a.bin", 4).await;
    let job = start(&engine, &target, Access::default());
    assert_eq!(job.outcome.await.unwrap(), Outcome::Completed(target.clone()));
    assert_complete(&server, &target);
    assert_eq!(server.ranges.lock().unwrap().len(), 4 + 5 + 3);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_server_that_keeps_failing_leaves_something_to_resume() {
    let (server, url) = serve(server(3 * MIB)).await;
    let (engine, dir) = (engine(3), tempfile::tempdir().unwrap());
    let target = prepare(&engine, &url, dir.path(), "a.bin", 2).await;
    server.refusals.store(1000, Relaxed);
    let job = start(&engine, &target, Access::default());
    let outcome = job.outcome.await.unwrap();
    assert!(matches!(&outcome, Outcome::Failed(why) if why.contains("503")), "{outcome:?}");
    assert!(part_path(&target).exists() && segmented::load(&target).is_ok());
    server.refusals.store(0, Relaxed);
    assert_eq!(start(&engine, &target, Access::default()).outcome.await.unwrap(), Outcome::Completed(target.clone()));
    assert_complete(&server, &target);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_file_that_changed_on_the_server_is_fetched_anew() {
    let (server, url) = serve(server(4 * MIB)).await;
    server.delay_ms.store(5, Relaxed);
    let (engine, dir) = (engine(3), tempfile::tempdir().unwrap());
    let target = prepare(&engine, &url, dir.path(), "a.bin", 4).await;
    let job = start(&engine, &target, Access::default());
    until("some arrived", || job.stats.received.load(Relaxed) > MIB as u64).await;
    job.command.send_replace(Command::Pause);
    assert_eq!(job.outcome.await.unwrap(), Outcome::Paused);

    *server.body.lock().unwrap() = pattern(4 * MIB, 99);
    *server.etag.lock().unwrap() = "\"two\"".into();
    server.delay_ms.store(0, Relaxed);
    assert_eq!(start(&engine, &target, Access::default()).outcome.await.unwrap(), Outcome::Completed(target.clone()));
    assert_complete(&server, &target);
}

#[tokio::test(flavor = "multi_thread")]
async fn without_ranges_the_download_is_left_to_chromium() {
    let (_server, url) = serve(Server { no_ranges: true, ..server(3 * MIB) }).await;
    assert_eq!(engine(3).probe(&url, "", &Access::default()).await.unwrap(), None);
}

#[tokio::test(flavor = "multi_thread")]
async fn only_a_few_files_transfer_at_once() {
    let (server, url) = serve(server(3 * MIB)).await;
    server.delay_ms.store(3, Relaxed);
    let (engine, dir) = (engine(2), tempfile::tempdir().unwrap());
    let mut jobs = Vec::new();
    for n in 0..10 {
        let target = prepare(&engine, &url, dir.path(), &format!("{n}.bin"), 2).await;
        jobs.push((start(&engine, &target, Access::default()), target));
    }
    until("two run and eight wait", || jobs.iter().filter(|(job, _)| job.stats.queued.load(Relaxed)).count() == 8).await;

    // A waiting job can be canceled without ever starting.
    let waiting = jobs.iter().position(|(job, _)| job.stats.queued.load(Relaxed)).unwrap();
    let (job, target) = jobs.remove(waiting);
    job.command.send_replace(Command::Cancel);
    assert_eq!(job.outcome.await.unwrap(), Outcome::Canceled);
    assert!(!part_path(&target).exists() && !meta_path(&target).exists() && !target.exists());

    for (job, target) in jobs {
        assert_eq!(job.outcome.await.unwrap(), Outcome::Completed(target.clone()));
        assert_complete(&server, &target);
    }
    assert!(server.most_open.load(Relaxed) <= 2 * 2, "at most two files of two segments: {}", server.most_open.load(Relaxed));
}

#[tokio::test(flavor = "multi_thread")]
async fn the_limit_can_change_while_jobs_run() {
    let (server, url) = serve(server(3 * MIB)).await;
    server.delay_ms.store(5, Relaxed);
    let (engine, dir) = (engine(1), tempfile::tempdir().unwrap());
    let mut jobs = Vec::new();
    for n in 0..3 {
        let target = prepare(&engine, &url, dir.path(), &format!("{n}.bin"), 1).await;
        jobs.push(start(&engine, &target, Access::default()));
    }
    let waiting = |jobs: &[Running]| jobs.iter().filter(|j| j.stats.queued.load(Relaxed)).count();
    until("one runs", || waiting(&jobs) == 2).await;
    engine.set_max_active(3);
    until("all run", || waiting(&jobs) == 0).await;
    engine.set_max_active(1);
    server.delay_ms.store(0, Relaxed);
    for job in jobs {
        assert!(matches!(job.outcome.await.unwrap(), Outcome::Completed(_)));
    }
    server.delay_ms.store(5, Relaxed);
    let mut again = Vec::new();
    for n in 3..5 {
        let target = prepare(&engine, &url, dir.path(), &format!("{n}.bin"), 1).await;
        again.push(start(&engine, &target, Access::default()));
    }
    until("the lower limit holds", || waiting(&again) == 1 && server.open.load(Relaxed) == 1).await;
}
