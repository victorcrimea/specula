//! The game page's loading screen, `#boot`: one bar across every stage of
//! a first load, from the wasm's own download (which the page's script
//! shows, as nothing of this runs yet) to the models of the first view.
//! It is shown once per page load; later downloads go to the `#loading`
//! chip. An observer's ends with the match's first view; a player's waits
//! for that view's models too, and for the start hold.

use wasm_bindgen::JsCast;
use wasm_bindgen::JsValue;
use web_sys::Document;
use web_sys::HtmlElement;

use crate::assets::Downloads;
use crate::lang;
use crate::worker::LOADING_STREAM;
use crate::worker::LOADING_TERRAIN;

/// Where each stage's share of the bar ends. The page's script fills the
/// first share, the wasm's download (its `engineShare`).
const ENGINE_END: f64 = 0.35;
const GRAPHICS_END: f64 = 0.45;
const INTERFACE_END: f64 = 0.55;
const INDEX_END: f64 = 0.6;
const WORKER_END: f64 = 0.63;
const STREAM_END: f64 = 0.67;
const MATCH_END: f64 = 0.7;

/// A finished request and the next one's Cache API lookup leave a frame or
/// two with nothing asked for, which must not end the load.
const IDLE_MS: f64 = 500.0;

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Stage {
    Graphics,
    Interface,
    Index,
    /// The stream worker starting.
    Worker,
    /// The stream's first data, the keyframe and the turns since.
    Stream,
    /// The terrain it names, and the first turn on the page.
    Terrain,
    Models,
    /// A seat's own view is in, the other players' are not yet.
    Waiting,
    Done,
}

impl Stage {
    /// The load report's name of the stage (`speculaBoot` in index.html).
    fn name(self) -> &'static str {
        match self {
            Stage::Graphics => "graphics",
            Stage::Interface => "interface",
            Stage::Index => "index",
            Stage::Worker => "worker",
            Stage::Stream => "stream",
            Stage::Terrain => "terrain",
            Stage::Models => "models",
            Stage::Waiting => "waiting",
            Stage::Done => "done",
        }
    }
}

/// What the page has so far, read each frame.
pub struct Signals {
    /// The minimap icons and the selection atlas, arrived or failed.
    pub interface: bool,
    /// The asset index, arrived or failed.
    pub index: bool,
    /// The terrain and a turn of the match.
    pub view: bool,
    /// The worker's last `worker::LOADING_*`, 0 before it runs.
    pub worker_loading: u8,
    pub downloads: Downloads,
    /// The page plays a seat. Only a player waits for the models of the
    /// first view; an observer watches them come in.
    pub seat: bool,
    /// Nothing to load for now: the stream's start countdown, the match
    /// hidden from observers, or no room for another observer.
    pub nothing_to_load: bool,
    /// A seat's page has told the server its view is in and waits for the
    /// answer, which says whether the start is held.
    pub asking: bool,
    /// A seat's page has sent its first `play/loaded`, or the page plays
    /// no seat.
    pub told: bool,
    /// A seat whose match holds its start until its players have loaded.
    pub hold: Option<Hold>,
}

/// The start hold as the server tells it.
#[derive(Clone)]
pub struct Hold {
    pub loaded: u32,
    pub players: u32,
    /// The names of the players whose pages have not loaded yet.
    pub waiting: Vec<String>,
    /// When it ends at the latest, on the page clock.
    pub ends_at: f64,
}

pub struct Boot {
    root: HtmlElement,
    spinner: HtmlElement,
    fill: HtmlElement,
    stage_text: HtmlElement,
    detail: HtmlElement,
    wait: HtmlElement,
    stage: Stage,
    /// The bar never goes back, though a stage's total may grow.
    fraction: f64,
    idle_since: Option<f64>,
    failed: bool,
    shown: String,
    /// What the load report was last told, so it is told only changes.
    reported_stage: Option<Stage>,
    reported_seat: bool,
    reported_bytes: u64,
}

