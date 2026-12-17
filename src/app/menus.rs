//! The main menu and the context menus.

use slint::SharedString;

use super::strip::TabId;
use super::{App, rgb};
use crate::cef_engine::client::MenuContext;
use crate::cef_engine::{View, ViewId};
use crate::profiles::{Profile, Profiles};
use crate::system::clipboard;
use crate::ui::{Icons, MenuRow, Popover, ProfileRow};
use cef::{ImplBrowserHost, ImplFrame};
use slint::ComponentHandle;

/// What the open context menu is about.
#[derive(Default)]
pub enum Target {
    #[default]
    None,
    Tab(TabId),
    Page(ViewId, Box<MenuContext>),
    Bookmark(i64),
    BookmarksBar,
    Extension(String),
}

pub fn profile_row(profiles: &Profiles, profile: &Profile, current: bool) -> ProfileRow {
    let picture = profiles.load_avatar(&profile.id).map(|rgba| {
        let (w, h) = rgba.dimensions();
        slint::Image::from_rgba8(slint::SharedPixelBuffer::<slint::Rgba8Pixel>::clone_from_slice(rgba.as_raw(), w, h))
    });
    ProfileRow {
        has_picture: picture.is_some(),
        picture: picture.unwrap_or_default(),
        id: profile.id.as_str().into(),
        name: profile.name.as_str().into(),
        avatar: profile.avatar.as_str().into(),
        color: rgb(&profile.color),
        current,
    }
}

struct Rows(Vec<MenuRow>);

impl Rows {
    fn add(&mut self, id: impl Into<SharedString>, text: impl Into<SharedString>, icon: SharedString, trailing: &str) {
        self.0.push(MenuRow { id: id.into(), text: text.into(), icon, trailing: trailing.into(), enabled: true, ..Default::default() });
    }

    fn add_if(&mut self, enabled: bool, id: &str, text: &str, icon: SharedString, trailing: &str) {
        self.add(id, text, icon, trailing);
        if let Some(row) = self.0.last_mut() {
            row.enabled = enabled;
        }
    }

    fn line(&mut self) {
        if self.0.last().is_some_and(|r| !r.separator) {
            self.0.push(MenuRow { separator: true, ..Default::default() });
        }
    }

    fn finish(mut self) -> Vec<MenuRow> {
        if self.0.last().is_some_and(|r| r.separator) {
            self.0.pop();
        }
        self.0
    }
}

fn short(text: &str, limit: usize) -> String {
    let text = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if text.chars().count() <= limit { text } else { format!("{}…", text.chars().take(limit).collect::<String>()) }
}

impl App {
    pub(super) fn main_menu(&self) -> Vec<MenuRow> {
        let i = self.ui.global::<Icons>();
        let mut m = Rows(Vec::new());
        if let Some(version) = self.update.borrow().as_deref() {
            m.add("update", format!("Prism {version} is available"), i.get_download(), "");
            m.line();
        }
        let split = self.strip.borrow().panes().len() > 1;
        let vertical = self.shell().get_vertical();
        m.add("new-tab", "New tab", i.get_add(), "Ctrl+T");
        m.add_if(!self.closed.borrow().is_empty(), "reopen-tab", "Reopen closed tab", i.get_history(), "Ctrl+Shift+T");
        m.add("split", if split { "Close split view" } else { "Split view" }, i.get_split(), "Ctrl+\\");
        m.add("toggle-vertical", if vertical { "Tabs on top" } else { "Vertical tabs" }, i.get_sidebar(), "Ctrl+Shift+E");
        m.line();
        m.add("open-history", "History", i.get_history(), "Ctrl+H");
        m.add("open-bookmarks", "Bookmarks", i.get_bookmark(), "Ctrl+Shift+O");
        m.add("open-downloads", "Downloads", i.get_download(), "Ctrl+J");
        m.add("open-extensions", "Extensions", i.get_extension(), "");
        m.add("manage-passwords", "Passwords", i.get_key(), "");
        m.line();
        m.add("find", "Find in page", i.get_search(), "Ctrl+F");
        m.add("reader", "Reader mode", i.get_article(), "Ctrl+Alt+R");
        m.add("screenshot", "Screenshot", i.get_camera(), "Ctrl+Shift+S");
        m.add("print", "Print or save as PDF", i.get_save(), "Ctrl+P");
        m.add("devtools", "Developer tools", i.get_code(), "F12");
        if let Some((label, url)) = self.strip.borrow().active_tab().map(|t| (t.label(), t.url.clone()))
            && self.can_install(&url)
        {
            m.add("install-app", format!("Install {} as app…", short(&label, 24)), i.get_install(), "");
        }
        m.line();
        m.add("import", "Import from another browser", i.get_open_external(), "");
        m.add("settings", "Settings", i.get_tune(), "Ctrl+,");
        m.add("quit", "Quit", i.get_close(), "Ctrl+Q");
        m.finish()
    }

