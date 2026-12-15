//! The star button and the bookmarks bar.

use super::{App, initial, model};
use crate::services::{db, host_of};
use crate::storage::db::BOOKMARKS_BAR;
use crate::ui::LinkRow;

impl App {
    /// The bar's content; call after any change to the bookmarks.
    pub fn refresh_bookmarks(&self) {
        let bookmarks = db().bookmarks_in_folder(BOOKMARKS_BAR).unwrap_or_default();
        let rows = bookmarks
            .into_iter()
            .take(60)
            .map(|b| {
                let icon = self.icon_of(&b.url);
                LinkRow {
                    id: b.id as i32,
                    initial: initial(&host_of(&b.url)),
                    title: b.title.into(),
                    url: b.url.into(),
                    has_icon: icon.is_some(),
                    icon: icon.unwrap_or_default(),
                }
            })
            .collect();
        self.shell().set_bookmarks(model(rows));
        self.refresh_bookmarked();
    }

    pub(super) fn refresh_bookmarked(&self) {
        let url = self.strip.borrow().active_tab().map(|t| t.url.clone()).unwrap_or_default();
        let marked = url.starts_with("http") && db().is_bookmarked(&url).unwrap_or(false);
        self.shell().set_bookmarked(marked);
    }

    pub(super) fn toggle_bookmark(&self) {
        let Some((url, title)) = self.strip.borrow().active_tab().map(|t| (t.url.clone(), t.label())) else { return };
        if !url.starts_with("http") {
            return;
        }
        let changed = db().toggle_bookmark(&title, &url);
        match changed {
            Ok(true) => self.toast_with("Bookmark added.", "Edit", |app| app.open_page("bookmarks")),
            Ok(false) => self.toast("Bookmark removed."),
            Err(err) => self.error(&format!("The bookmark was not changed: {err:#}")),
        }
        self.refresh_bookmarks();
    }

    pub(super) fn run_bookmark_menu(&self, id: i64, command: &str) {
        let Some(bookmark) = db().list_bookmarks("").unwrap_or_default().into_iter().find(|b| b.id == id) else { return };
        match command {
            "open" => self.open_tab(&bookmark.url, true),
            "copy" => crate::system::clipboard::copy_text(&bookmark.url),
            "edit" => self.open_page("bookmarks"),
            _ => {
                let removed = db().delete_bookmark(id);
                if let Err(err) = removed {
                    self.error(&format!("The bookmark was not removed: {err:#}"));
                }
                self.refresh_bookmarks();
            }
        }
    }
}
