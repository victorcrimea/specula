//! Challenges (CHALLENGE.md): a fixed setup that anyone plays from the
//! challenge's own page, `/<slug>`, ranked on a leaderboard there. The code
//! knows no challenge: each is a `[[challenge]]` of the config naming an
//! attributes file outside the repository, so the public source never
//! shows the map, the seed, the civs or the AI tuning.
//!
//! Play opens a setup the visitor hosts and sits in, with everything fixed
//! but what the challenge lets them change (`SetupLock`); Start then queues
//! it like any game. When its engine exits the registry hands the result
//! here, keyed by the seat's player id: the account's when signed in, else
//! the `sv` cookie's, which a later sign-in claims for the account (`/me`).
//! Only an account's results are ranked, unless accounts are off.
//!
//! Results live in the accounts SQLite file, next to the admin's bans, so
//! the nightly backup of that one file keeps them. Each owner's best match
//! is pinned against history eviction until `keep_days` after the end.

use std::collections::HashMap;
use std::collections::HashSet;
use std::net::IpAddr;
use std::path::Path;
use std::sync::Arc;
use std::sync::Mutex;
use std::time::Duration;
use std::time::SystemTime;

use rocket::State;
use rocket::http::CookieJar;
use rocket::http::Header;
use rocket::response::content::RawHtml;
use rocket::response::status::BadRequest;
use rusqlite::Connection;
use rusqlite::OptionalExtension;
use serde_json::Value;
use serde_json::json;

use crate::accounts::Accounts;
use crate::accounts::Player;
use crate::admin::Admin;
use crate::admin::AdminKey;
use crate::catalog::Catalog;
use crate::config::ChallengeSection;
use crate::feed::PLAYER_DEFEATED;
use crate::feed::PLAYER_WON;
use crate::history::History;
use crate::registry::MatchId;
use crate::registry::Registry;
use crate::settings::Choice;
use crate::settings::Settings;
use crate::settings::gamesetup::Change;
use crate::setup::SetupLock;
use crate::usage;
use crate::usage::Referrer;
use crate::usage::Usage;
use crate::web;

pub const RANK_SURVIVAL: &str = "survival_then_economy";
const EDITABLE: [&str; 2] = ["civ", "color"];
/// The site's own first path segments, which a slug would shadow or be
/// shadowed by.
const RESERVED: [&str; 25] = [
    "g",
    "new",
    "me",
    "signup",
    "signin",
    "signout",
    "account",
    "auth",
    "admin",
    "stats",
    "feedback",
    "consent",
    "beat",
    "catalog.json",
    "lobby.json",
    "challenges.json",
    "pkg",
    "assets",
    "gui",
    "lang",
    "i18n",
    "metrics",
    "history",
    "unit",
    "map",
];
/// A win this close to the cap is the AI giving up at it (attack waves end
/// there) or the cap's own decision, not a win.
const WIN_MARGIN: Duration = Duration::from_secs(10);
const DAY_SECS: i64 = 24 * 60 * 60;
const CLOSED: &str = "this challenge is not open";
const FAILED: &str = "the challenge store failed";

/// What a challenge's match carries, from its setup on.
#[derive(Clone)]
pub struct Tag {
    pub slug: String,
    /// The game time ranked at most, and the game's limit.
    pub cap: Duration,
    /// The player number the visitor plays.
    pub seat: u8,
}

/// How a challenge game ended for its player.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    /// Beat the AI before the cap.
    Won,
    /// Reached the cap.
    Survived,
    /// Defeated or resigned before the cap.
    Defeated,
    /// The engine stopped first: the tab closed, the seat timed out, a
    /// limit.
    Stopped,
}

