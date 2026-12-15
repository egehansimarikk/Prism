//! Questions to the user: from pages, from Chromium and from Prism itself.
//!
//! One is shown at a time. Questions of a page wait until its tab is in front,
//! so a background tab can neither interrupt nor disguise itself.

use std::collections::VecDeque;
use std::time::Duration;

use cef::*;

use super::{App, later, model};
use crate::cef_engine::ViewId;
use crate::cef_engine::client::{DialogKind, Question};
use crate::services;
use crate::sites;
use crate::ui::Prompt;

#[derive(Debug, Clone, Default)]
pub struct Spec {
    pub title: String,
    pub message: String,
    pub lines: Vec<String>,
    /// Label and initial text of a text field.
    pub input: Option<(String, String)>,
    /// Label of a password field.
    pub secret: Option<String>,
    pub accept: String,
    pub reject: String,
    pub danger: bool,
    pub remember: bool,
}

#[derive(Debug, Clone, Default)]
pub struct Answer {
    pub input: String,
    pub secret: String,
}

type Done = Box<dyn FnOnce(&App, Option<Answer>)>;

struct Request {
    view: Option<ViewId>,
    spec: Spec,
    done: Done,
}

#[derive(Default)]
pub struct Prompts {
    waiting: VecDeque<Request>,
    shown: Option<Request>,
}

impl App {
    /// Ask; `done` gets None for "no". It is not called if the page takes the question back.
    pub(super) fn prompt(&self, view: Option<ViewId>, spec: Spec, done: impl FnOnce(&App, Option<Answer>) + 'static) {
        self.prompts.borrow_mut().waiting.push_back(Request { view, spec, done: Box::new(done) });
        self.next_prompt();
    }

    pub(super) fn has_prompt_for(&self, view: ViewId) -> bool {
        let prompts = self.prompts.borrow();
        prompts.shown.iter().chain(&prompts.waiting).any(|r| r.view == Some(view))
    }

    pub(super) fn next_prompt(&self) {
        let visible: Vec<ViewId> = {
            let strip = self.strip.borrow();
            strip.panes().iter().filter_map(|id| strip.get(*id)?.view.as_ref().map(|v| v.id)).collect()
        };
        let spec = {
            let mut prompts = self.prompts.borrow_mut();
            let may_show = |r: &Request| r.view.is_none_or(|v| visible.contains(&v));
            // A page's question goes away with its tab and comes back with it.
            if let Some(hidden) = prompts.shown.take_if(|r| !may_show(r)) {
                prompts.waiting.push_front(hidden);
                drop(prompts);
                self.hide_prompt();
                return self.next_prompt_later();
            }
            if prompts.shown.is_some() {
                return;
            }
            let Some(index) = prompts.waiting.iter().position(may_show) else { return };
            let request = prompts.waiting.remove(index);
            let spec = request.as_ref().map(|r| r.spec.clone());
            prompts.shown = request;
            spec
        };
        let Some(spec) = spec else { return };
        self.close_popover();
        let shell = self.shell();
        let (label, text) = spec.input.clone().unwrap_or_default();
        shell.set_prompt_input(text.into());
        shell.set_prompt_secret("".into());
        shell.set_prompt_remember(spec.remember);
        shell.set_prompt(Prompt {
            visible: true,
            title: spec.title.into(),
            message: spec.message.into(),
            lines: model(spec.lines.iter().map(|l| l.as_str().into()).collect()),
            has_input: spec.input.is_some(),
            input_label: label.into(),
            has_secret: spec.secret.is_some(),
            secret_label: spec.secret.unwrap_or_default().into(),
            accept: spec.accept.into(),
            reject: spec.reject.into(),
            danger: spec.danger,
            has_remember: spec.remember,
        });
    }

    fn hide_prompt(&self) {
        self.shell().set_prompt(Prompt::default());
        self.ui.invoke_focus_page();
    }

    /// The dialog is created anew for each question, so it has to be gone for a moment.
    fn next_prompt_later(&self) {
        later(Duration::from_millis(30), App::next_prompt);
    }

    pub(super) fn prompt_answered(&self, yes: bool) {
        let Some(request) = self.prompts.borrow_mut().shown.take() else { return };
        let shell = self.shell();
        let answer = Answer {
            input: shell.get_prompt_input().into(),
            secret: shell.get_prompt_secret().into(),
        };
        shell.set_prompt_secret("".into());
        self.hide_prompt();
        (request.done)(self, yes.then_some(answer));
        self.next_prompt_later();
    }

    /// The page is gone or withdrew its question.
    pub(super) fn forget_prompts(&self, view: ViewId) {
        let shown = {
            let mut prompts = self.prompts.borrow_mut();
            prompts.waiting.retain(|r| r.view != Some(view));
            prompts.shown.take_if(|r| r.view == Some(view)).is_some()
        };
        if shown {
            self.hide_prompt();
            self.next_prompt_later();
        }
    }

