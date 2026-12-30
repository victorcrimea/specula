//! The matches the server runs: each hosted match has its own `Hub`, its
//! own `Play`, its own feed socket and the UDP port of its slot, and is
//! addressed by a UUID (`/g/<uuid>`). The broadcast hub of `--observe` and
//! `--slots 0` is one long-lived hub that many matches pass through; its
//! UUID is its live view, and each match it encodes gets a UUID of its own.
//! A match's UUID outlives its hub: once only the history holds it,
//! `/g/<uuid>` replays it from there (`Registry::resolve`).
//!
//! A match opens as a setup (D13): its seats, hub, play and `SetupRoom` exist
//! from `open_setup` on, the visitors join over the room's websocket, and
//! the host's launch (`launch_setup`) starts the engine. A setup holds no
//! hosting slot: the host's Start puts it in the launch queue, and
//! `dispatch` launches the first queued setups as slots free up; a rematch
//! of a game more than one human played may hold that game's slot for a
//! while instead (`holds`). A setup closes on its own (`tick_setups`, D16)
//! or when it is replaced or the server stops; the ids of closed ones are
//! kept (`closed`) so their page says why.
//!
//! `dispatching` is taken before the registry's `inner`, so one launch at a
//! time picks a free slot.
//!
//! Lock order: registry `inner`, then the `SetupRoom`, then `Play`'s inner,
//! then `Seats`, then `Hub` state.
//! Nothing called from inside a `SetupRoom`, `Play`, `Seats` or `Hub` lock
//! calls the registry; `Play::start`'s `on_exit` runs after its lock is
//! released. `launch_setup` resolves the settings under the room's lock and
//! releases it before it takes the registry's.
//!
//! An ended match frees its slot when its engine exits, and leaves once its
//! hub has released the end (M8): from then on `/g/<uuid>` is the history's,
//! or gone with the history off. Only who started it and its setup stay, for
//! a rematch.
//!
//! A stop (D22) waits until every hosted match has ended and its hub has
//! released the end, so observers see it and the history holds all of it.
//!
//! `watch_matches` stops an engine at L1 or L2 (D18, D19), and logs the 15,
//! 5 and 1 minute warnings the pages show from `limits` (D20). A reached
//! limit first has the players scored and the losers resigned (M30), then
//! stops the engine. It also stops a decided game's engine, which stays in
//! its session otherwise, and drops the ended matches.

use std::collections::HashMap;
use std::collections::VecDeque;
use std::collections::hash_map::RandomState;
use std::fs::File;
use std::hash::BuildHasher;
use std::io::ErrorKind;
use std::io::Read;
use std::net::IpAddr;
use std::os::unix::net::UnixListener;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::Weak;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;
use std::thread::JoinHandle;
use std::time::Duration;
use std::time::Instant;
use std::time::SystemTime;

use serde_json::Value;
use serde_json::json;

use crate::catalog::Catalog;
use crate::challenge::Challenges;
use crate::challenge::Finished;
use crate::challenge::Outcome;
use crate::challenge::Tag;
use crate::chat::Chat;
use crate::config::Config;
use crate::history::History;
use crate::history::StoredReplay;
use crate::nickname::Nickname;
use crate::observer;
use crate::play::Play;
use crate::seats::Seats;
use crate::settings::Choice;
use crate::settings::ObserverMode;
use crate::settings::Settings;
use crate::setup::CLOSED_KEEP;
use crate::setup::CloseReason;
use crate::setup::QueueSpot;
use crate::setup::Request;
use crate::setup::SetupLock;
use crate::setup::SetupRoom;
use crate::setup::catalog_json;
use crate::usage::Usage;
use crate::view::Hub;
use crate::view::Message;
use crate::view::MetaSource;
use crate::view::SummaryBody;
use crate::view::TerrainFile;
use crate::view::View;
use crate::view::stored_data;
use crate::view::stored_segment;
use crate::view::stored_summary;
use crate::view::stored_terrain;

/// `sockaddr_un.sun_path`, terminator included.
const SOCKET_PATH_LIMIT: usize = 108;
const ACCEPT_POLL: Duration = Duration::from_millis(100);
const FEED_SOCKET_ERROR: &str = "cannot open the feed socket";
const STOPPING_ERROR: &str = "the server is stopping";
const PAUSED_ERROR: &str = "new games are paused";
const ANONYMOUS_ERROR: &str = "sign in to host a game";
const SETUPS_FULL_ERROR: &str = "too many games are being set up, try again later";
const SETUPS_IP_ERROR: &str = "too many games are being set up from your address";
pub const ANONYMOUS_SEAT_ERROR: &str = "sign in to take a seat";
const RUNNING_ID_ERROR: &str = "you already have a challenge attempt running";
const RUNNING_IP_ERROR: &str = "a challenge attempt from your network is already running";
const HOURLY_ERROR: &str = "too many challenge attempts this hour, try again later";
const ATTEMPT_WINDOW: Duration = Duration::from_secs(3600);
/// How many of the newest stored matches a wait estimate averages.
const ESTIMATE_SAMPLES: usize = 20;
/// How often the queued setups get a fresh estimate; their pages count
/// down in between.
const ESTIMATE_EVERY: Duration = Duration::from_secs(10);

/// What the host's Start did.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Start {
    Launched,
    /// No slot was free: it waits in the launch queue.
    Queued,
    /// It was queued, and Start again took it out.
    LeftQueue,
}

/// A setup waiting for a hosting slot, its host having pressed Start.
struct Queued {
    id: MatchId,
    since: Instant,
    /// The first wait its page was shown, for the estimate's error.
    estimate: Option<Duration>,
    /// Its page was shown a place in the queue: it did not launch at once.
    waited: bool,
    /// The host's usage log id, for the entry of the start.
    logged: Option<String>,
}

/// The slots other than the demo slot: how many are free, and how many of
/// those are still kept for signed-in hosts.
struct Pools {
    free: u16,
    kept: u16,
    used: u16,
    registered_used: u16,
}
const STOP_POLL: Duration = Duration::from_secs(1);
const WATCH_POLL: Duration = Duration::from_secs(1);
/// Owns every demo match; no browser holds this cookie.
const DEMO_OWNER: &str = "specula-demo";
const DEMO_NAME: &str = "Demo";
/// The time left at which everyone is warned (D20), longest first; the
/// pages keep the same list.
const LIMIT_WARNINGS: [Duration; 3] = [
    Duration::from_secs(15 * 60),
    Duration::from_secs(5 * 60),
    Duration::from_secs(60),
];

/// `DEFAULT_TURN_LENGTH` (`TurnManager.h`), which a hosted game runs at.
pub(crate) const TURN_LENGTH: Duration = Duration::from_millis(200);

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub struct MatchId([u8; 16]);

impl MatchId {
    pub fn new_v4() -> Self {
        let mut bytes = [0; 16];
        let random = File::open("/dev/urandom").and_then(|mut file| file.read_exact(&mut bytes));
        if random.is_err() {
            let state = RandomState::new();
            let now = SystemTime::now();
            bytes[..8].copy_from_slice(&state.hash_one((now, 0u8)).to_le_bytes());
            bytes[8..].copy_from_slice(&state.hash_one((now, 1u8)).to_le_bytes());
        }
        bytes[6] = (bytes[6] & 0x0f) | 0x40;
        bytes[8] = (bytes[8] & 0x3f) | 0x80;
        MatchId(bytes)
    }

    pub fn parse(text: &str) -> Option<MatchId> {
        let text = text.as_bytes();
        if text.len() != 36 {
            return None;
        }
        let mut bytes = [0; 16];
        let mut nibbles = 0;
        for (index, &byte) in text.iter().enumerate() {
            if [8, 13, 18, 23].contains(&index) {
                if byte != b'-' {
                    return None;
                }
                continue;
            }
            let digit = match byte {
                b'0'..=b'9' => byte - b'0',
                b'a'..=b'f' => byte - b'a' + 10,
                _ => return None,
            };
            bytes[nibbles / 2] |= digit << (4 * (1 - nibbles % 2));
            nibbles += 1;
        }
        Some(MatchId(bytes))
    }
}

impl std::fmt::Display for MatchId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        for (index, byte) in self.0.iter().enumerate() {
            if [4, 6, 8, 10].contains(&index) {
                f.write_str("-")?;
            }
            write!(f, "{byte:02x}")?;
        }
        Ok(())
    }
}

impl<'r> rocket::request::FromParam<'r> for MatchId {
    type Error = &'r str;

    fn from_param(param: &'r str) -> Result<Self, Self::Error> {
        MatchId::parse(param).ok_or(param)
    }
}

#[derive(Clone, Copy, PartialEq)]
pub enum MatchState {
    /// Open for visitors to join, before the host's launch (D13).
    Setup,
    Running,
    Ended,
}

pub struct Match {
    /// The hosting slot its engine runs in, from the launch on.
    slot: Mutex<Option<u16>>,
    /// A `--demo` match: nobody hosts it, and it is stored as a demo.
    pub demo: bool,
    /// Its host was signed in when the setup opened, or signed in during
    /// it, so it fills a slot kept for signed-in hosts first.
    registered: AtomicBool,
    /// Opened by the server admin: it launches while new games are paused.
    admin: bool,
    /// `<SOCKET>.<uuid>`; its pid file is `<socket>.observer`.
    pub socket: String,
    pub hub: Arc<Hub>,
    pub play: Arc<Play>,
    /// From the setup's opening on (D13); `play` shares it.
    pub seats: Arc<Seats>,
    pub room: Arc<SetupRoom>,
    /// From the setup's opening on (D50), so setup chat carries into the
    /// game; a rematch is a new match with an empty chat.
    pub chat: Arc<Chat>,
    state: Mutex<MatchState>,
    /// The engine's runner thread, handed to a rematch in the same slot,
    /// which joins it first: the UDP port is the slot's.
    runner: Mutex<Option<JoinHandle<()>>>,
    /// The runner of the slot's previous engine, which the launch joins
    /// first for the same reason.
    previous: Mutex<Option<JoinHandle<()>>>,
    /// Taken as the engine's start for L1: the runner may first wait a
    /// moment for the slot's previous engine, which only makes it stricter.
    launched: Mutex<Option<Instant>>,
    /// The lobby's thumbnail as last drawn (M41), so a lobby full of
    /// visitors draws it once per `[thumbnails] ttl_secs`.
    thumb: Mutex<Option<(Instant, Arc<Vec<u8>>)>>,
    /// How many of `LIMIT_WARNINGS` were logged.
    warned: Mutex<usize>,
    /// When the watcher first saw the game decided.
    decided: Mutex<Option<Instant>>,
    /// Since when the host of an all-AI game has had no page open.
    host_gone: Mutex<Option<Instant>>,
    /// The setup a rematch opened for this match (M35), once its host
    /// started one.
    rematch: Mutex<Option<MatchId>>,
    /// The host's observer mode and the delay it was launched with; `None`
    /// before the launch.
    observers: Mutex<Option<(ObserverMode, Duration)>>,
    /// An attempt at this challenge.
    pub challenge: Option<Tag>,
    /// The address an anonymous host's attempts count against (`Host::ip`).
    host_ip: Option<IpAddr>,
}

impl Match {
    pub fn registered(&self) -> bool {
        self.registered.load(Ordering::SeqCst)
    }

    pub fn slot(&self) -> Option<u16> {
        *self.slot.lock().unwrap()
    }

    pub fn state(&self) -> MatchState {
        *self.state.lock().unwrap()
    }

    /// The mode and delay the game started with.
    pub fn observers(&self) -> Option<(ObserverMode, Duration)> {
        *self.observers.lock().unwrap()
    }

    /// Nobody may observe a game its host hid, until it ends (D56); the
    /// replay then opens.
    pub fn hidden(&self) -> bool {
        self.state() == MatchState::Running
            && matches!(self.observers(), Some((ObserverMode::Hidden, _)))
    }

    /// The thumbnail as WebP, at most `[thumbnails] ttl_secs` old; None while the
    /// match is not running or has shown nothing yet. Blocks while it
    /// draws, so call it off the async threads.
    pub fn thumb_webp(&self) -> Option<Arc<Vec<u8>>> {
        // A hidden match shows the lobby the map's stock preview (D61).
        if self.state() != MatchState::Running || self.hidden() {
            return None;
        }
        let mut cached = self.thumb.lock().unwrap();
        if let Some((drawn, bytes)) = &*cached
            && drawn.elapsed() < crate::config::secs(crate::config::tuning().thumbnails.ttl_secs)
        {
            crate::metrics::cache("thumb", true);
            return Some(Arc::clone(bytes));
        }
        crate::metrics::cache("thumb", false);
        let (thumb, terrain) = self.hub.thumb()?;
        let bytes = Arc::new(crate::thumb::render(&thumb, &terrain)?);
        *cached = Some((Instant::now(), Arc::clone(&bytes)));
        Some(bytes)
    }

    /// L2 counts this. Without save and restore it is the game clock; a
    /// restored match will add what it played before the save (D19).
    fn game_time(&self) -> Duration {
        TURN_LENGTH * self.hub.turn()
    }

