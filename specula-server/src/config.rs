//! The server's configuration: the TOML file (`--config`), which every
//! command line flag overrides, and the hosting limits built from it.

use std::collections::BTreeMap;
use std::io::Write;
use std::path::Path;
use std::path::PathBuf;
use std::process::Command;
use std::sync::OnceLock;
use std::time::Duration;

use documented::Documented;
use documented::DocumentedFields;
use serde::Deserialize;
use serde::Serialize;
use toml_edit::Decor;
use toml_edit::DocumentMut;

use crate::catalog::AI_DIFFICULTIES;
use crate::settings::MAX_PLAYERS;

/// Read when `--config` names no file and this one exists.
pub const DEFAULT_CONFIG_PATH: &str = "config.toml";
/// As `scripts/play.sh` finds the engine, relative to the repository root
/// the server runs from.
const DEFAULT_PYROGENESIS: &str = "../0ad-specula/binaries/system/pyrogenesis";
/// The scripts that start the engine read it from here too.
const PYROGENESIS_ENV: &str = "PYROGENESIS";
const MAX_BROTLI_QUALITY: u32 = 11;

const GENERATED_HEADER: &str = "# specula-server configuration. Command line flags override these values.\n\
# An empty string marks an optional setting as unset.\n\
# Copy this file to config.toml (read from the working directory by default)\n\
# or pass it with --config FILE.\n\n";

static TUNING: OnceLock<FileConfig> = OnceLock::new();

/// The validated file and flags; `main` sets it before any other thread
/// starts, so every reader sees the one final value.
pub fn tuning() -> &'static FileConfig {
    TUNING.get().expect("the configuration is set at startup")
}

pub fn set_tuning(config: FileConfig) {
    if TUNING.set(config).is_err() {
        panic!("the configuration is set once");
    }
}

pub fn secs(value: u64) -> Duration {
    Duration::from_secs(value)
}

pub fn web_root() -> &'static Path {
    &tuning().server.web_root
}

/// The environment wins over the file, as it always did for the scripts.
pub fn pyrogenesis() -> PathBuf {
    if let Some(engine) = std::env::var_os(PYROGENESIS_ENV) {
        return PathBuf::from(engine);
    }
    let file = &tuning().server.pyrogenesis;
    if file.as_os_str().is_empty() {
        PathBuf::from(DEFAULT_PYROGENESIS)
    } else {
        file.clone()
    }
}

/// The engine scripts find the binary on their own unless told; a binary
/// set only in the file has to reach them through their environment.
pub fn pass_pyrogenesis(command: &mut Command) {
    let file = &tuning().server.pyrogenesis;
    if std::env::var_os(PYROGENESIS_ENV).is_none() && !file.as_os_str().is_empty() {
        let engine = std::path::absolute(file).unwrap_or_else(|_| file.clone());
        command.env(PYROGENESIS_ENV, engine);
    }
}

// The generated file is this struct serialized, and TOML drops None, so an
// optional setting is an empty string here: otherwise the key would be
// missing from the generated file and nobody would know it exists.
// Field order is the generated file's table order.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct FileConfig {
    pub server: ServerSection,
    pub hosting: HostingSection,
    pub history: HistorySection,
    pub usage: UsageSection,
    pub metrics: MetricsSection,
    pub accounts: AccountsSection,
    #[serde(rename = "match")]
    pub game: MatchSection,
    pub pause: PauseSection,
    pub demo: DemoSection,
    pub chat: ChatSection,
    pub feedback: FeedbackSection,
    pub engine: EngineSection,
    pub thumbnails: ThumbnailSection,
    pub live: LiveSection,
    /// Left out of the generated file while empty: an array of tables has
    /// no empty form, so the example is written commented out instead.
    #[serde(rename = "challenge", skip_serializing_if = "Vec::is_empty")]
    pub challenges: Vec<ChallengeSection>,
}

/// A challenge: a fixed setup a visitor plays from its own page,
/// /<slug>, with a leaderboard. Repeat [[challenge]] for more. The setup
/// itself is a file outside the repository, so the code never names it.
#[derive(Debug, Clone, Serialize, Deserialize, Documented, DocumentedFields)]
#[serde(default, deny_unknown_fields)]
pub struct ChallengeSection {
    /// The page's path, /<slug>: lowercase letters, digits, "-" and "_".
    pub slug: String,
    /// When Play opens, in UTC, as YYYY-MM-DDTHH:MM:SSZ.
    pub starts: String,
    /// When Play closes and the board is final, in UTC, as
    /// YYYY-MM-DDTHH:MM:SSZ.
    pub ends: String,
    /// The game attributes as JSON, as a replay's start line or a stored
    /// match's attributes.json.br holds them; an optional "specula" object
    /// sets "observerMode" and "delay". Its Seed and AISeed are kept.
    pub attributes: PathBuf,
    /// The player number the visitor plays (1 is the first slot); it must
    /// be a slot no AI holds.
    pub human_slot: u8,
    /// What the player may change on the setup page, of "civ" and
    /// "color"; everything else is fixed.
    pub editable: Vec<String>,
    /// The civ codes the player may pick when "civ" is editable; empty
    /// allows every civ and random.
    pub civs: Vec<String>,
    /// Game time ranked at most, in minutes; the game ends there with the
    /// player as the winner.
    pub time_cap_mins: u32,
    /// How results rank: "survival_then_economy" (a win before the cap
    /// first, the faster the better; then the longer survival; ties by the
    /// summary's economy score).
    pub rank: String,
    /// Days after the end the board's matches are kept from history
    /// eviction.
    pub keep_days: u32,
    /// The page's title by language code ("en", "ru", "pt_BR"); "en" is
    /// the fallback.
    pub title: BTreeMap<String, String>,
    /// The page's description by language code, plain text; "en" is the
    /// fallback.
    pub description: BTreeMap<String, String>,
}

