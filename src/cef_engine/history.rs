//! A page's back stack: where "Back" may lead.
//!
//! Every browser starts on [`BLANK`], so the content bridge is in place before
//! the first real document. That entry is pruned as soon as the document
//! commits (`View::drop_placeholder`). The rules here keep the start page at
//! the bottom of the stack should a blank or second copy of it get below.

use std::sync::{Arc, Mutex};

use cef::*;

use super::text;
use super::view::lock;

/// The placeholder a browser is created on.
pub const BLANK: &str = "about:blank";

fn is_start_page(url: &str) -> bool {
    url.starts_with("prism://newtab")
}

/// `urls` is the whole stack, oldest first; `current` indexes the shown entry.
fn leads_somewhere(urls: &[String], current: usize) -> bool {
    let Some(previous) = current.checked_sub(1).and_then(|i| urls.get(i)) else { return false };
    let redundant = urls.get(current).is_some_and(|u| is_start_page(u)) && (previous == BLANK || is_start_page(previous));
    !redundant
}

#[derive(Default)]
struct Stack {
    urls: Vec<String>,
    current: Option<usize>,
}

wrap_navigation_entry_visitor! {
    struct Collect {
        stack: Arc<Mutex<Stack>>,
    }

    impl NavigationEntryVisitor {
        fn visit(&self, entry: Option<&mut NavigationEntry>, current: i32, _index: i32, _total: i32) -> i32 {
            let mut stack = lock(&self.stack);
            if current == 1 {
                stack.current = Some(stack.urls.len());
            }
            stack.urls.push(entry.map(|e| text(e.url())).unwrap_or_default());
            1
        }
    }
}

/// Chromium's answer, narrowed by the rules above. CEF's UI thread only.
pub fn can_go_back(browser: &Browser) -> bool {
    if browser.can_go_back() != 1 {
        return false;
    }
    let Some(host) = browser.host() else { return false };
    let stack = Arc::new(Mutex::new(Stack::default()));
    host.navigation_entries(Some(&mut Collect::new(stack.clone())), 0);
    let stack = lock(&stack);
    // Without the entries, Chromium's answer stands.
    stack.current.is_none_or(|current| leads_somewhere(&stack.urls, current))
}

#[cfg(test)]
mod tests {
    use super::*;

    const NEW_TAB: &str = "prism://newtab/";
    const SITE: &str = "https://example.com/";

    /// What Chromium's controller does with the calls Prism makes.
    struct Model {
        urls: Vec<String>,
        current: usize,
    }

    impl Model {
        fn open(url: &str) -> Self {
            let mut model = Self { urls: vec![BLANK.into()], current: 0 };
            model.load(url);
            // `Page.resetNavigationHistory`
            model.urls = vec![model.urls[model.current].clone()];
            model.current = 0;
            model
        }
        fn load(&mut self, url: &str) {
            self.urls.truncate(self.current + 1);
            self.urls.push(url.into());
            self.current += 1;
        }
        fn back(&mut self) {
            if self.can_go_back() {
                self.current -= 1;
            }
        }
        fn can_go_back(&self) -> bool {
            leads_somewhere(&self.urls, self.current)
        }
    }

    fn can_go_back_in(urls: &[&str]) -> bool {
        let urls: Vec<String> = urls.iter().map(|u| u.to_string()).collect();
        leads_somewhere(&urls, urls.len() - 1)
    }

    #[test]
    fn a_new_tab_has_nothing_behind_it() {
        let mut tab = Model::open(NEW_TAB);
        assert!(!tab.can_go_back());
        tab.load(SITE);
        assert!(tab.can_go_back());
        tab.back();
        assert_eq!(tab.urls[tab.current], NEW_TAB);
        assert!(!tab.can_go_back());
        tab.back();
        assert_eq!(tab.urls[tab.current], NEW_TAB);
    }

    #[test]
    fn the_start_page_ignores_blank_and_repeated_entries() {
        assert!(!can_go_back_in(&[BLANK, NEW_TAB]));
        assert!(!can_go_back_in(&[NEW_TAB, NEW_TAB]));
        assert!(!can_go_back_in(&[NEW_TAB]));
        assert!(can_go_back_in(&[SITE, NEW_TAB]));
        assert!(can_go_back_in(&[NEW_TAB, SITE]));
    }
}
