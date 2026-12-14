//! Layer 1 of the extension system: userscripts (Tampermonkey-compatible)
//! and user styles (Stylus-compatible) on WebKitGTK.
//!
//! [`store`] keeps the installed items (files + `prism.db`) and compiles them
//! into [`ContentSpec`]s. [`UserContent`] turns those into WebKit objects once
//! and shares them with every tab: each tab has its own `UserContentManager`
//! (wry creates one per webview and puts Prism's own init scripts in it), so
//! [`AttachedContent`] records exactly what was added to a tab and removes
//! only that — never `remove_all_scripts`, which would also drop wry's.

pub mod container;
pub mod filters;
pub mod gm;
pub mod matcher;
pub mod meta;
pub mod reply;
pub mod store;
pub mod usercss;

use std::cell::RefCell;
use std::rc::Rc;

use gtk::glib::{self, prelude::ObjectExt};
use webkit2gtk::{
    UserContentInjectedFrames, UserContentManager, UserContentManagerExt, UserScript, UserScriptInjectionTime, UserStyleLevel,
    UserStyleSheet,
};

pub use reply::GmReply;

/// One piece of user content, independent of WebKit (so it can be tested).
#[derive(Debug, Clone, PartialEq)]
pub enum ContentSpec {
    Script {
        ext_id: i64,
        source: String,
        top_frame_only: bool,
        at_document_start: bool,
        allow: Vec<String>,
        block: Vec<String>,
        /// `(world, handler)` for scripts that run isolated with the Rust channel.
        isolated: Option<(String, String)>,
        /// Isolated world without a channel (the user-style regexp helper).
        world: Option<String>,
    },
    Style {
        css: String,
        allow: Vec<String>,
        block: Vec<String>,
    },
}

/// The script world and reply handler of extension `id`.
pub fn world_names(id: i64) -> (String, String) {
    (format!("prism-us-{id}"), format!("prismus{id}"))
}

#[derive(Default, Clone)]
struct Built {
    scripts: Vec<UserScript>,
    sheets: Vec<UserStyleSheet>,
    /// `(extension id, handler name, world name)`.
    handlers: Vec<(i64, String, String)>,
    /// Compiled filter lists (Layer 2), in list order.
    filters: Vec<filters::ContentFilter>,
}

#[derive(Default)]
struct Inner {
    generation: u64,
    built: Rc<Built>,
}

/// Shared handle to the compiled user content; clones see the same content.
#[derive(Clone, Default)]
pub struct UserContent(Rc<RefCell<Inner>>);

impl UserContent {
    /// Replace the content (GTK must be initialised). Tabs pick it up in
    /// `Engine::sync_user_content`.
    pub fn set(&self, specs: &[ContentSpec]) {
        let mut built = Built::default();
        for spec in specs {
            match spec {
                ContentSpec::Script { ext_id, source, top_frame_only, at_document_start, allow, block, isolated, world } => {
                    let frames = if *top_frame_only { UserContentInjectedFrames::TopFrame } else { UserContentInjectedFrames::AllFrames };
                    let time = if *at_document_start { UserScriptInjectionTime::Start } else { UserScriptInjectionTime::End };
                    let allow: Vec<&str> = allow.iter().map(String::as_str).collect();
                    let block: Vec<&str> = block.iter().map(String::as_str).collect();
                    let world = isolated.as_ref().map(|(w, _)| w).or(world.as_ref());
                    let script = match world {
                        Some(world) => UserScript::for_world(source, frames, time, world, &allow, &block),
                        None => UserScript::new(source, frames, time, &allow, &block),
                    };
                    built.scripts.push(script);
                    if let Some((world, handler)) = isolated {
                        built.handlers.push((*ext_id, handler.clone(), world.clone()));
                    }
                }
                ContentSpec::Style { css, allow, block } => {
                    let allow: Vec<&str> = allow.iter().map(String::as_str).collect();
                    let block: Vec<&str> = block.iter().map(String::as_str).collect();
                    built.sheets.push(UserStyleSheet::new(css, UserContentInjectedFrames::AllFrames, UserStyleLevel::User, &allow, &block));
                }
            }
        }
        let mut inner = self.0.borrow_mut();
        built.filters = inner.built.filters.clone();
        inner.generation += 1;
        inner.built = Rc::new(built);
    }

    /// Replace the compiled filter lists (scripts and styles stay).
    pub fn set_filters(&self, filters: Vec<filters::ContentFilter>) {
        let mut inner = self.0.borrow_mut();
        let mut built = (*inner.built).clone();
        built.filters = filters;
        inner.generation += 1;
        inner.built = Rc::new(built);
    }

    pub fn filter_count(&self) -> usize {
        self.0.borrow().built.filters.len()
    }

    pub fn generation(&self) -> u64 {
        self.0.borrow().generation
    }

    pub fn is_empty(&self) -> bool {
        let inner = self.0.borrow();
        inner.built.scripts.is_empty() && inner.built.sheets.is_empty() && inner.built.filters.is_empty()
    }

    /// Add everything to a tab's content manager. `on_message(ext_id, body, reply)`
    /// is called for each message an isolated-world script posts. Filters are
    /// left out while blocking is paused for the tab's site.
    pub fn attach(
        &self,
        manager: &UserContentManager,
        filters_on: bool,
        on_message: impl Fn(i64, String, GmReply) + Clone + 'static,
    ) -> AttachedContent {
        let (generation, built) = {
            let inner = self.0.borrow();
            (inner.generation, inner.built.clone())
        };
        let mut signals = Vec::new();
        // Handlers first: a script that runs at document start may post at once.
        for (ext_id, handler, world) in &built.handlers {
            if manager.register_script_message_handler_with_reply(handler, world) {
                let on_message = on_message.clone();
                let id = *ext_id;
                signals.push(reply::connect(manager, handler, move |body, reply| on_message(id, body, reply)));
            }
        }
        for script in &built.scripts {
            manager.add_script(script);
        }
        for sheet in &built.sheets {
            manager.add_style_sheet(sheet);
        }
        let mut attached = AttachedContent { generation, built, signals, filters_on: false };
        attached.set_filters_on(manager, filters_on);
        attached
    }
}

/// What [`UserContent::attach`] added to one tab.
pub struct AttachedContent {
    generation: u64,
    built: Rc<Built>,
    signals: Vec<glib::SignalHandlerId>,
    filters_on: bool,
}

impl AttachedContent {
    pub fn generation(&self) -> u64 {
        self.generation
    }

    pub fn filters_on(&self) -> bool {
        self.filters_on
    }

    /// Add or remove this tab's filter lists ("pause blocking on this site").
    pub fn set_filters_on(&mut self, manager: &UserContentManager, on: bool) {
        if on == self.filters_on {
            return;
        }
        for filter in &self.built.filters {
            if on {
                filter.add_to(manager);
            } else {
                filters::remove_from(manager, &filter.identifier());
            }
        }
        self.filters_on = on;
    }

    /// Remove exactly what was added (wry's own scripts stay).
    pub fn detach(mut self, manager: &UserContentManager) {
        self.set_filters_on(manager, false);
        for script in &self.built.scripts {
            manager.remove_script(script);
        }
        for sheet in &self.built.sheets {
            manager.remove_style_sheet(sheet);
        }
        for id in self.signals {
            manager.disconnect(id);
        }
        for (_, handler, world) in &self.built.handlers {
            manager.unregister_script_message_handler_in_world(handler, world);
        }
    }
}