impl Boot {
    /// `None` on a page without the loading screen.
    pub fn new(document: &Document) -> Option<Boot> {
        let get =
            |id: &str| -> Option<HtmlElement> { document.get_element_by_id(id)?.dyn_into().ok() };
        let mut boot = Boot {
            root: get("boot")?,
            spinner: get("boot-spinner")?,
            fill: get("boot-fill")?,
            stage_text: get("boot-stage")?,
            detail: get("boot-detail")?,
            wait: get("boot-wait")?,
            stage: Stage::Graphics,
            fraction: ENGINE_END,
            idle_since: None,
            failed: false,
            shown: String::new(),
            reported_stage: None,
            reported_seat: false,
            reported_bytes: 0,
        };
        boot.report_stage();
        boot.show(String::new(), None);
        Some(boot)
    }

    pub fn finished(&self) -> bool {
        self.stage == Stage::Done
    }

    /// The seat's own first view is in, so the server may be told.
    pub fn view_loaded(&self) -> bool {
        self.stage >= Stage::Waiting
    }

    /// Stops the spinner and says why; the screen stays, as nothing
    /// behind it will come.
    pub fn fail(&mut self, error: &str) {
        self.failed = true;
        report_failed(error);
        self.spinner.set_hidden(true);
        let text = lang::format(
            &lang::translate("Loading failed: %(error)s"),
            &[("error", error)],
        );
        self.stage_text.set_text_content(Some(&text));
        self.detail.set_text_content(None);
    }

    pub fn frame(&mut self, now: f64, signals: &Signals) {
        if self.failed || self.stage == Stage::Done {
            return;
        }
        if signals.seat && !self.reported_seat {
            self.reported_seat = true;
            report("set", &["seat".into(), "1".into()]);
        }
        // Over the network only: a repeat visit's files come from the
        // browser's storage and say nothing of the connection.
        if signals.downloads.bytes != self.reported_bytes {
            self.reported_bytes = signals.downloads.bytes;
            report(
                "set",
                &[
                    "assets".into(),
                    JsValue::from_f64(self.reported_bytes as f64),
                ],
            );
        }
        if signals.nothing_to_load {
            self.finish();
            return;
        }
        let downloads = signals.downloads;
        if self.stage < Stage::Waiting {
            self.stage = if !signals.interface {
                Stage::Interface
            } else if !signals.index {
                Stage::Index
            } else if !signals.view {
                match signals.worker_loading {
                    LOADING_STREAM => Stage::Stream,
                    LOADING_TERRAIN => Stage::Terrain,
                    _ => Stage::Worker,
                }
            } else if signals.seat {
                Stage::Models
            } else {
                self.finish();
                return;
            };
        }
        if self.stage == Stage::Models {
            // Only the coarse files: the detail tiers of every texture in
            // view can take long, and the models show without them.
            if downloads.coarse_busy {
                self.idle_since = None;
            } else if self.idle_since.is_none() {
                self.idle_since = Some(now);
            }
            if self.idle_since.is_some_and(|since| now - since >= IDLE_MS) {
                self.stage = Stage::Waiting;
            }
        }
        // `signals` were read before this frame reached Waiting, so the
        // page has not told the server yet; finishing now would never tell
        // it, and every seat would wait out the start hold.
        if self.stage == Stage::Waiting && signals.told && !signals.asking {
            match &signals.hold {
                Some(hold) if hold.loaded < hold.players && now < hold.ends_at => {}
                _ => {
                    self.finish();
                    return;
                }
            }
        }
        // A stage's share fills when it ends; the models' share fills as
        // they come.
        let reached = match self.stage {
            Stage::Graphics => ENGINE_END,
            Stage::Interface => GRAPHICS_END,
            Stage::Index => INTERFACE_END,
            Stage::Worker => INDEX_END,
            Stage::Stream => WORKER_END,
            Stage::Terrain => STREAM_END,
            Stage::Models => {
                let part = if downloads.queued == 0 {
                    0.0
                } else {
                    downloads.done as f64 / downloads.queued as f64
                };
                MATCH_END + (1.0 - MATCH_END) * part.clamp(0.0, 1.0)
            }
            Stage::Waiting | Stage::Done => 1.0,
        };
        self.fraction = self.fraction.max(reached);
        let detail = if self.stage == Stage::Models && downloads.queued > 0 {
            lang::format(
                &lang::translate("%(done)s / %(total)s MB"),
                &[
                    ("done", &format!("{:.1}", downloads.done as f64 / 1e6)),
                    ("total", &format!("{:.1}", downloads.queued as f64 / 1e6)),
                ],
            )
        } else {
            String::new()
        };
        let wait = match (self.stage, &signals.hold) {
            (Stage::Waiting, Some(hold)) => {
                let seconds = ((hold.ends_at - now).max(0.0) / 1000.0).ceil();
                let count = lang::format(
                    &lang::translate(
                        "%(loaded)s / %(players)s players loaded; the game starts in %(seconds)s s at the latest",
                    ),
                    &[
                        ("loaded", &hold.loaded.to_string()),
                        ("players", &hold.players.to_string()),
                        ("seconds", &seconds.to_string()),
                    ],
                );
                Some(if hold.waiting.is_empty() {
                    count
                } else {
                    let names = lang::format(
                        &lang::translate("Still loading: %(names)s"),
                        &[("names", &hold.waiting.join(", "))],
                    );
                    format!("{count}\n{names}")
                })
            }
            _ => None,
        };
        self.report_stage();
        self.show(detail, wait);
    }

