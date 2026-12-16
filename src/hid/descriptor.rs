//! HID report descriptors, read from sysfs: the `collections` a page sees in
//! `HIDDevice.collections`, the size of each report, and which reports a page
//! must never touch.
//!
//! The protection rules follow Chromium's: what a keyboard or mouse reports is
//! input of the whole desktop, so a site with access to the same device may
//! use its vendor reports but not those.

use std::collections::{BTreeMap, BTreeSet};

use serde_json::{Value, json};

pub const INPUT: usize = 0;
pub const OUTPUT: usize = 1;
pub const FEATURE: usize = 2;

const PAGE_DESKTOP: u16 = 0x01;
const PAGE_KEYBOARD: u16 = 0x07;
const PAGE_FIDO: u16 = 0xF1D0;
/// A report larger than this is a broken (or hostile) descriptor.
const MAX_REPORT_BYTES: u64 = 16 * 1024;
const MAX_DEPTH: usize = 32;
const MAX_ITEMS: usize = 4096;

#[derive(Debug, Clone, Default)]
pub struct Descriptor {
    /// Top-level collections, as WebHID describes them.
    pub collections: Vec<Value>,
    /// `(usage page, usage)` of every collection, for `requestDevice` filters.
    pub usages: Vec<(u16, u16)>,
    /// Whether reports start with a report id.
    pub numbered: bool,
    /// Bits per report id, per kind.
    bits: [BTreeMap<u8, u64>; 3],
    protected: [BTreeSet<u8>; 3],
    /// A security key: the browser's business only.
    pub fido: bool,
}

impl Descriptor {
    /// Data bytes of a report, without its id.
    pub fn report_len(&self, kind: usize, id: u8) -> Option<usize> {
        self.bits[kind].get(&id).map(|bits| bits.div_ceil(8) as usize)
    }

    pub fn max_report_len(&self, kind: usize) -> usize {
        self.bits[kind].values().map(|bits| bits.div_ceil(8) as usize).max().unwrap_or(0)
    }

    pub fn is_protected(&self, kind: usize, id: u8) -> bool {
        self.fido || self.protected[kind].contains(&id)
    }

    /// Whether there is anything a page may use: a device that is only a
    /// keyboard or mouse is not offered at all.
    pub fn usable(&self) -> bool {
        !self.fido && (0..3).any(|kind| self.bits[kind].keys().any(|id| !self.protected[kind].contains(id)))
    }
}

fn protected_usage(page: u16, usage: u16) -> bool {
    match page {
        PAGE_KEYBOARD => true,
        // Pointer, mouse, keyboard, keypad, and system control keys.
        PAGE_DESKTOP => matches!(usage, 0x01 | 0x02 | 0x06 | 0x07 | 0x80..=0xB7),
        _ => false,
    }
}

#[derive(Debug, Clone, Copy, Default)]
struct Global {
    page: u16,
    logical_min: i32,
    logical_max: i32,
    physical_min: i32,
    physical_max: i32,
    unit_exponent: i32,
    unit: u32,
    size: u32,
    count: u32,
    id: u8,
}

#[derive(Default)]
struct Local {
    usages: Vec<u32>,
    min: Option<u32>,
    max: Option<u32>,
}

struct Collection {
    kind: u8,
    page: u16,
    usage: u16,
    children: Vec<Value>,
    reports: [BTreeMap<u8, Vec<Value>>; 3],
}

impl Collection {
    fn finish(self) -> Value {
        let reports = |map: BTreeMap<u8, Vec<Value>>| -> Vec<Value> {
            map.into_iter().map(|(id, items)| json!({ "reportId": id, "items": items })).collect()
        };
        let [input, output, feature] = self.reports;
        json!({
            "type": self.kind, "usagePage": self.page, "usage": self.usage, "children": self.children,
            "inputReports": reports(input), "outputReports": reports(output), "featureReports": reports(feature),
        })
    }
}