impl Outcome {
    pub fn name(self) -> &'static str {
        match self {
            Outcome::Won => "won",
            Outcome::Survived => "survived",
            Outcome::Defeated => "defeated",
            Outcome::Stopped => "stopped",
        }
    }

    fn from_name(name: &str) -> Option<Outcome> {
        [
            Outcome::Won,
            Outcome::Survived,
            Outcome::Defeated,
            Outcome::Stopped,
        ]
        .into_iter()
        .find(|outcome| outcome.name() == name)
    }

    /// The player's state (1 defeated, 2 won) and when it settled, or the
    /// game time at the engine's stop, as an outcome and its ranked time.
    pub fn of(
        settled: Option<(u8, Duration)>,
        stopped: Duration,
        cap: Duration,
    ) -> (Outcome, Duration) {
        let (outcome, at) = match settled {
            Some((PLAYER_WON, at)) if at + WIN_MARGIN < cap => (Outcome::Won, at),
            Some((PLAYER_WON, at)) => (Outcome::Survived, at),
            Some((PLAYER_DEFEATED, at)) => (Outcome::Defeated, at),
            Some((_, at)) => (Outcome::Defeated, at),
            None => (Outcome::Stopped, stopped),
        };
        if at >= cap {
            (Outcome::Survived, cap)
        } else {
            (outcome, at)
        }
    }
}

/// A finished challenge game, as the registry hands it over.
pub struct Finished {
    pub slug: String,
    pub uuid: MatchId,
    /// The history's id of the match, which pinning keeps.
    pub match_id: u64,
    /// The seat's player id.
    pub player: String,
    pub nickname: String,
    pub civ: String,
    pub outcome: Outcome,
    pub game: Duration,
    pub economy: f64,
}

struct Challenge {
    section: ChallengeSection,
    starts: i64,
    ends: i64,
    /// Opened from the attributes with the host seated, for each new setup.
    settings: Settings,
    /// What the page describes: the attributes as the setup resolves them,
    /// without the seeds.
    shown: Value,
    cap: Duration,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Status {
    Upcoming,
    Open,
    Ended,
}

impl Status {
    fn name(self) -> &'static str {
        match self {
            Status::Upcoming => "upcoming",
            Status::Open => "open",
            Status::Ended => "ended",
        }
    }
}

impl Challenge {
    fn status(&self, now: i64) -> Status {
        if now < self.starts {
            Status::Upcoming
        } else if now < self.ends {
            Status::Open
        } else {
            Status::Ended
        }
    }
}

pub struct Challenges {
    list: Vec<Challenge>,
    db: Mutex<Connection>,
    /// Sign-in is on: only results an account owns are ranked.
    accounts: bool,
    history: Option<Arc<Mutex<History>>>,
}

/// One result row.
struct Row {
    id: i64,
    uuid: String,
    match_id: u64,
    player: String,
    account: Option<String>,
    nickname: String,
    civ: String,
    outcome: Outcome,
    game_ms: i64,
    economy: i64,
    ended_at: i64,
    removed: bool,
}

impl Row {
    fn owner(&self) -> &str {
        self.account.as_deref().unwrap_or(&self.player)
    }

    /// Better first: a win before every other outcome, the faster the
    /// better; then the longer survival; then the economy; then the
    /// earlier.
    fn order(&self, other: &Row) -> std::cmp::Ordering {
        let won = |row: &Row| row.outcome == Outcome::Won;
        won(other)
            .cmp(&won(self))
            .then_with(|| {
                if won(self) {
                    self.game_ms.cmp(&other.game_ms)
                } else {
                    other.game_ms.cmp(&self.game_ms)
                }
            })
            .then_with(|| other.economy.cmp(&self.economy))
            .then_with(|| self.ended_at.cmp(&other.ended_at))
    }

    fn json(&self, rank: usize) -> Value {
        json!({
            "id": self.id,
            "rank": rank,
            "nickname": self.nickname,
            "civ": self.civ,
            "outcome": self.outcome.name(),
            "game_secs": self.game_ms / 1000,
            "economy": self.economy,
            "ended": self.ended_at * 1000,
            "match": self.uuid,
            "removed": self.removed,
            "owned": self.account.is_some(),
        })
    }
}