    /// Put the next popover where the pointer is.
    pub(super) fn anchor_at_pointer(&self) {
        let (x, y) = self.input.borrow().window_pointer;
        self.shell().set_anchor_x(x);
        self.shell().set_anchor_y(y);
    }

    fn open_context(&self, target: Target, rows: Rows) {
        let rows = rows.finish();
        if rows.is_empty() {
            return;
        }
        *self.menu_target.borrow_mut() = target;
        self.shell().set_context(super::model(rows));
        self.open_popover(Popover::Context);
    }

    pub(super) fn open_tab_menu(&self, id: TabId) {
        let i = self.ui.global::<Icons>();
        let mut m = Rows(Vec::new());
        {
            let strip = self.strip.borrow();
            let Some(tab) = strip.get(id) else { return };
            m.add("reload", "Reload", i.get_reload(), "");
            m.add("duplicate", "Duplicate", i.get_copy(), "");
            m.add("pin", if tab.pinned { "Unpin" } else { "Pin" }, i.get_pin(), "");
            m.add("mute", if tab.muted { "Unmute" } else { "Mute" }, if tab.muted { i.get_volume() } else { i.get_muted() }, "");
            m.line();
            m.add_if(id != strip.active, "split", "Show beside the current tab", i.get_split(), "");
            m.add_if(tab.view.is_some() && !strip.panes().contains(&id), "sleep", "Let it sleep", i.get_moon(), "");
            m.line();
            m.add("new-group", "Add to a new group", i.get_add(), "");
            for group in strip.groups.iter().filter(|g| tab.group != Some(g.id)) {
                let name = if group.title.is_empty() { "unnamed group" } else { &group.title };
                m.add(format!("group:{}", group.id), format!("Add to “{}”", short(name, 24)), i.get_folder(), "");
            }
            if tab.group.is_some() {
                m.add("ungroup", "Remove from the group", i.get_minus(), "");
            }
            m.line();
            m.add("close", "Close", i.get_close(), "Ctrl+W");
            m.add_if(strip.tabs.len() > 1, "close-others", "Close other tabs", SharedString::new(), "");
            m.add_if(strip.tabs.last().is_some_and(|t| t.id != id), "close-after", "Close tabs after this one", SharedString::new(), "");
            m.add_if(!self.closed.borrow().is_empty(), "reopen", "Reopen closed tab", i.get_history(), "Ctrl+Shift+T");
        }
        self.anchor_at_pointer();
        self.open_context(Target::Tab(id), m);
    }

