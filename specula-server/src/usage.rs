//! How the broadcast is used, for the operator's `/stats`. Usage logging
//! deliberately does not record addresses: a visitor is a random id in the
//! `sv` cookie, set on the first page load, and nothing else about the
//! visitor is kept here.
//!
//! The `sv` cookie only holds a player's seat. Its id goes into the log only
//! for a visitor who allowed it (the `sc` cookie, set by `/consent`); for
//! everyone else the visitor field is `-`, and the events that make no sense
//! without a visitor (`join`, `played`, `drop`, `back`) are not written.
//!
//! Every event is a line of the month's `events-YYYY-MM.log`, tab separated:
//! `<unix seconds> <kind> <visitor or -> <fields...>`:
//!
//! - `page <page> <referrer host or ->`: a page load.
//! - `live <seconds>`: a closed `/ws` stream, the line written at its end.
//! - `replay <match id>`: a stored match opened.
//! - `beat <seconds> <mode> <renderer> <fps> <cpu ms> <gpu ms> <settings>`:
//!   the client's heartbeat while it is shown, `-` for what it did not
//!   measure.
//! - `fail <reason>`: the client's renderer could not start.
//! - `boot <outcome> <stage> <total ms> <stages> <wasm kbps> <wasm>
//!   <asset bytes> <asset kbps> <renderer> <mode> <hidden> <stall ms>
//!   <device> <error>`: the game page's load report (`speculaBoot` in
//!   `index.html`).
//! - `setup <match id>`: someone opened a setup (New game).
//! - `join <match id>`: someone joined a setup, the host's own page too,
//!   once per match.
//! - `start <match id>`: the host launched the game.
//! - `played <match id> <seconds> <1 if the game was over>`: a seated
//!   page's game socket closed, after that many seconds open.
//! - `drop <match id>` / `back <match id> <seconds away>`: that socket
//!   closed while the game ran, and a seat's socket opened again.
//! - `end <match id> <reason>`: the match's engine is gone; no visitor.
//!
//! The report reads the kept months each time: it survives restarts with no
//! state of its own, and `[usage] keep_months` bounds what it reads.

use std::cmp::Reverse;
use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::collections::HashMap;
use std::collections::HashSet;
use std::collections::VecDeque;
use std::fmt::Write as _;
use std::fs;
use std::fs::File;
use std::fs::OpenOptions;
use std::hash::BuildHasher;
use std::hash::RandomState;
use std::io;
use std::io::Read;
use std::io::Write;
use std::net::IpAddr;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;
use std::time::Duration;
use std::time::Instant;
use std::time::SystemTime;

use rocket::Request;
use rocket::http::Cookie;
use rocket::http::CookieJar;
use rocket::http::SameSite;
use rocket::request::FromRequest;
use rocket::request::Outcome;

use crate::admin::Admin;
use crate::admin::Gate;
use crate::limit::Limiter;
use crate::play::Play;

const LOG_PREFIX: &str = "events-";
const LOG_SUFFIX: &str = ".log";
/// The single log of older versions, renamed to its month on start.
const LEGACY_LOG: &str = "events.log";
/// The longest real beat line is about 700 B, so a bigger body is not a
/// page of ours and is dropped before it can fill the disk.
const BEAT_BODY_MAX: usize = 2048;
const BEACON_WINDOW: Duration = Duration::from_secs(60);
const COOKIE: &str = "sv";
/// "1": the visitor allowed usage logging, "0": declined.
const CONSENT_COOKIE: &str = "sc";
/// About as long as a browser keeps a cookie anyway.
const COOKIE_DAYS: i64 = 400;
const DAY: u64 = 86_400;
const WEEK: u64 = 7 * DAY;
/// Shorter streams are a page that failed or was left at once.
const VIEWER_MIN_LIVE_SECS: u64 = 10;
/// Twice the client's beat interval.
const ACTIVE_SECS: u64 = 120;
/// A beat longer than its interval allows is not believed past this.
const MAX_BEAT_SECS: u64 = 600;
const DAILY_ROWS: u64 = 14;
const MAX_FIELD: usize = 4096;
const FEEDBACK_LOG: &str = "feedback.log";
const SHOTS_DIR: &str = "shots";
const FEEDBACK_TEXT_CHARS: usize = 2000;
const FEEDBACK_SHARE_CHARS: usize = 200;
pub const FEEDBACK_HEADER_MAX: usize = 8192;
/// The u32 LE length that starts a feedback body.
pub const FEEDBACK_LENGTH_PREFIX: usize = std::mem::size_of::<u32>();
const FEEDBACK_FIELDS: usize = 7; // time, visitor, page, match, contact, shot, text
const JPEG_SOI: [u8; 3] = [0xff, 0xd8, 0xff]; // JPEG start-of-image marker
const BEAT_SECONDS: usize = 0; // beat line fields, matching beat()
const BEAT_MODE: usize = 1;
const BEAT_RENDERER: usize = 2;
const BEAT_FPS: usize = 3;
const BEAT_CPU: usize = 4;
const BEAT_GPU: usize = 5;
const BEAT_SETTINGS: usize = 6;
const PLAYED_OVER: usize = 2; // played line over flag field
const PLAYED_MINUTES: [u64; 5] = [1, 2, 5, 30, 60]; // report played thresholds
const STAYED_MINUTES: [u64; 4] = [1, 5, 15, 60]; // funnel stayed thresholds
const SPREAD_PERCENTILES: [f64; 3] = [0.1, 0.5, 0.9]; // frame time spread
const LABEL_WIDTH: usize = 28; // report table label column
const COLUMN_WIDTH: usize = 10; // report table numeric columns

/// The open log and its month, as year * 12 + month - 1.
struct MonthLog {
    month: i64,
    file: File,
}

#[derive(Clone, PartialEq, Eq, Hash)]
enum BeaconKey {
    Ip(IpAddr),
    All,
}