    fn wall_time(&self) -> Option<Duration> {
        self.launched.lock().unwrap().map(|at| at.elapsed())
    }

    /// The wall time and the game time left before a limit stops it.
    fn limit_left(&self, config: &Config) -> (Duration, Duration) {
        let game_limit = self.game_limit(config);
        (
            config.wall_limit.saturating_sub(
                self.launched
                    .lock()
                    .unwrap()
                    .unwrap_or_else(Instant::now)
                    .elapsed(),
            ),
            game_limit.saturating_sub(self.game_time()),
        )
    }

    fn game_limit(&self, config: &Config) -> Duration {
        if let Some(tag) = &self.challenge {
            config.game_limit.min(tag.cap)
        } else if self.demo {
            config.game_limit.min(crate::config::secs(
                crate::config::tuning().demo.game_limit_minutes * 60,
            ))
        } else {
            config.game_limit
        }
    }
}

/// What a `/g/<uuid>` request reads.
pub struct Source {
    /// The hub still holding the match; None once only the history has it.
    pub hub: Option<Arc<Hub>>,
    /// The stream id of the match the UUID names; None for the broadcast's
    /// own UUID, which follows whatever match its hub shows. 0 for a hosted
    /// match before its first turn.
    match_id: Option<u64>,
    history: Option<Arc<Mutex<History>>>,
    /// `Observer`, or `Live` for the server admin.
    view: View,
}

impl Source {
    /// The same source without the delay, for the server admin (D55).
    pub fn live(self) -> Source {
        Source {
            view: View::Live,
            ..self
        }
    }

    pub fn view(&self) -> View {
        self.view
    }

    pub fn info(&self) -> Option<(u64, usize, bool)> {
        match (self.match_id, &self.hub) {
            (None, hub) => hub.as_ref()?.shown_info(self.view),
            (Some(id), Some(hub)) => hub
                .match_info(id, self.view)
                .map(|(segments, live)| (id, segments, live)),
            (Some(id), None) => {
                let count = self.history.as_ref()?.lock().unwrap().segment_count(id)?;
                Some((id, count, false))
            }
        }
    }

    /// A match's URL never serves another match.
    fn names(&self, mid: u64) -> bool {
        self.match_id.is_none_or(|id| id == mid)
    }

    pub fn segment(&self, mid: u64, index: usize, detail: bool) -> Option<(Message, bool)> {
        if !self.names(mid) {
            return None;
        }
        match &self.hub {
            Some(hub) if detail => hub.detail_segment(mid, index, self.view),
            Some(hub) => hub.segment(mid, index, self.view),
            None => stored_segment(self.history.as_deref()?, mid, detail, index),
        }
    }

    /// What the match started with, and whether it is still live (so its
    /// seeds are not to be shown).
    pub fn attributes(&self, mid: u64) -> Option<(Value, bool)> {
        if !self.names(mid) {
            return None;
        }
        let history = self.history.as_deref()?.lock().unwrap();
        Some((history.attributes(mid)?, history.is_live(mid)))
    }

    pub fn summary(&self, mid: u64, turn: Option<u32>) -> Option<SummaryBody> {
        if !self.names(mid) {
            return None;
        }
        match &self.hub {
            Some(hub) => hub.summary(mid, turn, self.view),
            None => stored_summary(self.history.as_deref()?, mid, turn),
        }
    }

    /// The summary of the match the UUID names, for a route that does not
    /// carry its stream id. None for the broadcast's own UUID.
    pub fn own_summary(&self, turn: Option<u32>) -> Option<SummaryBody> {
        self.summary(self.match_id?, turn)
    }

    /// The terrain an explored-mode match has shown so far, which changes
    /// as it is explored.
    pub fn explored_terrain(&self, id: u64) -> Option<Arc<[u8]>> {
        self.hub.as_ref()?.explored_terrain(id)
    }

    /// Content-addressed, so any match's URL may serve it.
    pub fn terrain(&self, id: u64) -> Option<TerrainFile> {
        match &self.hub {
            Some(hub) => hub.terrain(id),
            None => stored_terrain(self.history.as_deref()?, id),
        }
    }

    pub fn data(&self, hash: u64) -> Option<Arc<[u8]>> {
        match &self.hub {
            Some(hub) => hub.data(hash, self.view),
            None => stored_data(self.history.as_deref()?, hash),
        }
    }

    /// The stored vanilla replay, and when the match started in Unix ms;
    /// None for one without, or with the history off.
    pub fn replay(&self) -> Option<(StoredReplay, u64)> {
        let match_id = self.match_id?;
        let replay = self.history.as_ref()?.lock().unwrap().replay(match_id)?;
        // Match ids are nanoseconds since the epoch.
        Some((replay, match_id / 1_000_000))
    }

    /// The stored timeline (M43) as plain lines and as its brotli copy,
    /// whichever exist: plain while it is appended to, brotli once the
    /// match is packed.
    pub fn timeline_paths(&self) -> Option<(Option<PathBuf>, Option<PathBuf>)> {
        let id = self.timeline_match()?;
        self.history.as_ref()?.lock().unwrap().timeline_paths(id)
    }

    /// The timeline lines due in `since..cutoff` from the hub's memory;
    /// None once the hub no longer holds the match, so the file answers.
    pub fn timeline_due(&self, since: u64, cutoff: u64) -> Option<Vec<u8>> {
        let id = self.timeline_match()?;
        self.hub.as_ref()?.timeline_due(id, since, cutoff)
    }

    /// The match whose timeline the UUID names: its own, or for the
    /// broadcast's UUID the one being shown.
    fn timeline_match(&self) -> Option<u64> {
        let id = match self.match_id {
            Some(id) => id,
            None => self.hub.as_ref()?.shown_info(View::Observer)?.0,
        };
        (id != 0).then_some(id)
    }

    /// Whether the UUID names one match for good; the broadcast's own
    /// follows whatever its hub shows, so what it serves is never cached.
    pub fn names_fixed_match(&self) -> bool {
        self.match_id.is_some()
    }

    /// Whether observers have already reached the match's end.
    pub fn replay_only(&self) -> bool {
        match (self.match_id, &self.hub) {
            (None, _) => false,
            (Some(id), Some(hub)) => !hub.observers_running(id),
            (Some(_), None) => true,
        }
    }

    pub fn uuid_of(&self, mid: u64, requested: MatchId) -> Option<MatchId> {
        match self.match_id {
            Some(id) => (mid == id).then_some(requested),
            None => self
                .hub
                .as_ref()
                .and_then(|hub| hub.uuid_of(mid))
                .or_else(|| self.history.as_ref()?.lock().unwrap().uuid_of(mid)),
        }
    }
}

/// Why a setup is opened, which the metric counts and `open_unmetered`
/// seats by.
#[derive(Clone, Copy, PartialEq, Eq)]
enum SetupKind {
    Human,
    Rematch,
    /// A match's settings opened by a visitor, who hosts it unseated.
    Copy,
    Demo,
    /// An attempt at a challenge, its setup locked.
    Challenge,
}

impl SetupKind {
    fn name(self) -> &'static str {
        match self {
            SetupKind::Human => "human",
            SetupKind::Rematch => "rematch",
            SetupKind::Copy => "copy",
            SetupKind::Demo => "demo",
            SetupKind::Challenge => "challenge",
        }
    }
}

/// Who opens a setup.
#[derive(Clone, Copy)]
pub struct Host {
    /// Signed in with an account.
    pub registered: bool,
    /// The server admin, whose games neither admin switch holds back.
    pub admin: bool,
    /// An anonymous host's address for the challenge attempt limits, as
    /// `challenge::attempt_ip` gives it; `None` elsewhere.
    pub ip: Option<IpAddr>,
}

/// Whom the hourly challenge attempt limit counts.
#[derive(Clone, PartialEq, Eq, Hash)]
enum AttemptKey {
    Id(String),
    Ip(IpAddr),
}

pub struct Registry {
    config: Arc<Config>,
    /// The SOCKET argument; match sockets are `<base>.<uuid>`.
    socket_base: String,
    delay: Duration,
    history: Option<Arc<Mutex<History>>>,
    /// `--observe` or `--slots 0`: the one long-lived hub.
    broadcast: Option<(MatchId, Arc<Hub>)>,
    /// Hosting only.
    catalog: Option<Catalog>,
    /// What every setup socket is sent first.
    catalog_json: Option<String>,
    usage: Arc<Usage>,
    /// Held while a launch picks and takes a slot, before `inner`.
    dispatching: Mutex<()>,
    inner: Mutex<Inner>,
    observer_slots: Arc<ObserverSlots>,
    /// The admin's "no new games" (D55): reversible, unlike `stopping`;
    /// running matches play on and queued setups wait.
    new_games_off: AtomicBool,
    /// The admin's "no anonymous play": only signed-in visitors host or
    /// take a seat.
    anonymous_off: AtomicBool,
    /// Set once at startup, after the catalog the challenges open with.
    challenges: std::sync::OnceLock<Arc<Challenges>>,
}

/// How many observer sockets are open server-wide against `--max-observers`
/// (D58), per address against `observers_per_ip`, and how many detail
/// sockets each visitor holds against their own observer sockets.
pub struct ObserverSlots {
    /// A leaf lock: nothing else is taken under it.
    held: Mutex<Held>,
    max: u32,
    per_ip: u32,
}

#[derive(Default)]
struct Held {
    open: u32,
    by_ip: HashMap<IpAddr, u32>,
    by_visitor: HashMap<VisitorKey, Pair>,
}

type VisitorKey = (MatchId, String);

/// One visitor's sockets on one match.
struct Pair {
    observers: u32,
    details: u32,
    /// The observer count, so a detail socket notices its `/ws` went away.
    watch: rocket::tokio::sync::watch::Sender<u32>,
}

impl Held {
    fn forget_if_idle(&mut self, key: &VisitorKey) {
        if self
            .by_visitor
            .get(key)
            .is_some_and(|pair| pair.observers == 0 && pair.details == 0)
        {
            self.by_visitor.remove(key);
        }
    }
}

/// Frees its slot when the socket closes.
pub struct SlotGuard {
    slots: Arc<ObserverSlots>,
    ip: Option<IpAddr>,
    key: Option<VisitorKey>,
}

impl Drop for SlotGuard {
    fn drop(&mut self) {
        let mut held = self.slots.held.lock().unwrap();
        held.open = held.open.saturating_sub(1);
        if let Some(ip) = self.ip
            && let Some(count) = held.by_ip.get_mut(&ip)
        {
            *count -= 1;
            if *count == 0 {
                held.by_ip.remove(&ip);
            }
        }
        if let Some(key) = &self.key {
            if let Some(pair) = held.by_visitor.get_mut(key) {
                pair.observers -= 1;
                pair.watch.send_replace(pair.observers);
            }
            held.forget_if_idle(key);
        }
    }
}

/// Lets one detail socket per observer socket of the same visitor.
pub struct DetailGuard {
    slots: Arc<ObserverSlots>,
    key: VisitorKey,
    changes: rocket::tokio::sync::watch::Receiver<u32>,
    released: bool,
}

impl DetailGuard {
    /// Resolves once the visitor holds more detail sockets than observer
    /// sockets, for exactly the excess ones; never otherwise.
    pub async fn excess(&mut self) {
        while !self.released {
            if self.changes.changed().await.is_err() {
                break;
            }
            let mut held = self.slots.held.lock().unwrap();
            let over = held
                .by_visitor
                .get_mut(&self.key)
                .is_some_and(|pair| pair.details > pair.observers);
            if over {
                if let Some(pair) = held.by_visitor.get_mut(&self.key) {
                    pair.details -= 1;
                }
                held.forget_if_idle(&self.key);
                self.released = true;
                return;
            }
        }
        std::future::pending::<()>().await;
    }
}

impl Drop for DetailGuard {
    fn drop(&mut self) {
        if self.released {
            return;
        }
        let mut held = self.slots.held.lock().unwrap();
        if let Some(pair) = held.by_visitor.get_mut(&self.key) {
            pair.details -= 1;
        }
        held.forget_if_idle(&self.key);
    }
}

impl ObserverSlots {
    /// One locked update, so two sockets arriving at once cannot both take
    /// the last slot. `Err` is the refusal's reason.
    pub fn try_acquire(
        self: &Arc<Self>,
        id: MatchId,
        visitor: Option<&str>,
        ip: Option<IpAddr>,
    ) -> Result<SlotGuard, &'static str> {
        let ip = ip.map(crate::admin::subscriber);
        let mut held = self.held.lock().unwrap();
        if held.open >= self.max {
            return Err("full");
        }
        if self.per_ip > 0
            && let Some(ip) = ip
            && held.by_ip.get(&ip).copied().unwrap_or(0) >= self.per_ip
        {
            return Err("per ip");
        }
        held.open += 1;
        if let Some(ip) = ip {
            *held.by_ip.entry(ip).or_insert(0) += 1;
        }
        let key = visitor.map(|visitor| (id, visitor.to_string()));
        if let Some(key) = &key {
            let pair = held.by_visitor.entry(key.clone()).or_insert_with(|| Pair {
                observers: 0,
                details: 0,
                watch: rocket::tokio::sync::watch::channel(0).0,
            });
            pair.observers += 1;
            pair.watch.send_replace(pair.observers);
        }
        Ok(SlotGuard {
            slots: Arc::clone(self),
            ip,
            key,
        })
    }

    /// A detail permit, only while the visitor holds an observer socket
    /// per detail socket.
    pub fn try_detail(self: &Arc<Self>, id: MatchId, visitor: Option<&str>) -> Option<DetailGuard> {
        let key = (id, visitor?.to_string());
        let mut held = self.held.lock().unwrap();
        let pair = held.by_visitor.get_mut(&key)?;
        if pair.details >= pair.observers {
            return None;
        }
        pair.details += 1;
        let changes = pair.watch.subscribe();
        Some(DetailGuard {
            slots: Arc::clone(self),
            key,
            changes,
            released: false,
        })
    }
}