impl Default for ChallengeSection {
    fn default() -> Self {
        Self {
            slug: "example".to_string(),
            starts: "2027-01-01T00:00:00Z".to_string(),
            ends: "2027-01-08T00:00:00Z".to_string(),
            attributes: PathBuf::from("challenges/example.json"),
            human_slot: 1,
            editable: vec!["civ".to_string(), "color".to_string()],
            civs: Vec::new(),
            time_cap_mins: 180,
            rank: "survival_then_economy".to_string(),
            keep_days: 14,
            title: BTreeMap::from([("en".to_string(), "Example challenge".to_string())]),
            description: BTreeMap::from([(
                "en".to_string(),
                "Survive as long as you can.".to_string(),
            )]),
        }
    }
}

/// Where the server listens, what it serves and which engine it runs.
#[derive(Debug, Clone, Serialize, Deserialize, Documented, DocumentedFields)]
#[serde(default, deny_unknown_fields)]
pub struct ServerSection {
    /// The Unix socket the observer engine feeds the match into (the
    /// SOCKET argument).
    pub socket: String,
    /// HOST:PORT of a game to keep an observer joined to across matches
    /// (--observe). Set, it turns hosting off, and [hosting] slots and
    /// port_base are ignored.
    pub observe: String,
    /// The web server's address. Empty keeps Rocket's own (ROCKET_ADDRESS,
    /// Rocket.toml, else 127.0.0.1).
    pub address: String,
    /// The web server's port. 0 keeps Rocket's own (ROCKET_PORT,
    /// Rocket.toml, else 8000).
    pub port: u16,
    /// The browser client's files, relative to the working directory.
    pub web_root: PathBuf,
    /// The engine binary. Empty uses ../0ad-specula's build. The PYROGENESIS
    /// environment variable overrides it.
    pub pyrogenesis: PathBuf,
    /// The engines' logs and caches (--engine-dir).
    pub engine_dir: PathBuf,
}

impl Default for ServerSection {
    fn default() -> Self {
        Self {
            socket: "/tmp/specula-feed.sock".to_string(),
            observe: String::new(),
            address: String::new(),
            port: 0,
            web_root: PathBuf::from("specula-web"),
            pyrogenesis: PathBuf::new(),
            engine_dir: PathBuf::from("engines"),
        }
    }
}

/// The matches the server hosts and who may watch them.
#[derive(Debug, Clone, Serialize, Deserialize, Documented, DocumentedFields)]
#[serde(default, deny_unknown_fields)]
pub struct HostingSection {
    /// Matches hosted at once; 0 hosts none (--slots). Setups take no
    /// slot: a started game waits in a queue for one.
    pub slots: u16,
    /// Slots kept for hosts signed in with an account: an anonymous host's
    /// queued game gets a slot only while more are free than these still
    /// unfilled ones, so signed-in hosts behind it may go first.
    /// -1 for half the slots other than the demo slot, rounded down
    /// (--registered-slots). Without accounts (no discord_client_id) none
    /// are kept.
    pub registered_slots: i32,
    /// Slot i hosts its game on UDP port port_base + i (--port-base). The
    /// engine's default port is left to any 0 A.D. hosted on this machine.
    pub port_base: u16,
    /// Observer connections summed over every match; 0 refuses them all
    /// (--max-observers).
    pub max_observers: u32,
    /// Observer sockets one address (IPv6 by /64) may hold; 0 for no limit.
    /// Seats, hosts and the admin are not counted. A visitor's detail
    /// sockets are also capped at their own observer sockets.
    pub observers_per_ip: u32,
    /// The key of the admin page (--admin-key), asked for by the form at
    /// /admin. Empty turns the page off.
    pub admin_key: String,
    /// The request header that holds the visitor's IP address, which the
    /// admin page shows and bans by. Only a proxy that sets it on every
    /// request, like a Cloudflare Tunnel, makes it trustworthy, and only
    /// from a peer in `trusted_proxies`. Empty takes the connection's own
    /// address.
    pub ip_header: String,
    /// Addresses or CIDR ranges (1.2.3.4, 10.0.0.0/8, ::1) of the proxies
    /// whose ip_header is believed; from any other peer the header is
    /// ignored and the connection's own address is used, so a client that
    /// reaches the server around the proxy cannot pick its own address.
    pub trusted_proxies: Vec<String>,
    /// Named on /terms.html as who runs the site; empty leaves a neutral
    /// wording.
    pub operator_name: String,
    /// How to reach the operator, shown on /terms.html; empty leaves the
    /// address out.
    pub operator_email: String,
    /// How late viewers see the game, in seconds; 0 for live (--delay).
    /// Long enough that a player cannot scout the opponent through the
    /// broadcast.
    pub delay_secs: u32,
    /// Wall time a hosted match's engine may run, pauses included, in
    /// minutes, at least 1 (--wall-limit).
    pub wall_limit_minutes: u32,
    /// Game time a hosted match may play, in minutes, at least 1
    /// (--game-limit).
    pub game_limit_minutes: u32,
    /// Lets a host start a game whose every slot is an AI, to watch it
    /// (--allow-ai-only).
    pub allow_ai_only: bool,
    /// Challenge games one player may start in an hour, counted per
    /// player id and, for anonymous hosts, per IP address (IPv6 by /64);
    /// 0 for no hourly limit. One running attempt per player id and per
    /// address holds either way. Kept in memory: a restart resets it.
    pub challenge_attempts_per_hour: u32,
    /// Setups open at once server-wide (the demo and the admin's not
    /// counted); more are refused until one closes. 0 for no limit.
    pub max_open_setups: u32,
    /// Of `max_open_setups`, those kept for signed-in hosts: an anonymous
    /// host is refused once `max_open_setups` minus this are open. Only
    /// while accounts are on.
    pub registered_open_setups: u32,
    /// Setups an anonymous host's address (IPv6 by /64) may have open at
    /// once, generous for shared addresses; 0 for no limit.
    pub open_setups_per_ip: u32,
}

