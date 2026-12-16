//! Behind `hook.js`: who may use which device, and the I/O.
//!
//! The origin of a request is the one Chromium reports for the calling
//! JavaScript context, never one the page claims. An open device has a thread
//! of its own, which does its writes in order and reads its input reports.

use std::collections::HashMap;
use std::fs::{File, OpenOptions};
use std::io::{ErrorKind, Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::OpenOptionsExt;
use std::os::unix::net::UnixStream;
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex, OnceLock};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use serde::Deserialize;
use serde_json::{Value, json};

use super::descriptor::{Descriptor, FEATURE, INPUT, OUTPUT};
use super::{Filter, Interface};
use crate::cef_engine::cdp::{self, Origin};
use crate::cef_engine::view::lock;
use crate::cef_engine::{View, ViewId};
use crate::services::{self, db};

const HOOK: &str = include_str!("hook.js");
/// Input reports on their way to a page that does not keep up are dropped.
const MAX_QUEUED: usize = 64;

/// The names of the binding and of the page's receiver: new in every run, so
/// that a page cannot find them.
fn names() -> &'static (String, String) {
    static NAMES: OnceLock<(String, String)> = OnceLock::new();
    NAMES.get_or_init(|| {
        let bytes = crate::vault::random::<16>().unwrap_or_default();
        let hex: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
        (format!("h{}", &hex[..16]), format!("r{}", &hex[16..]))
    })
}

pub fn binding() -> &'static str {
    &names().0
}

pub fn hook() -> &'static str {
    static SCRIPT: OnceLock<String> = OnceLock::new();
    SCRIPT.get_or_init(|| HOOK.replace("__HID_BINDING__", binding()).replace("__HID_RECEIVE__", &names().1))
}

#[derive(Deserialize)]
#[serde(tag = "op", rename_all = "kebab-case")]
enum Request {
    GetDevices,
    #[serde(rename = "request-device")]
    Choose {
        filters: Vec<Filter>,
        #[serde(default, rename = "exclusionFilters")]
        exclusions: Vec<Filter>,
    },
    Open { key: String },
    Close { key: String },
    Forget { key: String },
    Send {
        key: String,
        #[serde(rename = "reportId")]
        report: u8,
        data: String,
    },
    SetFeature {
        key: String,
        #[serde(rename = "reportId")]
        report: u8,
        data: String,
    },
    GetFeature {
        key: String,
        #[serde(rename = "reportId")]
        report: u8,
    },
}

/// The page a request came from.
#[derive(Clone)]
pub struct Caller {
    pub view: View,
    pub origin: Origin,
    /// `https://hub.atk.pro`
    pub site: String,
    id: u64,
}

impl Caller {
    fn say(&self, message: &Value) {
        cdp::reply_to(&self.view, &self.origin, &names().1, message);
    }

    pub fn resolve(&self, result: Value) {
        self.say(&json!({ "id": self.id, "result": result }));
    }

    pub fn reject(&self, name: &str, message: &str) {
        self.say(&json!({ "id": self.id, "error": { "name": name, "message": message } }));
    }

    /// The chooser's answer; an empty list is "cancelled", as in Chromium.
    pub fn chosen(&self, interfaces: &[Interface]) {
        for i in interfaces {
            if let Err(err) = db().grant_hid(&self.site, i.vendor_id, i.product_id, &i.name) {
                eprintln!("prism: the device permission was not saved: {err:#}");
            }
        }
        self.resolve(json!({ "devices": interfaces.iter().map(info).collect::<Vec<_>>() }));
    }

    pub fn context(&self) -> (ViewId, i64) {
        (self.view.id, self.origin.context)
    }
}

fn info(i: &Interface) -> Value {
    json!({
        "key": i.key, "vendorId": i.vendor_id, "productId": i.product_id,
        "productName": i.name, "collections": i.descriptor.collections,
    })
}

enum Command {
    /// Output report: the bytes to write, id first.
    Write(Vec<u8>, Caller),
    SetFeature(Vec<u8>, Caller),
    GetFeature(u8, Caller),
}

struct Handle {
    commands: Sender<Command>,
    wake: UnixStream,
    name: String,
    descriptor: Arc<Descriptor>,
}

impl Handle {
    fn send(&self, command: Command) {
        if self.commands.send(command).is_ok() {
            let _ = (&self.wake).write_all(&[1]);
        }
    }
}

// Dropping a handle drops the sender and closes `wake`: the thread sees both and ends.

type Key = (ViewId, i64, String);

fn handles() -> std::sync::MutexGuard<'static, HashMap<Key, Handle>> {
    static HANDLES: OnceLock<Mutex<HashMap<Key, Handle>>> = OnceLock::new();
    lock(HANDLES.get_or_init(Mutex::default))
}