fn month_now() -> i64 {
    let (year, month, _) = civil_from_days(unix_now() / DAY);
    year * 12 + month - 1
}

fn month_name(month: i64) -> String {
    format!(
        "{LOG_PREFIX}{:04}-{:02}{LOG_SUFFIX}",
        month.div_euclid(12),
        month.rem_euclid(12) + 1
    )
}

fn parse_month(name: &str) -> Option<i64> {
    let stem = name.strip_prefix(LOG_PREFIX)?.strip_suffix(LOG_SUFFIX)?;
    let (year, month) = stem.split_once('-')?;
    if year.len() != 4 || month.len() != 2 {
        return None;
    }
    let (year, month) = (year.parse::<i64>().ok()?, month.parse::<i64>().ok()?);
    (1..=12).contains(&month).then_some(year * 12 + month - 1)
}

fn open_month(dir: &Path, month: i64) -> io::Result<File> {
    OpenOptions::new()
        .create(true)
        .append(true)
        .open(dir.join(month_name(month)))
}

/// The kept months' files, oldest first.
fn month_files(dir: &Path) -> Vec<(i64, PathBuf)> {
    let mut files: Vec<(i64, PathBuf)> = fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|entry| {
            let month = parse_month(entry.file_name().to_str()?)?;
            Some((month, entry.path()))
        })
        .collect();
    files.sort();
    files
}

fn prune(dir: &Path, current: i64) {
    let keep = i64::from(crate::config::tuning().usage.keep_months);
    if keep == 0 {
        return;
    }
    for (month, path) in month_files(dir) {
        if month <= current - keep
            && let Err(error) = fs::remove_file(&path)
        {
            eprintln!("cannot delete {}: {error}", path.display());
        }
    }
}

pub struct Usage {
    dir: PathBuf,
    file: Mutex<MonthLog>,
    beacons: Mutex<Limiter<BeaconKey>>,
    /// Off: `/stats` is not served.
    stats: Gate,
    live: AtomicUsize,
    /// Screenshots in `shots/`, counted once at startup and on each write.
    shots: AtomicUsize,
    /// A stored match is counted once per visitor: the client polls the
    /// open match's info while it plays.
    replays: Mutex<HashSet<(String, String)>>,
    /// (visitor, match) pairs already logged as joined: the page asks to
    /// join again on every reconnect.
    joins: Mutex<HashSet<(String, String)>>,
    /// A seat whose game socket closed mid-game, until it opens again.
    dropped: Mutex<HashMap<(String, String), Instant>>,
    feedback_at: Mutex<HashMap<String, Instant>>,
    feedback_global: Mutex<VecDeque<Instant>>,
}

impl Usage {
    pub fn open(dir: PathBuf, key: Option<String>) -> io::Result<Self> {
        fs::create_dir_all(&dir)?;
        let legacy = dir.join(LEGACY_LOG);
        if let Ok(modified) = fs::metadata(&legacy).and_then(|meta| meta.modified()) {
            let secs = modified
                .duration_since(SystemTime::UNIX_EPOCH)
                .map_or(0, |since| since.as_secs());
            let (year, month, _) = civil_from_days(secs / DAY);
            let target = dir.join(month_name(year * 12 + month - 1));
            if target.exists() {
                eprintln!(
                    "{} stays: {} exists already",
                    legacy.display(),
                    target.display()
                );
            } else {
                fs::rename(&legacy, &target)?;
            }
        }
        let month = month_now();
        let file = open_month(&dir, month)?;
        prune(&dir, month);
        let shots = fs::read_dir(dir.join(SHOTS_DIR))
            .map(|entries| entries.flatten().count())
            .unwrap_or(0);
        Ok(Usage {
            dir,
            file: Mutex::new(MonthLog { month, file }),
            beacons: Mutex::new(Limiter::new(BEACON_WINDOW)),
            stats: Gate::new(key, "specula_stats", "/stats"),
            live: AtomicUsize::new(0),
            shots: AtomicUsize::new(shots),
            replays: Mutex::new(HashSet::new()),
            joins: Mutex::new(HashSet::new()),
            dropped: Mutex::new(HashMap::new()),
            feedback_at: Mutex::new(HashMap::new()),
            feedback_global: Mutex::new(VecDeque::new()),
        })
    }

    pub fn summary(&self) -> String {
        format!(
            "usage logged to {}/{LOG_PREFIX}YYYY-MM{LOG_SUFFIX} ({} months kept), /stats {}",
            self.dir.display(),
            crate::config::tuning().usage.keep_months,
            if self.stats.on() {
                "served with --stats-key"
            } else {
                "off (no --stats-key)"
            }
        )
    }

    fn log(&self, kind: &str, visitor: &str, fields: &[&str]) {
        let mut line = format!("{}\t{kind}\t{}", unix_now(), clean(visitor));
        for field in fields {
            line.push('\t');
            line.push_str(&clean(field));
        }
        line.push('\n');
        // Usage is a side matter: a full disk must not take viewers down.
        let mut log = self.file.lock().unwrap();
        let month = month_now();
        if month != log.month {
            match open_month(&self.dir, month) {
                Ok(file) => {
                    *log = MonthLog { month, file };
                    prune(&self.dir, month);
                }
                Err(error) => eprintln!("cannot open the usage log: {error}"),
            }
        }
        if let Err(error) = log.file.write_all(line.as_bytes()) {
            eprintln!("cannot log usage: {error}");
        }
    }

    pub fn page(&self, cookies: &CookieJar<'_>, page: &str, referrer: &Referrer) {
        let visitor = visitor(cookies).unwrap_or_else(|| {
            let id = new_id();
            cookies.add(
                Cookie::build((COOKIE, id.clone()))
                    .max_age(rocket::time::Duration::days(COOKIE_DAYS))
                    .same_site(SameSite::Lax)
                    .http_only(true),
            );
            id
        });
        let logged = if consented(cookies) {
            visitor.as_str()
        } else {
            "-"
        };
        self.log(
            "page",
            logged,
            &[page, referrer.0.as_deref().unwrap_or("-")],
        );
    }