    fn report_stage(&mut self) {
        if self.reported_stage != Some(self.stage) {
            self.reported_stage = Some(self.stage);
            report("mark", &[self.stage.name().into()]);
        }
    }

    fn finish(&mut self) {
        self.stage = Stage::Done;
        report("finish", &[]);
        let _ = self.root.set_attribute("data-done", "");
        let _ = self.root.set_attribute("aria-hidden", "true");
    }

    fn show(&mut self, detail: String, wait: Option<String>) {
        let stage = lang::translate(match self.stage {
            Stage::Graphics => "Starting the graphics",
            Stage::Interface => "Loading the interface",
            Stage::Index => "Loading the list of game files",
            Stage::Worker => "Starting the match stream",
            Stage::Stream => "Receiving the match",
            Stage::Terrain => "Loading the map",
            Stage::Models => "Loading the models and textures",
            Stage::Waiting => "Waiting for the other players",
            Stage::Done => "",
        });
        let width = format!("{:.1}%", self.fraction * 100.0);
        let key = format!("{stage}|{width}|{detail}|{wait:?}");
        if key == self.shown {
            return;
        }
        self.shown = key;
        self.stage_text.set_text_content(Some(&stage));
        let _ = self.fill.style().set_property("width", &width);
        self.detail.set_text_content(Some(&detail));
        self.wait.set_hidden(wait.is_none());
        self.wait.set_text_content(wait.as_deref());
    }
}

/// The renderer the page started, for the load report.
pub fn report_renderer(backend: &str) {
    report("set", &["renderer".into(), backend.into()]);
}

/// The page could not load; the report says at which stage.
pub fn report_failed(error: &str) {
    report("fail", &[error.into()]);
}

/// Calls `speculaBoot.<method>` of the page's load report, which sends one
/// beacon when the loading screen ends, fails or the page is closed under
/// it. A page without it has nothing to report.
fn report(method: &str, args: &[JsValue]) {
    let Some(window) = web_sys::window() else {
        return;
    };
    let Ok(target) = js_sys::Reflect::get(&window, &"speculaBoot".into()) else {
        return;
    };
    if !target.is_object() {
        return;
    }
    let Ok(function) = js_sys::Reflect::get(&target, &method.into()) else {
        return;
    };
    let Ok(function) = function.dyn_into::<js_sys::Function>() else {
        return;
    };
    let array: js_sys::Array = args.iter().collect();
    let _ = function.apply(&target, &array);
}
