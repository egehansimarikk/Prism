//! The address bar: what typing suggests and what Enter does.

use super::strip::TabId;
use super::{App, address, model, windows};
use crate::services::db;
use crate::storage::db::SuggestionKind;
use crate::ui::{Popover, Suggestion};

const LIMIT: usize = 8;

#[derive(Debug, Clone, PartialEq)]
struct Entry {
    kind: &'static str,
    title: String,
    url: String,
    tab: TabId,
}

#[derive(Default)]
pub struct Suggestions {
    entries: Vec<Entry>,
    /// Answers to older keystrokes are ignored.
    generation: u64,
}

impl App {
    pub(super) fn suggest(&self, text: &str) {
        let query = text.trim().to_string();
        let generation = {
            let mut s = self.suggestions.borrow_mut();
            s.generation += 1;
            s.generation
        };
        self.shell().set_suggestion(-1);
        if query.is_empty() {
            self.suggestions.borrow_mut().entries.clear();
            self.shell().set_suggestions(model(Vec::new()));
            if self.shell().get_popover() == Popover::Suggestions {
                self.shell().set_popover(Popover::None);
            }
            return;
        }
        let engine = self.services.config().general.search_engine_name.clone();
        let mut entries = vec![match address::parse(&query) {
            Some(address::Target::Url(url)) => Entry { kind: "go", title: query.clone(), url, tab: 0 },
            _ => Entry { kind: "search", title: query.clone(), url: format!("Search with {engine}"), tab: 0 },
        }];
        let needle = query.to_lowercase();
        {
            let strip = self.strip.borrow();
            let open = strip.tabs.iter().filter(|t| t.id != strip.active && !t.url.starts_with("prism://newtab"));
            entries.extend(
                open.filter(|t| t.title.to_lowercase().contains(&needle) || t.url.to_lowercase().contains(&needle))
                    .take(2)
                    .map(|t| Entry { kind: "tab", title: t.label(), url: t.url.clone(), tab: t.id }),
            );
        }
        let window = self.id;
        self.services.runtime.spawn_blocking(move || {
            let found = db().search_omnibox(&query, LIMIT).unwrap_or_default();
            for s in found {
                if entries.len() < LIMIT && !entries.iter().any(|e| e.url == s.url) {
                    let kind = if s.kind == SuggestionKind::Bookmark { "bookmark" } else { "history" };
                    entries.push(Entry { kind, title: if s.title.is_empty() { s.url.clone() } else { s.title }, url: s.url, tab: 0 });
                }
            }
            windows::on_window(window, move |app| app.show_suggestions(generation, entries));
        });
    }

    fn show_suggestions(&self, generation: u64, entries: Vec<Entry>) {
        if self.suggestions.borrow().generation != generation || !self.ui.get_omnibox_focused() {
            return;
        }
        let rows = entries
            .iter()
            .map(|e| Suggestion {
                title: e.title.as_str().into(),
                url: e.url.trim_start_matches("https://").trim_start_matches("http://").trim_end_matches('/').into(),
                kind: e.kind.into(),
                tab: e.tab,
            })
            .collect();
        self.suggestions.borrow_mut().entries = entries;
        self.shell().set_suggestions(model(rows));
        self.open_popover(Popover::Suggestions);
    }

    pub(super) fn choose_suggestion(&self, index: i32) {
        let Some(entry) = self.suggestions.borrow().entries.get(index.max(0) as usize).cloned() else { return };
        match entry.kind {
            "tab" => {
                self.end_typing();
                self.select(entry.tab);
            }
            "search" | "go" => self.omnibox_entered(&entry.title),
            _ => self.omnibox_entered(&entry.url),
        }
    }

    pub(super) fn omnibox_entered(&self, text: &str) {
        let Some(url) = address::resolve(text, &self.services.config().general.search_engine_url) else { return };
        let id = self.strip.borrow().active;
        self.end_typing();
        self.navigate(id, &url);
    }

    fn end_typing(&self) {
        self.suggestions.borrow_mut().generation += 1;
        if self.shell().get_popover() == Popover::Suggestions {
            self.shell().set_popover(Popover::None);
        }
        self.ui.invoke_focus_page();
    }

    /// Esc in the address bar: first close the list, then give up typing.
    pub(super) fn leave_omnibox(&self) {
        if self.shell().get_popover() == Popover::Suggestions {
            self.shell().set_popover(Popover::None);
            return;
        }
        let url = self.strip.borrow().active_tab().map(|t| address::display(&t.url)).unwrap_or_default();
        self.shell().set_url(url.into());
        self.ui.invoke_focus_page();
    }
}
