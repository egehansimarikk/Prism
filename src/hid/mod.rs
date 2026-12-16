//! WebHID for Prism. Chromium draws no device chooser in an off-screen window
//! and CEF has no callback for one, so Prism provides `navigator.hid` itself:
//! `hook.js` in the page, [`bridge`] behind it, `/dev/hidraw*` underneath.

pub mod bridge;
pub mod descriptor;

use std::path::{Path, PathBuf};

use serde::Deserialize;

use descriptor::Descriptor;

/// One `hidraw` node: one interface of a device.
#[derive(Debug, Clone)]
pub struct Interface {
    /// The sysfs name (`0003:373B:1085.0002`): new after every re-plug.
    pub key: String,
    /// `hidraw1`.
    pub node: String,
    /// Interfaces of one physical device share this.
    pub group: String,
    pub name: String,
    pub vendor_id: u16,
    pub product_id: u16,
    pub descriptor: Descriptor,
}

pub const SYSFS: &str = "/sys/class/hidraw";

/// `HID_ID=0003:0000373B:00001085` → (bus, vendor, product).
pub fn parse_uevent(text: &str) -> Option<(u16, u16, u16, String)> {
    let value = |key: &str| text.lines().find_map(|l| l.strip_prefix(key)?.strip_prefix('='));
    let mut id = value("HID_ID")?.split(':').map(|part| u32::from_str_radix(part.trim(), 16).ok());
    let (bus, vendor, product) = (id.next()??, id.next()??, id.next()??);
    let name: String = value("HID_NAME").unwrap_or_default().chars().filter(|c| !c.is_control()).take(128).collect();
    Some((u16::try_from(bus).ok()?, u16::try_from(vendor).ok()?, u16::try_from(product).ok()?, name.trim().to_string()))
}

/// The HID interfaces below `class` (normally [`SYSFS`]).
pub fn enumerate_in(class: &Path) -> Vec<Interface> {
    const USB: u16 = 3;
    let mut found: Vec<Interface> = std::fs::read_dir(class)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|entry| {
            let node = entry.file_name().into_string().ok()?;
            let device = std::fs::canonicalize(entry.path().join("device")).ok()?;
            let (bus, vendor_id, product_id, name) = parse_uevent(&std::fs::read_to_string(device.join("uevent")).ok()?)?;
            let descriptor = descriptor::parse(&std::fs::read(device.join("report_descriptor")).unwrap_or_default());
            let key = device.file_name()?.to_str()?.to_string();
            // USB: …/<device>/<interface>/<hid>; the device is what the person plugged in.
            let physical = if bus == USB { device.parent().and_then(Path::parent) } else { None };
            let group = physical.unwrap_or(&device).to_string_lossy().into_owned();
            Some(Interface { key, node, group, name, vendor_id, product_id, descriptor })
        })
        .collect();
    found.sort_by_key(|i| (i.node.len(), i.node.clone()));
    found
}

pub fn enumerate() -> Vec<Interface> {
    enumerate_in(Path::new(SYSFS))
}

pub fn device_path(node: &str) -> PathBuf {
    Path::new("/dev").join(node)
}

/// Whether this user may read and write the node.
pub fn accessible(node: &str) -> bool {
    let Ok(path) = std::ffi::CString::new(device_path(node).into_os_string().into_encoded_bytes()) else { return false };
    // SAFETY: a valid C string; access() only looks.
    unsafe { libc::access(path.as_ptr(), libc::R_OK | libc::W_OK) == 0 }
}

/// A udev rule that gives the logged-in user the device, now and after re-plugging.
pub fn udev_command(vendor_id: u16) -> String {
    format!(
        "echo 'KERNEL==\"hidraw*\", ATTRS{{idVendor}}==\"{vendor_id:04x}\", TAG+=\"uaccess\"' | \
         sudo tee /etc/udev/rules.d/70-prism-hid-{vendor_id:04x}.rules && sudo udevadm control --reload && sudo udevadm trigger"
    )
}

/// One member of `requestDevice`'s `filters` / `exclusionFilters`.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct Filter {
    pub vendor_id: Option<u32>,
    pub product_id: Option<u16>,
    pub usage_page: Option<u16>,
    pub usage: Option<u16>,
}