/// Checks what needs no catalog: the slugs, times, ranks and editable
/// names. `Challenges::open` checks the setups.
pub fn validate(sections: &[ChallengeSection]) -> Result<(), String> {
    let mut seen = HashSet::new();
    for section in sections {
        let slug = &section.slug;
        let at = || format!("[[challenge]] {slug:?}");
        if slug.is_empty()
            || !slug.bytes().all(|byte| {
                byte.is_ascii_lowercase() || byte.is_ascii_digit() || matches!(byte, b'-' | b'_')
            })
        {
            return Err(format!(
                "{}: slug must be lowercase letters, digits, - and _",
                at()
            ));
        }
        if RESERVED.contains(&slug.as_str()) {
            return Err(format!("{}: the site already uses /{slug}", at()));
        }
        if !seen.insert(slug) {
            return Err(format!("{}: slug used twice", at()));
        }
        let starts = parse_utc(&section.starts)
            .ok_or_else(|| format!("{}: starts must be YYYY-MM-DDTHH:MM:SSZ", at()))?;
        let ends = parse_utc(&section.ends)
            .ok_or_else(|| format!("{}: ends must be YYYY-MM-DDTHH:MM:SSZ", at()))?;
        if ends <= starts {
            return Err(format!("{}: ends must be after starts", at()));
        }
        if section.rank != RANK_SURVIVAL {
            return Err(format!("{}: rank must be {RANK_SURVIVAL:?}", at()));
        }
        if section.time_cap_mins == 0 {
            return Err(format!("{}: time_cap_mins must be at least 1", at()));
        }
        if section.human_slot == 0 {
            return Err(format!("{}: human_slot counts from 1", at()));
        }
        if let Some(name) = section
            .editable
            .iter()
            .find(|name| !EDITABLE.contains(&name.as_str()))
        {
            return Err(format!(
                "{}: editable {name:?} is none of {}",
                at(),
                EDITABLE.join(", ")
            ));
        }
        if !section.title.contains_key("en") {
            return Err(format!("{}: title needs an \"en\" entry", at()));
        }
    }
    Ok(())
}

/// `YYYY-MM-DDTHH:MM:SSZ` as Unix seconds.
pub fn parse_utc(text: &str) -> Option<i64> {
    let bytes = text.as_bytes();
    if bytes.len() != 20
        || bytes[4] != b'-'
        || bytes[7] != b'-'
        || bytes[10] != b'T'
        || bytes[13] != b':'
        || bytes[16] != b':'
        || bytes[19] != b'Z'
    {
        return None;
    }
    let number = |from: usize, to: usize| -> Option<i64> {
        let part = text.get(from..to)?;
        part.bytes()
            .all(|byte| byte.is_ascii_digit())
            .then(|| part.parse().ok())
            .flatten()
    };
    let (year, month, day) = (number(0, 4)?, number(5, 7)?, number(8, 10)?);
    let (hour, minute, second) = (number(11, 13)?, number(14, 16)?, number(17, 19)?);
    if !(1..=12).contains(&month)
        || !(1..=31).contains(&day)
        || hour > 23
        || minute > 59
        || second > 59
    {
        return None;
    }
    Some(days_from_civil(year, month, day) * DAY_SECS + hour * 3600 + minute * 60 + second)
}

// Howard Hinnant's days_from_civil: days since 1970-01-01 of a proleptic
// Gregorian date.
fn days_from_civil(year: i64, month: i64, day: i64) -> i64 {
    let year = if month <= 2 { year - 1 } else { year };
    let era = year.div_euclid(400);
    let year_of_era = year - era * 400;
    let day_of_year = (153 * (month + if month > 2 { -3 } else { 9 }) + 2) / 5 + day - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    era * 146_097 + day_of_era - 719_468
}

/// The address an anonymous host's attempts are counted by; `None` when
/// signed in, as an account is limited by its player id alone.
pub fn attempt_ip(player: &Player) -> Option<IpAddr> {
    if player.account.is_some() {
        return None;
    }
    player.ip.map(crate::admin::subscriber)
}

fn now() -> i64 {
    SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_secs() as i64)
}