    /// Held for as long as a `/ws` stream is open.
    pub fn watch(self: &Arc<Self>, cookies: &CookieJar<'_>) -> Watch {
        self.live.fetch_add(1, Ordering::Relaxed);
        Watch {
            usage: Arc::clone(self),
            visitor: logged_visitor(cookies),
            start: Instant::now(),
        }
    }

    pub fn replay(&self, cookies: &CookieJar<'_>, match_id: &str) {
        let seen = visitor(cookies).unwrap_or_else(|| "-".to_string());
        if self
            .replays
            .lock()
            .unwrap()
            .insert((seen, match_id.to_string()))
        {
            self.log("replay", &logged_visitor(cookies), &[match_id]);
        }
    }

    /// `visitor` is None for one who did not allow usage logging.
    pub fn setup(&self, visitor: Option<&str>, match_id: &str) {
        self.log("setup", visitor.unwrap_or("-"), &[match_id]);
    }

    pub fn join(&self, visitor: Option<&str>, match_id: &str) {
        let Some(visitor) = visitor else {
            return;
        };
        let key = (visitor.to_string(), match_id.to_string());
        if self.joins.lock().unwrap().insert(key) {
            self.log("join", visitor, &[match_id]);
        }
    }

    pub fn start(&self, visitor: Option<&str>, match_id: &str) {
        self.log("start", visitor.unwrap_or("-"), &[match_id]);
    }

    pub fn end(&self, match_id: &str, reason: &str) {
        self.log("end", "-", &[match_id, reason]);
    }

    /// Held for as long as a seated page's game socket is open; `visitor` is
    /// None for one who did not allow usage logging.
    pub fn seat(
        self: &Arc<Self>,
        visitor: Option<&str>,
        match_id: &str,
        play: Arc<Play>,
    ) -> Option<SeatWatch> {
        let visitor = visitor?;
        let key = (visitor.to_string(), match_id.to_string());
        let away = self.dropped.lock().unwrap().remove(&key);
        if let Some(since) = away {
            let seconds = since.elapsed().as_secs().to_string();
            self.log("back", visitor, &[match_id, &seconds]);
        }
        Some(SeatWatch {
            usage: Arc::clone(self),
            visitor: key.0,
            match_id: key.1,
            play,
            start: Instant::now(),
        })
    }

    /// The visitor's answer to the cookie notice.
    pub fn set_consent(&self, cookies: &CookieJar<'_>, allow: bool) {
        cookies.add(
            Cookie::build((CONSENT_COOKIE, if allow { "1" } else { "0" }))
                .max_age(rocket::time::Duration::days(COOKIE_DAYS))
                .same_site(SameSite::Lax)
                .http_only(true),
        );
    }

    /// Checks a feedback post before its body is read, so that refused posts
    /// are never buffered. It takes the rate slot here, and the slot is spent
    /// whatever the body turns out to be: refunding it would let bad bodies be
    /// read for free.
    pub fn feedback_admit(&self, cookies: &CookieJar<'_>) -> Result<(), &'static str> {
        let visitor = visitor(cookies).ok_or("no visitor cookie")?;
        let limits = &crate::config::tuning().feedback;
        let log_path = self.dir.join(FEEDBACK_LOG);
        if fs::metadata(&log_path).is_ok_and(|meta| meta.len() > limits.log_max_bytes) {
            return Err("feedback is full");
        }
        {
            let mut last = self.feedback_at.lock().unwrap();
            let now = Instant::now();
            if last
                .get(&visitor)
                .is_some_and(|at| at.elapsed().as_secs() < limits.gap_secs)
            {
                return Err("wait a little before sending more");
            }
            let mut all = self.feedback_global.lock().unwrap();
            while all
                .front()
                .is_some_and(|at| at.elapsed().as_secs() >= limits.global_window_secs)
            {
                all.pop_front();
            }
            if all.len() >= limits.global_max {
                return Err("too much feedback just now, try again later");
            }
            all.push_back(now);
            last.retain(|_, at| at.elapsed().as_secs() < limits.gap_secs);
            last.insert(visitor.clone(), now);
        }
        Ok(())
    }

    /// A feedback form's body: a u32 LE length, that many bytes of JSON
    /// (`text`, `contact`, `page`, `match`), then an optional JPEG. A plain
    /// body rather than a multipart form, which would need a parser.
    /// Callers run `feedback_admit` first.
    pub fn feedback(&self, visitor: &str, body: &[u8]) -> Result<(), &'static str> {
        let length = body
            .get(..FEEDBACK_LENGTH_PREFIX)
            .and_then(|bytes| <[u8; FEEDBACK_LENGTH_PREFIX]>::try_from(bytes).ok())
            .map(|bytes| u32::from_le_bytes(bytes) as usize)
            .filter(|length| *length <= FEEDBACK_HEADER_MAX)
            .ok_or("bad feedback")?;
        let header: serde_json::Value = body
            .get(FEEDBACK_LENGTH_PREFIX..FEEDBACK_LENGTH_PREFIX + length)
            .and_then(|bytes| serde_json::from_slice(bytes).ok())
            .ok_or("bad feedback")?;
        let field = |name: &str, chars: usize| -> String {
            header[name]
                .as_str()
                .unwrap_or("")
                .chars()
                .take(chars)
                .collect()
        };
        let text = field("text", FEEDBACK_TEXT_CHARS);
        if text.trim().is_empty() {
            return Err("empty feedback");
        }
        let image = &body[FEEDBACK_LENGTH_PREFIX + length..];
        let limits = &crate::config::tuning().feedback;
        let log_path = self.dir.join(FEEDBACK_LOG);
        let at = unix_now();
        let mut shot = "-".to_string();
        let jpeg = image.len() <= limits.shot_max_bytes && image.starts_with(&JPEG_SOI);
        let dir = self.dir.join(SHOTS_DIR);
        if jpeg
            && fs::create_dir_all(&dir).is_ok()
            && self.shots.load(Ordering::Relaxed) < limits.shots_max
        {
            let name = format!("{at}-{}.jpg", new_id());
            if fs::write(dir.join(&name), image).is_ok() {
                shot = name;
                self.shots.fetch_add(1, Ordering::Relaxed);
            }
        }
        // A newline would split the line; the report turns this back.
        let text = text.replace('\n', "\\n");
        let line = format!(
            "{at}\t{}\t{}\t{}\t{}\t{shot}\t{}\n",
            visitor,
            clean(&field("page", FEEDBACK_SHARE_CHARS)),
            clean(&field("match", FEEDBACK_SHARE_CHARS)),
            clean(&field("contact", FEEDBACK_SHARE_CHARS)),
            clean(&text),
        );
        OpenOptions::new()
            .create(true)
            .append(true)
            .open(&log_path)
            .and_then(|mut file| file.write_all(line.as_bytes()))
            .map_err(|error| {
                eprintln!("cannot log feedback: {error}");
                "cannot save feedback"
            })
    }