impl Default for HostingSection {
    fn default() -> Self {
        Self {
            slots: 1,
            registered_slots: -1,
            challenge_attempts_per_hour: 3,
            max_open_setups: 200,
            registered_open_setups: 50,
            open_setups_per_ip: 20,
            port_base: 20777,
            max_observers: 100,
            observers_per_ip: 100,
            admin_key: String::new(),
            ip_header: "CF-Connecting-IP".to_string(),
            trusted_proxies: vec!["127.0.0.1".to_string(), "::1".to_string()],
            operator_name: String::new(),
            operator_email: String::new(),
            delay_secs: 120,
            wall_limit_minutes: 240,
            game_limit_minutes: 240,
            allow_ai_only: false,
        }
    }
}

/// Stored matches.
#[derive(Debug, Clone, Serialize, Deserialize, Documented, DocumentedFields)]
#[serde(default, deny_unknown_fields)]
pub struct HistorySection {
    /// Where every match is stored (--history).
    pub dir: PathBuf,
    /// The oldest matches are deleted to stay under this, in bytes or a size
    /// such as 500M or 1G; 0 keeps only the current and the previous match
    /// (--history-limit). 1G is about 70 one-hour 1v1s.
    pub limit: String,
    /// Threads recompressing finished matches at brotli compress_quality; 0
    /// for none (--compress-workers). Brotli 11 takes minutes per long
    /// match; two keep up with the slots without starving the engines.
    pub compress_workers: usize,
    /// The brotli quality finished matches are recompressed at, 0 to 11.
    pub compress_quality: u32,
    /// The brotli quality of a packed file unpacked to be served, 0 to 11.
    pub serve_quality: u32,
    /// Unpacked data packs kept in memory.
    pub pack_cache: usize,
    /// Recompressed summaries kept in memory.
    pub summary_cache: usize,
}

impl Default for HistorySection {
    fn default() -> Self {
        Self {
            dir: PathBuf::from("history"),
            limit: "1G".to_string(),
            compress_workers: 2,
            compress_quality: 11,
            serve_quality: 5,
            pack_cache: 4,
            summary_cache: 8,
        }
    }
}

/// The usage log and its report.
#[derive(Debug, Clone, Serialize, Deserialize, Documented, DocumentedFields)]
#[serde(default, deny_unknown_fields)]
pub struct UsageSection {
    /// Where visits and feedback are logged (--usage).
    pub dir: PathBuf,
    /// The key the form at /stats asks for (--stats-key). Empty turns
    /// /stats off.
    pub stats_key: String,
    /// Monthly event logs kept (events-YYYY-MM.log); older ones are
    /// deleted. 0 keeps every month.
    pub keep_months: u32,
    /// Beacons (/beat) one address (IPv6 by /64) may send in a minute. A
    /// page sends a boot line, then a beat every minute while it is
    /// visible, so this covers a LAN party's tabs behind one NAT.
    pub beacons_per_ip: usize,
    /// Beacons the whole server accepts in a minute, a backstop against
    /// many addresses at once.
    pub beacons_per_min: usize,
}

impl Default for UsageSection {
    fn default() -> Self {
        Self {
            dir: PathBuf::from("usage"),
            stats_key: String::new(),
            keep_months: 12,
            beacons_per_ip: 20,
            beacons_per_min: 600,
        }
    }
}

/// Discord sign-in, and the nickname/password accounts that an open
/// challenge unlocks. Anonymous play is the same with it off.
#[derive(Debug, Clone, Serialize, Deserialize, Documented, DocumentedFields)]
#[serde(default, deny_unknown_fields)]
pub struct AccountsSection {
    /// The SQLite file of accounts and sessions (--accounts).
    pub db: PathBuf,
    /// The Discord app's client id (--discord-client-id). Empty turns
    /// sign-in off; set, it needs the secret and public_url.
    pub discord_client_id: String,
    /// The Discord app's secret. The SPECULA_DISCORD_SECRET environment
    /// variable overrides it.
    pub discord_secret: String,
    /// The server's public URL, such as https://example.org (--public-url).
    /// The Discord app's redirect is <public_url>/auth/discord/callback.
    pub public_url: String,
    /// How long a sign-in lasts, in days.
    pub session_days: i64,
    /// How long the Discord sign-in page may take, in minutes.
    pub state_minutes: i64,
    /// How long a new account may take to pick its nickname, in minutes.
    pub pending_minutes: i64,
    /// New accounts waiting for their nickname at once.
    pub pending_max: usize,
    /// New accounts waiting for their nickname at once from one address
    /// (IPv6 by /64).
    pub pending_per_ip: usize,
    /// How long a request to Discord may take, in seconds.
    pub http_timeout_secs: u64,
    /// Game time a browser's own result in a challenge open now needs
    /// (a win needs none) before it may create a nickname/password
    /// account, in minutes; 0 turns password sign-up off. With no
    /// challenge open there is no password sign-up.
    pub password_signup_mins: u32,
    /// The shortest password a new account may pick.
    pub password_min_len: usize,
    /// Failed password sign-ins per address (IPv6 by /64) within
    /// password_fail_window_mins before further tries from it are refused.
    pub password_fail_limit: usize,
    /// The window password_fail_limit counts over, in minutes.
    pub password_fail_window_mins: u64,
}