/// Names of the devices a page has open, for the toolbar.
pub fn open_devices(view: ViewId) -> Vec<String> {
    let mut names: Vec<String> = handles().iter().filter(|((v, ..), _)| *v == view).map(|(_, h)| h.name.clone()).collect();
    names.sort();
    names.dedup();
    names
}

fn changed(view: ViewId) {
    crate::app::on_view(view, |app| app.sync_page());
}

/// A JavaScript context is gone (navigation, closed frame): its devices close.
pub fn context_gone(view: ViewId, context: Option<i64>) {
    let before = {
        let mut handles = handles();
        let before = handles.len();
        handles.retain(|(v, c, _), _| *v != view || context.is_some_and(|gone| gone != *c));
        before != handles.len()
    };
    crate::app::on_view(view, move |app| {
        app.hid_context_gone(view, context);
        if before {
            app.sync_page();
        }
    });
}

/// The person forgot the site's devices: close them.
pub fn revoke(view: ViewId) {
    handles().retain(|(v, ..), _| *v != view);
    changed(view);
}

/// A message on the binding. Runs on CEF's UI thread; the work does not.
pub fn received(view: &View, origin: Origin, site: String, payload: &str) {
    if payload.len() > 256 * 1024 || !(site.starts_with("https://") || site.starts_with("http://")) {
        return;
    }
    let Ok(body) = serde_json::from_str::<Value>(payload) else { return };
    let Some(id) = body["id"].as_u64() else { return };
    let caller = Caller { view: view.clone(), origin, site, id };
    match serde_json::from_value::<Request>(body) {
        // Opening and listing read sysfs; reports only queue.
        Ok(request) => handle(caller, request),
        Err(_) => caller.reject("TypeError", "The request was not understood."),
    }
}

fn granted(site: &str, interfaces: Vec<Interface>) -> Vec<Interface> {
    let grants = db().hid_grants(site).unwrap_or_default();
    interfaces
        .into_iter()
        .filter(|i| i.descriptor.usable() && grants.iter().any(|g| (g.vendor_id, g.product_id) == (i.vendor_id, i.product_id)))
        .collect()
}

/// The interface a request names, if this site may use it.
fn permitted(caller: &Caller, key: &str) -> Option<Interface> {
    granted(&caller.site, super::enumerate()).into_iter().find(|i| i.key == key)
}

fn handle(caller: Caller, request: Request) {
    let services = services::get();
    let entry = |key: String| (caller.view.id, caller.origin.context, key);
    match request {
        Request::GetDevices => {
            services.runtime.spawn_blocking(move || {
                let devices: Vec<Value> = granted(&caller.site, super::enumerate()).iter().map(info).collect();
                caller.resolve(json!({ "devices": devices }));
            });
        }
        Request::Choose { filters, exclusions } => {
            let view = caller.view.id;
            crate::app::on_view(view, move |app| app.hid_request(caller, filters, exclusions));
        }
        Request::Open { key } => {
            services.runtime.spawn_blocking(move || match permitted(&caller, &key) {
                None => caller.reject("NotAllowedError", "Access to the device is not allowed."),
                Some(interface) => match open(&caller, &interface) {
                    Ok(handle) => {
                        let view = caller.view.id;
                        handles().insert((view, caller.origin.context, key), handle);
                        caller.resolve(Value::Null);
                        changed(view);
                    }
                    Err(err) => {
                        eprintln!("prism: /dev/{} cannot be opened: {err}", interface.node);
                        caller.reject("NotAllowedError", "Failed to open the device.");
                    }
                },
            });
        }
        Request::Close { key } => {
            handles().remove(&entry(key));
            caller.resolve(Value::Null);
            changed(caller.view.id);
        }
        Request::Forget { key } => {
            services.runtime.spawn_blocking(move || {
                if let Some(i) = permitted(&caller, &key)
                    && let Err(err) = db().revoke_hid(&caller.site, i.vendor_id, i.product_id)
                {
                    eprintln!("prism: the device permission was not removed: {err:#}");
                }
                handles().remove(&(caller.view.id, caller.origin.context, key));
                caller.resolve(Value::Null);
                changed(caller.view.id);
            });
        }
        Request::Send { key, report, data } => transfer(caller, key, report, OUTPUT, Some(data)),
        Request::SetFeature { key, report, data } => transfer(caller, key, report, FEATURE, Some(data)),
        Request::GetFeature { key, report } => transfer(caller, key, report, FEATURE, None),
    }
}