fn item(global: &Global, local: &Local, flags: u32) -> Value {
    let bit = |n: u32| flags & (1 << n) != 0;
    let nibble = |shift: u32| {
        let n = ((global.unit >> shift) & 0xF) as i32;
        if n > 7 { n - 16 } else { n }
    };
    let systems = ["none", "si-linear", "si-rotation", "english-linear", "english-rotation"];
    let unit_system = match global.unit & 0xF {
        n if (n as usize) < systems.len() => systems[n as usize],
        0xF => "vendor-defined",
        _ => "reserved",
    };
    let exponent = global.unit_exponent & 0xF;
    let mut out = json!({
        "isConstant": bit(0), "isArray": !bit(1), "isAbsolute": !bit(2), "wrap": bit(3), "isLinear": !bit(4),
        "hasPreferredState": !bit(5), "hasNull": bit(6), "isVolatile": bit(7), "isBufferedBytes": bit(8),
        "isRange": local.min.is_some() && local.max.is_some(),
        "reportSize": global.size, "reportCount": global.count,
        "logicalMinimum": global.logical_min, "logicalMaximum": global.logical_max,
        "physicalMinimum": global.physical_min, "physicalMaximum": global.physical_max,
        "unitExponent": if exponent > 7 { exponent - 16 } else { exponent },
        "unitSystem": unit_system,
        "unitFactorLengthExponent": nibble(4), "unitFactorMassExponent": nibble(8), "unitFactorTimeExponent": nibble(12),
        "unitFactorTemperatureExponent": nibble(16), "unitFactorCurrentExponent": nibble(20),
        "unitFactorLuminousIntensityExponent": nibble(24),
        "strings": [],
    });
    match (local.min, local.max) {
        (Some(min), Some(max)) => (out["usageMinimum"], out["usageMaximum"]) = (min.into(), max.into()),
        _ => out["usages"] = local.usages.clone().into(),
    }
    out
}