impl Default for AccountsSection {
    fn default() -> Self {
        Self {
            db: PathBuf::from("accounts/accounts.db"),
            discord_client_id: String::new(),
            discord_secret: String::new(),
            public_url: String::new(),
            session_days: 400,
            state_minutes: 10,
            pending_minutes: 30,
            pending_max: 1000,
            pending_per_ip: 5,
            http_timeout_secs: 10,
            password_signup_mins: 30,
            password_min_len: 8,
            password_fail_limit: 5,
            password_fail_window_mins: 15,
        }
    }
}

/// How long a setup and a hosted match wait for their players, in seconds.
#[derive(Debug, Clone, Serialize, Deserialize, Documented, DocumentedFields)]
#[serde(default, deny_unknown_fields)]
pub struct MatchSection {
    /// A setup with no visitor left closes after this (D16), and leaves
    /// the launch queue; a setup otherwise stays open however long.
    pub empty_limit_secs: u64,
    /// A setup whose page never opened (nobody connected to it yet) closes
    /// after this, so a script's setups do not linger; long enough for the
    /// page to load on a slow link.
    pub unopened_limit_secs: u64,
    /// A member with no setup, game or chat socket for this many minutes
    /// is dropped, unless the host, seated or banned, so the table does
    /// not grow with every visitor who joined once.
    pub member_prune_mins: u64,
    /// Members one match holds at most; a visitor past it cannot join the
    /// setup or its chat (watching needs no membership). 0 for no limit.
    pub max_members: u32,
    /// A member whose last setup page closed counts as gone after this, so
    /// a refresh keeps the seat and the host powers (U2).
    pub leave_grace_secs: u64,
    /// A rematch holds each old player's slot for this long (D62).
    pub reserve_for_secs: u64,
    /// A rematch of a game with more than one human holds the old game's
    /// hosting slot for this long, past the launch queue; after it, it
    /// waits in the queue like any setup.
    pub rematch_hold_secs: u64,
    /// A seat with no game connection for this long counts as disconnected
    /// (D43).
    pub disconnect_grace_secs: u64,
    /// A seat with no pause time left and no game connection for this long
    /// counts as absent.
    pub absent_after_secs: u64,
    /// The host may end the game freely before this much game time (D45).
    pub end_free_secs: u64,
    /// With no human seat connected for this long the match ends (D17).
    pub nobody_connected_end_secs: u64,
    /// The start waits for every player's view to load, at most this long.
    pub start_hold_secs: u64,
    /// How long the host of an all-AI game may be away before it is shut
    /// down.
    pub host_grace_secs: u64,
    /// How long a decided game's engine runs on, so its final summary
    /// comes in.
    pub decided_grace_secs: u64,
    /// A seat's orders are counted over this many seconds; those past
    /// `orders_per_scope` in it are dropped, so one page cannot flood the
    /// engine.
    pub order_scope_secs: u64,
    /// Orders a seat may send within `order_scope_secs`. Generous on
    /// purpose: a batch Train sends one order per building, a mass tribute
    /// several at once, and a held hotkey repeats about 30 times a second.
    pub orders_per_scope: usize,
}

impl Default for MatchSection {
    fn default() -> Self {
        Self {
            empty_limit_secs: 30,
            unopened_limit_secs: 20,
            member_prune_mins: 10,
            max_members: 1000,
            leave_grace_secs: 5,
            reserve_for_secs: 60,
            rematch_hold_secs: 5 * 60,
            disconnect_grace_secs: 5,
            absent_after_secs: 5 * 60,
            end_free_secs: 60,
            nobody_connected_end_secs: 5 * 60,
            start_hold_secs: 60,
            host_grace_secs: 5 * 60,
            decided_grace_secs: 60,
            order_scope_secs: 1,
            orders_per_scope: 100,
        }
    }
}

/// Each human seat's pause time (D41), in seconds.
#[derive(Debug, Clone, Serialize, Deserialize, Documented, DocumentedFields)]
#[serde(default, deny_unknown_fields)]
pub struct PauseSection {
    /// Pause time each human seat has.
    pub budget_secs: u64,
    /// The least a voluntary pause costs, however short.
    pub min_charge_secs: u64,
    /// How long a pause lasts after its budget ran out.
    pub countdown_secs: u64,
}

impl Default for PauseSection {
    fn default() -> Self {
        Self {
            budget_secs: 5 * 60,
            min_charge_secs: 5,
            countdown_secs: 5,
        }
    }
}