    /// The newest feedback first, for the operator.
    pub fn feedback_report(&self) -> String {
        let text = fs::read_to_string(self.dir.join(FEEDBACK_LOG)).unwrap_or_default();
        let mut out = String::new();
        let lines: Vec<&str> = text.lines().collect();
        let _ = writeln!(out, "{} feedback, newest first\n", lines.len());
        for line in lines
            .iter()
            .rev()
            .take(crate::config::tuning().feedback.shown)
        {
            let parts: Vec<&str> = line.splitn(FEEDBACK_FIELDS, '\t').collect();
            let [at, visitor, page, match_id, contact, shot, text] = parts.as_slice() else {
                continue;
            };
            let at = at.parse().map_or(String::new(), format_time);
            let _ = writeln!(
                out,
                "{at} UTC visitor {visitor} page {page} match {match_id} contact {contact}"
            );
            if *shot != "-" {
                let _ = writeln!(out, "  screenshot: /stats/shot/{shot}");
            }
            let _ = writeln!(out, "  {}\n", text.replace("\\n", "\n  "));
        }
        out
    }

    /// The file of a stored screenshot, by name.
    pub fn shot_path(&self, name: &str) -> Option<PathBuf> {
        let plain = !name.starts_with('.')
            && name
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b"-_.".contains(&byte));
        plain.then(|| self.dir.join(SHOTS_DIR).join(name))
    }

    /// The body of a `/beat` beacon, as `usage.rs` in the client writes it.
    pub fn beat(&self, cookies: &CookieJar<'_>, ip: Option<IpAddr>, body: &str) {
        if visitor(cookies).is_none() || body.len() > BEAT_BODY_MAX {
            return;
        }
        let limits = &crate::config::tuning().usage;
        let mut keys = vec![(BeaconKey::All, limits.beacons_per_min)];
        if let Some(ip) = ip {
            keys.push((
                BeaconKey::Ip(crate::admin::subscriber(ip)),
                limits.beacons_per_ip,
            ));
        }
        if !self.beacons.lock().unwrap().allow(&keys, Instant::now()) {
            return;
        }
        let visitor = logged_visitor(cookies);
        let fields: Vec<&str> = body.trim_end().split('\t').collect();
        match fields.as_slice() {
            ["beat", seconds, mode, renderer, fps, cpu, gpu, settings] => {
                let Ok(seconds) = seconds.parse::<u64>() else {
                    return;
                };
                crate::metrics::beat(renderer);
                let seconds = seconds.min(MAX_BEAT_SECS).to_string();
                self.log(
                    "beat",
                    &visitor,
                    &[&seconds, mode, renderer, fps, cpu, gpu, settings],
                );
            }
            ["fail", reason] => {
                crate::metrics::render_failed();
                self.log("fail", &visitor, &[reason]);
            }
            // The game page's load report (`speculaBoot` in index.html).
            [
                "boot",
                outcome,
                stage,
                total_ms,
                stages,
                wasm_kbps,
                wasm,
                asset_bytes,
                asset_kbps,
                renderer,
                mode,
                hidden,
                stall_ms,
                device,
                error,
            ] => {
                let positive = |text: &str| {
                    text.parse::<f64>()
                        .ok()
                        .filter(|value| value.is_finite() && *value > 0.0)
                };
                crate::metrics::boot(
                    outcome,
                    stage,
                    renderer,
                    positive(total_ms).map(|ms| ms / 1000.0),
                    positive(wasm_kbps),
                );
                self.log(
                    "boot",
                    &visitor,
                    &[
                        outcome,
                        stage,
                        total_ms,
                        stages,
                        wasm_kbps,
                        wasm,
                        asset_bytes,
                        asset_kbps,
                        renderer,
                        mode,
                        hidden,
                        stall_ms,
                        device,
                        error,
                    ],
                );
            }
            _ => {}
        }
    }

    /// Whether the cookie holds a live stats session.
    pub fn authorized(&self, cookies: &CookieJar<'_>) -> bool {
        self.stats.authorized(cookies)
    }

    pub fn stats_on(&self) -> bool {
        self.stats.on()
    }

    /// Posts the stats key; true if the session cookie was set.
    pub fn login(
        &self,
        admin: &Admin,
        ip: Option<IpAddr>,
        given: &str,
        cookies: &CookieJar<'_>,
    ) -> bool {
        self.stats.login(admin, ip, given, cookies)
    }

    pub fn report(&self) -> String {
        let mut text = String::new();
        let mut since = None;
        // Appends are single write_all calls on O_APPEND files, so a reader
        // only has to drop a last line that has no newline yet.
        let mut result = Ok(());
        for (month, path) in month_files(&self.dir) {
            since.get_or_insert(month);
            result = File::open(&path)
                .and_then(|mut file| file.read_to_string(&mut text))
                .map(|_| ());
            if result.is_err() {
                break;
            }
        }
        if let Err(error) = result {
            return format!("cannot read the usage logs: {error}\n");
        }
        if !text.ends_with('\n') {
            let keep = text.rfind('\n').map_or(0, |at| at + 1);
            text.truncate(keep);
        }
        let since = since.map(|month| {
            format!(
                "{:04}-{:02}",
                month.div_euclid(12),
                month.rem_euclid(12) + 1
            )
        });
        report(
            &text,
            unix_now(),
            self.live.load(Ordering::Relaxed),
            since.as_deref(),
        )
    }
}

