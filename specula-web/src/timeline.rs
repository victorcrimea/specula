//! The stored timeline of a match (M43, MULTI.md D53): the public chat, the
//! flares and the observers' notifications by turn, which `/g/<uuid>/
//! timeline.jsonl` serves. A stored match reads it whole once; an observer
//! who rewinds a running match reads the lines due so far and asks for
//! more now and then.
//!
//! The segments carry flares and events too, but the worker drops them in
//! playback, so what a replay shows comes from here only.

use std::cell::RefCell;
use std::rc::Rc;

use wasm_bindgen::JsValue;

use crate::chat;

/// How long a rewound page waits before asking a running match for more.
const REFRESH_MS: f64 = 30_000.0;
/// How long a stored match's page waits before asking again after a
/// failure that was not a 404, as the server may be restarting.
const RETRY_MS: f64 = 10_000.0;

#[derive(Clone)]
pub enum Kind {
    Chat(chat::Entry),
    Flare {
        player: u8,
        /// An observer's nickname; None for a player's.
        name: Option<String>,
        x: f32,
        z: f32,
    },
    /// The kind 7 JSON object, as the observers were sent it.
    Event(JsValue),
}

#[derive(Clone)]
pub struct Line {
    pub turn: u32,
    /// Unix ms when it happened, for the `[HH:mm]` stamp.
    pub ms: f64,
    pub kind: Kind,
}

fn get(value: &JsValue, key: &str) -> JsValue {
    js_sys::Reflect::get(value, &key.into()).unwrap_or(JsValue::UNDEFINED)
}

fn number(value: &JsValue, key: &str) -> Option<f64> {
    get(value, key).as_f64()
}

/// The lines of a response, sorted by turn; a line that does not parse or
/// is of a kind this page does not know is skipped.
pub fn parse(text: &str) -> Vec<Line> {
    let mut lines = Vec::new();
    for (index, row) in text.lines().enumerate() {
        if row.is_empty() {
            continue;
        }
        let Ok(value) = js_sys::JSON::parse(row) else {
            continue;
        };
        let (Some(turn), Some(ms)) = (number(&value, "turn"), number(&value, "ms")) else {
            continue;
        };
        let kind = match get(&value, "kind").as_string().as_deref() {
            Some("chat") => Kind::Chat(chat::entry_from(&get(&value, "chat"), index as u64, false)),
            Some("flare") => {
                let (Some(x), Some(z)) = (number(&value, "x"), number(&value, "z")) else {
                    continue;
                };
                Kind::Flare {
                    player: number(&value, "player").unwrap_or(0.0) as u8,
                    name: get(&value, "name").as_string(),
                    x: x as f32,
                    z: z as f32,
                }
            }
            Some("event") => Kind::Event(get(&value, "event")),
            _ => continue,
        };
        lines.push(Line {
            turn: turn as u32,
            ms,
            kind,
        });
    }
    // Stable, so the lines of one turn stay in the order they were said.
    lines.sort_by_key(|line| line.turn);
    lines
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Mode {
    /// Nothing asked yet.
    None,
    /// A running match's lines so far.
    Incremental,
    /// A stored match's whole timeline.
    Final,
}

struct Arrived {
    lines: Vec<Line>,
    until: Option<u64>,
    finished: bool,
}

pub struct Timeline {
    lines: Vec<Line>,
    /// The last turn whose lines were delivered.
    pub cursor: Option<u32>,
    fetched_at: f64,
    fetching: bool,
    /// The last `X-Timeline-Until` received: the next request's `since`.
    until: Option<u64>,
    mode: Mode,
    arrived: Option<Arrived>,
    /// The last fetch of the whole timeline failed, so it is asked again
    /// after `RETRY_MS`.
    failed: bool,
}

impl Timeline {
    pub fn new() -> Self {
        Timeline {
            lines: Vec::new(),
            cursor: None,
            fetched_at: 0.0,
            fetching: false,
            until: None,
            mode: Mode::None,
            arrived: None,
            failed: false,
        }
    }

    /// The lines after turn `after` up to and including `upto`.
    pub fn between(&self, after: u32, upto: u32) -> &[Line] {
        let from = self.lines.partition_point(|line| line.turn <= after);
        let to = self.lines.partition_point(|line| line.turn <= upto);
        &self.lines[from..to.max(from)]
    }

    /// Every line up to and including `turn`.
    pub fn upto(&self, turn: u32) -> &[Line] {
        let to = self.lines.partition_point(|line| line.turn <= turn);
        &self.lines[..to]
    }

    /// Takes in what a fetch brought. Some(finished) when something came:
    /// a stored match's whole timeline replaces what was held, a running
    /// match's lines are added to it.
    pub fn absorb(&mut self) -> Option<bool> {
        let arrived = self.arrived.take()?;
        if arrived.finished {
            self.lines = arrived.lines;
        } else {
            self.lines.extend(arrived.lines);
            self.lines.sort_by_key(|line| line.turn);
        }
        if arrived.until.is_some() {
            self.until = arrived.until;
        }
        Some(arrived.finished)
    }

    /// Whether to ask now, and for the stored match's whole timeline
    /// (true) or a running match's lines so far (false). A page that
    /// rewound during the match and then finds it stored starts over with
    /// the whole one.
    pub fn next_fetch(&mut self, archived: bool, rewound: bool, now: f64) -> Option<bool> {
        if self.fetching {
            return None;
        }
        if archived {
            if self.mode == Mode::Final || (self.failed && now - self.fetched_at < RETRY_MS) {
                return None;
            }
            self.lines.clear();
            self.until = None;
            return Some(true);
        }
        if rewound && (self.mode == Mode::None || now - self.fetched_at > REFRESH_MS) {
            return Some(false);
        }
        None
    }
}

/// Asks for the timeline in the background; `absorb` takes the answer.
pub fn fetch(this: &Rc<RefCell<Timeline>>, finished: bool, now: f64) {
    let since = {
        let mut timeline = this.borrow_mut();
        timeline.fetching = true;
        timeline.fetched_at = now;
        timeline.mode = if finished {
            Mode::Final
        } else {
            Mode::Incremental
        };
        timeline.until.unwrap_or(0)
    };
    let base = crate::match_base();
    let url = if finished {
        format!("{base}/timeline.jsonl")
    } else {
        format!("{base}/timeline.jsonl?since={since}")
    };
    let this = Rc::clone(this);
    wasm_bindgen_futures::spawn_local(async move {
        let fetched = crate::fetch_with_header(&url, "X-Timeline-Until").await;
        let mut timeline = this.borrow_mut();
        timeline.fetching = false;
        let (lines, until) = match fetched {
            Ok((bytes, until)) => (
                parse(&String::from_utf8_lossy(&bytes)),
                until.and_then(|until| until.parse::<u64>().ok()),
            ),
            // A match stored before the timeline existed has none.
            Err(error) if error == "HTTP 404" => (Vec::new(), None),
            Err(error) => {
                web_sys::console::warn_1(&format!("cannot read the timeline: {error}").into());
                // The whole timeline is asked for again; a running match's
                // next ask comes anyway.
                if finished {
                    timeline.mode = Mode::None;
                    timeline.failed = true;
                }
                return;
            }
        };
        timeline.failed = false;
        timeline.arrived = Some(Arrived {
            lines,
            until,
            finished,
        });
    });
}