/// The seated players a rematch holds slots for (M35).
pub type Followers = Vec<(String, Nickname, u8)>;

/// What an ended match leaves once it is dropped.
struct Ended {
    owner: String,
    settings: Settings,
    nickname: Nickname,
    /// The owner's player number, which a rematch keeps if it is still a
    /// slot.
    seat: Option<u8>,
    /// The seated members at the drop, whose slots the rematch reserves.
    players: Followers,
    /// The setup a rematch opened for this match (M35).
    rematch: Option<MatchId>,
    challenge: Option<Tag>,
}

struct Inner {
    /// The slot `--demo` reserves: the last, so humans fill the others
    /// first. Humans never get it, the demo driver always does.
    demo_slot: Option<u16>,
    matches: HashMap<MatchId, Arc<Match>>,
    ended: HashMap<MatchId, Ended>,
    /// Launch order, oldest first.
    order: Vec<MatchId>,
    /// `config.slots` entries; the match whose engine holds the slot's port.
    slots: Vec<Option<MatchId>>,
    generation: u64,
    /// Here rather than in `Registry`, so `launch_setup` and `stop` agree on
    /// it.
    stopping: bool,
    /// The newest closed setups, oldest first.
    closed: VecDeque<(MatchId, CloseReason)>,
    /// The last engine of a slot, which the next game of the slot joins
    /// first: the UDP port is the slot's.
    pending: HashMap<u16, JoinHandle<()>>,
    /// The setups waiting for a slot, first to launch first.
    queue: VecDeque<Queued>,
    /// Slots kept for a rematch past the queue (`rematch_hold_secs`), by the
    /// match that may launch in them, and until when: an ended game more
    /// than one human played, until its host opens the rematch, and then
    /// that rematch's setup.
    holds: HashMap<MatchId, (u16, Instant)>,
    /// When the queued setups last got an estimate.
    estimated: Option<Instant>,
    /// A slot was free at the last dispatch.
    slot_idle: bool,
    /// When each player id and anonymous address launched its challenge
    /// games in the last `ATTEMPT_WINDOW`.
    attempts: HashMap<AttemptKey, VecDeque<Instant>>,
}

impl Inner {
    /// The match that holds `slot`: its engine's, or a rematch's hold.
    fn holder(&self, slot: u16) -> Option<MatchId> {
        self.slots[usize::from(slot)].or_else(|| {
            self.holds
                .iter()
                .find(|(_, (held, _))| *held == slot)
                .map(|(id, _)| *id)
        })
    }

    /// A slot other than the demo slot that nothing holds.
    fn free_slot(&self) -> Option<u16> {
        (0..self.slots.len() as u16)
            .find(|slot| self.demo_slot != Some(*slot) && self.holder(*slot).is_none())
    }

    fn queued(&self, id: MatchId) -> Option<usize> {
        self.queue.iter().position(|queued| queued.id == id)
    }

    /// Why `owner` (and `ip`, if anonymous) may not start another attempt
    /// at challenge `slug` now (CHALLENGE.md 11); `except` is the setup
    /// being started. Only started attempts count: a setup takes no slot.
    fn attempt_refusal(
        &mut self,
        owner: &str,
        ip: Option<IpAddr>,
        except: Option<MatchId>,
        slug: &str,
        per_hour: u32,
    ) -> Result<(), &'static str> {
        let refuse = |reason, text| {
            crate::metrics::challenge_attempt_refused(slug, reason);
            Err(text)
        };
        // A decided game's engine runs on for a grace, but the player is
        // done with it and may go again.
        let started = |id: &MatchId, found: &Match| {
            found.challenge.is_some()
                && Some(*id) != except
                && found.state() != MatchState::Ended
                && (self.queued(*id).is_some()
                    || (found.play.game_running() && !found.play.decided()))
        };
        let mut running = self.matches.iter().filter(|(id, found)| started(id, found));
        let mut by_ip = false;
        if running.any(|(_, found)| {
            if found.seats.is_host(owner) {
                return true;
            }
            by_ip |= ip.is_some() && found.host_ip == ip && !found.registered();
            false
        }) {
            return refuse("running_id", RUNNING_ID_ERROR);
        }
        if by_ip {
            return refuse("running_ip", RUNNING_IP_ERROR);
        }
        if per_hour == 0 {
            return Ok(());
        }
        let now = Instant::now();
        self.attempts.retain(|_, times| {
            while times
                .front()
                .is_some_and(|at| now.duration_since(*at) >= ATTEMPT_WINDOW)
            {
                times.pop_front();
            }
            !times.is_empty()
        });
        let full = |key: &AttemptKey| {
            self.attempts
                .get(key)
                .is_some_and(|times| times.len() >= per_hour as usize)
        };
        if full(&AttemptKey::Id(owner.to_string())) {
            return refuse("hourly_id", HOURLY_ERROR);
        }
        if ip.is_some_and(|ip| full(&AttemptKey::Ip(ip))) {
            return refuse("hourly_ip", HOURLY_ERROR);
        }
        Ok(())
    }

    /// Counts a challenge game `found` launched by `owner`.
    fn note_attempt(&mut self, owner: &str, found: &Match) {
        let now = Instant::now();
        let ip = found.host_ip.filter(|_| !found.registered());
        let keys = std::iter::once(AttemptKey::Id(owner.to_string())).chain(ip.map(AttemptKey::Ip));
        for key in keys {
            self.attempts.entry(key).or_default().push_back(now);
        }
    }
}

/// One handle that joins both.
fn chain(first: Option<JoinHandle<()>>, second: Option<JoinHandle<()>>) -> Option<JoinHandle<()>> {
    match (first, second) {
        (Some(first), Some(second)) => Some(std::thread::spawn(move || {
            let _ = first.join();
            let _ = second.join();
        })),
        (first, second) => first.or(second),
    }
}

/// The publisher thread runs until `Hub::retire`, which only a dropped
/// match's hub gets.
pub fn spawn_hub(
    delay: Duration,
    history: Option<Arc<Mutex<History>>>,
    uuid: Option<MatchId>,
) -> Arc<Hub> {
    let hub = Arc::new(Hub::new(delay, history, uuid));
    hub.start_publisher();
    hub
}

impl Registry {
    pub fn new(
        config: Arc<Config>,
        socket_base: String,
        delay: Duration,
        history: Option<Arc<Mutex<History>>>,
        broadcast: Option<Arc<Hub>>,
        catalog: Option<Catalog>,
        usage: Arc<Usage>,
    ) -> Self {
        let slots = vec![None; usize::from(config.slots)];
        let demo_slot = config.demo.then(|| config.slots - 1);
        let catalog_json = catalog.as_ref().map(catalog_json);
        let observer_slots = Arc::new(ObserverSlots {
            held: Mutex::new(Held::default()),
            max: config.max_observers,
            per_ip: config.observers_per_ip,
        });
        Registry {
            observer_slots,
            config,
            socket_base,
            delay,
            history,
            broadcast: broadcast.map(|hub| (MatchId::new_v4(), hub)),
            catalog,
            catalog_json,
            usage,
            dispatching: Mutex::new(()),
            new_games_off: AtomicBool::new(false),
            anonymous_off: AtomicBool::new(false),
            challenges: std::sync::OnceLock::new(),
            inner: Mutex::new(Inner {
                demo_slot,
                matches: HashMap::new(),
                ended: HashMap::new(),
                order: Vec::new(),
                slots,
                generation: 0,
                stopping: false,
                closed: VecDeque::new(),
                pending: HashMap::new(),
                queue: VecDeque::new(),
                holds: HashMap::new(),
                estimated: None,
                slot_idle: false,
                attempts: HashMap::new(),
            }),
        }
    }

    /// `resolve` for what observers may watch: a hosted match its host hid
    /// is nothing to them until it ends.
    pub fn observable(&self, id: MatchId) -> Option<Source> {
        if self.hosted(id).is_some_and(|found| found.hidden()) {
            return None;
        }
        self.resolve(id)
    }

    /// `observable`, or for the server admin (D55) any match, hidden or
    /// not, without the delay.
    pub fn watchable(&self, id: MatchId, admin: bool) -> Option<Source> {
        if admin {
            return self.resolve(id).map(Source::live);
        }
        self.observable(id)
    }

    /// Whether `/g/<id>` is a hosted match its host hid, for the sockets
    /// that close with a reason rather than 404.
    pub fn hidden(&self, id: MatchId) -> bool {
        self.hosted(id).is_some_and(|found| found.hidden())
    }