/// Held for as long as a seated page's game socket is open.
pub struct SeatWatch {
    usage: Arc<Usage>,
    visitor: String,
    match_id: String,
    play: Arc<Play>,
    start: Instant,
}

impl Drop for SeatWatch {
    fn drop(&mut self) {
        let seconds = self.start.elapsed().as_secs().to_string();
        let over = !self.play.game_running();
        self.usage.log(
            "played",
            &self.visitor,
            &[&self.match_id, &seconds, if over { "1" } else { "0" }],
        );
        if !over {
            self.usage.dropped.lock().unwrap().insert(
                (self.visitor.clone(), self.match_id.clone()),
                Instant::now(),
            );
            self.usage.log("drop", &self.visitor, &[&self.match_id]);
        }
    }
}

pub struct Watch {
    usage: Arc<Usage>,
    visitor: String,
    start: Instant,
}

impl Drop for Watch {
    fn drop(&mut self) {
        self.usage.live.fetch_sub(1, Ordering::Relaxed);
        let seconds = self.start.elapsed().as_secs().to_string();
        self.usage.log("live", &self.visitor, &[&seconds]);
    }
}

/// The host of the page a visitor came from, if another site.
pub struct Referrer(Option<String>);

#[rocket::async_trait]
impl<'r> FromRequest<'r> for Referrer {
    type Error = ();

    async fn from_request(request: &'r Request<'_>) -> Outcome<Self, ()> {
        let host = |url: &str| {
            let rest = url.split_once("://").map_or(url, |(_, rest)| rest);
            let host = rest.split(['/', '?', '#']).next().unwrap_or("");
            host.strip_prefix("www.")
                .unwrap_or(host)
                .to_ascii_lowercase()
        };
        let own = request.headers().get_one("Host").map(host);
        let referrer = request
            .headers()
            .get_one("Referer")
            .map(host)
            .filter(|referrer| !referrer.is_empty() && Some(referrer) != own.as_ref());
        Outcome::Success(Referrer(referrer))
    }
}

/// Whether the visitor allowed usage logging.
pub fn consented(cookies: &CookieJar<'_>) -> bool {
    cookies
        .get(CONSENT_COOKIE)
        .is_some_and(|cookie| cookie.value() == "1")
}

/// The visitor id for the log: `-` unless they allowed it.
pub(crate) fn logged_visitor(cookies: &CookieJar<'_>) -> String {
    visitor(cookies)
        .filter(|_| consented(cookies))
        .unwrap_or_else(|| "-".to_string())
}

/// The visitor id, which also binds a player's seat (`play.rs`).
pub fn visitor(cookies: &CookieJar<'_>) -> Option<String> {
    let value = cookies.get(COOKIE)?.value();
    (value.len() == 16 && value.bytes().all(|byte| byte.is_ascii_hexdigit()))
        .then(|| value.to_string())
}

fn new_id() -> String {
    let mut bytes = [0; 8];
    let random = File::open("/dev/urandom").and_then(|mut file| file.read_exact(&mut bytes));
    if random.is_err() {
        // Still unique enough to tell visitors apart.
        let state = RandomState::new();
        bytes = state.hash_one(SystemTime::now()).to_le_bytes();
    }
    format!("{:016x}", u64::from_le_bytes(bytes))
}

fn clean(field: &str) -> String {
    field
        .chars()
        .take(MAX_FIELD)
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect()
}

fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map_or(0, |since| since.as_secs())
}

struct Event<'a> {
    at: u64,
    kind: &'a str,
    /// None for a visitor without the cookie.
    visitor: Option<&'a str>,
    fields: Vec<&'a str>,
}

fn parse(text: &str) -> Vec<Event<'_>> {
    text.lines()
        .filter_map(|line| {
            let mut parts = line.split('\t');
            let at = parts.next()?.parse().ok()?;
            let kind = parts.next()?;
            let visitor = parts.next()?;
            Some(Event {
                at,
                kind,
                visitor: (visitor != "-").then_some(visitor),
                fields: parts.collect(),
            })
        })
        .collect()
}

fn number(field: Option<&&str>) -> Option<f64> {
    field?.parse().ok()
}

/// The seconds an event adds to the time watched, and whether it makes its
/// visitor a viewer.
fn watched(event: &Event) -> Option<(u64, bool)> {
    let seconds = number(event.fields.first())? as u64;
    match event.kind {
        "live" => Some((seconds, seconds >= VIEWER_MIN_LIVE_SECS)),
        "beat" => Some((seconds, true)),
        _ => None,
    }
}

#[derive(Default)]
struct Period {
    page_loads: u64,
    page_visitors: HashSet<String>,
    viewers: HashSet<String>,
    new_viewers: u64,
    live_secs: u64,
    beat_secs: u64,
    replays: u64,
    fails: u64,
    /// Stream start and end, for the peak.
    streams: Vec<(u64, u64)>,
    setup_hosts: HashSet<String>,
    /// Joined someone else's setup.
    guests: HashSet<String>,
    started: HashSet<String>,
    /// Seconds a seat's game socket was open, by (visitor, match).
    played: HashMap<(String, String), u64>,
    /// Seats still connected when the game was over.
    stayed: HashSet<(String, String)>,
    ended: BTreeMap<String, u64>,
    drops: u64,
    backs: u64,
}