/// The bytes of a report as hidraw wants them: id first (0 for unnumbered
/// devices), then the data padded to the report's size.
fn frame(descriptor: &Descriptor, kind: usize, report: u8, data: &[u8]) -> Result<Vec<u8>, &'static str> {
    if descriptor.is_protected(kind, report) {
        return Err("This report is protected.");
    }
    let length = descriptor.report_len(kind, report).ok_or("The device has no report with this id.")?;
    if data.len() > length {
        return Err("The report is longer than the device accepts.");
    }
    let mut out = vec![report];
    out.extend_from_slice(data);
    out.resize(length + 1, 0);
    Ok(out)
}

fn transfer(caller: Caller, key: String, report: u8, kind: usize, data: Option<String>) {
    let handles = handles();
    let Some(handle) = handles.get(&(caller.view.id, caller.origin.context, key)) else {
        return caller.reject("InvalidStateError", "The device is not open.");
    };
    let Some(data) = data else {
        if handle.descriptor.is_protected(FEATURE, report) || handle.descriptor.report_len(FEATURE, report).is_none() {
            return caller.reject("NotAllowedError", "This report cannot be read.");
        }
        return handle.send(Command::GetFeature(report, caller));
    };
    let Ok(data) = BASE64.decode(data) else { return caller.reject("TypeError", "The data was not understood.") };
    match frame(&handle.descriptor, kind, report, &data) {
        Ok(bytes) if kind == OUTPUT => handle.send(Command::Write(bytes, caller)),
        Ok(bytes) => handle.send(Command::SetFeature(bytes, caller)),
        Err(message) => caller.reject("NotAllowedError", message),
    }
}

fn open(caller: &Caller, interface: &Interface) -> std::io::Result<Handle> {
    let file = OpenOptions::new().read(true).write(true).custom_flags(libc::O_NONBLOCK).open(super::device_path(&interface.node))?;
    let (wake, woken) = UnixStream::pair()?;
    woken.set_nonblocking(true)?;
    let (commands, queue) = mpsc::channel();
    let descriptor = Arc::new(interface.descriptor.clone());
    let device = Device { file, woken, queue, descriptor: descriptor.clone(), key: interface.key.clone(), owner: caller.clone() };
    std::thread::Builder::new().name("prism-hid".into()).spawn(move || device.run())?;
    Ok(Handle { commands, wake, name: interface.name.clone(), descriptor })
}

const HIDIOC_SET_FEATURE: u32 = 0x06;
const HIDIOC_GET_FEATURE: u32 = 0x07;

/// `HIDIOC[SG]FEATURE(len)`.
fn feature_request(number: u32, length: usize) -> libc::c_ulong {
    let value = (3u32 << 30) | ((length as u32 & 0x3FFF) << 16) | (u32::from(b'H') << 8) | number;
    value as libc::c_ulong
}

fn feature(file: &File, number: u32, buffer: &mut [u8]) -> std::io::Result<usize> {
    // SAFETY: the request encodes the buffer's length; the kernel stays inside it.
    let n = unsafe { libc::ioctl(file.as_raw_fd(), feature_request(number, buffer.len()) as _, buffer.as_mut_ptr()) };
    usize::try_from(n).map_err(|_| std::io::Error::last_os_error())
}

struct Device {
    file: File,
    woken: UnixStream,
    queue: Receiver<Command>,
    descriptor: Arc<Descriptor>,
    key: String,
    owner: Caller,
}

impl Device {
    fn run(mut self) {
        let in_flight = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let mut buffer = vec![0u8; self.descriptor.max_report_len(INPUT) + 1];
        loop {
            let mut fds = [
                libc::pollfd { fd: self.file.as_raw_fd(), events: libc::POLLIN, revents: 0 },
                libc::pollfd { fd: self.woken.as_raw_fd(), events: libc::POLLIN, revents: 0 },
            ];
            // SAFETY: two initialised entries, both descriptors alive.
            if unsafe { libc::poll(fds.as_mut_ptr(), 2, -1) } < 0 {
                if std::io::Error::last_os_error().kind() == ErrorKind::Interrupted {
                    continue;
                }
                return;
            }
            if fds[1].revents != 0 {
                let mut drain = [0u8; 64];
                let closed = matches!(self.woken.read(&mut drain), Ok(0));
                loop {
                    match self.queue.try_recv() {
                        Ok(command) => self.command(command),
                        Err(mpsc::TryRecvError::Empty) => break,
                        Err(mpsc::TryRecvError::Disconnected) => return,
                    }
                }
                if closed {
                    return;
                }
            }
            if fds[0].revents & libc::POLLIN != 0 {
                match self.file.read(&mut buffer) {
                    Ok(n) if n > 0 => self.input(&buffer[..n], &in_flight),
                    Err(err) if err.kind() == ErrorKind::WouldBlock => {}
                    _ => return self.unplugged(),
                }
            }
            if fds[0].revents & (libc::POLLERR | libc::POLLHUP) != 0 {
                return self.unplugged();
            }
        }
    }