/// Opens the challenge's setup the way each attempt gets it.
fn open_settings(
    catalog: &Catalog,
    section: &ChallengeSection,
    default_delay: u32,
) -> Result<(Settings, Value), String> {
    let path = &section.attributes;
    let text = std::fs::read_to_string(path)
        .map_err(|error| format!("cannot read {}: {error}", path.display()))?;
    let attributes: Value =
        serde_json::from_str(&text).map_err(|error| format!("{}: {error}", path.display()))?;
    let seat = section.human_slot;
    let mut settings = Settings::open_strict(catalog, &attributes, &[seat], default_delay)?;
    let slot = usize::from(seat) - 1;
    if slot >= settings.player_count.players
        || settings.player_ai.get(slot).is_none_or(Option::is_some)
        || settings.player_removed.get(slot) == Some(&true)
    {
        return Err(format!(
            "human_slot {seat} is not an open slot of the setup"
        ));
    }
    let seed = |name: &str| {
        attributes["settings"][name]
            .as_u64()
            .and_then(|value| u32::try_from(value).ok())
    };
    settings.seeds.seed = seed("Seed").map_or(Choice::Random, Choice::Fixed);
    settings.seeds.ai_seed = seed("AISeed").map_or(Choice::Random, Choice::Fixed);
    let cap_secs = u64::from(section.time_cap_mins) * 60;
    // Attack waves that end before the cap would hand every player a win
    // there, which ranks above surviving.
    if let Some(survive) = settings
        .player_ai
        .iter()
        .flatten()
        .filter_map(|ai| ai.waves)
        .map(|waves| u64::from(waves.survive) * 60)
        .find(|survive| *survive < cap_secs)
    {
        return Err(format!(
            "an AI's attack waves end at {} min, before time_cap_mins {}",
            survive / 60,
            section.time_cap_mins
        ));
    }
    for civ in &section.civs {
        let mut trial = settings.clone();
        trial
            .apply(
                catalog,
                Change::Civ {
                    index: slot,
                    civ: Choice::Fixed(civ.clone()),
                },
                &[seat],
            )
            .map_err(|error| format!("civ {civ:?}: {error}"))?;
    }
    let mut shown = settings.to_init_attributes();
    if let Some(settings) = shown["settings"].as_object_mut() {
        settings.remove("Seed");
        settings.remove("AISeed");
    }
    Ok((settings, shown))
}