impl Period {
    fn add(
        &mut self,
        event: &Event,
        first_seen: &HashMap<&str, u64>,
        hosts: &HashMap<&str, &str>,
        from: u64,
    ) {
        let visitor = event.visitor;
        match event.kind {
            "page" => {
                self.page_loads += 1;
                if let Some(visitor) = visitor {
                    self.page_visitors.insert(visitor.to_string());
                }
            }
            "replay" => self.replays += 1,
            "fail" => self.fails += 1,
            "setup" => {
                if let Some(visitor) = visitor {
                    self.setup_hosts.insert(visitor.to_string());
                }
            }
            "join" => {
                if let (Some(visitor), Some(id)) = (visitor, event.fields.first())
                    && hosts.get(id) != Some(&visitor)
                {
                    self.guests.insert(visitor.to_string());
                }
            }
            "start" => {
                if let Some(id) = event.fields.first() {
                    self.started.insert((*id).to_string());
                }
            }
            "played" => {
                if let (Some(visitor), Some(id), Some(seconds)) =
                    (visitor, event.fields.first(), number(event.fields.get(1)))
                {
                    let key = (visitor.to_string(), (*id).to_string());
                    if event.fields.get(PLAYED_OVER) == Some(&"1") {
                        self.stayed.insert(key.clone());
                    }
                    *self.played.entry(key).or_default() += seconds as u64;
                }
            }
            "drop" => self.drops += 1,
            "back" => self.backs += 1,
            "end" => {
                let reason = event.fields.get(1).copied().unwrap_or("?");
                *self.ended.entry(reason.to_string()).or_default() += 1;
            }
            _ => {}
        }
        if let Some((seconds, viewer)) = watched(event) {
            if event.kind == "live" {
                self.live_secs += seconds;
                self.streams
                    .push((event.at.saturating_sub(seconds), event.at));
            } else {
                self.beat_secs += seconds;
            }
            if viewer
                && let Some(visitor) = visitor
                && self.viewers.insert(visitor.to_string())
                && first_seen.get(visitor).is_some_and(|first| *first >= from)
            {
                self.new_viewers += 1;
            }
        }
    }

    /// The most streams open at once, and when.
    fn peak(&self) -> (usize, u64) {
        let mut edges: Vec<(u64, i32)> = Vec::new();
        for (start, end) in &self.streams {
            edges.push((*start, 1));
            edges.push((*end, -1));
        }
        // Ends before starts at the same second: a reconnect is one viewer.
        edges.sort_unstable_by_key(|(at, step)| (*at, *step));
        let (mut open, mut peak, mut peak_at) = (0, 0, 0);
        for (at, step) in edges {
            open += step;
            if open > peak {
                peak = open;
                peak_at = at;
            }
        }
        (peak as usize, peak_at)
    }
}

