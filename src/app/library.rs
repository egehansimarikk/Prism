//! History (Ctrl+H) and Bookmarks (Ctrl+Shift+O) management views. The
//! Downloads section (Ctrl+J) shows the live download model directly.

use slint::{ComponentHandle, ModelRc, VecModel};

use super::App;
use crate::storage::db::{BOOKMARKS_BAR, format_relative};
use crate::{BookmarkRow, HistoryRow, LibraryState, SettingsState};

const HISTORY_LIMIT: usize = 500;

impl App {
    /// Reload the visible Library section, filtered by its search query.
    pub(super) fn refresh_library(&self) {
        let Some(ui) = self.ui.upgrade() else { return };
        let state = ui.global::<LibraryState>();
        let query = state.get_query().to_string();
        let query = query.trim();
        if state.get_section() == 0 {
            let rows: Vec<HistoryRow> = self
                .db
                .list_history(query, HISTORY_LIMIT)
                .unwrap_or_default()
                .into_iter()
                .map(|h| HistoryRow {
                    id: h.id as i32,
                    title: if h.title.is_empty() { h.url.clone().into() } else { h.title.into() },
                    url: h.url.into(),
                    when: format_relative(h.last_visited_at).into(),
                })
                .collect();
            state.set_history(ModelRc::new(VecModel::from(rows)));
        } else if state.get_section() == 1 {
            let rows: Vec<BookmarkRow> = self
                .db
                .list_bookmarks(query)
                .unwrap_or_default()
                .into_iter()
                .map(|b| BookmarkRow { id: b.id as i32, title: b.title.into(), url: b.url.into(), folder: b.folder.into() })
                .collect();
            state.set_bookmarks(ModelRc::new(VecModel::from(rows)));
        }
    }

    pub(super) fn delete_history(&self, id: i32) {
        if let Err(err) = self.db.delete_history(id as i64) {
            self.banner(&format!("Could not delete: {err:#}"), true, Some(6));
        }
        self.refresh_library();
    }

    pub(super) fn delete_bookmark(&self, id: i32) {
        if let Err(err) = self.db.delete_bookmark(id as i64) {
            self.banner(&format!("Could not delete: {err:#}"), true, Some(6));
        }
        self.after_bookmarks_changed();
    }

    pub(super) fn save_bookmark(&self) {
        let Some(ui) = self.ui.upgrade() else { return };
        let state = ui.global::<LibraryState>();
        let id = state.get_editing_id();
        if id < 0 {
            return;
        }
        let url_input = state.get_edit_url().trim().to_string();
        let url = if url::Url::parse(&url_input).is_ok() { url_input } else { self.engine.borrow().normalize(&url_input) };
        if url.is_empty() {
            return;
        }
        let title = state.get_edit_title().trim().to_string();
        let folder = state.get_edit_folder().trim().to_string();
        let folder = if folder.is_empty() { BOOKMARKS_BAR.to_string() } else { folder };
        let title = if title.is_empty() { url.clone() } else { title };
        if let Err(err) = self.db.update_bookmark(id as i64, &title, &url, &folder) {
            self.banner(&format!("Could not save the bookmark: {err:#}"), true, Some(6));
        }
        state.set_editing_id(-1);
        self.after_bookmarks_changed();
    }

    fn after_bookmarks_changed(&self) {
        self.refresh_library();
        self.refresh_bookmarks_bar();
        if let Some(ui) = self.ui.upgrade() {
            self.sync_tabs(&ui);
        }
    }

    /// The Library's "Clear browsing data…" opens the dialog in Settings › Privacy.
    pub(super) fn library_clear_browsing_data(&self) {
        let Some(ui) = self.ui.upgrade() else { return };
        self.open_settings(&ui, 2);
        ui.global::<SettingsState>().set_show_clear_dialog(true);
    }
}