impl Challenges {
    /// Every configured challenge, its setup opened and checked; the
    /// results table is created in the accounts file `db`.
    pub fn open(
        sections: &[ChallengeSection],
        catalog: Option<&Catalog>,
        db: &Path,
        accounts: bool,
        history: Option<Arc<Mutex<History>>>,
        default_delay: u32,
    ) -> Result<Challenges, String> {
        let mut list = Vec::new();
        for section in sections {
            let catalog =
                catalog.ok_or_else(|| "[[challenge]] needs hosting (--slots)".to_string())?;
            let (settings, shown) = open_settings(catalog, section, default_delay)
                .map_err(|error| format!("[[challenge]] {:?}: {error}", section.slug))?;
            list.push(Challenge {
                starts: parse_utc(&section.starts).unwrap_or(0),
                ends: parse_utc(&section.ends).unwrap_or(0),
                cap: Duration::from_secs(u64::from(section.time_cap_mins) * 60),
                section: section.clone(),
                settings,
                shown,
            });
        }
        if let Some(dir) = db.parent().filter(|dir| !dir.as_os_str().is_empty()) {
            std::fs::create_dir_all(dir).map_err(|error| error.to_string())?;
        }
        let connection = Connection::open(db).map_err(|error| error.to_string())?;
        connection
            .execute_batch(
                "CREATE TABLE IF NOT EXISTS challenge_results (
                     id INTEGER PRIMARY KEY,
                     challenge TEXT NOT NULL,
                     match_uuid TEXT NOT NULL,
                     match_id TEXT NOT NULL,
                     player TEXT NOT NULL,
                     account TEXT,
                     nickname TEXT NOT NULL,
                     civ TEXT NOT NULL,
                     outcome TEXT NOT NULL,
                     game_ms INTEGER NOT NULL,
                     economy INTEGER NOT NULL,
                     ended_at INTEGER NOT NULL,
                     removed INTEGER NOT NULL DEFAULT 0
                 );
                 CREATE INDEX IF NOT EXISTS challenge_results_challenge
                     ON challenge_results (challenge);
                 CREATE INDEX IF NOT EXISTS challenge_results_player
                     ON challenge_results (player);",
            )
            .map_err(|error| error.to_string())?;
        let challenges = Challenges {
            list,
            db: Mutex::new(connection),
            accounts,
            history,
        };
        crate::metrics::challenges_configured(
            &challenges
                .list
                .iter()
                .map(|challenge| challenge.section.slug.as_str())
                .collect::<Vec<_>>(),
        );
        challenges.refresh();
        Ok(challenges)
    }

    pub fn summary(&self) -> Option<String> {
        if self.list.is_empty() {
            return None;
        }
        Some(format!(
            "challenges: {}",
            self.list
                .iter()
                .map(|challenge| format!(
                    "/{} ({} to {})",
                    challenge.section.slug, challenge.section.starts, challenge.section.ends
                ))
                .collect::<Vec<_>>()
                .join(", ")
        ))
    }

    fn get(&self, slug: &str) -> Option<&Challenge> {
        self.list
            .iter()
            .find(|challenge| challenge.section.slug == slug)
    }

    /// A new attempt's settings, tag and lock; the admin may play outside
    /// the window, to try a challenge before it opens.
    pub fn setup_for(
        &self,
        slug: &str,
        admin: bool,
    ) -> Result<(Settings, Tag, SetupLock), &'static str> {
        let challenge = self.get(slug).ok_or("no such challenge")?;
        if !admin && challenge.status(now()) != Status::Open {
            return Err(CLOSED);
        }
        let section = &challenge.section;
        Ok((
            challenge.settings.clone(),
            Tag {
                slug: section.slug.clone(),
                cap: challenge.cap,
                seat: section.human_slot,
            },
            SetupLock {
                seat: section.human_slot,
                editable: section.editable.clone(),
                civs: section.civs.clone(),
            },
        ))
    }

    /// Stores a finished game; `None` for one that cannot be ranked.
    pub fn record(&self, result: Option<Finished>, slug: &str) {
        let Some(result) = result else {
            crate::metrics::challenge_game(slug, "unranked");
            return;
        };
        let account = if self.accounts {
            "(SELECT player FROM accounts WHERE player = ?4)"
        } else {
            "NULL"
        };
        let sql = format!(
            "INSERT INTO challenge_results
                 (challenge, match_uuid, match_id, player, account, nickname, civ,
                  outcome, game_ms, economy, ended_at)
             VALUES (?1, ?2, ?3, ?4, {account}, ?5, ?6, ?7, ?8, ?9, ?10)"
        );
        let stored = self.db.lock().unwrap().execute(
            &sql,
            rusqlite::params![
                result.slug,
                result.uuid.to_string(),
                format!("{:016x}", result.match_id),
                result.player,
                result.nickname,
                result.civ,
                result.outcome.name(),
                i64::try_from(result.game.as_millis()).unwrap_or(i64::MAX),
                result.economy.round() as i64,
                now(),
            ],
        );
        match stored {
            Ok(_) => {
                println!(
                    "challenge {}: {} {} at {} s, economy {}, match {}",
                    result.slug,
                    result.nickname,
                    result.outcome.name(),
                    result.game.as_secs(),
                    result.economy.round(),
                    result.uuid
                );
                crate::metrics::challenge_game(&result.slug, result.outcome.name());
            }
            Err(error) => {
                eprintln!("cannot store a challenge result: {error}");
                crate::metrics::challenge_game(&result.slug, "unranked");
            }
        }
        self.refresh();
    }

    /// Moves the anonymous `cookie`'s results in challenges still open to
    /// the account whose player id is `account`.
    pub fn claim(&self, cookie: &str, account: &str) {
        if self.list.is_empty() || cookie == account {
            return;
        }
        let now = now();
        let open: Vec<&Challenge> = self
            .list
            .iter()
            .filter(|challenge| challenge.ends > now)
            .collect();
        if open.is_empty() {
            return;
        }
        let mut claimed = 0;
        {
            let db = self.db.lock().unwrap();
            // Almost every call has nothing to move; a read-only check
            // avoids opening a write transaction on the shared file.
            let pending = db
                .prepare(
                    "SELECT 1 FROM challenge_results
                     WHERE challenge = ?1 AND player = ?2 AND account IS NULL
                     LIMIT 1",
                )
                .and_then(|mut statement| {
                    for challenge in &open {
                        if statement
                            .query_row(
                                rusqlite::params![challenge.section.slug, cookie],
                                |_| Ok(()),
                            )
                            .optional()?
                            .is_some()
                        {
                            return Ok(true);
                        }
                    }
                    Ok(false)
                })
                .unwrap_or(true);
            if !pending {
                return;
            }
            for challenge in open {
                let moved = db.execute(
                    "UPDATE challenge_results SET account = ?1
                     WHERE challenge = ?2 AND player = ?3 AND account IS NULL",
                    rusqlite::params![account, challenge.section.slug, cookie],
                );
                match moved {
                    Ok(0) => {}
                    Ok(count) => {
                        claimed += count;
                        crate::metrics::challenge_claims(&challenge.section.slug, count);
                    }
                    Err(error) => eprintln!("cannot claim challenge results: {error}"),
                }
            }
        }
        if claimed > 0 {
            println!("challenge: {claimed} results claimed by an account");
            self.refresh();
        }
    }

    /// Whether the anonymous `cookie` owns an unclaimed result in a
    /// challenge open now that played at least `min` or won: the proof of
    /// a human a nickname/password account needs, having no outside
    /// identity.
    pub fn qualifies(&self, cookie: &str, min: Duration) -> bool {
        let now = now();
        let min_ms = i64::try_from(min.as_millis()).unwrap_or(i64::MAX);
        let db = self.db.lock().unwrap();
        self.list
            .iter()
            .filter(|challenge| challenge.status(now) == Status::Open)
            .any(|challenge| {
                let found = db
                    .query_row(
                        "SELECT 1 FROM challenge_results
                         WHERE challenge = ?1 AND player = ?2 AND account IS NULL
                             AND removed = 0 AND (game_ms >= ?3 OR outcome = ?4)
                         LIMIT 1",
                        rusqlite::params![
                            challenge.section.slug,
                            cookie,
                            min_ms,
                            Outcome::Won.name()
                        ],
                        |_| Ok(()),
                    )
                    .optional();
                match found {
                    Ok(found) => found.is_some(),
                    Err(error) => {
                        eprintln!("cannot read challenge results: {error}");
                        false
                    }
                }
            })
    }

    /// Hides an entry from its board, or shows it again.
    pub fn set_removed(&self, slug: &str, id: i64, removed: bool) -> Result<(), &'static str> {
        let changed = self
            .db
            .lock()
            .unwrap()
            .execute(
                "UPDATE challenge_results SET removed = ?1 WHERE id = ?2 AND challenge = ?3",
                rusqlite::params![removed, id, slug],
            )
            .map_err(|error| {
                eprintln!("cannot change a challenge result: {error}");
                FAILED
            })?;
        if changed == 0 {
            return Err("no such entry");
        }
        println!(
            "admin: challenge {slug} entry {id} {}",
            if removed { "removed" } else { "restored" }
        );
        self.refresh();
        Ok(())
    }

    /// Every result of `slug`, with the account's current nickname when
    /// sign-in is on; a deleted account's results go with it.
    fn rows(&self, slug: &str) -> Vec<Row> {
        let sql = if self.accounts {
            "SELECT r.id, r.match_uuid, r.match_id, r.player, r.account,
                    COALESCE(a.nickname, r.nickname), r.civ, r.outcome, r.game_ms,
                    r.economy, r.ended_at, r.removed
             FROM challenge_results r LEFT JOIN accounts a ON a.player = r.account
             WHERE r.challenge = ?1 AND (r.account IS NULL OR a.player IS NOT NULL)"
        } else {
            "SELECT id, match_uuid, match_id, player, account, nickname, civ, outcome,
                    game_ms, economy, ended_at, removed
             FROM challenge_results WHERE challenge = ?1"
        };
        let db = self.db.lock().unwrap();
        let rows = db.prepare(sql).and_then(|mut statement| {
            statement
                .query_map([slug], |row| {
                    Ok(Row {
                        id: row.get(0)?,
                        uuid: row.get(1)?,
                        match_id: u64::from_str_radix(&row.get::<_, String>(2)?, 16).unwrap_or(0),
                        player: row.get(3)?,
                        account: row.get(4)?,
                        nickname: row.get(5)?,
                        civ: row.get(6)?,
                        outcome: Outcome::from_name(&row.get::<_, String>(7)?)
                            .unwrap_or(Outcome::Stopped),
                        game_ms: row.get(8)?,
                        economy: row.get(9)?,
                        ended_at: row.get(10)?,
                        removed: row.get(11)?,
                    })
                })?
                .collect::<rusqlite::Result<Vec<Row>>>()
        });
        rows.unwrap_or_else(|error| {
            eprintln!("cannot read challenge results: {error}");
            Vec::new()
        })
    }

    /// Each owner's best result, best first; `ranked_only` leaves out what
    /// no account owns while sign-in is on.
    fn best(&self, rows: &[Row], ranked_only: bool) -> Vec<usize> {
        let mut best: HashMap<&str, usize> = HashMap::new();
        for (index, row) in rows.iter().enumerate() {
            if row.removed || (ranked_only && self.accounts && row.account.is_none()) {
                continue;
            }
            best.entry(row.owner())
                .and_modify(|held| {
                    if row.order(&rows[*held]).is_lt() {
                        *held = index;
                    }
                })
                .or_insert(index);
        }
        let mut best: Vec<usize> = best.into_values().collect();
        best.sort_by(|a, b| rows[*a].order(&rows[*b]));
        best
    }

    /// Pins each owner's best match in the history and updates the board
    /// sizes.
    fn refresh(&self) {
        let now = now();
        let mut pinned = HashSet::new();
        for challenge in &self.list {
            let slug = &challenge.section.slug;
            let rows = self.rows(slug);
            let board = self.best(&rows, true);
            crate::metrics::challenge_entries(slug, board.len());
            let keep_until = challenge.ends + i64::from(challenge.section.keep_days) * DAY_SECS;
            if now < keep_until {
                pinned.extend(
                    self.best(&rows, false)
                        .into_iter()
                        .map(|index| rows[index].match_id),
                );
            }
        }
        if let Some(history) = &self.history {
            history.lock().unwrap().set_pinned(pinned);
        }
    }

    /// The page's view of a challenge, for `viewer`'s player id and `cookie`
    /// (their anonymous one, which may own unclaimed results).
    fn state_json(
        &self,
        challenge: &Challenge,
        player: &Player,
        cookie: Option<&str>,
        admin: bool,
        password_signup: bool,
    ) -> String {
        let section = &challenge.section;
        let rows = self.rows(&section.slug);
        let board: Vec<Value> = self
            .best(&rows, true)
            .into_iter()
            .enumerate()
            .map(|(rank, index)| rows[index].json(rank + 1))
            .collect();
        // The admin also sees what was taken off, to put it back.
        let removed: Vec<Value> = if admin {
            rows.iter()
                .filter(|row| row.removed)
                .map(|row| row.json(0))
                .collect()
        } else {
            Vec::new()
        };
        let own = |row: &&Row| {
            player.id.as_deref() == Some(row.owner())
                || (row.account.is_none() && cookie == Some(row.player.as_str()))
        };
        let mut mine: Vec<&Row> = rows.iter().filter(own).collect();
        mine.sort_by_key(|row| std::cmp::Reverse(row.ended_at));
        let unclaimed = self.accounts
            && player.account.is_none()
            && mine.iter().any(|row| row.account.is_none());
        let now = now();
        json!({
            "slug": section.slug,
            "title": section.title,
            "description": section.description,
            "starts": challenge.starts * 1000,
            "ends": challenge.ends * 1000,
            "now": now * 1000,
            "status": challenge.status(now).name(),
            "cap_mins": section.time_cap_mins,
            "rank": section.rank,
            "editable": section.editable,
            "civs": section.civs,
            "attributes": challenge.shown,
            "observers": {
                "mode": challenge.settings.observers.mode.name(),
                "delay": challenge.settings.observers.delay_secs,
            },
            "board": board,
            "removed": removed,
            "mine": mine.iter().take(10).map(|row| row.json(0)).collect::<Vec<_>>(),
            "unclaimed": unclaimed,
            "accounts": self.accounts,
            "signed_in": player.account.is_some(),
            "password_signup": password_signup,
            "admin": admin,
        })
        .to_string()
    }

    /// The open challenges, for the lobby's banner.
    fn open_json(&self) -> String {
        let now = now();
        let open: Vec<Value> = self
            .list
            .iter()
            .filter(|challenge| challenge.status(now) == Status::Open)
            .map(|challenge| {
                json!({
                    "slug": challenge.section.slug,
                    "title": challenge.section.title,
                    "ends": challenge.ends * 1000,
                })
            })
            .collect();
        json!({ "open": open }).to_string()
    }
}

