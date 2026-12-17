//! Files dragged in from outside, handed to a page as Chromium's drag target.
//!
//! Each call is one step of the sequence Chromium expects: enter, over…, then
//! leave or drop. Positions are page coordinates in logical pixels.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use cef::*;

use super::input::LEFT_BUTTON;
use super::view::View;
use crate::system::file_drag::dnd_log;

/// One dropped file as `DragData` takes it.
#[derive(Debug, Clone, PartialEq)]
pub struct DragFile {
    pub path: String,
    pub name: String,
}

/// The absolute paths CEF can name (UTF-8), once each, with their file names.
pub fn prepare(paths: &[PathBuf]) -> Arc<[DragFile]> {
    let mut files: Vec<DragFile> = Vec::new();
    for path in paths.iter().filter(|p| p.is_absolute()) {
        let (Some(path), Some(name)) = (path.to_str(), path.file_name().and_then(|n| Path::new(n).to_str())) else { continue };
        if !files.iter().any(|f| f.path == path) {
            files.push(DragFile { path: path.into(), name: name.into() });
        }
    }
    files.into()
}

fn mouse(x: i32, y: i32) -> MouseEvent {
    MouseEvent { x, y, modifiers: LEFT_BUTTON }
}

fn copy() -> DragOperationsMask {
    cef::sys::cef_drag_operations_mask_t::DRAG_OPERATION_COPY.into()
}

pub fn enter(view: &View, files: Arc<[DragFile]>, x: i32, y: i32) {
    view.with_host(move |_, host| {
        let Some(mut data) = drag_data_create() else { return };
        for file in files.iter() {
            data.add_file(Some(&file.path.as_str().into()), Some(&file.name.as_str().into()));
        }
        dnd_log!("CEF drag_target_drag_enter {x},{y} {files:?}");
        host.drag_target_drag_enter(Some(&mut data), Some(&mouse(x, y)), copy());
    });
}

pub fn over(view: &View, x: i32, y: i32) {
    view.with_host(move |_, host| {
        dnd_log!("CEF drag_target_drag_over {x},{y}");
        host.drag_target_drag_over(Some(&mouse(x, y)), copy());
    });
}

pub fn leave(view: &View) {
    view.with_host(|_, host| {
        dnd_log!("CEF drag_target_drag_leave");
        host.drag_target_drag_leave();
    });
}

pub fn drop_at(view: &View, x: i32, y: i32) {
    view.with_host(move |_, host| {
        dnd_log!("CEF drag_target_drop {x},{y}");
        host.drag_target_drop(Some(&mouse(x, y)));
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dropped_paths_become_drag_files() {
        let paths: Vec<PathBuf> =
            ["/tmp/a b.png", "/tmp/çay.txt", "/tmp/a b.png", "relative.txt", "/"].iter().map(PathBuf::from).collect();
        let files = prepare(&paths);
        let names: Vec<_> = files.iter().map(|f| (f.path.as_str(), f.name.as_str())).collect();
        assert_eq!(names, [("/tmp/a b.png", "a b.png"), ("/tmp/çay.txt", "çay.txt")]);
    }

    #[test]
    fn unnameable_paths_are_left_out() {
        use std::os::unix::ffi::OsStrExt;
        let odd = PathBuf::from(std::ffi::OsStr::from_bytes(b"/tmp/\xff.bin"));
        assert!(prepare(&[odd]).is_empty());
    }
}
