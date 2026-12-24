//! Prism's name and icon where Chromium speaks to the desktop itself, above all in web notifications.
//!
//! Chromium sends those over D-Bus on its own, with three things that say who is asking:
//!
//! | Field | Where Chromium takes it from |
//! |---|---|
//! | `desktop-entry` | the environment variable `CHROME_DESKTOP`, else `chromium-browser` |
//! | `app_name` | its string `IDS_PRODUCT_NAME`, "Chromium" |
//! | `app_icon` | its 64×64 product logo |
//!
//! All three are needed: from the desktop entry Plasma takes only the small icon in the title, and
//! shows the other two as they are. [`claim_desktop_entry`] replaces the first, [`resources`] the others.

use std::ffi::{c_int, c_void};
use std::sync::OnceLock;

use cef::rc::Rc;
use cef::*;

const NAME: &str = "Prism";
/// `assets/icons/prism.svg` as a still Lottie image, with the mark Chromium knows those by. A PNG
/// would not do: Chromium asks [`Resources`] for the logo, but unless the answer is a Lottie image
/// it goes on to read the picture from its own `resources.pak`.
static LOGO: &str = concat!("LOTTIE", include_str!("../../assets/icons/prism-64x64.lottie.json"));
/// Chromium's `IDR_PRODUCT_LOGO_64`. `cef_pack_resources.h` leaves it out, so CEF cannot look it up
/// by name and the number belongs to the pinned CEF version; a test below checks it.
const LOGO_ID: c_int = 15150;

/// Name Prism's desktop entry to Chromium, whatever the program that started Prism left there:
/// Chromium-based ones pass their own on. Call while the process has only one thread.
pub fn claim_desktop_entry() {
    // SAFETY: single-threaded, see above.
    unsafe { std::env::set_var("CHROME_DESKTOP", crate::system::desktop::DESKTOP_ID) };
}

/// Chromium's resources with Prism's name and logo. For the browser process.
pub fn resources() -> ResourceBundleHandler {
    let handler = Resources::new();
    // cef-rs cannot hand out data: its wrapper copies the bytes over the pointer meant to receive
    // their address. So this one function is given to CEF directly.
    // SAFETY: the object was made above and CEF has not seen it yet.
    unsafe { (*handler.get_raw()).get_data_resource = Some(data_resource) };
    handler
}

fn is_product_name(id: c_int) -> bool {
    static IDS: OnceLock<[c_int; 2]> = OnceLock::new();
    // SAFETY: a lookup in a constant table.
    let ids = IDS.get_or_init(|| [c"IDS_PRODUCT_NAME", c"IDS_SHORT_PRODUCT_NAME"].map(|name| unsafe { sys::cef_id_for_pack_string_name(name.as_ptr()) }));
    id >= 0 && ids.contains(&id)
}

wrap_resource_bundle_handler! {
    struct Resources;

    impl ResourceBundleHandler {
        fn localized_string(&self, string_id: c_int, string: Option<&mut CefString>) -> c_int {
            c_int::from(is_product_name(string_id) && string.is_some_and(|s| s.try_set(NAME)))
        }
    }
}

unsafe extern "C" fn data_resource(_: *mut sys::_cef_resource_bundle_handler_t, id: c_int, data: *mut *mut c_void, size: *mut usize) -> c_int {
    if id != LOGO_ID || data.is_null() || size.is_null() {
        return 0;
    }
    // SAFETY: CEF passes two places to write to, and only reads the bytes, which live for ever.
    unsafe {
        *data = LOGO.as_ptr().cast_mut().cast();
        *size = LOGO.len();
    }
    1
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The entry `id` of the `resources.pak` beside the `libcef.so` this test runs with. A version 5
    /// pak has the number of entries at byte 8 and, from byte 12, their ids (`u16`) and offsets (`u32`).
    fn stock_resource(id: c_int) -> Vec<u8> {
        let maps = std::fs::read_to_string("/proc/self/maps").unwrap();
        let library = maps.lines().find_map(|l| l.find('/').map(|at| &l[at..]).filter(|p| p.ends_with("/libcef.so"))).unwrap();
        let pak = std::fs::read(std::path::Path::new(library).with_file_name("resources.pak")).unwrap();
        assert_eq!(pak[..4], [5, 0, 0, 0]);
        let entries: Vec<(c_int, usize)> = pak[12..]
            .as_chunks::<6>()
            .0
            .iter()
            .take(usize::from(u16::from_le_bytes([pak[8], pak[9]])) + 1)
            .map(|e| (u16::from_le_bytes([e[0], e[1]]).into(), u32::from_le_bytes([e[2], e[3], e[4], e[5]]) as usize))
            .collect();
        let at = entries.iter().position(|e| e.0 == id).unwrap();
        pak[entries[at].1..entries[at + 1].1].to_vec()
    }

    /// Fails after a CEF update that gave the logo another number: look for the 64×64 PNG with
    /// Chromium's logo in the new `resources.pak`.
    #[test]
    fn the_logo_has_the_expected_number() {
        let logo = stock_resource(LOGO_ID);
        assert!(logo.starts_with(b"\x89PNG"));
        assert_eq!(logo[16..24], [0, 0, 0, 64, 0, 0, 0, 64]);
    }

    #[test]
    fn only_the_name_and_the_logo_are_replaced() {
        let handler = resources();
        let ask = |id| unsafe {
            let (mut data, mut size) = (std::ptr::null_mut(), 0);
            let found = (*handler.get_raw()).get_data_resource.unwrap()(handler.get_raw(), id, &mut data, &mut size);
            (found == 1).then(|| std::slice::from_raw_parts(data.cast::<u8>(), size))
        };
        let logo = ask(LOGO_ID).unwrap().strip_prefix(b"LOTTIE").unwrap();
        assert_eq!(serde_json::from_slice::<serde_json::Value>(logo).unwrap()["w"], 64);
        assert_eq!(ask(LOGO_ID + 1), None);
        assert!(is_product_name(unsafe { sys::cef_id_for_pack_string_name(c"IDS_PRODUCT_NAME".as_ptr()) }));
        assert!(!is_product_name(-1) && !is_product_name(LOGO_ID));
    }
}