/// Read a descriptor. Garbage gives what could be understood, never a panic.
pub fn parse(bytes: &[u8]) -> Descriptor {
    let mut out = Descriptor::default();
    let mut global = Global::default();
    let mut saved: Vec<Global> = Vec::new();
    let mut local = Local::default();
    let mut stack: Vec<Collection> = Vec::new();
    let mut items = 0usize;
    let mut at = 0;
    while at < bytes.len() {
        let prefix = bytes[at];
        at += 1;
        if prefix == 0xFE {
            // A long item: its data length follows. Nothing defines one.
            at += 2 + usize::from(*bytes.get(at).unwrap_or(&0));
            continue;
        }
        let length = [0, 1, 2, 4][usize::from(prefix & 3)];
        let Some(data) = bytes.get(at..at + length) else { break };
        at += length;
        let value = data.iter().rev().fold(0u32, |n, b| (n << 8) | u32::from(*b));
        let signed = match length {
            1 => i32::from(value as u8 as i8),
            2 => i32::from(value as u16 as i16),
            _ => value as i32,
        };
        // A 4-byte usage carries its own page.
        let usage = if length == 4 { value } else { (u32::from(global.page) << 16) | value };
        match prefix & 0xFC {
            0x04 => global.page = value as u16,
            0x14 => global.logical_min = signed,
            0x24 => global.logical_max = signed,
            0x34 => global.physical_min = signed,
            0x44 => global.physical_max = signed,
            0x54 => global.unit_exponent = signed,
            0x64 => global.unit = value,
            0x74 => global.size = value,
            0x84 => {
                global.id = value as u8;
                out.numbered = true;
            }
            0x94 => global.count = value,
            0xA4 if saved.len() < MAX_DEPTH => saved.push(global),
            0xB4 => global = saved.pop().unwrap_or(global),
            0x08 if local.usages.len() < MAX_ITEMS => local.usages.push(usage),
            0x18 => local.min = Some(usage),
            0x28 => local.max = Some(usage),
            0xA0 => {
                if stack.len() >= MAX_DEPTH || items >= MAX_ITEMS {
                    break;
                }
                items += 1;
                let full = local.usages.first().copied().or(local.min).unwrap_or(u32::from(global.page) << 16);
                let (page, usage) = ((full >> 16) as u16, full as u16);
                out.usages.push((page, usage));
                out.fido |= page == PAGE_FIDO;
                stack.push(Collection { kind: value as u8, page, usage, children: Vec::new(), reports: Default::default() });
                local = Local::default();
            }
            0xC0 => {
                if let Some(done) = stack.pop() {
                    let done = done.finish();
                    match stack.last_mut() {
                        Some(parent) => parent.children.push(done),
                        None => out.collections.push(done),
                    }
                }
                local = Local::default();
            }
            main @ (0x80 | 0x90 | 0xB0) => {
                let kind = match main {
                    0x80 => INPUT,
                    0x90 => OUTPUT,
                    _ => FEATURE,
                };
                items += 1;
                if items > MAX_ITEMS {
                    break;
                }
                let bits = out.bits[kind].entry(global.id).or_insert(0);
                *bits = bits.saturating_add(u64::from(global.size) * u64::from(global.count)).min(MAX_REPORT_BYTES * 8);
                let keys = local.usages.iter().chain(local.min.iter()).any(|u| (u >> 16) as u16 == PAGE_KEYBOARD)
                    || global.page == PAGE_KEYBOARD;
                if keys || stack.iter().any(|c| protected_usage(c.page, c.usage)) {
                    out.protected[kind].insert(global.id);
                }
                let described = item(&global, &local, value);
                for collection in &mut stack {
                    collection.reports[kind].entry(global.id).or_default().push(described.clone());
                }
                local = Local::default();
            }
            _ => {}
        }
    }
    while let Some(open) = stack.pop() {
        let done = open.finish();
        match stack.last_mut() {
            Some(parent) => parent.children.push(done),
            None => out.collections.push(done),
        }
    }
    out
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// Second interface of a VXE / ATK wireless dongle (373B:1085).
    pub(crate) const VXE: &str = "05010902a10185010901a10005091901290515002501950575018102950175038101050109300931 \
        16018026ff7f75109502810609381581257f750895018106050c0a380295018106c0c00603ff0900 \
        a10185020900150026ff00750895078102c0050c0901a101850526140519002a1405751095018100 \
        c005010980a1018503198129832501950375018102950175058101c00602ff0902a101850826ff00 \
        750895100902810009029100c00604ff0902a101850609029507b102c0";

    pub(crate) fn hex(text: &str) -> Vec<u8> {
        let digits: Vec<u8> = text.chars().filter_map(|c| c.to_digit(16).map(|d| d as u8)).collect();
        digits.chunks(2).map(|pair| (pair[0] << 4) | pair[1]).collect()
    }

    #[test]
    fn a_mouse_dongle_exposes_its_vendor_reports_only() {
        let d = parse(&hex(VXE));
        assert!(d.numbered && d.usable() && !d.fido);
        assert_eq!(d.collections.len(), 6);
        assert!(d.usages.contains(&(0xFF02, 0x02)));
        // The vendor channel configuration hubs talk over.
        assert_eq!((d.report_len(INPUT, 8), d.report_len(OUTPUT, 8)), (Some(16), Some(16)));
        assert!(!d.is_protected(INPUT, 8) && !d.is_protected(OUTPUT, 8));
        assert_eq!(d.report_len(FEATURE, 6), Some(7));
        // Pointer movement and system keys stay with the desktop.
        assert!(d.is_protected(INPUT, 1) && d.is_protected(INPUT, 3));
        let vendor = &d.collections[4];
        assert_eq!((vendor["usagePage"].as_u64(), vendor["usage"].as_u64()), (Some(0xFF02), Some(2)));
        assert_eq!(vendor["outputReports"][0]["reportId"], 8);
        assert_eq!(vendor["outputReports"][0]["items"][0]["reportCount"], 16);
    }

    #[test]
    fn a_plain_keyboard_is_not_offered() {
        let keyboard = hex("05010906a101050719e029e715002501750195088102750895018101050719002aff0026ff00750895068100c0");
        let d = parse(&keyboard);
        assert!(!d.numbered && d.is_protected(INPUT, 0) && !d.usable());
        assert_eq!(d.report_len(INPUT, 0), Some(8));
    }

    #[test]
    fn security_keys_and_garbage() {
        let fido = parse(&hex("06d0f10901a1010920150026ff007508954081020921 9102c0"));
        assert!(fido.fido && !fido.usable());
        for junk in [&[0xFFu8; 64][..], &[0xA1; 4096], &[0x95, 0xFF, 0x75], &[0xFE, 0xFF]] {
            let d = parse(junk);
            assert!(d.max_report_len(INPUT) <= MAX_REPORT_BYTES as usize);
        }
    }
}