#[derive(rocket::Responder)]
#[response(content_type = "json")]
pub struct Json(String, Header<'static>);

fn no_store(body: String) -> Json {
    Json(body, Header::new("Cache-Control", "no-store"))
}

/// The challenge's page; ranked after the file server, so it never shadows
/// a file or another page. Its other routes are ranked as low, as their
/// leading slug matches any first segment.
#[rocket::get("/<slug>", rank = 20)]
#[allow(clippy::too_many_arguments)]
pub async fn page(
    slug: &str,
    challenges: &State<Arc<Challenges>>,
    pkg: &State<web::Pkg>,
    assets: &State<web::AssetsSize>,
    atlases: &State<web::AtlasVersions>,
    usage: &State<Arc<Usage>>,
    cookies: &CookieJar<'_>,
    referrer: Referrer,
) -> Option<RawHtml<String>> {
    challenges.get(slug)?;
    web::render(
        "challenge.html",
        pkg,
        assets,
        atlases,
        usage,
        cookies,
        referrer,
    )
    .await
}

#[rocket::get("/<slug>/state", rank = 20)]
pub fn state(
    slug: &str,
    challenges: &State<Arc<Challenges>>,
    accounts: &State<Arc<Accounts>>,
    player: Player,
    cookies: &CookieJar<'_>,
) -> Option<Json> {
    let challenge = challenges.get(slug)?;
    let cookie = accounts.visitor(cookies);
    // The page a visitor comes back to after signing in claims at once.
    if let (Some(cookie), Some(account)) = (&cookie, &player.account) {
        challenges.claim(cookie, &account.player);
    }
    let password_signup = accounts.password_signup(challenges, &player, cookie.as_deref());
    Some(no_store(challenges.state_json(
        challenge,
        &player,
        cookie.as_deref(),
        player.admin,
        password_signup,
    )))
}

#[rocket::get("/challenges.json")]
pub fn open_list(challenges: &State<Arc<Challenges>>) -> Json {
    no_store(challenges.open_json())
}

/// Opens an attempt's setup for the visitor and answers its UUID; the text
/// says why not. The form is the nickname only.
#[rocket::post("/<slug>/play", data = "<form>", rank = 20)]
#[allow(clippy::too_many_arguments)]
pub fn play(
    slug: &str,
    form: rocket::form::Form<HashMap<String, String>>,
    challenges: &State<Arc<Challenges>>,
    registry: &State<Arc<Registry>>,
    usage: &State<Arc<Usage>>,
    accounts: &State<Arc<Accounts>>,
    admin: &State<Arc<Admin>>,
    cookies: &CookieJar<'_>,
    player: Player,
) -> Result<String, BadRequest<&'static str>> {
    let (visitor, nickname) = crate::host_prelude(accounts, admin, &form, &player)?;
    let (settings, tag, lock) = challenges
        .setup_for(slug, player.admin)
        .map_err(BadRequest)?;
    registry
        .open_challenge(
            &visitor,
            nickname,
            settings,
            tag,
            lock,
            crate::registry::Host {
                registered: player.account.is_some(),
                admin: player.admin,
                ip: attempt_ip(&player),
            },
        )
        .map(|id| {
            usage.setup(
                usage::visitor(cookies)
                    .filter(|_| usage::consented(cookies))
                    .as_deref(),
                &id.to_string(),
            );
            id.to_string()
        })
        .map_err(BadRequest)
}

/// The admin takes an entry off a board (CHALLENGE.md 1), or puts it back.
#[rocket::post("/admin/challenge/<slug>/<id>?<removed>")]
pub fn admin_remove(
    _admin: AdminKey,
    slug: &str,
    id: i64,
    removed: bool,
    challenges: &State<Arc<Challenges>>,
) -> Result<(), BadRequest<&'static str>> {
    challenges
        .set_removed(slug, id, removed)
        .map_err(BadRequest)?;
    crate::metrics::admin_action("challenge_entry");
    Ok(())
}