    /// A slot of the server-wide observer limit, unless `cookie` is exempt:
    /// a seat holder or the host watching their own match must not be
    /// locked out by a full server. `Err` is the refusal's reason.
    pub fn observer_slot(
        &self,
        id: MatchId,
        cookie: Option<&str>,
        ip: Option<IpAddr>,
    ) -> Result<Option<SlotGuard>, &'static str> {
        if self.seat_or_host(id, cookie) {
            return Ok(None);
        }
        self.observer_slots.try_acquire(id, cookie, ip).map(Some)
    }

    /// The detail socket's permit, with the same exemption. `Err` is a
    /// refusal.
    pub fn detail_slot(
        &self,
        id: MatchId,
        cookie: Option<&str>,
    ) -> Result<Option<DetailGuard>, ()> {
        if self.seat_or_host(id, cookie) {
            return Ok(None);
        }
        self.observer_slots
            .try_detail(id, cookie)
            .map(Some)
            .ok_or(())
    }

    fn seat_or_host(&self, id: MatchId, cookie: Option<&str>) -> bool {
        matches!((self.hosted(id), cookie), (Some(found), Some(cookie))
            if found.seats.player_of(cookie).is_some() || found.seats.is_host(cookie))
    }

    pub fn broadcast(&self) -> Option<MatchId> {
        self.broadcast.as_ref().map(|(id, _)| *id)
    }

    /// What `/g/<id>` reads: a hub still holding the match, or else the
    /// history.
    pub fn resolve(&self, id: MatchId) -> Option<Source> {
        let source = |hub: Option<Arc<Hub>>, match_id: Option<u64>| Source {
            hub,
            match_id,
            history: self.history.clone(),
            view: View::Observer,
        };
        if let Some((broadcast, hub)) = &self.broadcast
            && *broadcast == id
        {
            return Some(source(Some(Arc::clone(hub)), None));
        }
        if let Some(found) = self.hosted(id) {
            let match_id = found.hub.match_of(id).unwrap_or(0);
            return Some(source(Some(Arc::clone(&found.hub)), Some(match_id)));
        }
        if let Some((_, hub)) = &self.broadcast
            && let Some(match_id) = hub.match_of(id)
        {
            return Some(source(Some(Arc::clone(hub)), Some(match_id)));
        }
        // After `hosted` released `inner`: no registry lock is taken under
        // the history's.
        let match_id = self.history.as_ref()?.lock().unwrap().match_of(id)?;
        Some(source(None, Some(match_id)))
    }

    /// Hosted matches only, for the seats' routes.
    pub fn hosted(&self, id: MatchId) -> Option<Arc<Match>> {
        self.inner.lock().unwrap().matches.get(&id).cloned()
    }

    /// The newest setup or running match `visitor` hosts.
    pub fn own_hosted(&self, visitor: &str) -> Option<MatchId> {
        let inner = self.inner.lock().unwrap();
        inner.order.iter().rev().copied().find(|id| {
            inner.matches.get(id).is_some_and(|found| {
                found.state() != MatchState::Ended && found.seats.is_host(visitor)
            })
        })
    }

    /// The newest setup or running match `owner` hosts, which a new setup
    /// of theirs replaces (D14).
    fn own_current_in(inner: &Inner, owner: &str) -> Option<(MatchId, Arc<Match>)> {
        inner.order.iter().rev().find_map(|id| {
            let found = inner.matches.get(id)?;
            (found.state() != MatchState::Ended && found.seats.is_host(owner))
                .then(|| (*id, Arc::clone(found)))
        })
    }

    pub fn latest_running(&self) -> Option<MatchId> {
        let inner = self.inner.lock().unwrap();
        inner.order.iter().rev().copied().find(|id| {
            inner
                .matches
                .get(id)
                .is_some_and(|found| found.state() == MatchState::Running)
        })
    }

    /// `/lobby.json` (M40, D59): the setups, the running matches and the
    /// newest `replays` stored ones.
    /// `unfinished`: also the stored matches with no result.
    pub fn lobby_json(&self, replays: usize, unfinished: bool, demo: bool) -> String {
        let hosted: Vec<(MatchId, Arc<Match>)> = {
            let inner = self.inner.lock().unwrap();
            inner
                .order
                .iter()
                .rev()
                .filter_map(|id| Some((*id, Arc::clone(inner.matches.get(id)?))))
                .collect()
        };
        let color = |color: u32| format!("#{color:06x}");
        let host_of = |found: &Match| {
            found
                .seats
                .host()
                .and_then(|host| found.seats.nickname_of(&host))
                .map(|nickname| nickname.as_str().to_string())
                .unwrap_or_default()
        };
        let mut setups = Vec::new();
        let mut running = Vec::new();
        // Off the registry lock, as `watch_matches`: each read takes the
        // match's own locks.
        for (id, found) in &hosted {
            match found.state() {
                MatchState::Setup => {
                    let Some((map, max, observers)) = found.room.lobby_info() else {
                        continue;
                    };
                    setups.push(json!({
                        "id": id.to_string(),
                        "host": host_of(found),
                        "map": map.name,
                        "preview": map.preview,
                        "seated": found.seats.seated_names().len(),
                        "max": max,
                        "observers_mode": observers.mode.name(),
                        "observers_delay": observers.effective_delay().as_secs(),
                    }));
                }
                // An ended match stays under running until its delayed view
                // has caught up and it leaves memory, as the history lists
                // it only then.
                MatchState::Running | MatchState::Ended => {
                    // A demo's page cannot open before the engine has loaded
                    // the map and played a turn, and nobody is there to wait
                    // for it, so the card appears only then.
                    if found.demo && found.hub.turn() == 0 {
                        continue;
                    }
                    let map = found.play.lobby_info();
                    let mut players: Vec<Value> = found
                        .hub
                        .lobby_players()
                        .into_iter()
                        .map(|player| {
                            json!({
                                "name": player.name,
                                "civ": player.civ,
                                "color": color(player.color),
                                "ai": player.ai,
                            })
                        })
                        .collect();
                    // Before the first turn the feed has no players yet.
                    if players.is_empty() {
                        players = found
                            .seats
                            .seated_names()
                            .into_iter()
                            .map(|(_, name)| json!({ "name": name.as_str(), "civ": "", "color": null, "ai": false }))
                            .collect();
                    }
                    running.push(json!({
                        "id": id.to_string(),
                        "host": host_of(found),
                        "map": map.as_ref().and_then(|map| map.name.clone()),
                        "preview": map.and_then(|map| map.preview),
                        "players": players,
                        "elapsed": found.game_time().as_secs(),
                        "observers": found.hub.observer_count(),
                        "observers_mode": found.observers().map(|(mode, _)| mode.name()),
                        "observers_delay": found.observers().map(|(_, delay)| delay.as_secs()),
                        "demo": found.demo,
                    }));
                }
            }
        }
        let (stored, more) = match &self.history {
            Some(history) => history.lock().unwrap().list(replays, unfinished, demo),
            None => (Vec::new(), false),
        };
        // The history lists a match a little before it leaves memory, when
        // its card is still under running.
        let stored: Vec<Value> = stored
            .into_iter()
            .filter(|info| !hosted.iter().any(|(id, _)| *id == info.uuid))
            .map(|info| {
                let meta = info.meta.as_ref();
                json!({
                    "id": info.uuid.to_string(),
                    "map": meta.and_then(|meta| meta.map_name.clone()),
                    "host": meta.map(|meta| meta.host.clone()),
                    "players": meta.map_or_else(Vec::new, |meta| {
                        meta.players
                            .iter()
                            .map(|player| {
                                json!({
                                    "name": player.name,
                                    "civ": player.civ,
                                    "color": color(player.color),
                                    "ai": player.ai,
                                })
                            })
                            .collect()
                    }),
                    "preview": meta.and_then(|meta| meta.preview.clone()),
                    "resolved": info.resolved(),
                    "winners": meta.map_or_else(Vec::new, |meta| meta.winners.clone()),
                    "duration": info.duration_secs,
                    "started": info.started_ms,
                    "replay": info.replay,
                    "demo": meta.is_some_and(|meta| meta.demo),
                    "admin_ended": meta.is_some_and(|meta| meta.admin_ended),
                    "challenge": meta.and_then(|meta| meta.challenge.clone()),
                })
            })
            .collect();
        json!({
            "setups": setups,
            "running": running,
            "replays": stored,
            "more": more,
        })
        .to_string()
    }

    /// How many setups wait in the launch queue, for the lobby.
    pub fn queue_length(&self) -> usize {
        self.inner.lock().unwrap().queue.len()
    }

    /// Counted rather than tied to slot numbers, so a signed-in host takes
    /// whichever slot is free and fills the kept ones first.
    fn pools_in(&self, inner: &Inner) -> Pools {
        let (mut free, mut used, mut registered_used) = (0, 0, 0);
        for slot in 0..inner.slots.len() as u16 {
            if inner.demo_slot == Some(slot) {
                continue;
            }
            match inner.holder(slot) {
                None => free += 1,
                Some(id)
                    if inner
                        .matches
                        .get(&id)
                        .is_some_and(|found| found.registered()) =>
                {
                    registered_used += 1;
                }
                Some(_) => used += 1,
            }
        }
        Pools {
            free,
            kept: self
                .config
                .registered_slots
                .saturating_sub(registered_used)
                .min(free),
            used,
            registered_used,
        }
    }

    /// Opens a setup for `owner`, its host, seated as a player (vanilla's
    /// `onClientJoin` gives the host the first free slot). `from` is a
    /// finished game's settings, the host's seat in it and the other seated
    /// players, for a rematch; their slots are reserved for them (M35).
    /// `batch` is the host's stored settings (D34), used only when `from` is
    /// `None`. A new setup replaces the game the visitor hosts (D14), whose
    /// hosting slot goes to the launch queue, unless `held_from` names it:
    /// a rematch then takes over its slot's hold.
    pub fn open_setup(
        self: &Arc<Self>,
        owner: &str,
        nickname: Nickname,
        from: Option<(Settings, Option<u8>, Followers)>,
        batch: Option<&Value>,
        host: Host,
        held_from: Option<MatchId>,
    ) -> Result<MatchId, &'static str> {
        let kind = if from.is_some() {
            SetupKind::Rematch
        } else {
            SetupKind::Human
        };
        let opened = self.open_in(owner, nickname, from, batch, host, kind, held_from, None);
        // A replaced setup may have left the queue or a hold.
        self.dispatch();
        opened
    }

    /// `open_setup`, or with `demo` the demo slot's setup: owned by
    /// `DEMO_OWNER`, which is host without a seat, with random settings.
    #[allow(clippy::too_many_arguments)]
    fn open_in(
        self: &Arc<Self>,
        owner: &str,
        nickname: Nickname,
        from: Option<(Settings, Option<u8>, Followers)>,
        batch: Option<&Value>,
        host: Host,
        kind: SetupKind,
        held_from: Option<MatchId>,
        challenge: Option<(Tag, SetupLock)>,
    ) -> Result<MatchId, &'static str> {
        let opened = self.open_unmetered(
            owner, nickname, from, batch, host, kind, held_from, challenge,
        );
        match opened {
            Ok(_) => crate::metrics::setup_opened(kind.name()),
            Err(reason) => crate::metrics::setup_refused(reason),
        }
        opened
    }

    #[allow(clippy::too_many_arguments)]
    fn open_unmetered(
        self: &Arc<Self>,
        owner: &str,
        nickname: Nickname,
        from: Option<(Settings, Option<u8>, Followers)>,
        batch: Option<&Value>,
        host: Host,
        kind: SetupKind,
        held_from: Option<MatchId>,
        challenge: Option<(Tag, SetupLock)>,
    ) -> Result<MatchId, &'static str> {
        let demo = kind == SetupKind::Demo;
        let (tag, lock) = challenge.unzip();
        let catalog = self.catalog.as_ref().ok_or("not hosting")?;
        let default_delay = u32::try_from(self.delay.as_secs()).unwrap_or(u32::MAX);
        let id = MatchId::new_v4();
        let socket = format!("{}.{id}", self.socket_base);
        if socket.len() >= SOCKET_PATH_LIMIT {
            eprintln!(
                "feed socket path too long ({} bytes): {socket}",
                socket.len()
            );
            return Err(FEED_SOCKET_ERROR);
        }
        if !demo && !host.admin && self.new_games_off() {
            return Err(PAUSED_ERROR);
        }
        if !demo && !host.admin && !host.registered && self.anonymous_off() {
            return Err(ANONYMOUS_ERROR);
        }
        let mut inner = self.inner.lock().unwrap();
        if inner.stopping {
            return Err(STOPPING_ERROR);
        }
        if let Some(tag) = tag.as_ref().filter(|_| !host.admin) {
            inner.attempt_refusal(
                owner,
                host.ip,
                None,
                &tag.slug,
                self.config.challenge_attempts_per_hour,
            )?;
        }
        let old = Self::own_current_in(&inner, owner);
        // A running game is replaced only if its host may end it (D14, D45);
        // one whose engine is already stopped is waited for, as before.
        if let Some((_, old)) = &old
            && old.state() == MatchState::Running
            && old.play.game_running()
            && !old.play.may_end(owner)
        {
            return Err("your game is still running");
        }
        if !demo && !host.admin {
            let open = |found: &Match| found.state() == MatchState::Setup && !found.demo;
            let replaced = old.as_ref().map(|(old_id, _)| *old_id);
            let others = || {
                inner
                    .matches
                    .iter()
                    .filter(|(id, found)| Some(**id) != replaced && open(found))
            };
            let max = self.config.max_open_setups as usize;
            let kept = self.config.registered_open_setups as usize;
            if max > 0 {
                let count = others().count();
                if count >= max || (!host.registered && count >= max.saturating_sub(kept)) {
                    return Err(SETUPS_FULL_ERROR);
                }
            }
            let per_ip = self.config.open_setups_per_ip as usize;
            if per_ip > 0
                && !host.registered
                && let Some(ip) = host.ip
                && others()
                    .filter(|(_, found)| found.host_ip == Some(ip) && !found.registered())
                    .count()
                    >= per_ip
            {
                return Err(SETUPS_IP_ERROR);
            }
        }
        let seats = Arc::new(Seats::new());
        let nickname = seats.join(owner, nickname);
        let seat = from
            .as_ref()
            .and_then(|(settings, seat, _)| {
                seat.filter(|seat| usize::from(*seat) <= settings.player_count.players)
            })
            .unwrap_or(1);
        let (settings, followers) = match from {
            _ if demo => (
                Settings::demo(catalog, default_delay, &mut rand::thread_rng()).map_err(
                    |error| {
                        eprintln!("cannot open a demo: {error}");
                        "cannot open a demo"
                    },
                )?,
                Vec::new(),
            ),
            // The host takes a slot themselves, so none is seated yet.
            Some((mut settings, _, players)) if kind == SetupKind::Copy => {
                settings.on_seated(catalog, &[]);
                (settings, players)
            }
            Some((mut settings, _, players)) => {
                settings.on_seated(catalog, &[seat]);
                (settings, players)
            }
            None => (
                Settings::open(catalog, batch, &[seat], default_delay).map_err(|error| {
                    eprintln!("cannot open a setup: {error}");
                    "cannot open a setup"
                })?,
                Vec::new(),
            ),
        };
        let (reserved, dropped): (Followers, Followers) =
            followers.into_iter().partition(|(_, _, player)| {
                let slot = usize::from(*player) - 1;
                *player != seat
                    && slot < settings.player_count.players
                    && settings.player_ai.get(slot).is_some_and(Option::is_none)
                    && settings.player_removed.get(slot) != Some(&true)
            });
        // Rare (the host took the seat, or it is no slot any more), and
        // otherwise invisible: the player just finds no slot held.
        for (_, name, player) in &dropped {
            println!(
                "match {id}: no slot held for {} (player {player}), it is not open",
                name.as_str()
            );
        }
        if !demo && kind != SetupKind::Copy {
            seats.set_player(owner, Some(seat))?;
        }
        seats.force_host_stay();
        // Before the old game is ended, so its engine's exit cannot hand
        // the slot to the queue first.
        if let Some(held_from) = held_from {
            Self::move_hold(&mut inner, held_from, id);
        }
        // Only now: nothing above can fail after the old game was ended.
        if let Some((old_id, old)) = &old {
            match old.state() {
                MatchState::Setup => Self::close_in(&mut inner, *old_id, CloseReason::Replaced),
                MatchState::Running => old.play.end_replaced(),
                MatchState::Ended => {}
            }
        }
        // The publisher thread starts at the launch: a setup costs none.
        let hub = Arc::new(Hub::new(self.delay, self.history.clone(), Some(id)));
        // The cache named here is never used: `start_engine` gives the
        // engine its slot's.
        let dirs = observer::EngineDirs::new(&self.config.engine_dir, id, "setup")
            .with_settings()
            .with_replay();
        let play = Arc::new(Play::new(
            socket.clone(),
            Arc::clone(&hub),
            dirs,
            Arc::clone(&seats),
        ));
        inner.matches.insert(
            id,
            Arc::new(Match {
                slot: Mutex::new(None),
                demo,
                registered: AtomicBool::new(host.registered && !demo),
                admin: host.admin,
                socket,
                hub,
                play,
                seats,
                room: Arc::new(SetupRoom::new(
                    settings,
                    reserved,
                    self.config.ai_only || demo,
                    lock,
                )),
                chat: Arc::new(Chat::new(self.delay)),
                state: Mutex::new(MatchState::Setup),
                runner: Mutex::new(None),
                previous: Mutex::new(None),
                launched: Mutex::new(None),
                thumb: Mutex::new(None),
                warned: Mutex::new(0),
                decided: Mutex::new(None),
                host_gone: Mutex::new(None),
                rematch: Mutex::new(None),
                observers: Mutex::new(None),
                challenge: tag,
                host_ip: host.ip,
            }),
        );
        inner.order.push(id);
        println!("match {id} setup opened by {}", nickname.as_str());
        Ok(id)
    }

    /// Hands the slot `from` holds, or whose engine it still runs, to the
    /// rematch `to`, for `rematch_hold_secs` from now.
    fn move_hold(inner: &mut Inner, from: MatchId, to: MatchId) {
        let slot = inner.holds.remove(&from).map(|(slot, _)| slot).or_else(|| {
            let slot = inner.matches.get(&from)?.slot()?;
            (inner.slots[usize::from(slot)] == Some(from)).then_some(slot)
        });
        if let Some(slot) = slot {
            let until = Instant::now()
                + crate::config::secs(crate::config::tuning().game.rematch_hold_secs);
            inner.holds.insert(to, (slot, until));
        }
    }

    /// The host's Start (M16): the engine starts with the resolved
    /// settings in a slot the setup holds or a free one, or else the setup
    /// waits in the launch queue; Start again while it waits takes it out.
    /// `logged` is the host's usage log id.
    pub fn launch_setup(
        self: &Arc<Self>,
        id: MatchId,
        cookie: &str,
        logged: Option<&str>,
    ) -> Result<Start, &'static str> {
        let _order = self.dispatching.lock().unwrap();
        let found = self
            .hosted(id)
            .filter(|found| found.state() == MatchState::Setup)
            .ok_or("no such setup")?;
        if found.demo {
            if self.new_games_off() {
                return Err(PAUSED_ERROR);
            }
            let slot = self.inner.lock().unwrap().demo_slot.ok_or("no demo slot")?;
            return self.launch_in(id, &found, slot).map(|()| Start::Launched);
        }
        let held = {
            let mut inner = self.inner.lock().unwrap();
            if let Some(at) = inner.queued(id) {
                if !found.seats.is_host(cookie) {
                    return Err("only the host can start the game");
                }
                inner.queue.remove(at);
                drop(inner);
                found.room.set_queue(None, None);
                crate::metrics::queue_left("cancelled");
                self.refresh_queue(true);
                return Ok(Start::LeftQueue);
            }
            if inner.stopping {
                return Err(STOPPING_ERROR);
            }
            if let Some(tag) = found.challenge.as_ref().filter(|_| !found.admin)
                && let Some(host) = found.seats.host()
            {
                inner.attempt_refusal(
                    &host,
                    found.host_ip.filter(|_| !found.registered()),
                    Some(id),
                    &tag.slug,
                    self.config.challenge_attempts_per_hour,
                )?;
            }
            // While new games are paused a held rematch queues like any
            // other; the dispatch gives it its own slot once they resume.
            inner
                .holds
                .get(&id)
                .map(|(slot, _)| *slot)
                .filter(|_| found.admin || !self.new_games_off())
        };
        found.room.check_launch(&found.seats, cookie)?;
        if let Some(slot) = held {
            self.launch_in(id, &found, slot)?;
            self.usage.start(logged, &id.to_string());
            return Ok(Start::Launched);
        }
        self.inner.lock().unwrap().queue.push_back(Queued {
            id,
            since: Instant::now(),
            estimate: None,
            waited: false,
            logged: logged.map(str::to_string),
        });
        let failed = self.dispatch_ordered();
        if let Some((_, reason)) = failed.iter().find(|(failed, _)| *failed == id) {
            return Err(reason);
        }
        if self.inner.lock().unwrap().queued(id).is_some() {
            self.refresh_queue(true);
            Ok(Start::Queued)
        } else {
            Ok(Start::Launched)
        }
    }

    /// Launches the queued setups that a free slot may take, first come
    /// first, but a slot kept for signed-in hosts only for one of theirs.
    fn dispatch(self: &Arc<Self>) {
        let _order = self.dispatching.lock().unwrap();
        self.dispatch_ordered();
    }

    /// `dispatch` with `dispatching` held; answers the setups that could
    /// not start, and why, which left the queue.
    fn dispatch_ordered(self: &Arc<Self>) -> Vec<(MatchId, &'static str)> {
        let mut failed = Vec::new();
        let mut changed = false;
        loop {
            let (queued, found, slot) = {
                let mut inner = self.inner.lock().unwrap();
                if inner.stopping {
                    break;
                }
                // While new games are paused only the admin's own launch.
                let paused = self.new_games_off();
                let may_launch = |queued: &Queued| {
                    !paused
                        || inner
                            .matches
                            .get(&queued.id)
                            .is_some_and(|found| found.admin)
                };
                // A rematch that queued while new games were paused still
                // has its own slot kept.
                let held = inner.queue.iter().enumerate().find_map(|(at, queued)| {
                    let slot = inner.holds.get(&queued.id)?.0;
                    may_launch(queued).then_some((at, slot))
                });
                let (at, slot) = match held {
                    Some(held) => held,
                    None => {
                        let pools = self.pools_in(&inner);
                        let Some(slot) = inner.free_slot() else {
                            break;
                        };
                        let anyone = pools.free > pools.kept;
                        let Some(at) = inner.queue.iter().position(|queued| {
                            may_launch(queued)
                                && (anyone
                                    || inner
                                        .matches
                                        .get(&queued.id)
                                        .is_some_and(|found| found.registered()))
                        }) else {
                            break;
                        };
                        (at, slot)
                    }
                };
                let queued = inner.queue.remove(at).unwrap_or_else(|| unreachable!());
                changed = true;
                let Some(found) = inner.matches.get(&queued.id).cloned() else {
                    continue;
                };
                (queued, found, slot)
            };
            found.room.set_queue(None, None);
            match self.launch_in(queued.id, &found, slot) {
                Ok(()) => {
                    if queued.waited {
                        crate::metrics::queue_launched(queued.since.elapsed(), queued.estimate);
                    }
                    self.usage
                        .start(queued.logged.as_deref(), &queued.id.to_string());
                }
                Err(reason) => {
                    println!("match {}: queued launch failed: {reason}", queued.id);
                    crate::metrics::queue_left("invalid");
                    found.room.set_queue(None, Some(reason));
                    failed.push((queued.id, reason));
                }
            }
        }
        // A slot that freed for nobody in the queue may be a kept one, which
        // the anonymous hosts waiting are offered to sign in for.
        let idle = {
            let mut inner = self.inner.lock().unwrap();
            let idle = inner.free_slot().is_some();
            let newly = idle && !inner.slot_idle;
            inner.slot_idle = idle;
            newly
        };
        if changed || idle {
            self.refresh_queue(true);
        }
        failed
    }

    /// Starts the engine of setup `id` in `slot`, with its host's launch.
    fn launch_in(
        self: &Arc<Self>,
        id: MatchId,
        found: &Arc<Match>,
        slot: u16,
    ) -> Result<(), &'static str> {
        let catalog = self.catalog.as_ref().ok_or("not hosting")?;
        let host = found.seats.host().ok_or("the setup has no host")?;
        let launch = found
            .room
            .begin_launch(catalog, &found.seats, &host, &id.to_string())?;
        let started = self.start_engine(id, found, launch, slot);
        found.room.finish_launch(started.is_ok());
        match started {
            Ok(()) => crate::metrics::game_started(found.demo),
            Err(reason) => crate::metrics::game_start_failed(reason),
        }
        started
    }

    fn start_engine(
        self: &Arc<Self>,
        id: MatchId,
        found: &Arc<Match>,
        launch: crate::settings::Launch,
        slot: u16,
    ) -> Result<(), &'static str> {
        let mut inner = self.inner.lock().unwrap();
        // A stop or a replacement may have closed it since the room's check.
        if inner.stopping {
            return Err(STOPPING_ERROR);
        }
        if !inner.matches.contains_key(&id) {
            return Err("the setup is closed");
        }
        let held = inner.holds.get(&id).is_some_and(|(held, _)| *held == slot);
        let occupant = inner.slots[usize::from(slot)];
        if !held && inner.holder(slot).is_some() {
            return Err("the server slot is taken");
        }
        // Stored only once the launch succeeds, so the log numbers games.
        let generation = inner.generation + 1;
        let socket = found.socket.clone();
        let listener = crate::remove_stale_socket(&socket)
            .and_then(|()| UnixListener::bind(&socket))
            .and_then(|listener| listener.set_nonblocking(true).map(|()| listener))
            .map_err(|error| {
                eprintln!("cannot open the feed socket {socket}: {error}");
                FEED_SOCKET_ERROR
            })?;
        let observers = launch.settings.observers;
        let delay = observers.effective_delay();
        found.hub.set_delay(delay);
        let ai_players: Vec<u32> = launch
            .settings
            .player_ai
            .iter()
            .enumerate()
            .filter(|(_, ai)| ai.is_some())
            .map(|(slot, _)| slot as u32 + 1)
            .collect();
        found
            .hub
            .set_observer_mode(observers.mode == ObserverMode::Explored, ai_players.clone());
        found.chat.set_delay(delay);
        found
            .chat
            .set_locked(observers.mode == ObserverMode::Explored);
        *found.observers.lock().unwrap() = Some((observers.mode, delay));
        println!(
            "match {id}: observers {}, delay {} s",
            observers.mode.name(),
            delay.as_secs()
        );
        found.hub.set_meta_source(MetaSource {
            host: found
                .seats
                .host()
                .and_then(|host| found.seats.nickname_of(&host))
                .map(|nickname| nickname.as_str().to_string())
                .unwrap_or_default(),
            map_name: launch.settings.map_name.clone(),
            preview: launch.settings.map_preview.clone(),
            ai_players: ai_players.clone(),
            demo: found.demo,
            challenge: found.challenge.as_ref().map(|tag| tag.slug.clone()),
        });
        found.play.set_humans_win_limit(found.challenge.is_some());
        let engine_done = Arc::new(AtomicBool::new(false));
        {
            let (hub, play) = (Arc::clone(&found.hub), Arc::clone(&found.play));
            let (engine_done, socket) = (Arc::clone(&engine_done), socket.clone());
            hub.start_publisher();
            std::thread::spawn(move || feed_match(listener, &hub, &play, &engine_done, &socket));
        }
        let on_exit = {
            let registry: Weak<Registry> = Arc::downgrade(self);
            let engine_done = Arc::clone(&engine_done);
            move || {
                engine_done.store(true, Ordering::SeqCst);
                if let Some(registry) = registry.upgrade() {
                    registry.finished(id);
                }
            }
        };
        // A held slot's old engine may still be dying; this one waits.
        let mut previous = inner.pending.remove(&slot);
        if let Some(old) = occupant.and_then(|old| inner.matches.get(&old)) {
            previous = chain(old.runner.lock().unwrap().take(), previous);
        }
        *found.previous.lock().unwrap() = previous;
        let engine_dirs = found
            .play
            .dirs()
            .with_cache(&self.config.engine_dir, &format!("slot-{slot}"));
        let runner = match found.play.start(
            launch,
            &found.previous,
            generation,
            self.config.port(slot),
            engine_dirs,
            on_exit,
        ) {
            Ok(runner) => runner,
            Err(error) => {
                engine_done.store(true, Ordering::SeqCst);
                // Not taken: the slot's next game joins it.
                if let Some(previous) = found.previous.lock().unwrap().take() {
                    inner.pending.insert(slot, previous);
                }
                return Err(error);
            }
        };
        inner.generation = generation;
        inner.slots[usize::from(slot)] = Some(id);
        inner.holds.remove(&id);
        *found.slot.lock().unwrap() = Some(slot);
        *found.runner.lock().unwrap() = Some(runner);
        *found.launched.lock().unwrap() = Some(Instant::now());
        *found.state.lock().unwrap() = MatchState::Running;
        if found.challenge.is_some()
            && !found.admin
            && let Some(host) = found.seats.host()
        {
            inner.note_attempt(&host, found);
        }
        println!(
            "match {id} (game {generation}) by {} in slot {slot}, port {}, feed {socket}",
            found
                .seats
                .host()
                .and_then(|host| found.seats.nickname_of(&host))
                .map(|nickname| nickname.as_str().to_string())
                .unwrap_or_default(),
            self.config.port(slot)
        );
        let live: Vec<MatchId> = inner
            .matches
            .iter()
            .filter(|(_, found)| *found.state.lock().unwrap() == MatchState::Running)
            .map(|(id, _)| *id)
            .collect();
        let root = self.config.engine_dir.clone();
        // Off the registry lock: removing a log dir can take a while.
        std::thread::spawn(move || observer::prune_logs(&root, &live));
        Ok(())
    }

    /// A new setup from the settings of the game `owner` hosts in `id`,
    /// holding the other seated players' slots for them (M35).
    pub fn rematch(
        self: &Arc<Self>,
        owner: &str,
        id: MatchId,
        host: Host,
    ) -> Result<MatchId, &'static str> {
        let (settings, seat, nickname, followers, challenge) = {
            let inner = self.inner.lock().unwrap();
            match inner.matches.get(&id) {
                Some(found) => found.play.rematch_settings_of(owner).and_then(|settings| {
                    Some((
                        settings,
                        found.seats.player_of(owner),
                        found.seats.nickname_of(owner)?,
                        found
                            .seats
                            .seated_members()
                            .into_iter()
                            .filter(|(cookie, _, _)| cookie != owner)
                            .collect(),
                        found.challenge.clone(),
                    ))
                }),
                None => inner
                    .ended
                    .get(&id)
                    .filter(|ended| ended.owner == owner)
                    .map(|ended| {
                        (
                            ended.settings.clone(),
                            ended.seat,
                            ended.nickname.clone(),
                            ended.players.clone(),
                            ended.challenge.clone(),
                        )
                    }),
            }
        }
        .ok_or("no game to repeat")?;
        if let Some(tag) = challenge {
            let new = self.challenge_rematch(owner, nickname, &settings, &tag, host)?;
            let inner = &mut *self.inner.lock().unwrap();
            if let Some(found) = inner.matches.get(&id) {
                *found.rematch.lock().unwrap() = Some(new);
            } else if let Some(ended) = inner.ended.get_mut(&id) {
                ended.rematch = Some(new);
            }
            return Ok(new);
        }
        // A game of one human goes back to the queue: nobody else waits on
        // it to play on.
        let humans = followers.len() + usize::from(seat.is_some());
        let held_from = (humans > 1).then_some(id);
        // D62: a rematch repeats the old game, not the host's stored copy.
        let new = self.open_setup(
            owner,
            nickname,
            Some((settings, seat, followers)),
            None,
            host,
            held_from,
        )?;
        let inner = &mut *self.inner.lock().unwrap();
        if let Some(found) = inner.matches.get(&id) {
            *found.rematch.lock().unwrap() = Some(new);
        } else if let Some(ended) = inner.ended.get_mut(&id) {
            ended.rematch = Some(new);
        }
        Ok(new)
    }

    /// Opens a setup for `owner` from the settings match `mid` of `id`
    /// started with. `owner` hosts it with no seat, and nothing is held or
    /// reserved: it is an ordinary new game (the queue, the registered
    /// slots, the bans and the admin switches apply).
    pub fn copy_setup(
        self: &Arc<Self>,
        owner: &str,
        nickname: Nickname,
        id: MatchId,
        mid: u64,
        same_seeds: bool,
        host: Host,
    ) -> Result<MatchId, &'static str> {
        let (catalog, _) = self.catalog().ok_or("not hosting")?;
        let source = self
            .watchable(id, host.admin)
            .ok_or("no settings are stored for this match")?;
        let (attributes, live) = source
            .attributes(mid)
            .ok_or("no settings are stored for this match")?;
        if same_seeds && live && !host.admin {
            return Err("the seeds stay hidden until the match ends");
        }
        let default_delay = u32::try_from(self.delay.as_secs()).unwrap_or(u32::MAX);
        let mut settings =
            Settings::open(catalog, Some(&attributes), &[], default_delay).map_err(|error| {
                eprintln!("cannot open a match's settings: {error}");
                "this match's settings cannot be opened"
            })?;
        let seed = |name: &str| {
            attributes["settings"][name]
                .as_u64()
                .and_then(|value| u32::try_from(value).ok())
        };
        settings.seeds.seed = Choice::Random;
        settings.seeds.ai_seed = Choice::Random;
        if same_seeds {
            if let Some(value) = seed("Seed") {
                settings.seeds.seed = Choice::Fixed(value);
            }
            if let Some(value) = seed("AISeed") {
                settings.seeds.ai_seed = Choice::Fixed(value);
            }
        }
        let opened = self.open_in(
            owner,
            nickname,
            Some((settings, None, Vec::new())),
            None,
            host,
            SetupKind::Copy,
            None,
            None,
        );
        self.dispatch();
        opened
    }

    /// Opens an attempt at a challenge for `owner`, who hosts it seated in
    /// the challenge's slot with every other setting fixed (`SetupLock`).
    /// Like a new game it replaces the game they host (D14), which is what
    /// keeps them to one attempt at a time.
    pub fn open_challenge(
        self: &Arc<Self>,
        owner: &str,
        nickname: Nickname,
        settings: Settings,
        tag: Tag,
        lock: SetupLock,
        host: Host,
    ) -> Result<MatchId, &'static str> {
        let seat = tag.seat;
        let opened = self.open_in(
            owner,
            nickname,
            Some((settings, Some(seat), Vec::new())),
            None,
            host,
            SetupKind::Challenge,
            None,
            Some((tag, lock)),
        );
        self.dispatch();
        opened
    }

    pub fn set_challenges(&self, challenges: Arc<Challenges>) {
        let _ = self.challenges.set(challenges);
    }

    /// A rematch of a challenge game is a new attempt: the challenge's own
    /// setup, with the civ and colour the player last picked if it lets
    /// them pick.
    fn challenge_rematch(
        self: &Arc<Self>,
        owner: &str,
        nickname: Nickname,
        old: &Settings,
        tag: &Tag,
        host: Host,
    ) -> Result<MatchId, &'static str> {
        let challenges = self.challenges.get().ok_or("no such challenge")?;
        let catalog = self.catalog.as_ref().ok_or("not hosting")?;
        let (mut settings, tag, lock) = challenges.setup_for(&tag.slug, host.admin)?;
        let slot = usize::from(tag.seat) - 1;
        let picked = &old.to_init_attributes()["settings"]["PlayerData"][slot];
        let mut changes = Vec::new();
        if lock.editable.iter().any(|name| name == "civ")
            && let Some(civ) = picked["Civ"].as_str()
        {
            changes.push(crate::settings::gamesetup::Change::Civ {
                index: slot,
                civ: crate::settings::Choice::from_name(civ),
            });
        }
        let channel = |name: &str| {
            picked["Color"][name]
                .as_u64()
                .and_then(|value| u8::try_from(value).ok())
        };
        if lock.editable.iter().any(|name| name == "color")
            && let (Some(r), Some(g), Some(b)) = (channel("r"), channel("g"), channel("b"))
        {
            changes.push(crate::settings::gamesetup::Change::Color {
                index: slot,
                color: [r, g, b],
            });
        }
        for change in changes {
            // A pick the challenge no longer allows keeps its default.
            let mut trial = settings.clone();
            if trial.apply(catalog, change, &[tag.seat]).is_ok() {
                settings = trial;
            }
        }
        self.open_challenge(owner, nickname, settings, tag, lock, host)
    }

    /// The registry's part of a challenge game's result, taken when its
    /// engine has exited: the player's defeat or win from the feed, else
    /// the game time at the stop, and the economy score of the last
    /// summary. A game the admin ended or one with no summary is not
    /// ranked.
    fn record_challenge(&self, id: MatchId, found: &Match) {
        let (Some(tag), Some(challenges)) = (&found.challenge, self.challenges.get()) else {
            return;
        };
        let ranked = (|| {
            if found.play.admin_ended() {
                return None;
            }
            let cookie = found.seats.cookie_of_player(tag.seat)?;
            let nickname = found.seats.nickname_of(&cookie)?.as_str().to_string();
            let (_, summary) = found.play.last_summary()?;
            let economy = crate::score::scores(&summary)?
                .into_iter()
                .find(|score| score.player == tag.seat)?
                .economy;
            let settled = found
                .hub
                .settled_state(tag.seat)
                .map(|(state, turn)| (state, TURN_LENGTH * turn));
            let (outcome, game) = Outcome::of(settled, found.game_time(), tag.cap);
            let civ = found
                .hub
                .lobby_players()
                .get(usize::from(tag.seat) - 1)
                .map(|player| player.civ.clone())
                .unwrap_or_default();
            Some(Finished {
                slug: tag.slug.clone(),
                uuid: id,
                match_id: found.hub.encoding_match(),
                player: cookie,
                nickname,
                civ,
                outcome,
                game,
                economy,
            })
        })();
        if ranked.is_none() {
            println!("match {id}: challenge {} game not ranked", tag.slug);
        }
        challenges.record(ranked, &tag.slug);
    }

    /// The setup `visitor` follows `id` into (M35), while it is still open:
    /// an old player's, not the host's, and not an observer's. Also after
    /// the match was dropped.
    pub fn rematch_of(&self, id: MatchId, visitor: &str) -> Option<MatchId> {
        let inner = self.inner.lock().unwrap();
        let next = match inner.matches.get(&id) {
            Some(found) => {
                if found.seats.player_of(visitor).is_none() || found.seats.is_host(visitor) {
                    return None;
                }
                *found.rematch.lock().unwrap()
            }
            None => {
                let ended = inner.ended.get(&id)?;
                if !ended.players.iter().any(|(cookie, _, _)| cookie == visitor) {
                    return None;
                }
                ended.rematch
            }
        }?;
        (inner.matches.get(&next)?.state() == MatchState::Setup).then_some(next)
    }

    /// A member of setup `id` who signed in meanwhile: their membership
    /// moves from the anonymous `old` cookie to the account's player id
    /// `new`, under the account's nickname. A host's setup then counts as
    /// a signed-in one, and may take a kept slot at once.
    pub fn claim_account(
        self: &Arc<Self>,
        id: MatchId,
        old: &str,
        new: &str,
        nickname: Nickname,
    ) -> Result<(), &'static str> {
        {
            let inner = self.inner.lock().unwrap();
            let found = inner
                .matches
                .get(&id)
                .filter(|found| found.state() == MatchState::Setup)
                .ok_or("no such setup")?;
            found.seats.rekey(old, new, nickname)?;
            if found.seats.is_host(new) {
                found.registered.store(true, Ordering::SeqCst);
            }
            found.room.bump();
        }
        crate::metrics::setup_signin();
        println!("match {id}: a member signed in");
        self.dispatch();
        Ok(())
    }

    /// Whether `id` is an open setup, or one that closed (its page says why).
    pub fn setup_page(&self, id: MatchId) -> bool {
        let inner = self.inner.lock().unwrap();
        inner
            .matches
            .get(&id)
            .is_some_and(|found| found.state() == MatchState::Setup)
            || inner.closed.iter().any(|(closed, _)| *closed == id)
    }

    pub fn closed_reason(&self, id: MatchId) -> Option<CloseReason> {
        let inner = self.inner.lock().unwrap();
        inner
            .closed
            .iter()
            .find(|(closed, _)| *closed == id)
            .map(|(_, reason)| *reason)
    }

    /// What a setup socket is sent first, and the catalog the room's rules
    /// read.
    pub fn catalog(&self) -> Option<(&Catalog, &str)> {
        Some((self.catalog.as_ref()?, self.catalog_json.as_deref()?))
    }

    /// A visitor's request in a setup; the reason is for the visitor only
    /// when it is a launch.
    pub fn setup_request(
        self: &Arc<Self>,
        id: MatchId,
        cookie: &str,
        request: Request,
    ) -> Result<(), &'static str> {
        if matches!(request, Request::Launch) {
            return self.launch_setup(id, cookie, None).map(|_| ());
        }
        let catalog = self.catalog.as_ref().ok_or("not hosting")?;
        let found = self.hosted(id).ok_or("no such setup")?;
        if self.anonymous_off() {
            let seated = match &request {
                Request::Take(_) => Some(cookie.to_string()),
                Request::Move { member, .. } => found.seats.cookie_at(*member),
                _ => None,
            };
            if seated.is_some_and(|seated| !found.seats.may_sit(&seated)) {
                return Err(ANONYMOUS_SEAT_ERROR);
            }
        }
        found.room.handle(catalog, &found.seats, cookie, request)
    }

    /// Removes a setup and tells its sockets why (D16, D22); the caller
    /// dispatches, as a hold it had may have gone.
    fn close_in(inner: &mut Inner, id: MatchId, reason: CloseReason) {
        let Some(found) = inner.matches.remove(&id) else {
            return;
        };
        inner.order.retain(|known| *known != id);
        if let Some(at) = inner.queued(id) {
            inner.queue.remove(at);
            crate::metrics::queue_left("closed");
        }
        inner.holds.remove(&id);
        *found.state.lock().unwrap() = MatchState::Ended;
        crate::metrics::setup_closed(reason.name());
        found.room.close(reason);
        found.chat.close();
        found.hub.retire();
        inner.closed.push_back((id, reason));
        while inner.closed.len() > CLOSED_KEEP {
            inner.closed.pop_front();
        }
        println!("match {id} setup closed: {}", reason.name());
    }

    /// Drops the members of every hosted match who have been gone a while,
    /// and counts those that remain.
    fn prune_members(&self) {
        let hosted: Vec<Arc<Match>> = {
            let inner = self.inner.lock().unwrap();
            inner.matches.values().map(Arc::clone).collect()
        };
        let grace = Duration::from_secs(60 * crate::config::tuning().game.member_prune_mins);
        let mut total = 0;
        for found in hosted {
            if found.state() == MatchState::Ended {
                continue;
            }
            total += found.seats.prune(grace, &found.chat.online_cookies());
        }
        crate::metrics::MATCH_MEMBERS.set(total as i64);
    }

    /// Members whose last setup socket is gone leave (U2), the setups
    /// nobody is in close (D16), and the slots of expired holds go to the
    /// queue.
    fn tick_setups(self: &Arc<Self>) {
        let Some(catalog) = &self.catalog else {
            return;
        };
        let setups: Vec<(MatchId, Arc<Match>)> = {
            let inner = self.inner.lock().unwrap();
            inner
                .matches
                .iter()
                .filter(|(_, found)| found.state() == MatchState::Setup)
                .map(|(id, found)| (*id, Arc::clone(found)))
                .collect()
        };
        let mut closed = false;
        for (id, found) in &setups {
            for cookie in found.seats.due_to_leave(crate::config::secs(
                crate::config::tuning().game.leave_grace_secs,
            )) {
                let was_seated = found.seats.leave_setup(&cookie);
                found.room.after_leave(catalog, &found.seats, was_seated);
            }
            found.room.expire_reservations();
            if let Some(reason) = found.room.due() {
                let inner = &mut *self.inner.lock().unwrap();
                if found.state() == MatchState::Setup {
                    Self::close_in(inner, *id, reason);
                    closed = true;
                }
            }
        }
        {
            let mut inner = self.inner.lock().unwrap();
            let now = Instant::now();
            let before = inner.holds.len();
            inner.holds.retain(|_, (_, until)| *until > now);
            if inner.holds.len() != before {
                println!("a rematch's slot hold expired");
            }
        }
        self.dispatch();
        // A closed setup moves the ones behind it up.
        self.refresh_queue(closed);
    }

    /// Gives every queued setup its place and wait estimate; unless
    /// `now`, only every `ESTIMATE_EVERY`.
    fn refresh_queue(&self, now: bool) {
        /// A held slot.
        enum Busy {
            /// Held for a game of this many players, as long as their
            /// games last on average.
            Game {
                players: usize,
                elapsed: Duration,
            },
            Frees(Duration),
        }
        let (queued, busy, free, kept_free) = {
            let mut inner = self.inner.lock().unwrap();
            if !now
                && inner
                    .estimated
                    .is_some_and(|at| at.elapsed() < ESTIMATE_EVERY)
            {
                return;
            }
            inner.estimated = Some(Instant::now());
            let queued: Vec<(MatchId, Arc<Match>)> = inner
                .queue
                .iter()
                .filter_map(|queued| Some((queued.id, Arc::clone(inner.matches.get(&queued.id)?))))
                .collect();
            let mut busy = Vec::new();
            let mut free = 0;
            for slot in 0..inner.slots.len() as u16 {
                if inner.demo_slot == Some(slot) {
                    continue;
                }
                let Some(holder) = inner.holder(slot) else {
                    free += 1;
                    continue;
                };
                let found = inner.matches.get(&holder);
                busy.push(match found.map(|found| found.state()) {
                    // A rematch about to start: its game is to come.
                    Some(MatchState::Setup) => Busy::Game {
                        players: found.map_or(0, |found| found.room.player_total()),
                        elapsed: Duration::ZERO,
                    },
                    Some(MatchState::Running) => Busy::Game {
                        players: found.map_or(0, |found| found.room.player_total()),
                        elapsed: found.map_or(Duration::ZERO, |found| found.game_time()),
                    },
                    // An ended game's hold, unless a rematch takes it
                    // over, or a dying engine.
                    _ => Busy::Frees(
                        inner
                            .holds
                            .get(&holder)
                            .map_or(Duration::ZERO, |(_, until)| {
                                until.saturating_duration_since(Instant::now())
                            }),
                    ),
                });
            }
            let pools = self.pools_in(&inner);
            // A setup waits next to a free slot only if it is kept for
            // signed-in hosts and the setup's host is anonymous.
            let kept_free = pools.free.min(pools.kept);
            (queued, busy, free - usize::from(kept_free), kept_free > 0)
        };
        if queued.is_empty() {
            return;
        }
        let players: Vec<usize> = queued
            .iter()
            .map(|(_, found)| found.room.player_total())
            .collect();
        // Off the registry lock, as `lobby_json`.
        let mut averages: HashMap<Option<usize>, Option<Duration>> = HashMap::new();
        let mut average = |count: Option<usize>| -> Option<Duration> {
            *averages.entry(count).or_insert_with(|| {
                let history = self.history.as_ref()?.lock().unwrap();
                let mut lengths = history.recent_human_lengths(count, ESTIMATE_SAMPLES);
                if lengths.is_empty() && count.is_some() {
                    lengths = history.recent_human_lengths(None, ESTIMATE_SAMPLES);
                }
                if lengths.is_empty() {
                    return None;
                }
                let total: u64 = lengths.iter().map(|&secs| u64::from(secs)).sum();
                Some(Duration::from_secs(total / lengths.len() as u64))
            })
        };
        // When each slot frees, earliest first as the queue takes them.
        let mut frees: Option<Vec<Duration>> = Some(vec![Duration::ZERO; free]);
        for slot in &busy {
            let left = match slot {
                Busy::Game { players, elapsed } => {
                    average(Some(*players)).map(|length| length.saturating_sub(*elapsed))
                }
                Busy::Frees(left) => Some(*left),
            };
            match (frees.as_mut(), left) {
                (Some(frees), Some(left)) => frees.push(left),
                _ => frees = None,
            }
        }
        let at = Instant::now();
        let mut waits = Vec::with_capacity(queued.len());
        for count in &players {
            let wait = frees.as_mut().and_then(|frees| {
                let (index, _) = frees.iter().enumerate().min_by_key(|(_, free)| **free)?;
                let wait = frees.swap_remove(index);
                Some((wait, average(Some(*count))?))
            });
            match wait {
                Some((wait, length)) => {
                    if let Some(frees) = frees.as_mut() {
                        frees.push(wait + length);
                    }
                    waits.push(Some(wait));
                }
                None => {
                    frees = None;
                    waits.push(None);
                }
            }
        }
        for (position, ((id, found), wait)) in queued.iter().zip(&waits).enumerate() {
            found.room.set_queue(
                Some(QueueSpot {
                    position: position + 1,
                    wait: wait.map(|wait| (wait, at)),
                    signin: kept_free && !found.registered(),
                }),
                None,
            );
            let mut inner = self.inner.lock().unwrap();
            if let Some(at) = inner.queued(*id) {
                let entry = &mut inner.queue[at];
                entry.waited = true;
                if entry.estimate.is_none() {
                    entry.estimate = *wait;
                }
            }
        }
    }

    /// Whether `visitor` started the dropped match `id`; None if it is not
    /// one.
    pub fn ended_owned(&self, id: MatchId, visitor: Option<&str>) -> Option<bool> {
        let inner = self.inner.lock().unwrap();
        let ended = inner.ended.get(&id)?;
        Some(visitor == Some(ended.owner.as_str()))
    }

    /// Drops the ended matches whose hub has released the end, so the
    /// history serves them and their hub is freed.
    fn drop_settled(&self) {
        let inner = &mut *self.inner.lock().unwrap();
        let settled: Vec<MatchId> = inner
            .matches
            .iter()
            .filter(|(_, found)| found.state() == MatchState::Ended && found.hub.settled())
            .map(|(id, _)| *id)
            .collect();
        for id in settled {
            let Some(found) = inner.matches.remove(&id) else {
                continue;
            };
            inner.order.retain(|known| *known != id);
            if let Some((owner, settings)) = found.play.owner_settings()
                && let Some(nickname) = found.seats.nickname_of(&owner)
            {
                let seat = found.seats.player_of(&owner);
                let players = found
                    .seats
                    .seated_members()
                    .into_iter()
                    .filter(|(cookie, _, _)| *cookie != owner)
                    .collect();
                let rematch = *found.rematch.lock().unwrap();
                inner.ended.insert(
                    id,
                    Ended {
                        owner,
                        settings,
                        nickname,
                        seat,
                        players,
                        rematch,
                        challenge: found.challenge.clone(),
                    },
                );
            }
            found.chat.close();
            found.hub.retire();
            println!("match {id} dropped from memory");
        }
    }

    fn finished(self: &Arc<Self>, id: MatchId) {
        self.finished_in(id);
        // Off the registry lock: it writes the results file.
        let found = self.inner.lock().unwrap().matches.get(&id).cloned();
        if let Some(found) = found {
            self.record_challenge(id, &found);
        }
        self.dispatch();
    }

    fn finished_in(&self, id: MatchId) {
        let mut inner = self.inner.lock().unwrap();
        let Some(found) = inner.matches.get(&id).cloned() else {
            return;
        };
        *found.state.lock().unwrap() = MatchState::Ended;
        self.usage.end(&id.to_string(), found.play.end_reason());
        crate::metrics::game_ended(
            found.play.end_reason(),
            found.demo,
            found.launched.lock().unwrap().map(|at| at.elapsed()),
            found.game_time(),
        );
        // A rematch may already own the slot.
        let Some(slot) = found.slot() else {
            return;
        };
        if inner.slots[usize::from(slot)] != Some(id) {
            return;
        }
        inner.slots[usize::from(slot)] = None;
        // This runs on the runner's own thread, which returns right after.
        if let Some(runner) = found.runner.lock().unwrap().take() {
            let waiting = inner.pending.remove(&slot);
            if let Some(joined) = chain(waiting, Some(runner)) {
                inner.pending.insert(slot, joined);
            }
        }
        // Its players may want a rematch: the queue gets the slot only if
        // its host does not open one in time. A game its host replaced
        // with a new setup has no rematch coming.
        if !found.demo
            && found.play.end_reason() != "replaced"
            && found.seats.seated_members().len() > 1
            && !inner.holds.values().any(|(held, _)| *held == slot)
        {
            let until = Instant::now()
                + crate::config::secs(crate::config::tuning().game.rematch_hold_secs);
            inner.holds.insert(id, (slot, until));
            println!("match {id}: slot {slot} held for a rematch");
        }
    }

    /// Sets the gauges whose source is the registry's own state, as a
    /// scrape asks, rather than at every change of it.
    pub fn refresh_metrics(&self) {
        crate::metrics::OBSERVER_SLOTS_OPEN
            .set(i64::from(self.observer_slots.held.lock().unwrap().open));
        let inner = self.inner.lock().unwrap();
        let pools = self.pools_in(&inner);
        let (mut demo_free, mut demo_used) = (0, 0);
        if let Some(slot) = inner.demo_slot {
            match inner.slots[usize::from(slot)] {
                None => demo_free += 1,
                Some(_) => demo_used += 1,
            }
        }
        for (state, count) in [
            ("free", i64::from(pools.free - pools.kept)),
            ("used", i64::from(pools.used)),
            ("registered_free", i64::from(pools.kept)),
            ("registered_used", i64::from(pools.registered_used)),
            ("demo_free", demo_free),
            ("demo_used", demo_used),
        ] {
            crate::metrics::SLOTS.with_label_values(&[state]).set(count);
        }
        let (mut setup, mut loading, mut running, mut ended) = (0, 0, 0, 0);
        let mut idle = Duration::ZERO;
        for found in inner.matches.values() {
            match found.state() {
                MatchState::Setup => setup += 1,
                MatchState::Running if !found.hub.has_turn() => loading += 1,
                MatchState::Running => {
                    running += 1;
                    if let Some(at) = found.hub.feed_activity() {
                        idle = idle.max(at.elapsed());
                    }
                }
                MatchState::Ended => ended += 1,
            }
        }
        for (phase, count) in [
            ("setup", setup),
            ("loading", loading),
            ("running", running),
            ("ended", ended),
        ] {
            crate::metrics::MATCHES
                .with_label_values(&[phase])
                .set(count);
        }
        crate::metrics::FEED_IDLE.set(idle.as_secs_f64());
        crate::metrics::QUEUE_LENGTH.set(inner.queue.len() as i64);
        crate::metrics::STOPPING.set(i64::from(inner.stopping));
    }

    /// A running hosted match's wall time left and its game limit as a
    /// game time, which a page turns into its own countdown: the wall time
    /// runs on while the game is paused, the game time follows the turns
    /// the page is shown.
    pub fn limits(&self, id: MatchId) -> Option<(Duration, Duration)> {
        let found = self.hosted(id)?;
        if found.state() != MatchState::Running {
            return None;
        }
        let (wall, _) = found.limit_left(&self.config);
        Some((wall, found.game_limit(&self.config)))
    }

    /// Never returns; one thread for every hosted match.
    pub fn watch_matches(self: &Arc<Self>) {
        loop {
            let running: Vec<(MatchId, Arc<Match>)> = {
                let inner = self.inner.lock().unwrap();
                inner
                    .matches
                    .iter()
                    .filter(|(_, found)| found.state() == MatchState::Running)
                    .map(|(id, found)| (*id, Arc::clone(found)))
                    .collect()
            };
            // Off the registry lock: stopping an engine runs `kill`.
            for (id, found) in &running {
                found.play.tick_pause();
                found.play.tick_control();
                let (wall, game) = found.limit_left(&self.config);
                let (left, limit) = if wall <= game {
                    (wall, "wall")
                } else {
                    (game, "game")
                };
                {
                    // A limit shorter than a warning passes it at once; one
                    // line says the same.
                    let crossed = LIMIT_WARNINGS.iter().filter(|&&at| left <= at).count();
                    let mut warned = found.warned.lock().unwrap();
                    if crossed > *warned {
                        *warned = crossed;
                        println!(
                            "match {id}: {limit} time limit in {} min",
                            left.as_secs().div_ceil(60)
                        );
                    }
                }
                if left.is_zero() && found.play.tick_limit(limit) && found.play.end_at_limit() {
                    println!("match {id} reached the {limit} time limit, stopping its engine");
                }
                if found.play.ai_only() && !found.demo {
                    // Nobody else can end it, so a host who left must not
                    // leave an engine running unwatched.
                    let here = found
                        .seats
                        .host()
                        .is_some_and(|host| found.chat.is_online(&host));
                    let mut gone = found.host_gone.lock().unwrap();
                    if here {
                        *gone = None;
                    } else if gone.get_or_insert_with(Instant::now).elapsed()
                        >= crate::config::secs(crate::config::tuning().game.host_grace_secs)
                    {
                        drop(gone);
                        found.play.end_abandoned();
                    }
                }
                if found.play.decided() {
                    let since = *found
                        .decided
                        .lock()
                        .unwrap()
                        .get_or_insert_with(Instant::now);
                    if since.elapsed()
                        >= crate::config::secs(crate::config::tuning().game.decided_grace_secs)
                    {
                        found.play.end_decided();
                    }
                }
            }
            self.tick_setups();
            self.prune_members();
            self.drop_settled();
            std::thread::sleep(WATCH_POLL);
        }
    }

    /// Never returns until the server stops; one thread for `--demo`. Each
    /// pass opens a setup in the demo slot, starts it with random settings
    /// and waits for its engine to end.
    pub fn run_demos(self: &Arc<Self>) {
        let Some(nickname) = Nickname::parse(DEMO_NAME) else {
            return;
        };
        while !self.stopping() {
            if self.new_games_off() {
                std::thread::sleep(WATCH_POLL);
                continue;
            }
            let started = self
                .open_in(
                    DEMO_OWNER,
                    nickname.clone(),
                    None,
                    None,
                    Host {
                        registered: false,
                        admin: false,
                        ip: None,
                    },
                    SetupKind::Demo,
                    None,
                    None,
                )
                .and_then(|id| self.launch_setup(id, DEMO_OWNER, None).map(|_| id));
            match started {
                Ok(id) => {
                    while !self.stopping() && self.state_of(id) == Some(MatchState::Running) {
                        std::thread::sleep(WATCH_POLL);
                    }
                    std::thread::sleep(crate::config::secs(
                        crate::config::tuning().demo.pause_secs,
                    ));
                }
                Err(error) => {
                    eprintln!("demo not started: {error}");
                    std::thread::sleep(crate::config::secs(
                        crate::config::tuning().demo.retry_secs,
                    ));
                }
            }
        }
    }

    fn state_of(&self, id: MatchId) -> Option<MatchState> {
        self.inner
            .lock()
            .unwrap()
            .matches
            .get(&id)
            .map(|found| found.state())
    }

    pub fn stopping(&self) -> bool {
        self.inner.lock().unwrap().stopping
    }

    pub fn new_games_off(&self) -> bool {
        self.new_games_off.load(Ordering::SeqCst)
    }

    pub fn anonymous_off(&self) -> bool {
        self.anonymous_off.load(Ordering::SeqCst)
    }

    /// The admin's switch; turned back on, the queue launches what it can.
    pub fn set_new_games_off(self: &Arc<Self>, off: bool) {
        self.new_games_off.store(off, Ordering::SeqCst);
        if !off {
            self.dispatch();
        }
    }

    pub fn set_anonymous_off(&self, off: bool) {
        self.anonymous_off.store(off, Ordering::SeqCst);
    }

    /// Whether the server admin ended match `id`, running or stored.
    pub fn admin_ended(&self, id: MatchId) -> bool {
        if let Some(found) = self.hosted(id) {
            return found.play.admin_ended();
        }
        let Some(history) = &self.history else {
            return false;
        };
        let history = history.lock().unwrap();
        history
            .match_of(id)
            .is_some_and(|match_id| history.admin_ended(match_id))
    }

    /// The slug of the challenge `id` is an attempt at, while hosted, once
    /// dropped, or from its history record.
    pub fn challenge_of(&self, id: MatchId) -> Option<String> {
        if let Some(found) = self.hosted(id) {
            return found.challenge.as_ref().map(|tag| tag.slug.clone());
        }
        if let Some(ended) = self.inner.lock().unwrap().ended.get(&id) {
            return ended.challenge.as_ref().map(|tag| tag.slug.clone());
        }
        let history = self.history.as_ref()?.lock().unwrap();
        history.challenge(history.match_of(id)?)
    }

    /// The admin ends a match (D55): a setup closes, a running game's
    /// engine is stopped.
    pub fn admin_end(self: &Arc<Self>, id: MatchId) -> Result<(), &'static str> {
        let found = self.hosted(id).ok_or("no such match")?;
        match found.state() {
            MatchState::Setup => {
                Self::close_in(&mut self.inner.lock().unwrap(), id, CloseReason::Admin);
                self.dispatch();
                Ok(())
            }
            MatchState::Running => found.play.admin_end(),
            MatchState::Ended => Err("the match has ended"),
        }
    }

    /// The admin kicks member `member` of match `id`, with a ban when asked
    /// (D55). The host cannot leave a match with nobody to hold the host's
    /// powers, so kicking them ends it.
    pub fn admin_kick(
        self: &Arc<Self>,
        id: MatchId,
        member: usize,
        ban: bool,
    ) -> Result<(), &'static str> {
        let found = self.hosted(id).ok_or("no such match")?;
        let cookie = found.seats.cookie_at(member).ok_or("no such member")?;
        if found.seats.is_host(&cookie) {
            if ban {
                found.seats.ban(&cookie);
            }
            return self.admin_end(id);
        }
        match found.state() {
            MatchState::Setup => {
                let catalog = self.catalog.as_ref().ok_or("not hosting")?;
                found.room.admin_kick(catalog, &found.seats, &cookie, ban)
            }
            MatchState::Running => match found.seats.player_of(&cookie) {
                Some(player) if found.play.game_running() => found.play.admin_kick(player, ban),
                _ if ban => {
                    found.play.admin_ban_observer(&cookie);
                    Ok(())
                }
                _ => Err("only a player can be kicked"),
            },
            MatchState::Ended => Err("the match has ended"),
        }
    }

    /// Bans every member of a setup or running match whom `banned` names
    /// by player id or address, as `admin_kick` does; answers how many.
    pub fn admin_sweep(
        self: &Arc<Self>,
        banned: impl Fn(&str, Option<std::net::IpAddr>) -> bool,
    ) -> usize {
        let hosted: Vec<(MatchId, Arc<Match>)> = {
            let inner = self.inner.lock().unwrap();
            inner
                .matches
                .iter()
                .map(|(id, found)| (*id, Arc::clone(found)))
                .collect()
        };
        let mut swept = 0;
        for (id, found) in hosted {
            if found.state() == MatchState::Ended {
                continue;
            }
            for member in found.seats.admin_members() {
                let index = member.id;
                // The admin's own seat stays, whatever a ban names.
                if member.banned || member.admin || !banned(&member.cookie, member.ip) {
                    continue;
                }
                match self.admin_kick(id, index, true) {
                    Ok(()) => swept += 1,
                    Err(reason) => {
                        println!("match {id}: ban of member {index} not applied: {reason}")
                    }
                }
            }
        }
        swept
    }

    /// Every setup and running match with its members, for the admin page
    /// (D55); `banned` marks the members a server-wide ban names.
    pub fn admin_json(
        &self,
        banned: impl Fn(&str, Option<std::net::IpAddr>) -> bool,
    ) -> Vec<Value> {
        let hosted: Vec<(MatchId, Arc<Match>, Option<usize>)> = {
            let inner = self.inner.lock().unwrap();
            inner
                .order
                .iter()
                .rev()
                .filter_map(|id| Some((*id, Arc::clone(inner.matches.get(id)?), inner.queued(*id))))
                .collect()
        };
        let mut matches = Vec::new();
        for (id, found, queued) in hosted {
            let state = match found.state() {
                MatchState::Setup if queued.is_some() => "queued",
                MatchState::Setup => "setup",
                MatchState::Running => "running",
                MatchState::Ended => continue,
            };
            let map = match found.state() {
                MatchState::Setup => found.room.lobby_info().and_then(|(map, _, _)| map.name),
                _ => found.play.lobby_info().and_then(|map| map.name),
            };
            let members: Vec<Value> = found
                .seats
                .admin_members()
                .into_iter()
                .map(|member| {
                    json!({
                        "name": member.nickname.as_str(),
                        "player": member.player,
                        "host": member.host,
                        "present": member.present,
                        "banned": member.banned,
                        "server_banned": banned(&member.cookie, member.ip),
                        "account": member.account,
                        "id": member.cookie,
                        "index": member.id,
                        "ip": member.ip.map(|ip| ip.to_string()),
                    })
                })
                .collect();
            matches.push(json!({
                "id": id.to_string(),
                "state": state,
                "demo": found.demo,
                "map": map,
                "elapsed": found.game_time().as_secs(),
                "wall": found.wall_time().map(|wall| wall.as_secs()),
                "sim_micros": found.hub.sim_micros(),
                "engine": found.hub.engine_pid().map(|pid| json!({
                    "load": crate::engine_load::load(pid),
                    "rss": crate::engine_load::rss(pid),
                })),
                "turn_ms": TURN_LENGTH.as_millis(),
                "observers": found.hub.observer_count(),
                "members": members,
            }));
        }
        matches
    }

    /// Refuses new games and closes the open setups (D22); answers how many
    /// matches are still running.
    pub fn stop(&self) -> usize {
        let inner = &mut *self.inner.lock().unwrap();
        inner.stopping = true;
        let mut running = 0;
        let mut setups = Vec::new();
        for (id, found) in &inner.matches {
            match found.state() {
                MatchState::Setup => setups.push(*id),
                MatchState::Running => running += 1,
                MatchState::Ended => {}
            }
        }
        for id in setups {
            Self::close_in(inner, id, CloseReason::Stopping);
        }
        running
    }

    /// Blocks until every hosted match has ended and been released.
    pub fn wait_stopped(&self) {
        loop {
            let running: Vec<Arc<Match>> = {
                let inner = self.inner.lock().unwrap();
                inner
                    .matches
                    .values()
                    .filter(|found| found.state() == MatchState::Running)
                    .cloned()
                    .collect()
            };
            // Off the registry lock: stopping an engine runs `kill`.
            for found in &running {
                if found.demo {
                    found.play.end_for_stop();
                } else {
                    found.play.end_decided();
                }
            }
            if self.idle() {
                return;
            }
            std::thread::sleep(STOP_POLL);
        }
    }

    fn idle(&self) -> bool {
        let inner = self.inner.lock().unwrap();
        inner
            .matches
            .values()
            .all(|found| found.state() == MatchState::Ended && found.hub.settled())
    }

    /// At exit: no engine may outlive the server.
    pub fn kill_all(&self) {
        let inner = self.inner.lock().unwrap();
        for found in inner.matches.values() {
            if found.state() == MatchState::Running {
                observer::kill_recorded(&found.socket);
            }
        }
    }
}

