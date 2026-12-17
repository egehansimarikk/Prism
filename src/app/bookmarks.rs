//! The star button and the bookmarks bar.

use cef::{ImplBrowser, ImplFrame};

use super::{App, initial, on_every_window, update_model};
use crate::services::{db, host_of};
use crate::storage::db::{BOOKMARKS_BAR, Bookmark};
use crate::ui::{BookmarkEdit, LinkRow};

/// Pills the bar holds at most; the rest are on the Bookmarks page.
const BAR_LIMIT: usize = 60;

/// Something about the bookmarks changed: every window's bar and star, and any
/// open Bookmarks page, show it.
pub fn bookmarks_changed() {
    on_every_window(|app| {
        app.refresh_bookmarks();
        app.redraw_bookmark_pages();
    });
}

/// The address the bar's dialog saves for what was typed: a web address, with
/// `https://` added when no scheme was typed.
fn bar_address(input: &str) -> Option<String> {
    let text = input.trim();
    let full = if text.contains("://") {
        text.to_string()
    } else {
        // "javascript:…" or "mailto:…" is another scheme; "host:8080" is a port.
        let authority = text.split(['/', '?', '#']).next().unwrap_or_default();
        if !authority.starts_with('[')
            && let Some((_, after)) = authority.split_once(':')
            && !after.starts_with(|c: char| c.is_ascii_digit())
        {
            return None;
        }
        format!("https://{text}")
    };
    url::Url::parse(&full).ok().filter(|u| matches!(u.scheme(), "http" | "https") && u.host_str().is_some()).map(String::from)
}

/// The place a pill dragged from `from` gets when dropped into the gap `slot`
/// (0 = before the first pill).
fn drop_index(from: usize, slot: usize) -> usize {
    if slot > from { slot - 1 } else { slot }
}

fn bar() -> Vec<Bookmark> {
    db().bookmarks_in_folder(BOOKMARKS_BAR).unwrap_or_default()
}

impl App {
    /// The bar's content; call after any change to the bookmarks.
    pub fn refresh_bookmarks(&self) {
        let rows = bar()
            .into_iter()
            .take(BAR_LIMIT)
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
        // In place, so that pills (and their icons) do not flicker.
        update_model(&self.bookmarks, rows);
        self.refresh_bookmarked();
    }

    pub(super) fn redraw_bookmark_pages(&self) {
        for view in self.views() {
            if view.current_url().starts_with("prism://bookmarks") {
                view.with_host(|browser, _| {
                    if let Some(frame) = browser.main_frame() {
                        frame.execute_java_script(Some(&"dispatchEvent(new Event('prism-bookmarks'))".into()), None, 0);
                    }
                });
            }
        }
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
        bookmarks_changed();
    }

    pub(super) fn run_bookmark_menu(&self, id: i64, command: &str) {
        let Some(bookmark) = db().list_bookmarks("").unwrap_or_default().into_iter().find(|b| b.id == id) else { return };
        match command {
            "open" => self.open_tab(&bookmark.url, true),
            "copy" => crate::system::clipboard::copy_text(&bookmark.url),
            "edit" => self.edit_bookmark(Some(&bookmark)),
            "move-left" | "move-right" => {
                let Some(from) = bar().iter().position(|b| b.id == id) else { return };
                let to = if command == "move-left" { from.saturating_sub(1) } else { from + 1 };
                self.reorder_bookmark(id, to);
            }
            "remove" => {
                if let Err(err) = db().delete_bookmark(id) {
                    self.error(&format!("The bookmark was not removed: {err:#}"));
                }
                bookmarks_changed();
            }
            _ => {}
        }
    }

    fn reorder_bookmark(&self, id: i64, to: usize) {
        let moved = db().reorder_bookmark(id, to);
        if let Err(err) = moved {
            self.error(&format!("The bookmark was not moved: {err:#}"));
        }
        bookmarks_changed();
    }

    /// A dragged pill was let go in the gap `slot`.
    pub(super) fn drop_bookmark(&self, id: i64, slot: usize) {
        let Some(from) = bar().iter().position(|b| b.id == id) else { return };
        self.reorder_bookmark(id, drop_index(from, slot));
    }

    /// Open the Name/URL dialog: blank for a new bookmark on the bar.
    pub(super) fn edit_bookmark(&self, existing: Option<&Bookmark>) {
        self.close_popover();
        self.editing_bookmark.set(existing.map(|b| b.id));
        let shell = self.shell();
        shell.set_bookmark_name(existing.map_or("", |b| &b.title).into());
        shell.set_bookmark_url(existing.map_or("", |b| &b.url).into());
        shell.set_bookmark_error("".into());
        let title = if existing.is_some() { "Edit bookmark" } else { "Add bookmark" };
        shell.set_bookmark_edit(BookmarkEdit { visible: true, title: title.into() });
    }

    pub(super) fn bookmark_answered(&self, save: bool) {
        let shell = self.shell();
        if !shell.get_bookmark_edit().visible {
            return;
        }
        if save && let Err(problem) = self.save_edited_bookmark() {
            shell.set_bookmark_error(problem.into());
            return;
        }
        shell.set_bookmark_edit(BookmarkEdit::default());
        self.ui.invoke_focus_page();
        if save {
            bookmarks_changed();
        }
    }

    fn save_edited_bookmark(&self) -> Result<(), String> {
        let shell = self.shell();
        let typed = shell.get_bookmark_url();
        let existing = match self.editing_bookmark.get() {
            Some(id) => db().list_bookmarks("").unwrap_or_default().into_iter().find(|b| b.id == id),
            None => None,
        };
        // An address left alone is kept, whatever its scheme.
        let url = match &existing {
            Some(b) if b.url == typed.as_str() => b.url.clone(),
            _ => bar_address(&typed).ok_or("Enter a web address, like example.com.")?,
        };
        let name = shell.get_bookmark_name();
        let title = Some(name.trim()).filter(|t| !t.is_empty()).unwrap_or(&url);
        let saved = match existing {
            Some(b) => db().update_bookmark(b.id, title, &url, &b.folder),
            None => db().add_bookmark(title, &url, BOOKMARKS_BAR).map(drop),
        };
        saved.map_err(|err| format!("The bookmark was not saved: {err:#}"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn typed_addresses_get_a_scheme() {
        assert_eq!(bar_address(" example.com "), Some("https://example.com/".into()));
        assert_eq!(bar_address("localhost:8080/x"), Some("https://localhost:8080/x".into()));
        assert_eq!(bar_address("http://a.test/p?q=1"), Some("http://a.test/p?q=1".into()));
        assert_eq!(bar_address("[::1]:80"), Some("https://[::1]:80/".into()));
        for bad in ["", "  ", "javascript:alert(1)", "data:text/html,x", "mailto:a@b.test", "file:///etc/passwd", "two words"] {
            assert_eq!(bar_address(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn a_drop_between_pills_becomes_an_index() {
        assert_eq!(drop_index(0, 3), 2, "first to last of three");
        assert_eq!(drop_index(2, 0), 0, "last to first");
        assert_eq!((drop_index(1, 1), drop_index(1, 2)), (1, 1), "either side of itself stays");
    }
}
