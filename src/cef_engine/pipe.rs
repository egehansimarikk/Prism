//! The browser-wide DevTools connection.
//!
//! `--remote-debugging-pipe` makes Chromium read commands from fd 3 and write
//! answers to fd 4 of the browser process. Prism *is* that process, so it
//! holds both ends: no socket is opened and nothing outside can connect.
//! It is used for what no CEF API offers any more: loading and removing
//! extensions while the browser runs.

use std::collections::HashMap;
use std::fs::File;
use std::io::{BufRead, BufReader, Write};
use std::os::fd::FromRawFd;
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Mutex, OnceLock, mpsc};
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use serde_json::{Value, json};

const CHROMIUM_READS: i32 = 3;
const CHROMIUM_WRITES: i32 = 4;

struct Pipe {
    tx: Mutex<File>,
    rx: Mutex<Option<File>>,
    pending: Mutex<HashMap<i64, mpsc::Sender<Value>>>,
    next: AtomicI64,
}

static PIPE: OnceLock<Pipe> = OnceLock::new();

fn pipe_pair() -> Result<(i32, i32)> {
    let mut fds = [0i32; 2];
    // SAFETY: plain fd syscalls; the fds are moved out of the way of 3 and 4.
    unsafe {
        if libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) != 0 {
            bail!("pipe2: {}", std::io::Error::last_os_error());
        }
        let read = libc::fcntl(fds[0], libc::F_DUPFD_CLOEXEC, 10);
        let write = libc::fcntl(fds[1], libc::F_DUPFD_CLOEXEC, 10);
        libc::close(fds[0]);
        libc::close(fds[1]);
        if read < 0 || write < 0 {
            bail!("fcntl: {}", std::io::Error::last_os_error());
        }
        Ok((read, write))
    }
}

/// Create the pipe and put Chromium's ends on fds 3 and 4. Before `initialize`,
/// and before anything else (a window, a database) can have taken those numbers:
/// `dup2` silently replaces whatever file descriptor already has one.
pub fn open() -> Result<()> {
    if PIPE.get().is_some() {
        return Ok(());
    }
    let (command_read, command_write) = pipe_pair()?;
    let (answer_read, answer_write) = pipe_pair()?;
    // SAFETY: this runs before any thread exists and before 3 and 4 mean anything
    // to Prism; the raw fds are owned by the `File`s from here on.
    unsafe {
        if libc::dup2(command_read, CHROMIUM_READS) < 0 || libc::dup2(answer_write, CHROMIUM_WRITES) < 0 {
            bail!("dup2: {}", std::io::Error::last_os_error());
        }
        libc::close(command_read);
        libc::close(answer_write);
        // Writes must never stall a caller: see `write_bounded`.
        let flags = libc::fcntl(command_write, libc::F_GETFL);
        libc::fcntl(command_write, libc::F_SETFL, flags | libc::O_NONBLOCK);
        let _ = PIPE.set(Pipe {
            tx: Mutex::new(File::from_raw_fd(command_write)),
            rx: Mutex::new(Some(File::from_raw_fd(answer_read))),
            pending: Mutex::default(),
            next: AtomicI64::new(1),
        });
    }
    Ok(())
}

/// Start reading answers.
pub fn start() {
    let Some(pipe) = PIPE.get() else { return };
    let Some(rx) = pipe.rx.lock().ok().and_then(|mut rx| rx.take()) else { return };
    let spawned = std::thread::Builder::new().name("prism-cdp".into()).spawn(move || {
        for message in BufReader::new(rx).split(0) {
            let Ok(message) = message else { break };
            let Ok(value) = serde_json::from_slice::<Value>(&message) else { continue };
            let Some(id) = value.get("id").and_then(Value::as_i64) else { continue };
            if let Some(reply) = pipe.pending.lock().ok().and_then(|mut p| p.remove(&id)) {
                let _ = reply.send(value);
            }
        }
    });
    if let Err(err) = spawned {
        eprintln!("prism: cannot start the DevTools reader: {err}");
    }
}

/// Write to the non-blocking command end, giving up after 500 ms in total.
fn write_bounded(file: &mut File, mut bytes: &[u8]) -> Result<()> {
    let deadline = std::time::Instant::now() + Duration::from_millis(500);
    while !bytes.is_empty() {
        match file.write(bytes) {
            Ok(n) => bytes = &bytes[n..],
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                if std::time::Instant::now() >= deadline {
                    bail!("Chromium is not reading the DevTools pipe");
                }
                std::thread::sleep(Duration::from_millis(5));
            }
            Err(e) => return Err(e.into()),
        }
    }
    Ok(())
}

/// Send a browser-level command and wait for its answer. Never call this on
/// the Slint or a CEF thread.
pub fn call(method: &str, params: Value) -> Result<Value> {
    call_in(None, method, params)
}

pub fn call_in(session: Option<&str>, method: &str, params: Value) -> Result<Value> {
    let pipe = PIPE.get().context("the DevTools pipe is not open")?;
    let id = pipe.next.fetch_add(1, Ordering::Relaxed);
    let mut message = json!({ "id": id, "method": method, "params": params });
    if let Some(session) = session {
        message["sessionId"] = session.into();
    }
    let (tx, rx) = mpsc::channel();
    pipe.pending.lock().map_err(|_| anyhow!("pipe lock"))?.insert(id, tx);
    let mut bytes = serde_json::to_vec(&message)?;
    bytes.push(0);
    write_bounded(&mut *pipe.tx.lock().map_err(|_| anyhow!("pipe lock"))?, &bytes)?;
    let answer = rx.recv_timeout(Duration::from_secs(20)).with_context(|| format!("{method} was not answered"))?;
    if let Some(error) = answer.get("error") {
        bail!("{}", error.get("message").and_then(Value::as_str).unwrap_or("unknown DevTools error"));
    }
    Ok(answer.get("result").cloned().unwrap_or(Value::Null))
}