impl Filter {
    fn matches(&self, i: &Interface) -> bool {
        self.vendor_id.is_none_or(|v| v == u32::from(i.vendor_id))
            && self.product_id.is_none_or(|p| p == i.product_id)
            && match (self.usage_page, self.usage) {
                (None, _) => true,
                (Some(page), usage) => i.descriptor.usages.iter().any(|(p, u)| *p == page && usage.is_none_or(|w| w == *u)),
            }
    }
}

/// What the chooser lists: physical devices, each with the interfaces the page asked for.
pub fn candidates(interfaces: Vec<Interface>, filters: &[Filter], exclusions: &[Filter]) -> Vec<Vec<Interface>> {
    let mut groups: Vec<Vec<Interface>> = Vec::new();
    for interface in interfaces {
        let wanted = (filters.is_empty() || filters.iter().any(|f| f.matches(&interface)))
            && !exclusions.iter().any(|f| f.matches(&interface));
        if !wanted || !interface.descriptor.usable() {
            continue;
        }
        match groups.iter_mut().find(|g| g[0].group == interface.group) {
            Some(group) => group.push(interface),
            None => groups.push(vec![interface]),
        }
    }
    groups
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    const UEVENT: &str = "DRIVER=hid-generic\nHID_ID=0003:0000373B:00001085\nHID_NAME=CX Wireless mouse -1k dongle\n\
                          HID_PHYS=usb-0000:00:14.0-2/input1\nHID_UNIQ=\nMODALIAS=hid:b0003g0001v0000373Bp00001085\n";

    /// A copy of the sysfs shape of a USB device with two interfaces.
    pub(crate) fn fake_sysfs() -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let class = dir.path().join("class");
        let vxe = descriptor::tests::hex(descriptor::tests::VXE);
        for (node, path) in [("hidraw0", "usb1/1-2/1-2:1.0/0003:373B:1085.0001"), ("hidraw1", "usb1/1-2/1-2:1.1/0003:373B:1085.0002")] {
            let device = dir.path().join("devices").join(path);
            std::fs::create_dir_all(&device).unwrap();
            std::fs::write(device.join("uevent"), UEVENT).unwrap();
            std::fs::write(device.join("report_descriptor"), &vxe).unwrap();
            std::fs::create_dir_all(class.join(node)).unwrap();
            std::os::unix::fs::symlink(&device, class.join(node).join("device")).unwrap();
        }
        (dir, class)
    }

    #[test]
    fn uevent_is_parsed() {
        assert_eq!(parse_uevent(UEVENT), Some((3, 0x373B, 0x1085, "CX Wireless mouse -1k dongle".into())));
        assert_eq!(parse_uevent("HID_ID=0018:00002808:00000102\n"), Some((0x18, 0x2808, 0x102, String::new())));
        for bad in ["", "HID_NAME=x", "HID_ID=0003:zz:1", "HID_ID=0003:00000001", "HID_ID=0003:00010000:0001"] {
            assert_eq!(parse_uevent(bad), None, "{bad}");
        }
    }

    #[test]
    fn interfaces_of_one_usb_device_are_one_choice() {
        let (_dir, class) = fake_sysfs();
        let found = enumerate_in(&class);
        assert_eq!(found.iter().map(|i| i.node.as_str()).collect::<Vec<_>>(), ["hidraw0", "hidraw1"]);
        assert_eq!(found[1].key, "0003:373B:1085.0002");
        let groups = candidates(found.clone(), &[], &[]);
        assert_eq!((groups.len(), groups[0].len()), (1, 2));

        let vendor = |v| Filter { vendor_id: Some(v), ..Filter::default() };
        assert_eq!(candidates(found.clone(), &[vendor(0x373B)], &[]).len(), 1);
        assert!(candidates(found.clone(), &[vendor(0x1234)], &[]).is_empty());
        assert!(candidates(found.clone(), &[vendor(0x373B)], &[vendor(0x373B)]).is_empty());
        let usage = Filter { usage_page: Some(0xFF02), usage: Some(2), ..Filter::default() };
        assert_eq!(candidates(found.clone(), std::slice::from_ref(&usage), &[]).len(), 1);
        let other = Filter { usage_page: Some(0xFF09), ..Filter::default() };
        assert!(candidates(found, &[other], &[]).is_empty());
    }

    #[test]
    fn the_hint_names_the_vendor() {
        let command = udev_command(0x373B);
        assert!(command.contains(r#"ATTRS{idVendor}=="373b""#) && command.contains("uaccess"));
    }
}