    pub(super) fn open_page_menu(&self, view: ViewId, c: MenuContext) {
        let i = self.ui.global::<Icons>();
        let none = SharedString::new;
        let mut m = Rows(Vec::new());
        if self.popup.borrow().as_ref().is_some_and(|p| p.id == view) {
            return; // Opening a menu would close the extension's pop-up.
        }
        for (n, word) in c.suggestions.iter().enumerate() {
            m.add(format!("spell:{n}"), word.as_str(), i.get_check(), "");
        }
        if !c.misspelled.is_empty() {
            m.add("learn-word", format!("Add “{}” to the dictionary", short(&c.misspelled, 20)), i.get_add(), "");
            m.line();
        }
        if !c.link.is_empty() {
            m.add("link-tab", "Open link in new tab", i.get_add(), "");
            m.add("link-background", "Open link in background tab", none(), "");
            m.add("link-split", "Open link in split view", i.get_split(), "");
            m.line();
        }
        if !c.link.is_empty() {
            m.add("copy-link", "Copy link address", i.get_copy(), "");
            m.add("save-link", "Save link", i.get_download(), "");
            m.line();
        }
        if !c.image.is_empty() {
            m.add("image-tab", "Open image in new tab", i.get_open_external(), "");
            m.add("copy-image", "Copy image", i.get_copy(), "");
            m.add("copy-image-address", "Copy image address", none(), "");
            m.add("save-image", "Save image", i.get_download(), "");
            m.line();
        }
        if !c.media.is_empty() {
            m.add("copy-media", "Copy media address", i.get_copy(), "");
            m.add("save-media", "Save media", i.get_download(), "");
            m.line();
        }
        if c.editable {
            m.add("undo", "Undo", none(), "Ctrl+Z");
            m.add("redo", "Redo", none(), "Ctrl+Shift+Z");
            m.line();
            m.add_if(!c.selection.is_empty(), "cut", "Cut", none(), "Ctrl+X");
        }
        if c.editable || !c.selection.is_empty() {
            m.add_if(!c.selection.is_empty(), "copy", "Copy", i.get_copy(), "Ctrl+C");
        }
        if c.editable {
            m.add("paste", "Paste", i.get_paste(), "Ctrl+V");
            m.add("paste-plain", "Paste as plain text", none(), "Ctrl+Shift+V");
            m.add("select-all", "Select all", none(), "Ctrl+A");
        }
        if !c.selection.trim().is_empty() {
            let engine = self.services.config().general.search_engine_name.clone();
            m.add("search", format!("Search {engine} for “{}”", short(&c.selection, 22)), i.get_search(), "");
        }
        m.line();
        if c.link.is_empty() && c.image.is_empty() && c.media.is_empty() && !c.editable && c.selection.is_empty() {
            let (back, forward, readable) =
                self.strip.borrow_mut().by_view(view).map_or((false, false, false), |t| (t.back, t.forward, t.readable));
            m.add_if(back, "back", "Back", i.get_back(), "Alt+←");
            m.add_if(forward, "forward", "Forward", i.get_forward(), "Alt+→");
            m.add("reload", "Reload", i.get_reload(), "Ctrl+R");
            m.line();
            m.add("save-page", "Save page as…", i.get_save(), "Ctrl+S");
            m.add("print", "Print or save as PDF…", none(), "Ctrl+P");
            m.add("screenshot", "Screenshot", i.get_camera(), "Ctrl+Shift+S");
            if readable {
                m.add("reader", "Reader mode", i.get_article(), "Ctrl+Alt+R");
            }
            m.line();
            for (n, command) in self.services.userscripts.menu_commands(view).iter().enumerate() {
                m.add(format!("userscript:{n}"), short(&command.caption, 40), i.get_code(), "");
            }
            m.line();
            m.add("view-source", "View page source", i.get_code(), "Ctrl+U");
        }
        m.add("inspect", "Inspect", none(), "F12");
        let (left, top) = self.page_origin();
        self.shell().set_anchor_x(left + c.x as f32);
        self.shell().set_anchor_y(top + c.y as f32);
        self.open_context(Target::Page(view, Box::new(c)), m);
    }

    pub(super) fn open_bookmark_menu(&self, id: i64) {
        let i = self.ui.global::<Icons>();
        let mut m = Rows(Vec::new());
        m.add("open", "Open in new tab", i.get_add(), "");
        m.add("copy", "Copy address", i.get_copy(), "");
        m.add("edit", "Edit…", i.get_edit(), "");
        let bar = crate::services::db().bookmarks_in_folder(crate::storage::db::BOOKMARKS_BAR).unwrap_or_default();
        let at = bar.iter().position(|b| b.id == id);
        m.line();
        m.add_if(at.is_some_and(|n| n > 0), "move-left", "Move left", i.get_back(), "");
        m.add_if(at.is_some_and(|n| n + 1 < bar.len()), "move-right", "Move right", i.get_forward(), "");
        m.line();
        m.add("remove", "Delete", i.get_delete(), "");
        self.anchor_at_pointer();
        self.open_context(Target::Bookmark(id), m);
    }

    /// Right-click on the empty part of the bookmarks bar.
    pub(super) fn open_bookmarks_bar_menu(&self) {
        let i = self.ui.global::<Icons>();
        let mut m = Rows(Vec::new());
        m.add("add-bookmark", "Add bookmark…", i.get_add(), "");
        m.add("hide-bar", "Hide bookmarks bar", i.get_close(), "Ctrl+Shift+B");
        self.anchor_at_pointer();
        self.open_context(Target::BookmarksBar, m);
    }

    pub(super) fn open_extension_menu(&self, id: &str) {
        let Some(entry) = self.services.extensions.get(id) else { return };
        let i = self.ui.global::<Icons>();
        let mut m = Rows(Vec::new());
        m.add_if(entry.info.options.is_some(), "options", "Options", i.get_tune(), "");
        m.add("pin", if entry.record.pinned { "Hide from the toolbar" } else { "Show in the toolbar" }, i.get_pin(), "");
        m.add("manage", "Manage extensions", i.get_extension(), "");
        m.line();
        m.add("remove", format!("Remove {}", short(&entry.record.name, 24)), i.get_delete(), "");
        self.anchor_at_pointer();
        self.open_context(Target::Extension(id.to_string()), m);
    }