/// Back-to-back AI-only matches with random settings in the last slot, so
/// the lobby always has something to watch.
#[derive(Debug, Clone, Serialize, Deserialize, Documented, DocumentedFields)]
#[serde(default, deny_unknown_fields)]
pub struct DemoSection {
    /// Reserves the last hosting slot for demos (--demo).
    pub enabled: bool,
    /// Game time a demo may play, in minutes, whatever the game limit says.
    pub game_limit_minutes: u64,
    /// The pause between two demos, in seconds, so the last one's engine
    /// has let go of the port.
    pub pause_secs: u64,
    /// The wait after a demo that could not open or start, in seconds.
    pub retry_secs: u64,
    /// The fewest players of a demo, if the map takes them.
    pub min_players: usize,
    /// The most players of a demo; crowded matches are the show.
    pub max_players: usize,
    /// The Petra difficulties a demo picks from (0 sandbox to 5 very hard).
    /// Weaker AIs build too slowly to be worth watching and sandbox does
    /// not fight at all.
    pub difficulties: Vec<u8>,
    /// The one victory condition of every demo; the others are switched off.
    pub victory: String,
    /// Starting resources as [amount, weight] pairs. Deathmatch (50000)
    /// ends before anything can be seen.
    pub resources: Vec<(u32, u32)>,
    /// Population cap types as [type, weight] pairs.
    pub population: Vec<(String, u32)>,
    /// How many teams, 0 for none, as [count, weight] pairs.
    pub team_counts: Vec<(i32, u32)>,
}

impl Default for DemoSection {
    fn default() -> Self {
        Self {
            enabled: false,
            game_limit_minutes: 90,
            pause_secs: 10,
            retry_secs: 30,
            min_players: 4,
            max_players: 14,
            difficulties: vec![3, 4, 5],
            victory: "conquest_civic_centers".to_string(),
            resources: vec![(300, 40), (500, 30), (1000, 20), (3000, 10)],
            population: vec![
                ("player".to_string(), 70),
                ("team".to_string(), 20),
                ("world".to_string(), 10),
            ],
            team_counts: vec![(0, 25), (2, 50), (3, 25)],
        }
    }
}

/// Chat and flare rate limits (D52); vanilla has none.
#[derive(Debug, Clone, Serialize, Deserialize, Documented, DocumentedFields)]
#[serde(default, deny_unknown_fields)]
pub struct ChatSection {
    /// The window the chat rates count over, in seconds.
    pub rate_scope_secs: u64,
    /// Messages a member may send in the window.
    pub rate_per_member: usize,
    /// Messages all unseated senders of a match share in the window, since
    /// a visitor can open more cookies than a per-member limit sees.
    pub rate_observers: usize,
    /// Messages kept for the backlog of a (re)connecting page.
    pub log_keep: usize,
    /// The window the flare rate counts over, in seconds. Vanilla's own
    /// limit, which the pages keep too, is 16 flares in 6 s.
    pub flare_scope_secs: u64,
    /// Flares a sender may send in the window.
    pub flare_maximum: usize,
}

impl Default for ChatSection {
    fn default() -> Self {
        Self {
            rate_scope_secs: 5,
            rate_per_member: 5,
            rate_observers: 20,
            log_keep: 500,
            flare_scope_secs: 6,
            flare_maximum: 16,
        }
    }
}

/// The pages' Feedback form.
#[derive(Debug, Clone, Serialize, Deserialize, Documented, DocumentedFields)]
#[serde(default, deny_unknown_fields)]
pub struct FeedbackSection {
    /// One feedback per visitor in this many seconds.
    pub gap_secs: u64,
    /// The largest screenshot taken, in bytes. The page sends at most
    /// 1280 px wide at JPEG quality 70, far under 2 MB.
    pub shot_max_bytes: usize,
    /// Screenshots kept; later feedback is text only.
    pub shots_max: usize,
    /// Feedback the whole server takes in global_window_secs: a visitor's
    /// cookie is free to get, so the per-visitor gap alone does not bound
    /// a flood.
    pub global_max: usize,
    /// The window of global_max, in seconds.
    pub global_window_secs: u64,
    /// The feedback log stops growing at this many bytes.
    pub log_max_bytes: u64,
    /// Entries /stats?feedback=1 lists, newest first.
    pub shown: usize,
}

impl Default for FeedbackSection {
    fn default() -> Self {
        Self {
            gap_secs: 30,
            shot_max_bytes: 2_000_000,
            shots_max: 2000,
            global_max: 20,
            global_window_secs: 600,
            log_max_bytes: 20 << 20,
            shown: 100,
        }
    }
}

/// The engines the server runs: the observer of --observe and each hosted
/// match's host.
#[derive(Debug, Clone, Serialize, Deserialize, Documented, DocumentedFields)]
#[serde(default, deny_unknown_fields)]
pub struct EngineSection {
    /// How long an engine may take until its feed connects, in seconds,
    /// before it is killed. The feed connects as the game starts, before a
    /// late joiner downloads the game state, so a long game needs no more.
    pub join_limit_secs: u64,
    /// How long a connected feed may be silent between turns, in seconds,
    /// before the engine is killed. Long enough to download and catch up on
    /// a game that has run for hours; a paused game sends keepalives.
    pub silence_limit_secs: u64,
    /// The wait before the --observe observer is restarted, in seconds; the
    /// restarted host refuses connections for a while, and each failed
    /// join costs the engine's startup.
    pub restart_delay_secs: u64,
    /// Run log dirs kept under <engine_dir>/logs, newest first.
    pub keep_logs: usize,
    /// Mods each hosted match's engine loads on top of public (--mod DIR,
    /// repeatable): directories holding a mod.json, such as
    /// ../argus-specula/mod for the Argus bot. The AIs they hold can be
    /// picked in the setup. Each game gets a copy as the mod is when the
    /// game starts.
    pub mods: Vec<PathBuf>,
}

