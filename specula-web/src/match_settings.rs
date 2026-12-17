//! The Match Settings dialog, a port of
//! `gui/session/match_settings/MatchSettingsDialog` into `#match-settings`:
//! the game description of the settings the shown match started with, read
//! only. Specula adds Play this setup, which opens a new setup from them
//! (`/g/<uuid>/match/<mid>/copy`).

use std::cell::RefCell;
use std::rc::Rc;

use js_sys::Reflect;
use wasm_bindgen::JsValue;
use web_sys::Document;
use web_sys::HtmlElement;

use crate::lang;
use crate::setup;

/// What the page learns of the shown match, and what the open dialog shows.
#[derive(Default)]
struct Shared {
    /// `/catalog.json`, once fetched.
    catalog: Option<JsValue>,
    /// The match the description shows (or is being fetched for).
    loaded: Option<u64>,
    /// Whether the server lets the visitor copy it.
    copy: bool,
    /// Whether "Same seeds" is allowed: not while the match is live.
    same_seeds: bool,
}

pub struct MatchSettings {
    document: Document,
    button: HtmlElement,
    panel: HtmlElement,
    title: HtmlElement,
    description: HtmlElement,
    copy: HtmlElement,
    close: HtmlElement,
    error: HtmlElement,
    shared: Rc<RefCell<Shared>>,
}

impl MatchSettings {
    pub fn new(document: &Document) -> Result<Self, String> {
        let find = |id: &str| crate::element::<HtmlElement>(document, id);
        let settings = MatchSettings {
            document: document.clone(),
            button: find("top-match-settings")?,
            panel: find("match-settings")?,
            title: find("match-settings-title")?,
            description: find("match-settings-description")?,
            copy: find("match-settings-copy")?,
            close: find("match-settings-close")?,
            error: find("match-settings-error")?,
            shared: Rc::new(RefCell::new(Shared::default())),
        };
        lang::set_text(&settings.title, "Match Settings");
        lang::set_text(&settings.close, "Close");
        Ok(settings)
    }

    pub fn button(&self) -> &HtmlElement {
        &self.button
    }

    pub fn close_button(&self) -> &HtmlElement {
        &self.close
    }

    pub fn copy_button(&self) -> &HtmlElement {
        &self.copy
    }

    pub fn is_open(&self) -> bool {
        !self.panel.hidden()
    }

    pub fn close(&mut self) {
        self.panel.set_hidden(true);
    }

    /// Shows the top panel's button once the server has settings to show,
    /// which only a hosting server has (it answers `/catalog.json`).
    pub fn probe(&self) {
        let button = self.button.clone();
        let shared = Rc::clone(&self.shared);
        wasm_bindgen_futures::spawn_local(async move {
            if let Some(catalog) = fetch_json("/catalog.json").await {
                shared.borrow_mut().catalog = Some(catalog);
                button.set_hidden(false);
            }
        });
    }

    /// `MatchSettingsDialog.toggle`, or with `open` set to it. `mid` is the
    /// stream id of the shown match, 0 before it is known.
    pub fn set_open(&mut self, open: bool, mid: u64) {
        if !open {
            self.close();
            return;
        }
        if mid == 0 {
            return;
        }
        self.panel.set_hidden(false);
        if self.shared.borrow().loaded == Some(mid) {
            return;
        }
        self.shared.borrow_mut().loaded = Some(mid);
        self.copy.set_hidden(true);
        self.error.set_text_content(None);
        self.description.set_text_content(None);
        let document = self.document.clone();
        let description = self.description.clone();
        let copy = self.copy.clone();
        let panel = self.panel.clone();
        let button = self.button.clone();
        let shared = Rc::clone(&self.shared);
        wasm_bindgen_futures::spawn_local(async move {
            let url = format!("{}/match/{mid:016x}/settings", crate::match_base());
            let response = fetch_json(&url).await;
            let catalog = fetch_catalog(&shared).await;
            let Some(response) = response else {
                // The match has no stored settings, or this is a broadcast.
                shared.borrow_mut().loaded = None;
                panel.set_hidden(true);
                button.set_hidden(true);
                return;
            };
            let Some(catalog) = catalog else {
                shared.borrow_mut().loaded = None;
                return;
            };
            let attributes = field(&response, "attributes");
            let observers = field(&response, "observers");
            let lines = setup::game_description(&attributes, &observers, &catalog);
            setup::render_description(&document, &description, &lines);
            let mut shared = shared.borrow_mut();
            shared.copy = field(&response, "copy").as_bool().unwrap_or(false);
            shared.same_seeds = field(&response, "same_seeds").as_bool().unwrap_or(false);
            copy.set_hidden(!shared.copy);
        });
    }

    /// The match the dialog shows, which a copy is made of.
    pub fn loaded(&self) -> Option<u64> {
        self.shared.borrow().loaded
    }

    /// Whether the seeds box may offer the same seeds.
    pub fn same_seeds(&self) -> bool {
        self.shared.borrow().same_seeds
    }

    /// Opens a setup from the shown match's settings with the stored
    /// nickname, then goes to it; a refusal shows in the dialog.
    pub fn copy_setup(&self, mid: u64, same: bool) {
        let Some(window) = web_sys::window() else {
            return;
        };
        let nickname = window
            .local_storage()
            .ok()
            .flatten()
            .and_then(|storage| {
                storage
                    .get_item(crate::game_menu::NICKNAME_KEY)
                    .ok()
                    .flatten()
            })
            .filter(|name| !name.is_empty());
        let Some(nickname) = nickname else {
            // `lobby.html` asks for a name; this page has no form for one.
            let _ = window.location().set_href("/");
            return;
        };
        let encoded = js_sys::encode_uri_component(&nickname)
            .as_string()
            .unwrap_or_default();
        let body = format!(
            "nickname={encoded}&seeds={}",
            if same { "same" } else { "new" }
        );
        let path = format!("{}/match/{mid:016x}/copy", crate::match_base());
        let error = self.error.clone();
        self.error.set_text_content(None);
        wasm_bindgen_futures::spawn_local(async move {
            match crate::game_menu::post_form(&path, &body).await {
                Ok(id) => {
                    if let Some(window) = web_sys::window() {
                        let _ = window.location().set_href(&format!("/g/{id}"));
                    }
                }
                Err(reason) => {
                    error.set_text_content(Some(&lang::format(
                        &lang::translate("Cannot start the game: %(error)s"),
                        &[("error", &lang::translate(&reason))],
                    )));
                }
            }
        });
    }
}

async fn fetch_catalog(shared: &Rc<RefCell<Shared>>) -> Option<JsValue> {
    if let Some(catalog) = shared.borrow().catalog.clone() {
        return Some(catalog);
    }
    let catalog = fetch_json("/catalog.json").await;
    shared.borrow_mut().catalog = catalog.clone();
    catalog
}

async fn fetch_json(url: &str) -> Option<JsValue> {
    let bytes = crate::fetch_bytes(url).await.ok()?;
    js_sys::JSON::parse(&String::from_utf8(bytes).ok()?).ok()
}

fn field(value: &JsValue, key: &str) -> JsValue {
    Reflect::get(value, &key.into()).unwrap_or(JsValue::UNDEFINED)
}