    pub(super) fn run_context(&self, command: &str) {
        let target = std::mem::take(&mut *self.menu_target.borrow_mut());
        self.close_popover();
        match target {
            Target::None => {}
            Target::Tab(id) => self.run_tab_menu(id, command),
            Target::Page(view, context) => {
                if let Some(view) = self.views().into_iter().find(|v| v.id == view) {
                    self.run_page_menu(&view, &context, command);
                }
                self.ui.invoke_focus_page();
            }
            Target::Bookmark(id) => self.run_bookmark_menu(id, command),
            Target::BookmarksBar => match command {
                "add-bookmark" => self.edit_bookmark(None),
                "hide-bar" => self.command("toggle-bookmarks-bar"),
                _ => {}
            },
            Target::Extension(id) => match command {
                "options" => {
                    if let Some(url) = self.services.extensions.get(&id).and_then(|e| e.info.options.as_ref().map(|p| e.url(p))) {
                        self.open_tab(&url, true);
                    }
                }
                "pin" => self.item("extension-pin", &id),
                "manage" => self.open_page("extensions"),
                _ => {
                    self.services.runtime.spawn(async move {
                        if let Err(err) = crate::services::get().extensions.remove(&id).await {
                            super::notify_error(format!("The extension was not removed: {err:#}"));
                        }
                    });
                }
            },
        }
    }

    fn run_tab_menu(&self, id: TabId, command: &str) {
        match command {
            "reload" => {
                let view = self.strip.borrow().get(id).and_then(|t| t.view.as_ref().map(|v| v.id));
                match view {
                    Some(view) => self.reload_view(view),
                    None => self.select(id),
                }
            }
            "duplicate" => self.duplicate(id),
            "pin" | "mute" | "close" => self.tab_command(command, id),
            "split" => self.split_with(Some(id)),
            "sleep" => self.put_to_sleep(id, true),
            "new-group" => {
                let group = self.strip.borrow_mut().new_group(&[id]);
                self.sync();
                self.edit_group(group);
            }
            "ungroup" => self.change(id, |t| t.group = None),
            "close-others" => self.close_others(id, false),
            "close-after" => self.close_others(id, true),
            "reopen" => self.reopen_closed(),
            _ => {
                if let Some(group) = command.strip_prefix("group:").and_then(|g| g.parse().ok()) {
                    self.change(id, |t| {
                        t.group = Some(group);
                        t.pinned = false;
                    });
                }
            }
        }
    }

    fn run_page_menu(&self, view: &View, c: &MenuContext, command: &str) {
        match command {
            "link-tab" => self.open_tab_from(view.id, &c.link, true),
            "link-background" => self.open_tab_from(view.id, &c.link, false),
            "link-split" => {
                let opener = self.strip.borrow_mut().by_view(view.id).map(|t| t.id);
                let id = self.add_tab(super::Tab { opener, ..super::Tab::new(&c.link) }, false);
                self.split_with(Some(id));
            }
            "copy-link" => clipboard::copy_text(&c.link),
            "save-link" => self.download(&c.link),
            "image-tab" => self.open_tab_from(view.id, &c.image, true),
            "copy-image" => self.copy_image(view, &c.image),
            "copy-image-address" => clipboard::copy_text(&c.image),
            "save-image" => self.download(&c.image),
            "copy-media" => clipboard::copy_text(&c.media),
            "save-media" => self.download(&c.media),
            "undo" => self.run_frame(|f| f.undo()),
            "redo" => self.run_frame(|f| f.redo()),
            "cut" => self.run_frame(|f| f.cut()),
            "copy" => self.run_frame(|f| f.copy()),
            "paste" => self.paste(false),
            "paste-plain" => self.paste(true),
            "select-all" => self.run_frame(|f| f.select_all()),
            "search" => {
                let url = self.services.config().search_url(c.selection.trim());
                self.open_tab_from(view.id, &url, true);
            }
            "inspect" => view.show_dev_tools(Some((c.x, c.y))),
            "learn-word" => {
                let word = c.misspelled.clone();
                view.with_host(move |_, host| host.add_word_to_dictionary(Some(&word.as_str().into())));
            }
            "back" | "forward" | "reload" | "save-page" | "print" | "screenshot" | "reader" | "view-source" => self.command(command),
            _ => {
                if let Some(word) = command.strip_prefix("spell:").and_then(|n| c.suggestions.get(n.parse::<usize>().ok()?)).cloned() {
                    view.with_host(move |_, host| host.replace_misspelling(Some(&word.as_str().into())));
                } else if let Some(n) = command.strip_prefix("userscript:").and_then(|n| n.parse::<usize>().ok())
                    && let Some(entry) = self.services.userscripts.menu_commands(view.id).get(n)
                {
                    self.services.userscripts.run_menu(view, entry);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn menus_have_no_stray_separators() {
        let mut m = Rows(Vec::new());
        m.line();
        m.add("a", "A", SharedString::new(), "");
        m.line();
        m.line();
        assert_eq!(m.finish().len(), 1);
        assert_eq!(short("a  b\nc", 10), "a b c");
        assert_eq!(short("abcdef", 3), "abc…");
    }
}