impl Default for EngineSection {
    fn default() -> Self {
        Self {
            join_limit_secs: 30,
            silence_limit_secs: 120,
            restart_delay_secs: 5,
            keep_logs: 20,
            mods: Vec::new(),
        }
    }
}

/// The lobby's live match pictures.
#[derive(Debug, Clone, Serialize, Deserialize, Documented, DocumentedFields)]
#[serde(default, deny_unknown_fields)]
pub struct ThumbnailSection {
    /// Width and height in pixels.
    pub size: usize,
    /// WebP quality, 0 to 100.
    pub quality: f32,
    /// How long a drawing is served before it is drawn again, in seconds.
    /// The lobby refreshes every 15 s.
    pub ttl_secs: u64,
    /// A snapshot for the picture is taken every this many turns, and
    /// shown once the viewers' delay is over (50 turns are 10 s of game).
    pub every_turns: u32,
}

impl Default for ThumbnailSection {
    fn default() -> Self {
        Self {
            size: 256,
            quality: 75.0,
            ttl_secs: 10,
            every_turns: 50,
        }
    }
}

/// The live stream to the pages.
#[derive(Debug, Clone, Serialize, Deserialize, Documented, DocumentedFields)]
#[serde(default, deny_unknown_fields)]
pub struct LiveSection {
    /// The brotli quality of live frames and segments, 0 to 11; finished
    /// matches are recompressed at [history] compress_quality.
    pub brotli_quality: u32,
}

impl Default for LiveSection {
    fn default() -> Self {
        Self { brotli_quality: 5 }
    }
}

/// The Prometheus endpoint, a listener of its own so the public site and
/// any cache in front of it never serve it.
#[derive(Debug, Clone, Serialize, Deserialize, Documented, DocumentedFields)]
#[serde(default, deny_unknown_fields)]
pub struct MetricsSection {
    /// The address /metrics listens on (--metrics-address). Loopback by
    /// default: exposing it further is the operator's decision.
    pub address: String,
    /// The port /metrics listens on (--metrics-port). 0 turns it off.
    pub port: u16,
}

impl Default for MetricsSection {
    fn default() -> Self {
        Self {
            address: "127.0.0.1".to_string(),
            port: 9091,
        }
    }
}

impl FileConfig {
    pub fn load(path: &Path) -> Result<FileConfig, String> {
        let text = std::fs::read_to_string(path)
            .map_err(|error| format!("config {}: {error}", path.display()))?;
        toml::from_str(&text).map_err(|error| format!("config {}: {error}", path.display()))
    }

    /// The flags were applied already, so a bad value is reported however
    /// it was given.
    pub fn validate(&self) -> Result<(), String> {
        let hosting = &self.hosting;
        for entry in &hosting.trusted_proxies {
            if crate::admin::Net::parse(entry).is_none() {
                return Err(format!(
                    "[hosting] trusted_proxies: {entry:?} is not an address or CIDR range"
                ));
            }
        }
        if self.metrics.port != 0 && self.metrics.address.parse::<std::net::IpAddr>().is_err() {
            return Err(format!(
                "[metrics] address must be an IP address, got {:?}",
                self.metrics.address
            ));
        }
        if hosting.wall_limit_minutes == 0 || hosting.game_limit_minutes == 0 {
            return Err("the wall and game limits must be at least 1 minute".to_string());
        }
        if self.observe().is_some() && self.demo.enabled {
            return Err("--demo needs a hosting slot, so not --observe".to_string());
        }
        let slots = self.slots();
        if self.demo.enabled && slots == 0 {
            return Err("--demo needs a hosting slot, so not --slots 0".to_string());
        }
        let human = slots - u16::from(self.demo.enabled);
        if hosting.registered_slots < -1 || hosting.registered_slots > i32::from(human) {
            return Err(format!(
                "registered slots {}: expected -1 (half) or 0 to {human}, the slots open to players",
                hosting.registered_slots
            ));
        }
        if slots > 0 && u32::from(hosting.port_base) + u32::from(slots) - 1 > u32::from(u16::MAX) {
            return Err(format!(
                "{slots} slots from port {} run past port 65535",
                hosting.port_base
            ));
        }
        if !self.server.observe.is_empty()
            && self
                .server
                .observe
                .rsplit_once(':')
                .filter(|(host, port)| !host.is_empty() && port.parse::<u16>().is_ok())
                .is_none()
        {
            return Err(format!(
                "observe {}: expected HOST:PORT",
                self.server.observe
            ));
        }
        if crate::history::parse_size(&self.history.limit).is_none() {
            return Err(format!(
                "history limit {}: expected bytes or a size such as 500M or 1G",
                self.history.limit
            ));
        }
        if !self.accounts.public_url.is_empty() && !self.accounts.public_url.starts_with("http") {
            return Err(format!(
                "public URL {}: expected a URL such as https://example.org",
                self.accounts.public_url
            ));
        }
        for (name, quality) in [
            ("[history] compress_quality", self.history.compress_quality),
            ("[history] serve_quality", self.history.serve_quality),
            ("[live] brotli_quality", self.live.brotli_quality),
        ] {
            if quality > MAX_BROTLI_QUALITY {
                return Err(format!(
                    "{name} must be at most {MAX_BROTLI_QUALITY}, got {quality}"
                ));
            }
        }
        for (name, value) in [
            ("[history] pack_cache", self.history.pack_cache),
            ("[history] summary_cache", self.history.summary_cache),
            (
                "[match] order_scope_secs",
                self.game.order_scope_secs as usize,
            ),
            ("[match] orders_per_scope", self.game.orders_per_scope),
            ("[chat] rate_per_member", self.chat.rate_per_member),
            ("[chat] rate_observers", self.chat.rate_observers),
            ("[chat] flare_maximum", self.chat.flare_maximum),
            ("[thumbnails] size", self.thumbnails.size),
            (
                "[thumbnails] every_turns",
                self.thumbnails.every_turns as usize,
            ),
        ] {
            if value == 0 {
                return Err(format!("{name} must be at least 1"));
            }
        }
        if !(0.0..=100.0).contains(&self.thumbnails.quality) {
            return Err(format!(
                "[thumbnails] quality must be 0 to 100, got {}",
                self.thumbnails.quality
            ));
        }
        let demo = &self.demo;
        if demo.min_players == 0
            || demo.min_players > demo.max_players
            || demo.max_players > MAX_PLAYERS
        {
            return Err(format!(
                "[demo] needs 1 <= min_players <= max_players <= {MAX_PLAYERS}"
            ));
        }
        if demo.difficulties.is_empty()
            || demo
                .difficulties
                .iter()
                .any(|&level| usize::from(level) >= AI_DIFFICULTIES.len())
        {
            return Err(format!(
                "[demo] difficulties must list levels 0 to {}",
                AI_DIFFICULTIES.len() - 1
            ));
        }
        let accounts = &self.accounts;
        if accounts.session_days < 1 || accounts.state_minutes < 1 || accounts.pending_minutes < 1 {
            return Err(
                "[accounts] session_days, state_minutes and pending_minutes must be at least 1"
                    .to_string(),
            );
        }
        if demo.game_limit_minutes == 0 {
            return Err("[demo] game_limit_minutes must be at least 1".to_string());
        }
        crate::challenge::validate(&self.challenges)?;
        // A table whose weights add up to 0 has nothing to pick.
        if demo.resources.iter().map(|(_, weight)| weight).sum::<u32>() == 0
            || demo
                .population
                .iter()
                .map(|(_, weight)| weight)
                .sum::<u32>()
                == 0
            || demo
                .team_counts
                .iter()
                .map(|(_, weight)| weight)
                .sum::<u32>()
                == 0
        {
            return Err(
                "[demo] resources, population and team_counts need a nonzero weight".to_string(),
            );
        }
        Ok(())
    }