    pub(super) fn ask(&self, view: ViewId, question: Question) {
        match question {
            Question::Dialog { kind, origin, message, default, callback } => {
                let site = if origin.is_empty() { "This page".to_string() } else { origin };
                let (title, accept, reject) = match kind {
                    DialogKind::Alert => (format!("{site} says"), "OK", ""),
                    DialogKind::Confirm => (format!("{site} asks"), "OK", "Cancel"),
                    DialogKind::Prompt => (format!("{site} asks"), "OK", "Cancel"),
                    DialogKind::LeavePage => ("Leave this page?".into(), "Leave", "Stay"),
                };
                let input = (kind == DialogKind::Prompt).then(|| (String::new(), default));
                let message = message.chars().take(4000).collect();
                let spec = Spec { title, message, input, accept: accept.into(), reject: reject.into(), ..Default::default() };
                self.prompt(Some(view), spec, move |app, answer| {
                    if kind == DialogKind::LeavePage && answer.is_none() {
                        app.keep_tab(view);
                    }
                    let text = answer.as_ref().map(|a| a.input.clone()).unwrap_or_default();
                    callback.cont(i32::from(answer.is_some()), Some(&text.as_str().into()));
                });
            }
            Question::Permission { origin, what, callback } => {
                let spec = Spec {
                    title: format!("{origin} wants to:"),
                    lines: what.into_iter().map(String::from).collect(),
                    accept: "Allow".into(),
                    reject: "Block".into(),
                    ..Default::default()
                };
                self.prompt(Some(view), spec, move |_, answer| {
                    callback.cont(if answer.is_some() { PermissionRequestResult::ACCEPT } else { PermissionRequestResult::DENY });
                });
            }
            Question::Media { origin, camera, microphone, requested, callback } => {
                let host = services::host_of(&origin);
                let mut lines = Vec::new();
                if camera {
                    lines.push("use your camera".to_string());
                }
                if microphone {
                    lines.push("use your microphone".to_string());
                }
                let spec = Spec {
                    title: format!("{host} wants to:"),
                    lines,
                    accept: "Allow".into(),
                    reject: "Block".into(),
                    remember: true,
                    ..Default::default()
                };
                self.prompt(Some(view), spec, move |app, answer| {
                    let allowed = answer.is_some();
                    if app.shell().get_prompt_remember() {
                        let value = Some(if allowed { "allow" } else { "block" });
                        for (wanted, key) in [(camera, sites::CAMERA), (microphone, sites::MICROPHONE)] {
                            if wanted {
                                app.services.sites.set(&host, key, value);
                            }
                        }
                    }
                    if allowed { callback.cont(requested) } else { callback.cancel() }
                });
            }
            Question::Certificate { url, error, issuer, callback } => {
                let host = services::host_of(&url);
                let mut lines = vec![format!("Chromium reports: {error}")];
                if !issuer.is_empty() {
                    lines.push(format!("The certificate was issued by {issuer}"));
                }
                let spec = Spec {
                    title: "This connection is not safe".into(),
                    message: format!("The certificate of {host} cannot be trusted. Someone may be trying to read or change what you send. Go back unless you know why this happens."),
                    lines,
                    accept: "Continue anyway".into(),
                    reject: "Go back".into(),
                    danger: true,
                    ..Default::default()
                };
                self.prompt(Some(view), spec, move |_, answer| if answer.is_some() { callback.cont() } else { callback.cancel() });
            }
            Question::Login { host, realm, callback } => {
                let spec = Spec {
                    title: format!("Sign in to {host}"),
                    message: if realm.is_empty() { String::new() } else { format!("The site says: “{}”", realm.chars().take(200).collect::<String>()) },
                    input: Some(("User name".into(), String::new())),
                    secret: Some("Password".into()),
                    accept: "Sign in".into(),
                    reject: "Cancel".into(),
                    ..Default::default()
                };
                self.prompt(Some(view), spec, move |_, answer| match answer {
                    Some(a) => callback.cont(Some(&a.input.as_str().into()), Some(&a.secret.as_str().into())),
                    None => callback.cancel(),
                });
            }
        }
    }

    /// A page wants another program to open a link. Only ever with the user's consent.
    pub(super) fn ask_external(&self, url: &str) {
        let scheme = url.split(':').next().unwrap_or_default().to_string();
        let spec = Spec {
            title: "Open another program?".into(),
            message: format!("This page wants to open a “{scheme}” link:\n{}", url.chars().take(200).collect::<String>()),
            accept: "Open".into(),
            reject: "Cancel".into(),
            ..Default::default()
        };
        let (view, url) = (self.active_view().map(|v| v.id), url.to_string());
        self.prompt(view, spec, move |_, answer| {
            if answer.is_some() {
                crate::system::open_external(&url);
            }
        });
    }

    pub(super) fn ask_new_profile(&self) {
        let spec = Spec {
            title: "Add a profile".into(),
            message: "A profile has its own tabs, bookmarks, passwords, extensions and sign-ins. It opens in a window of its own.".into(),
            input: Some(("Name, for example Work".into(), String::new())),
            accept: "Create".into(),
            reject: "Cancel".into(),
            ..Default::default()
        };
        self.prompt(None, spec, |app, answer| {
            let Some(answer) = answer else { return };
            let name = answer.input.trim();
            let number = app.services.profiles.list().len();
            let avatar = crate::profiles::AVATARS[number % crate::profiles::AVATARS.len()];
            let color = crate::profiles::COLORS[number % crate::profiles::COLORS.len()];
            let name = if name.is_empty() { format!("Profile {}", number + 1) } else { name.to_string() };
            let created = app.services.profiles.create(&name, avatar, color).and_then(|p| crate::profiles::launch(&p.id));
            if let Err(err) = created {
                app.error(&format!("The profile could not be created: {err:#}"));
            }
            app.refresh_profile();
        });
    }
}