fn report(text: &str, now: u64, live_now: usize, since: Option<&str>) -> String {
    let events = parse(text);
    let mut first_seen: HashMap<&str, u64> = HashMap::new();
    for event in &events {
        if let Some((_, true)) = watched(event)
            && let Some(visitor) = event.visitor
        {
            first_seen.entry(visitor).or_insert(event.at);
        }
    }
    // Who opened each setup, so its host is not counted as a guest.
    let mut hosts: HashMap<&str, &str> = HashMap::new();
    for event in &events {
        if event.kind == "setup"
            && let (Some(visitor), Some(id)) = (event.visitor, event.fields.first())
        {
            hosts.insert(id, visitor);
        }
    }
    let today_from = now - now % DAY;
    let week_from = now.saturating_sub(WEEK);
    let mut today = Period::default();
    let mut week = Period::default();
    let mut total = Period::default();
    let first_day = (now / DAY).saturating_sub(DAILY_ROWS - 1);
    let mut days: BTreeMap<u64, Period> = BTreeMap::new();
    for event in &events {
        total.add(event, &first_seen, &hosts, 0);
        if event.at >= week_from {
            week.add(event, &first_seen, &hosts, week_from);
        }
        if event.at >= today_from {
            today.add(event, &first_seen, &hosts, today_from);
        }
        let day = event.at / DAY;
        if day >= first_day {
            days.entry(day)
                .or_default()
                .add(event, &first_seen, &hosts, day * DAY);
        }
    }

    let mut out = String::new();
    let active: HashSet<&str> = events
        .iter()
        .filter(|event| event.kind == "beat" && event.at + ACTIVE_SECS >= now)
        .filter_map(|event| event.visitor)
        .collect();
    let _ = writeln!(out, "now {} UTC", format_time(now));
    if let Some(since) = since {
        let _ = writeln!(out, "log kept from {since}");
    }
    let _ = writeln!(
        out,
        "watching now: {live_now} live streams open, {} visitors active in the last {} s",
        active.len(),
        ACTIVE_SECS
    );
    let _ = writeln!(out);

    let _ = writeln!(
        out,
        "{:<label_width$}{:>column_width$}{:>column_width$}{:>column_width$}",
        "",
        "today",
        "7 days",
        "total",
        label_width = LABEL_WIDTH,
        column_width = COLUMN_WIDTH
    );
    let periods = [&today, &week, &total];
    let row = |out: &mut String, label: &str, value: &dyn Fn(&Period) -> String| {
        let _ = write!(out, "{label:<width$}", width = LABEL_WIDTH);
        for period in periods {
            let _ = write!(out, "{:>width$}", value(period), width = COLUMN_WIDTH);
        }
        let _ = writeln!(out);
    };
    row(&mut out, "page loads", &|p| p.page_loads.to_string());
    row(&mut out, "visitors (page loaded)", &|period| {
        period.page_visitors.len().to_string()
    });
    row(&mut out, "viewers (watched)", &|period| {
        period.viewers.len().to_string()
    });
    row(&mut out, "new viewers", &|p| p.new_viewers.to_string());
    row(&mut out, "minutes watched (shown)", &|period| {
        minutes(period.beat_secs).to_string()
    });
    row(&mut out, "minutes of live streams", &|period| {
        minutes(period.live_secs).to_string()
    });
    row(&mut out, "stored matches opened", &|period| {
        period.replays.to_string()
    });
    row(&mut out, "renderer failed", &|p| p.fails.to_string());
    row(&mut out, "peak live streams", &|p| p.peak().0.to_string());
    let _ = writeln!(
        out,
        "  (minutes shown: the page visible; live streams: open, also in background tabs)"
    );
    let (peak, peak_at) = week.peak();
    if peak > 0 {
        let _ = writeln!(out, "7-day peak of {peak} at {} UTC", format_time(peak_at));
    }

    let _ = writeln!(out, "\nplaying (a player is a visitor with a seat)");
    row(&mut out, "opened a setup (hosts)", &|period| {
        period.setup_hosts.len().to_string()
    });
    row(&mut out, "joined a setup (guests)", &|period| {
        period.guests.len().to_string()
    });
    row(&mut out, "games started", &|p| p.started.len().to_string());
    row(&mut out, "players", &|p| players(p, 0).to_string());
    for minutes in PLAYED_MINUTES {
        row(&mut out, &format!("  played {minutes}+ min"), &|period| {
            players(period, minutes * 60).to_string()
        });
    }
    row(&mut out, "  still there at the end", &|period| {
        period
            .stayed
            .iter()
            .map(|(visitor, _)| visitor)
            .collect::<HashSet<_>>()
            .len()
            .to_string()
    });
    row(&mut out, "disconnects", &|p| p.drops.to_string());
    row(&mut out, "  came back", &|p| p.backs.to_string());
    row(&mut out, "  never came back", &|period| {
        period.drops.saturating_sub(period.backs).to_string()
    });
    let reasons: BTreeSet<&String> = total.ended.keys().collect();
    row(&mut out, "games ended", &|period| {
        period.ended.values().sum::<u64>().to_string()
    });
    for reason in reasons {
        row(&mut out, &format!("  {reason}"), &|period| {
            period.ended.get(reason).copied().unwrap_or(0).to_string()
        });
    }
    let _ = writeln!(
        out,
        "  (minutes: the game socket open, a pause counts; a reload is a disconnect that came back;\n   players, hosts and guests are only those who allowed usage logging, the game counts are all)\n"
    );
    let recent: Vec<&Event> = events
        .iter()
        .filter(|event| event.at >= week_from)
        .collect();
    funnel(&mut out, &recent);
    modes(&mut out, &recent);
    referrers(&mut out, &recent);
    renderers(&mut out, &recent);
    frame_times(&mut out, &recent);
    settings(&mut out, &recent);

    let _ = writeln!(out, "\nby day (UTC)");
    let _ = writeln!(
        out,
        "{:<12}{:>9}{:>9}{:>9}{:>9}{:>9}{:>7}",
        "", "visitors", "viewers", "new", "min seen", "min live", "peak"
    );
    for day in (first_day..=now / DAY).rev() {
        let empty = Period::default();
        let period = days.get(&day).unwrap_or(&empty);
        let _ = writeln!(
            out,
            "{:<12}{:>9}{:>9}{:>9}{:>9}{:>9}{:>7}",
            format_date(day),
            period.page_visitors.len(),
            period.viewers.len(),
            period.new_viewers,
            minutes(period.beat_secs),
            minutes(period.live_secs),
            period.peak().0
        );
    }
    out
}

/// The visitors who had a seat's game socket open for `secs` seconds in
/// one match.
fn players(period: &Period, secs: u64) -> usize {
    period
        .played
        .iter()
        .filter(|(_, seconds)| **seconds >= secs)
        .map(|((visitor, _), _)| visitor)
        .collect::<HashSet<_>>()
        .len()
}

fn heading(out: &mut String, title: &str) {
    let _ = writeln!(out, "\n{title}, last 7 days");
}

/// How far visitors got: loaded the page, saw the match, stayed.
fn funnel(out: &mut String, events: &[&Event]) {
    let mut loaded = HashSet::new();
    let mut seconds: HashMap<&str, u64> = HashMap::new();
    for event in events {
        let Some(visitor) = event.visitor else {
            continue;
        };
        if event.kind == "page" {
            loaded.insert(visitor);
        }
        if let Some((watched, viewer)) = watched(event)
            && viewer
        {
            *seconds.entry(visitor).or_default() += watched;
        }
    }
    heading(out, "funnel, by visitor");
    let _ = writeln!(out, "  loaded a page        {}", loaded.len());
    let _ = writeln!(out, "  watched              {}", seconds.len());
    for minutes in STAYED_MINUTES {
        let count = seconds
            .values()
            .filter(|seconds| **seconds >= minutes * 60)
            .count();
        let _ = writeln!(out, "  stayed {minutes:>2}+ min        {count}");
    }
}

fn modes(out: &mut String, events: &[&Event]) {
    let mut by_mode: BTreeMap<&str, u64> = BTreeMap::new();
    for event in events.iter().filter(|event| event.kind == "beat") {
        if let (Some(seconds), Some(mode)) = (
            number(event.fields.get(BEAT_SECONDS)),
            event.fields.get(BEAT_MODE),
        ) {
            *by_mode.entry(mode).or_default() += seconds as u64;
        }
    }
    heading(out, "minutes shown by mode");
    for (mode, seconds) in by_mode {
        let _ = writeln!(out, "  {mode:<20} {}", minutes(seconds));
    }
}