    pub fn observe(&self) -> Option<(String, String)> {
        self.server
            .observe
            .rsplit_once(':')
            .map(|(host, port)| (host.to_string(), port.to_string()))
    }

    /// The slots kept for signed-in hosts; `validate` has checked the
    /// number fits.
    pub fn registered_slots(&self) -> u16 {
        if self.accounts.discord_client_id.is_empty() {
            return 0;
        }
        let human = self.slots().saturating_sub(u16::from(self.demo.enabled));
        u16::try_from(self.hosting.registered_slots).unwrap_or(human / 2)
    }

    /// Both would feed the one socket, so observing hosts nothing.
    pub fn slots(&self) -> u16 {
        if self.server.observe.is_empty() {
            self.hosting.slots
        } else {
            0
        }
    }

    pub fn write_example(path: &Path) -> Result<(), String> {
        let body = toml::to_string(&FileConfig::default())
            .map_err(|error| format!("cannot serialize the default config: {error}"))?;
        // Serializing drops every comment, so each section's doc comments are
        // attached afterwards; values and prose then share one source each.
        let mut doc: DocumentMut = body
            .parse()
            .map_err(|error| format!("cannot parse the default config: {error}"))?;
        decorate_section::<ServerSection>(&mut doc, "server");
        decorate_section::<HostingSection>(&mut doc, "hosting");
        decorate_section::<HistorySection>(&mut doc, "history");
        decorate_section::<UsageSection>(&mut doc, "usage");
        decorate_section::<MetricsSection>(&mut doc, "metrics");
        decorate_section::<AccountsSection>(&mut doc, "accounts");
        decorate_section::<MatchSection>(&mut doc, "match");
        decorate_section::<PauseSection>(&mut doc, "pause");
        decorate_section::<DemoSection>(&mut doc, "demo");
        decorate_section::<ChatSection>(&mut doc, "chat");
        decorate_section::<FeedbackSection>(&mut doc, "feedback");
        decorate_section::<EngineSection>(&mut doc, "engine");
        decorate_section::<ThumbnailSection>(&mut doc, "thumbnails");
        decorate_section::<LiveSection>(&mut doc, "live");
        let challenge = challenge_example()?;
        // create_new, so a regenerate never wipes a tuned config.
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(path)
            .map_err(|error| format!("cannot create {}: {error}", path.display()))?;
        file.write_all(GENERATED_HEADER.as_bytes())
            .and_then(|()| file.write_all(doc.to_string().as_bytes()))
            .and_then(|()| file.write_all(challenge.as_bytes()))
            .map_err(|error| format!("cannot write {}: {error}", path.display()))
    }
}