    fn input(&self, bytes: &[u8], in_flight: &Arc<std::sync::atomic::AtomicUsize>) {
        use std::sync::atomic::Ordering;
        let (report, data) = if self.descriptor.numbered { (bytes[0], &bytes[1..]) } else { (0, bytes) };
        if self.descriptor.is_protected(INPUT, report) || in_flight.load(Ordering::Relaxed) >= MAX_QUEUED {
            return;
        }
        let message = json!({ "event": "input", "key": self.key, "reportId": report, "data": BASE64.encode(data) });
        in_flight.fetch_add(1, Ordering::Relaxed);
        let in_flight = in_flight.clone();
        let literal = serde_json::to_string(&message.to_string()).unwrap_or_default();
        let params = json!({
            "expression": format!("globalThis.{0}&&globalThis.{0}({literal})", names().1),
            "contextId": self.owner.origin.context,
        });
        cdp::call(&self.owner.view, None, "Runtime.evaluate", params, move |_| {
            in_flight.fetch_sub(1, Ordering::Relaxed);
        });
    }

    fn command(&mut self, command: Command) {
        match command {
            Command::Write(bytes, caller) => match self.file.write_all(&bytes) {
                Ok(()) => caller.resolve(Value::Null),
                Err(err) => caller.reject("NetworkError", &format!("Failed to write the report: {err}")),
            },
            Command::SetFeature(mut bytes, caller) => match feature(&self.file, HIDIOC_SET_FEATURE, &mut bytes) {
                Ok(_) => caller.resolve(Value::Null),
                Err(err) => caller.reject("NotAllowedError", &format!("Failed to write the report: {err}")),
            },
            Command::GetFeature(report, caller) => {
                let length = self.descriptor.report_len(FEATURE, report).unwrap_or(0);
                let mut bytes = vec![0u8; length + 1];
                bytes[0] = report;
                match feature(&self.file, HIDIOC_GET_FEATURE, &mut bytes) {
                    Ok(n) => {
                        // An unnumbered report comes back after a zero byte that is not part of it.
                        let data = &bytes[usize::from(!self.descriptor.numbered).min(n)..n.min(bytes.len())];
                        caller.resolve(json!({ "data": BASE64.encode(data) }));
                    }
                    Err(err) => caller.reject("NotAllowedError", &format!("Failed to read the report: {err}")),
                }
            }
        }
    }

    fn unplugged(self) {
        let view = self.owner.view.id;
        handles().remove(&(view, self.owner.origin.context, self.key.clone()));
        self.owner.say(&json!({ "event": "gone", "key": self.key }));
        changed(view);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hid::descriptor::{self, tests::VXE};

    #[test]
    fn reports_are_framed_and_protected_ones_refused() {
        let d = descriptor::parse(&descriptor::tests::hex(VXE));
        let bytes = frame(&d, OUTPUT, 8, &[1, 2, 3]).unwrap();
        assert_eq!((bytes.len(), &bytes[..5]), (17, &[8, 1, 2, 3, 0][..]));
        assert!(frame(&d, OUTPUT, 8, &[0; 17]).is_err(), "too long");
        assert!(frame(&d, OUTPUT, 9, &[]).is_err(), "no such report");
        assert!(d.is_protected(INPUT, 1));
    }

    #[test]
    fn ioctl_numbers_match_the_kernel() {
        assert_eq!(feature_request(HIDIOC_SET_FEATURE, 8), 0xC008_4806);
        assert_eq!(feature_request(HIDIOC_GET_FEATURE, 17), 0xC011_4807);
    }

    #[test]
    fn the_hook_has_its_names_filled_in() {
        assert!(!hook().contains("__HID_"));
        assert!(hook().contains(binding()));
    }

    #[test]
    fn requests_are_understood() {
        let parse = |text: &str| serde_json::from_str::<Request>(text);
        assert!(matches!(
            parse(r#"{"id":1,"op":"request-device","filters":[{"vendorId":14139}],"exclusionFilters":[]}"#),
            Ok(Request::Choose { .. })
        ));
        assert!(matches!(parse(r#"{"id":2,"op":"send","key":"k","reportId":8,"data":"AA=="}"#), Ok(Request::Send { report: 8, .. })));
        assert!(matches!(parse(r#"{"id":3,"op":"get-feature","key":"k","reportId":6}"#), Ok(Request::GetFeature { .. })));
        assert!(parse(r#"{"id":4,"op":"erase-disk"}"#).is_err());
    }
}