fn referrers(out: &mut String, events: &[&Event]) {
    let mut by_host: HashMap<&str, HashSet<&str>> = HashMap::new();
    for event in events.iter().filter(|event| event.kind == "page") {
        let host = match event.fields.get(1) {
            Some(&"-") | None => "(none)",
            Some(host) => host,
        };
        by_host
            .entry(host)
            .or_default()
            .insert(event.visitor.unwrap_or("-"));
    }
    let mut hosts: Vec<(&str, usize)> = by_host
        .into_iter()
        .map(|(host, visitors)| (host, visitors.len()))
        .collect();
    hosts.sort_unstable_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(b.0)));
    heading(out, "referrers, by visitor");
    for (host, count) in hosts {
        let _ = writeln!(out, "  {host:<32} {count}");
    }
}

/// Each viewer's last renderer, or the failure if none ever started.
fn renderers(out: &mut String, events: &[&Event]) {
    let mut last: HashMap<&str, &str> = HashMap::new();
    for event in events {
        let Some(visitor) = event.visitor else {
            continue;
        };
        match event.kind {
            "beat" => {
                if let Some(renderer) = event
                    .fields
                    .get(BEAT_RENDERER)
                    .filter(|renderer| **renderer != "-")
                {
                    last.insert(visitor, renderer);
                }
            }
            "fail" => {
                last.entry(visitor).or_insert("failed");
            }
            _ => {}
        }
    }
    let mut counts: BTreeMap<&str, usize> = BTreeMap::new();
    for renderer in last.values() {
        *counts.entry(renderer).or_default() += 1;
    }
    heading(out, "renderer, by visitor");
    for (renderer, count) in counts {
        let _ = writeln!(out, "  {renderer:<20} {count}");
    }
    let mut reasons: BTreeMap<&str, usize> = BTreeMap::new();
    for event in events.iter().filter(|event| event.kind == "fail") {
        *reasons
            .entry(event.fields.first().unwrap_or(&""))
            .or_default() += 1;
    }
    for (reason, count) in reasons {
        let _ = writeln!(out, "  failed x{count}: {reason}");
    }
}

/// Over viewers, each one's median of its beats, so a long session does
/// not outweigh many short ones.
fn frame_times(out: &mut String, events: &[&Event]) {
    // Renderer, then visitor, then fps, CPU and GPU samples.
    type Samples = [Vec<f64>; 3];
    let mut by_renderer: BTreeMap<&str, HashMap<&str, Samples>> = BTreeMap::new();
    for event in events.iter().filter(|event| event.kind == "beat") {
        let (Some(visitor), Some(renderer)) = (event.visitor, event.fields.get(BEAT_RENDERER))
        else {
            continue;
        };
        let samples = by_renderer
            .entry(renderer)
            .or_default()
            .entry(visitor)
            .or_default();
        for (index, field) in [BEAT_FPS, BEAT_CPU, BEAT_GPU].into_iter().enumerate() {
            if let Some(value) = number(event.fields.get(field)) {
                samples[index].push(value);
            }
        }
    }
    heading(out, "frame times, by visitor median (p10 / p50 / p90)");
    for (renderer, mut visitors) in by_renderer {
        if renderer == "-" {
            continue;
        }
        let mut medians: Samples = Default::default();
        for samples in visitors.values_mut() {
            for (index, values) in samples.iter_mut().enumerate() {
                values.sort_unstable_by(f64::total_cmp);
                if let Some(median) = percentile(values, 0.5) {
                    medians[index].push(median);
                }
            }
        }
        let _ = writeln!(out, "  {renderer}, {} visitors", visitors.len());
        for (label, mut values) in ["fps", "CPU ms", "GPU ms"].into_iter().zip(medians) {
            values.sort_unstable_by(f64::total_cmp);
            let spread = SPREAD_PERCENTILES
                .map(|p| percentile(&values, p).map_or("-".into(), |v| format!("{v:.1}")));
            let _ = writeln!(
                out,
                "    {label:<8} {:>7} {:>7} {:>7}   ({} visitors)",
                spread[0],
                spread[1],
                spread[2],
                values.len()
            );
        }
    }
}

fn percentile(sorted: &[f64], p: f64) -> Option<f64> {
    if sorted.is_empty() {
        return None;
    }
    let index = ((sorted.len() - 1) as f64 * p).round() as usize;
    Some(sorted[index])
}

/// Each viewer's last settings, as counts per value.
fn settings(out: &mut String, events: &[&Event]) {
    let mut last: HashMap<&str, &str> = HashMap::new();
    for event in events.iter().filter(|event| event.kind == "beat") {
        if let (Some(visitor), Some(settings)) = (event.visitor, event.fields.get(BEAT_SETTINGS))
            && !settings.is_empty()
        {
            last.insert(visitor, settings);
        }
    }
    let mut counts: BTreeMap<&str, BTreeMap<&str, usize>> = BTreeMap::new();
    for settings in last.values() {
        for pair in settings.split(' ') {
            if let Some((id, value)) = pair.split_once('=') {
                *counts.entry(id).or_default().entry(value).or_default() += 1;
            }
        }
    }
    heading(out, "settings, by visitor");
    for (id, values) in counts {
        let mut values: Vec<(&str, usize)> = values.into_iter().collect();
        values.sort_unstable_by_key(|(_, count)| Reverse(*count));
        let list: Vec<String> = values
            .iter()
            .map(|(value, count)| format!("{} {count}", if value.is_empty() { "-" } else { value }))
            .collect();
        let _ = writeln!(out, "  {id:<24} {}", list.join(", "));
    }
}

fn minutes(seconds: u64) -> u64 {
    (seconds + 30) / 60
}

fn format_time(unix: u64) -> String {
    let seconds = unix % DAY;
    format!(
        "{} {:02}:{:02}",
        format_date(unix / DAY),
        seconds / 3600,
        seconds % 3600 / 60
    )
}

fn format_date(days: u64) -> String {
    let (year, month, day) = civil_from_days(days);
    format!("{year:04}-{month:02}-{day:02}")
}

/// Days since 1970-01-01 as (year, month, day), after Howard Hinnant's
/// `civil_from_days`.
pub fn civil_from_days(days: u64) -> (i64, i64, i64) {
    let z = days as i64 + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    (year, month, day)
}