/// Serves the one connection of a match's engine, then removes the socket.
fn feed_match(
    listener: UnixListener,
    hub: &Arc<Hub>,
    play: &Arc<Play>,
    engine_done: &AtomicBool,
    socket: &str,
) {
    // Polled: an engine that dies before connecting would leave a blocking
    // accept waiting for good.
    let stream = loop {
        match listener.accept() {
            Ok((stream, _)) => break Some(stream),
            Err(error) if error.kind() == ErrorKind::WouldBlock => {
                if engine_done.load(Ordering::SeqCst) {
                    break None;
                }
                std::thread::sleep(ACCEPT_POLL);
            }
            Err(error) => {
                eprintln!("accept failed on {socket}: {error}");
                break None;
            }
        }
    };
    if let Some(stream) = stream {
        let _ = stream.set_nonblocking(false);
        println!("match {socket} observer connected");
        hub.start_feed();
        play.set_uplink(stream.try_clone().ok());
        let served = crate::serve(stream, hub, Some(play));
        play.set_uplink(None);
        match served {
            Ok(()) => println!("match {socket} observer disconnected"),
            Err(error) => eprintln!("match {socket} observer feed failed: {error}"),
        }
        // Whether the host quit, the game was won or the observer died,
        // this match gets no more turns.
        hub.end_match();
    }
    let _ = crate::remove_stale_socket(socket);
}