// No challenge runs unless one is configured, so the example is all
// comment: its prose and its keys, ready to uncomment.
fn challenge_example() -> Result<String, String> {
    #[derive(Serialize)]
    struct Example {
        challenge: Vec<ChallengeSection>,
    }
    let body = toml::to_string(&Example {
        challenge: vec![ChallengeSection::default()],
    })
    .map_err(|error| format!("cannot serialize the example challenge: {error}"))?;
    let mut doc: DocumentMut = body
        .parse()
        .map_err(|error| format!("cannot parse the example challenge: {error}"))?;
    if let Some(table) = doc
        .get_mut("challenge")
        .and_then(|item| item.as_array_of_tables_mut())
        .and_then(|tables| tables.get_mut(0))
    {
        for (key, comment) in ChallengeSection::FIELD_NAMES
            .iter()
            .zip(ChallengeSection::FIELD_DOCS)
        {
            // A map is written as a table of its own, whose comment goes
            // before its header rather than inside it.
            if let Some(subtable) = table.get_mut(key).and_then(|item| item.as_table_mut()) {
                subtable
                    .decor_mut()
                    .set_prefix(format!("\n{}", comment_text(comment)));
            } else if let Some(mut key) = table.key_mut(key) {
                key.leaf_decor_mut().set_prefix(comment_text(comment));
            }
        }
    }
    let mut out = format!("\n{}", comment_text(ChallengeSection::DOCS));
    for line in doc.to_string().lines() {
        if line.starts_with('#') || line.is_empty() {
            out.push_str(line);
        } else {
            out.push_str("# ");
            out.push_str(line);
        }
        out.push('\n');
    }
    Ok(out)
}

// The operator reads a section's doc comments as the generated file's
// comments, so prose written for rustdoc is never retyped for TOML.
fn decorate_section<T: Documented + DocumentedFields>(doc: &mut DocumentMut, table: &str) {
    let Some(table_item) = doc.get_mut(table).and_then(|item| item.as_table_mut()) else {
        return;
    };
    prepend_comment(table_item.decor_mut(), T::DOCS);
    for (key, comment) in T::FIELD_NAMES.iter().zip(T::FIELD_DOCS) {
        if let Some(mut key) = table_item.key_mut(key) {
            key.leaf_decor_mut().set_prefix(comment_text(comment));
        }
    }
}

// The blank line between tables lives in the old prefix, so it is kept, or
// the tables would run together.
fn prepend_comment(decor: &mut Decor, comment: &str) {
    let old = decor
        .prefix()
        .and_then(|raw| raw.as_str())
        .unwrap_or_default();
    let gap = if old.starts_with('\n') { "\n" } else { "" };
    decor.set_prefix(format!("{gap}{}", comment_text(comment)));
}

fn comment_text(comment: &str) -> String {
    let mut out = String::new();
    for line in comment.lines() {
        out.push_str("# ");
        out.push_str(line.trim_end());
        out.push('\n');
    }
    out
}

pub struct Config {
    /// Matches hosted at once; 0 hosts none (`--observe`, or a feed
    /// started by hand).
    pub slots: u16,
    /// Of the slots other than the demo slot, those kept for signed-in
    /// hosts.
    pub registered_slots: u16,
    /// Slot `i` hosts its game on UDP port `port_base + i`.
    pub port_base: u16,
    /// Observer connections summed over every match; 0 refuses them all.
    pub max_observers: u32,
    pub observers_per_ip: u32,
    pub admin_key: Option<String>,
    /// Absolute: the engine reads a relative XDG path as relative to $HOME
    /// (`Paths::XDG_Path`).
    pub engine_dir: PathBuf,
    /// L1 (D18): how long an engine may run, pauses included.
    pub wall_limit: Duration,
    /// L2 (D19): how much game time a match may play.
    pub game_limit: Duration,
    /// Lets a host start a game whose every slot is an AI, to watch it.
    pub ai_only: bool,
    /// Challenge games launched per player id or address in an hour; 0
    /// for no limit.
    pub challenge_attempts_per_hour: u32,
    /// Setups open at once server-wide; 0 for no limit.
    pub max_open_setups: u32,
    /// Of those, the ones kept for signed-in hosts.
    pub registered_open_setups: u32,
    /// Setups one anonymous address may have open; 0 for no limit.
    pub open_setups_per_ip: u32,
    /// Keeps one slot running AI-only matches with random settings, so the
    /// lobby always has something to watch.
    pub demo: bool,
}

impl Config {
    /// The port of slot `index`; `parse_args` has checked it fits.
    pub fn port(&self, index: u16) -> u16 {
        self.port_base + index
    }

    /// One line for the startup log.
    pub fn summary(&self) -> String {
        let hosting = match self.slots {
            0 => "hosting off".to_string(),
            1 => format!("hosting 1 match on port {}", self.port_base),
            slots => format!(
                "hosting up to {slots} matches on ports {} to {}",
                self.port_base,
                self.port(slots - 1)
            ),
        };
        let registered = match self.registered_slots {
            0 => String::new(),
            1 => ", 1 slot kept for signed-in players".to_string(),
            n => format!(", {n} slots kept for signed-in players"),
        };
        let admin = if self.admin_key.is_some() {
            "admin key set"
        } else {
            "admin key off (no --admin-key)"
        };
        let ai_only = if self.ai_only {
            ", games with only AI players allowed"
        } else {
            ""
        };
        let per_ip = if self.observers_per_ip > 0 {
            format!(" ({} per address)", self.observers_per_ip)
        } else {
            String::new()
        };
        let demo = if self.demo {
            ", one slot runs demo matches"
        } else {
            ""
        };
        format!(
            "{hosting}{registered}, at most {} observers{per_ip}, {admin}, matches stop after {} min of wall time or {} min of game time{ai_only}{demo}",
            self.max_observers,
            self.wall_limit.as_secs() / 60,
            self.game_limit.as_secs() / 60
        )
    }
}
