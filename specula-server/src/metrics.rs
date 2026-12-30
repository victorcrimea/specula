//! Prometheus metrics, served on their own listener (`[metrics]`).
//!
//! Every label value comes from a fixed set or from a `&'static str` of the
//! server's own (or, for a challenge, its slug from the config), never from
//! what a visitor sent, so no request can add series. Nothing is labelled by match: a dashboard shows the server, the
//! history and the logs show a match.

use std::collections::HashMap;
use std::sync::LazyLock;
use std::sync::Mutex;
use std::time::Duration;
use std::time::Instant;

use prometheus::Counter;
use prometheus::Encoder;
use prometheus::Gauge;
use prometheus::Histogram;
use prometheus::HistogramVec;
use prometheus::IntCounter;
use prometheus::IntCounterVec;
use prometheus::IntGauge;
use prometheus::IntGaugeVec;
use prometheus::TextEncoder;
use prometheus::register_counter;
use prometheus::register_gauge;
use prometheus::register_histogram;
use prometheus::register_histogram_vec;
use prometheus::register_int_counter;
use prometheus::register_int_counter_vec;
use prometheus::register_int_gauge;
use prometheus::register_int_gauge_vec;
use rocket::Data;
use rocket::Request;
use rocket::Response;
use rocket::fairing::Fairing;
use rocket::fairing::Info;
use rocket::fairing::Kind;

// A game runs from a few minutes to the 4 h limit.
const GAME_SECONDS_BUCKETS: &[f64] = &[
    60.0, 300.0, 600.0, 900.0, 1200.0, 1800.0, 2700.0, 3600.0, 5400.0, 7200.0, 10800.0, 14400.0,
];
// Most requests are files and JSON; the slow tail is a replay zip or a
// history read that missed the caches.
const HTTP_SECONDS_BUCKETS: &[f64] = &[
    0.001, 0.0025, 0.005, 0.01, 0.025, 0.05, 0.1, 0.25, 0.5, 1.0, 2.5, 10.0,
];
// A release shown more than a frame late is already worth seeing.
const HISTORY_WRITE_BUCKETS: &[f64] = &[0.001, 0.005, 0.02, 0.1, 0.5, 2.0, 10.0, 60.0];
const LATE_SECONDS_BUCKETS: &[f64] = &[0.001, 0.005, 0.02, 0.05, 0.1, 0.25, 0.5, 1.0, 5.0];
// From a slot freeing at once to waiting out a whole game.
const QUEUE_WAIT_BUCKETS: &[f64] = &[
    5.0, 30.0, 60.0, 120.0, 300.0, 600.0, 1200.0, 1800.0, 3600.0, 7200.0, 14400.0,
];
// Negative: the slot came sooner than estimated.
const QUEUE_ERROR_BUCKETS: &[f64] = &[
    -3600.0, -1800.0, -900.0, -300.0, -120.0, -30.0, 30.0, 120.0, 300.0, 900.0, 1800.0, 3600.0,
];
const QUEUE_LEAVES: &[&str] = &["launched", "cancelled", "closed", "invalid"];
const COMPRESS_SECONDS_BUCKETS: &[f64] = &[1.0, 5.0, 15.0, 30.0, 60.0, 120.0, 300.0, 600.0, 1800.0];

const SOCKET_KINDS: &[&str] = &[
    "observer",
    "observer_detail",
    "play",
    "play_detail",
    "command",
    "setup",
    "chat",
];
const PHASES: &[&str] = &["setup", "loading", "running", "ended"];
/// The threads that survive a panic: `run_supervised` in main.rs restarts
/// the first two, the history writer drops the job that panicked.
const SUPERVISED_THREADS: &[&str] = &["watch_matches", "run_demos", "history_writer"];
const SLOT_STATES: &[&str] = &[
    "free",
    "used",
    "registered_free",
    "registered_used",
    "demo_free",
    "demo_used",
];
const RENDERERS: &[&str] = &["webgpu", "webgl2", "other"];
/// The game page's load stages as its load report names them, `other` for
/// anything else; `none` is a page whose renderer had not started.
const BOOT_STAGES: &[&str] = &[
    "engine",
    "compile",
    "graphics",
    "interface",
    "index",
    "worker",
    "stream",
    "terrain",
    "models",
    "waiting",
    "done",
    "other",
];
const BOOT_OUTCOMES: &[&str] = &["done", "closed", "failed"];
const BOOT_RENDERERS: &[&str] = &["webgpu", "webgl2", "none"];
// From a cached page in a moment to a phone giving up after minutes.
const BOOT_SECONDS_BUCKETS: &[f64] = &[
    1.0, 2.0, 5.0, 10.0, 20.0, 30.0, 45.0, 60.0, 90.0, 120.0, 180.0, 300.0,
];
// Kilobits a second, from a weak mobile link to a fast line.
const DOWNLOAD_KBPS_BUCKETS: &[f64] = &[
    250.0, 500.0, 1000.0, 2000.0, 5000.0, 10000.0, 20000.0, 50000.0, 100000.0, 200000.0, 500000.0,
];
const ADMIN_SWITCHES: &[&str] = &["anonymous_play", "new_games"];
const BAN_KINDS: &[&str] = &["player", "discord", "ip"];
const BANNED_ACTIONS: &[&str] = &["host", "join", "chat", "flare", "signin"];
const ADMIN_ACTIONS: &[&str] = &["end", "kick", "ban", "unban", "switch", "challenge_entry"];

// Matches and slots.

pub static SLOTS: LazyLock<IntGaugeVec> = LazyLock::new(|| {
    register_int_gauge_vec!(
        "specula_slots",
        "Hosting slots, by whether a match holds the slot and its pool: free and used are anonymous hosts' (free: open to anyone), registered_* those kept for or held by signed-in hosts, demo_* the demo slot",
        &["state"]
    )
    .unwrap()
});

pub static MATCHES: LazyLock<IntGaugeVec> = LazyLock::new(|| {
    register_int_gauge_vec!(
        "specula_matches",
        "Hosted matches in memory, by phase (loading: running, no turn encoded yet)",
        &["phase"]
    )
    .unwrap()
});

pub static STOPPING: LazyLock<IntGauge> = LazyLock::new(|| {
    register_int_gauge!(
        "specula_stopping",
        "1 once a stop signal came and new games are refused"
    )
    .unwrap()
});

pub static OBSERVER_SLOTS_OPEN: LazyLock<IntGauge> = LazyLock::new(|| {
    register_int_gauge!(
        "specula_observer_slots_open",
        "Observer sockets holding a slot of --max-observers"
    )
    .unwrap()
});

static SETUPS_OPENED: LazyLock<IntCounterVec> = LazyLock::new(|| {
    register_int_counter_vec!(
        "specula_setups_opened_total",
        "Setups opened, by kind (human, rematch, copy, demo)",
        &["kind"]
    )
    .unwrap()
});

static SETUPS_REFUSED: LazyLock<IntCounterVec> = LazyLock::new(|| {
    register_int_counter_vec!(
        "specula_setups_refused_total",
        "Setups that could not be opened, by reason",
        &["reason"]
    )
    .unwrap()
});

static SETUPS_CLOSED: LazyLock<IntCounterVec> = LazyLock::new(|| {
    register_int_counter_vec!(
        "specula_setups_closed_total",
        "Setups closed without a game, by reason",
        &["reason"]
    )
    .unwrap()
});

pub static QUEUE_LENGTH: LazyLock<IntGauge> = LazyLock::new(|| {
    register_int_gauge!(
        "specula_queue_length",
        "Setups whose host pressed Start waiting for a free hosting slot"
    )
    .unwrap()
});

pub static MATCH_MEMBERS: LazyLock<IntGauge> = LazyLock::new(|| {
    register_int_gauge!(
        "specula_match_members",
        "Members held by every hosted match, whether or not they are online"
    )
    .unwrap()
});

static QUEUE_WAIT: LazyLock<Histogram> = LazyLock::new(|| {
    register_histogram!(
        "specula_queue_wait_seconds",
        "How long a setup that launched waited in the queue",
        QUEUE_WAIT_BUCKETS.to_vec()
    )
    .unwrap()
});

static QUEUE_LEFT: LazyLock<IntCounterVec> = LazyLock::new(|| {
    register_int_counter_vec!(
        "specula_queue_left_total",
        "Setups that left the queue, by reason: launched, cancelled (the host), closed (setup closed), invalid (it could no longer start)",
        &["reason"]
    )
    .unwrap()
});

static QUEUE_ESTIMATE_ERROR: LazyLock<Histogram> = LazyLock::new(|| {
    register_histogram!(
        "specula_queue_estimate_error_seconds",
        "A launched setup's actual wait minus its first estimate",
        QUEUE_ERROR_BUCKETS.to_vec()
    )
    .unwrap()
});

static SIGNIN_OFFERS: LazyLock<IntCounterVec> = LazyLock::new(|| {
    register_int_counter_vec!(
        "specula_signin_offers_total",
        "Sign-in offers shown, by where: setup (an anonymous queued host while a slot kept for signed-in hosts is free)",
        &["where"]
    )
    .unwrap()
});

static SETUP_SIGNINS: LazyLock<IntCounter> = LazyLock::new(|| {
    register_int_counter!(
        "specula_setup_signins_total",
        "Setup members moved to the account they signed in to during the setup"
    )
    .unwrap()
});

static GAMES_STARTED: LazyLock<IntCounterVec> = LazyLock::new(|| {
    register_int_counter_vec!(
        "specula_games_started_total",
        "Games whose engine was started",
        &["demo"]
    )
    .unwrap()
});

static GAME_START_FAILED: LazyLock<IntCounterVec> = LazyLock::new(|| {
    register_int_counter_vec!(
        "specula_game_start_failed_total",
        "Launches that did not start an engine, by reason",
        &["reason"]
    )
    .unwrap()
});

static GAMES_ENDED: LazyLock<IntCounterVec> = LazyLock::new(|| {
    register_int_counter_vec!(
        "specula_games_ended_total",
        "Games whose engine has stopped, by reason",
        &["reason", "demo"]
    )
    .unwrap()
});

static GAME_DURATION: LazyLock<HistogramVec> = LazyLock::new(|| {
    register_histogram_vec!(
        "specula_game_duration_seconds",
        "Wall time from a game's launch to its engine's exit, pauses included",
        &["demo"],
        GAME_SECONDS_BUCKETS.to_vec()
    )
    .unwrap()
});

static GAME_TIME: LazyLock<HistogramVec> = LazyLock::new(|| {
    register_histogram_vec!(
        "specula_game_time_seconds",
        "Game time a game had reached when its engine exited",
        &["demo"],
        GAME_SECONDS_BUCKETS.to_vec()
    )
    .unwrap()
});

// Viewers and sockets.

static WEBSOCKETS: LazyLock<IntGaugeVec> = LazyLock::new(|| {
    register_int_gauge_vec!("specula_websockets", "Open websockets, by kind", &["kind"]).unwrap()
});

static WEBSOCKET_SENT: LazyLock<IntCounterVec> = LazyLock::new(|| {
    register_int_counter_vec!(
        "specula_websocket_sent_bytes_total",
        "Payload bytes sent on websockets, by kind",
        &["kind"]
    )
    .unwrap()
});

static WEBSOCKET_REFUSED: LazyLock<IntCounterVec> = LazyLock::new(|| {
    register_int_counter_vec!(
        "specula_websocket_closed_by_server_total",
        "Websockets the server closed with a reason, by reason",
        &["reason"]
    )
    .unwrap()
});

static COMMAND_REFUSED: LazyLock<IntCounterVec> = LazyLock::new(|| {
    register_int_counter_vec!(
        "specula_command_refused_total",
        "Player orders the server refused, by reason (rate, malformed)",
        &["reason"]
    )
    .unwrap()
});

static PAGE_VIEWS: LazyLock<IntCounterVec> = LazyLock::new(|| {
    register_int_counter_vec!(
        "specula_page_views_total",
        "HTML pages served, by page",
        &["page"]
    )
    .unwrap()
});

static SEAT_DISCONNECTS: LazyLock<IntCounter> = LazyLock::new(|| {
    register_int_counter!(
        "specula_seat_disconnects_total",
        "Seats whose last command socket closed while their game ran"
    )
    .unwrap()
});

static SEAT_RECONNECTS: LazyLock<IntCounter> = LazyLock::new(|| {
    register_int_counter!(
        "specula_seat_reconnects_total",
        "Seats that opened a command socket again after having none"
    )
    .unwrap()
});

static BEATS: LazyLock<IntCounterVec> = LazyLock::new(|| {
    register_int_counter_vec!(
        "specula_client_beats_total",
        "Usage beats the pages sent, by renderer",
        &["renderer"]
    )
    .unwrap()
});

static BOOT_OUTCOME: LazyLock<IntCounterVec> = LazyLock::new(|| {
    register_int_counter_vec!(
        "specula_boot_outcome_total",
        "Game page loads by how they ended (done, closed under the loading screen, failed), the stage reached and the renderer",
        &["stage", "outcome", "renderer"]
    )
    .unwrap()
});

static BOOT_SECONDS: LazyLock<HistogramVec> = LazyLock::new(|| {
    register_histogram_vec!(
        "specula_boot_seconds",
        "Seconds from the game page's navigation to its loading screen ending, of the loads that ended",
        &["renderer"],
        BOOT_SECONDS_BUCKETS.to_vec()
    )
    .unwrap()
});

static DOWNLOAD_SPEED: LazyLock<Histogram> = LazyLock::new(|| {
    register_histogram!(
        "specula_download_speed_kbps",
        "Kilobits a second of the game engine's download, of the pages that did not have it cached",
        DOWNLOAD_KBPS_BUCKETS.to_vec()
    )
    .unwrap()
});

static RENDER_FAILURES: LazyLock<IntCounter> = LazyLock::new(|| {
    register_int_counter!(
        "specula_client_render_failures_total",
        "Pages whose renderer could not start"
    )
    .unwrap()
});

static HTTP_REQUESTS: LazyLock<IntCounterVec> = LazyLock::new(|| {
    register_int_counter_vec!(
        "specula_http_requests_total",
        "HTTP responses, by route and status",
        &["route", "status"]
    )
    .unwrap()
});

static HTTP_DURATION: LazyLock<HistogramVec> = LazyLock::new(|| {
    register_histogram_vec!(
        "specula_http_request_duration_seconds",
        "Time from a request's arrival to its response, by route (a websocket counts to its upgrade)",
        &["route"],
        HTTP_SECONDS_BUCKETS.to_vec()
    )
    .unwrap()
});

// Engines.

static ENGINES_RUNNING: LazyLock<IntGauge> = LazyLock::new(|| {
    register_int_gauge!("specula_engines_running", "Engine processes running").unwrap()
});

static ENGINE_EXITS: LazyLock<IntCounterVec> = LazyLock::new(|| {
    register_int_counter_vec!(
        "specula_engine_exits_total",
        "Engine runs that ended, by outcome (clean, crashed, silent_killed, wait_failed, spawn_failed)",
        &["outcome"]
    )
    .unwrap()
});

static ENGINE_RSS: LazyLock<IntGauge> = LazyLock::new(|| {
    register_int_gauge!(
        "specula_engine_resident_memory_bytes",
        "Resident memory of every running engine, summed"
    )
    .unwrap()
});

static ENGINE_RSS_MAX: LazyLock<IntGauge> = LazyLock::new(|| {
    register_int_gauge!(
        "specula_engine_resident_memory_max_bytes",
        "Resident memory of the largest running engine"
    )
    .unwrap()
});

static ENGINE_CPU: LazyLock<Counter> = LazyLock::new(|| {
    register_counter!(
        "specula_engine_cpu_seconds_total",
        "CPU time the engines used (all threads), as seen at scrapes"
    )
    .unwrap()
});

static THREAD_PANICS: LazyLock<IntCounterVec> = LazyLock::new(|| {
    register_int_counter_vec!(
        "specula_thread_panics_total",
        "Panics caught in a background thread, which was restarted, by thread",
        &["thread"]
    )
    .unwrap()
});

pub static FEED_IDLE: LazyLock<Gauge> = LazyLock::new(|| {
    register_gauge!(
        "specula_feed_idle_max_seconds",
        "Longest time since a running match's feed last gave a turn"
    )
    .unwrap()
});

static PUBLISH_LATE: LazyLock<Histogram> = LazyLock::new(|| {
    register_histogram!(
        "specula_publish_late_seconds",
        "How long after its due time a delayed release reached the viewers",
        LATE_SECONDS_BUCKETS.to_vec()
    )
    .unwrap()
});

// Storage and background work.

static HISTORY_BYTES: LazyLock<IntGauge> = LazyLock::new(|| {
    register_int_gauge!(
        "specula_history_bytes",
        "Bytes the history holds on disk, in 4 KiB blocks"
    )
    .unwrap()
});

static HISTORY_LIMIT: LazyLock<IntGauge> = LazyLock::new(|| {
    register_int_gauge!("specula_history_limit_bytes", "The history's size limit").unwrap()
});

static HISTORY_MATCHES: LazyLock<IntGauge> = LazyLock::new(|| {
    register_int_gauge!("specula_history_matches", "Matches stored in the history").unwrap()
});

static HISTORY_EVICTIONS: LazyLock<IntCounterVec> = LazyLock::new(|| {
    register_int_counter_vec!(
        "specula_history_evictions_total",
        "Matches deleted to stay under the limit, by whether a human played (bot, human)",
        &["kind"]
    )
    .unwrap()
});

static HISTORY_EVICTED_BYTES: LazyLock<IntCounter> = LazyLock::new(|| {
    register_int_counter!(
        "specula_history_evicted_bytes_total",
        "Bytes freed by deleting matches"
    )
    .unwrap()
});

static HISTORY_OVER_LIMIT: LazyLock<IntCounter> = LazyLock::new(|| {
    register_int_counter!(
        "specula_history_over_limit_total",
        "Writes that left the history over its limit, every deletable match gone"
    )
    .unwrap()
});

static FEEDS_LOST: LazyLock<IntCounterVec> = LazyLock::new(|| {
    register_int_counter_vec!(
        "specula_feeds_lost_total",
        "Hosted feeds that closed before the game ended, by reason (closed, error)",
        &["reason"]
    )
    .unwrap()
});

static HISTORY_WRITE_QUEUE: LazyLock<IntGauge> = LazyLock::new(|| {
    register_int_gauge!("specula_history_write_queue", "History writes waiting").unwrap()
});

static HISTORY_WRITE_SECONDS: LazyLock<Histogram> = LazyLock::new(|| {
    register_histogram!(
        "specula_history_write_seconds",
        "Time per history write job, eviction included",
        HISTORY_WRITE_BUCKETS.to_vec()
    )
    .unwrap()
});

static COMPRESS_QUEUE: LazyLock<IntGaugeVec> = LazyLock::new(|| {
    register_int_gauge_vec!(
        "specula_compress_jobs",
        "History recompression jobs, by state (queued, running)",
        &["state"]
    )
    .unwrap()
});

static COMPRESS_DONE: LazyLock<IntCounterVec> = LazyLock::new(|| {
    register_int_counter_vec!(
        "specula_compress_jobs_total",
        "Recompression jobs finished, by outcome (ok, gone, error)",
        &["outcome"]
    )
    .unwrap()
});

static COMPRESS_DURATION: LazyLock<Histogram> = LazyLock::new(|| {
    register_histogram!(
        "specula_compress_duration_seconds",
        "Time a whole match's first recompression took",
        COMPRESS_SECONDS_BUCKETS.to_vec()
    )
    .unwrap()
});

static CACHE_REQUESTS: LazyLock<IntCounterVec> = LazyLock::new(|| {
    register_int_counter_vec!(
        "specula_cache_requests_total",
        "Cache lookups, by cache (summary, pack, thumb) and result (hit, miss)",
        &["cache", "result"]
    )
    .unwrap()
});

static REPLAY_DOWNLOADS: LazyLock<IntCounterVec> = LazyLock::new(|| {
    register_int_counter_vec!(
        "specula_replay_downloads_total",
        "Replay downloads, by source (zip: stored, files: zipped per request)",
        &["source"]
    )
    .unwrap()
});

static SIGNINS: LazyLock<IntCounterVec> = LazyLock::new(|| {
    register_int_counter_vec!(
        "specula_signins_total",
        "Discord sign-ins, by outcome (ok, new_account, failed, banned, pending_full, pending_ip)",
        &["outcome"]
    )
    .unwrap()
});

static SIGNUPS: LazyLock<IntCounterVec> = LazyLock::new(|| {
    register_int_counter_vec!(
        "specula_signups_total",
        "Nickname picks of new accounts, by outcome",
        &["outcome"]
    )
    .unwrap()
});

const PASSWORD_SIGNUPS: [&str; 7] = [
    "ok",
    "not_qualified",
    "banned",
    "bad_nickname",
    "taken",
    "bad_password",
    "failed",
];
const PASSWORD_SIGNINS: [&str; 5] = ["ok", "wrong", "throttled", "banned", "failed"];

static PASSWORD_SIGNUPS_TOTAL: LazyLock<IntCounterVec> = LazyLock::new(|| {
    register_int_counter_vec!(
        "specula_password_signups_total",
        "Nickname/password account creations, by outcome",
        &["outcome"]
    )
    .unwrap()
});

static PASSWORD_SIGNINS_TOTAL: LazyLock<IntCounterVec> = LazyLock::new(|| {
    register_int_counter_vec!(
        "specula_password_signins_total",
        "Nickname/password sign-ins, by outcome",
        &["outcome"]
    )
    .unwrap()
});

static SESSIONS_CREATED: LazyLock<IntCounter> = LazyLock::new(|| {
    register_int_counter!("specula_sessions_created_total", "Account sessions opened").unwrap()
});

static ADMIN_SWITCH: LazyLock<IntGaugeVec> = LazyLock::new(|| {
    register_int_gauge_vec!(
        "specula_admin_switch",
        "1 while an admin switch is on: anonymous_play off, new_games paused",
        &["switch"]
    )
    .unwrap()
});

static BANS: LazyLock<IntGaugeVec> = LazyLock::new(|| {
    register_int_gauge_vec!(
        "specula_bans",
        "Server-wide bans in force, by kind (player, discord, ip)",
        &["kind"]
    )
    .unwrap()
});

static BANNED_REFUSALS: LazyLock<IntCounterVec> = LazyLock::new(|| {
    register_int_counter_vec!(
        "specula_banned_refusals_total",
        "Requests refused by a server-wide ban, by what was asked",
        &["action"]
    )
    .unwrap()
});

static ADMIN_ACTIONS_TOTAL: LazyLock<IntCounterVec> = LazyLock::new(|| {
    register_int_counter_vec!(
        "specula_admin_actions_total",
        "What the admin page did, by action",
        &["action"]
    )
    .unwrap()
});

static FEEDBACK: LazyLock<IntCounterVec> = LazyLock::new(|| {
    register_int_counter_vec!(
        "specula_feedback_total",
        "Feedback form posts, by outcome",
        &["outcome"]
    )
    .unwrap()
});

const CHALLENGE_OUTCOMES: &[&str] = &["won", "survived", "defeated", "stopped", "unranked"];

static CHALLENGE_GAMES: LazyLock<IntCounterVec> = LazyLock::new(|| {
    register_int_counter_vec!(
        "specula_challenge_games_total",
        "Challenge games ended, by challenge and outcome (won, survived, defeated, stopped, unranked)",
        &["challenge", "outcome"]
    )
    .unwrap()
});

static CHALLENGE_CLAIMS: LazyLock<IntCounterVec> = LazyLock::new(|| {
    register_int_counter_vec!(
        "specula_challenge_claims_total",
        "Anonymous challenge results moved to an account on sign-in, by challenge",
        &["challenge"]
    )
    .unwrap()
});

/// Why `POST /<slug>/play`, a challenge rematch or a challenge setup's
/// Start was refused by the attempt limits (CHALLENGE.md 11).
const ATTEMPT_REFUSALS: &[&str] = &["running_id", "running_ip", "hourly_id", "hourly_ip"];

static CHALLENGE_ATTEMPT_REFUSALS: LazyLock<IntCounterVec> = LazyLock::new(|| {
    register_int_counter_vec!(
        "specula_challenge_attempt_refusals_total",
        "Challenge attempts refused by the attempt limits, by challenge and reason (running_id, running_ip, hourly_id, hourly_ip)",
        &["challenge", "reason"]
    )
    .unwrap()
});

static CHALLENGE_ENTRIES: LazyLock<IntGaugeVec> = LazyLock::new(|| {
    register_int_gauge_vec!(
        "specula_challenge_entries",
        "Rows on a challenge's leaderboard, by challenge",
        &["challenge"]
    )
    .unwrap()
});

/// The pid of every running engine and the CPU time it had used at the
/// last scrape, so the counter grows by what each used since.
static ENGINES: LazyLock<Mutex<HashMap<u32, Duration>>> = LazyLock::new(Mutex::default);

/// The statics register on first use, so without this a scrape before the
/// first event would be missing families rather than showing 0, and a
/// labelled family would have no series to graph at all.
pub fn init() {
    for state in SLOT_STATES {
        SLOTS.with_label_values(&[state]);
    }
    for phase in PHASES {
        MATCHES.with_label_values(&[phase]);
    }
    LazyLock::force(&STOPPING);
    LazyLock::force(&OBSERVER_SLOTS_OPEN);
    for kind in ["human", "rematch", "copy", "demo", "challenge"] {
        SETUPS_OPENED.with_label_values(&[kind]);
    }
    LazyLock::force(&SETUPS_REFUSED);
    LazyLock::force(&SETUPS_CLOSED);
    LazyLock::force(&QUEUE_LENGTH);
    LazyLock::force(&MATCH_MEMBERS);
    LazyLock::force(&QUEUE_WAIT);
    for reason in QUEUE_LEAVES {
        QUEUE_LEFT.with_label_values(&[reason]);
    }
    LazyLock::force(&QUEUE_ESTIMATE_ERROR);
    SIGNIN_OFFERS.with_label_values(&["setup"]);
    LazyLock::force(&SETUP_SIGNINS);
    for demo in ["false", "true"] {
        GAMES_STARTED.with_label_values(&[demo]);
        GAME_DURATION.with_label_values(&[demo]);
        GAME_TIME.with_label_values(&[demo]);
    }
    LazyLock::force(&GAME_START_FAILED);
    LazyLock::force(&GAMES_ENDED);
    for kind in SOCKET_KINDS {
        WEBSOCKETS.with_label_values(&[kind]);
        WEBSOCKET_SENT.with_label_values(&[kind]);
    }
    LazyLock::force(&WEBSOCKET_REFUSED);
    LazyLock::force(&PAGE_VIEWS);
    LazyLock::force(&SEAT_DISCONNECTS);
    LazyLock::force(&SEAT_RECONNECTS);
    for renderer in RENDERERS {
        BEATS.with_label_values(&[renderer]);
    }
    LazyLock::force(&RENDER_FAILURES);
    for renderer in BOOT_RENDERERS {
        BOOT_SECONDS.with_label_values(&[renderer]);
        for outcome in BOOT_OUTCOMES {
            for stage in BOOT_STAGES {
                BOOT_OUTCOME.with_label_values(&[stage, outcome, renderer]);
            }
        }
    }
    LazyLock::force(&DOWNLOAD_SPEED);
    LazyLock::force(&HTTP_REQUESTS);
    LazyLock::force(&HTTP_DURATION);
    LazyLock::force(&ENGINES_RUNNING);
    for outcome in ["clean", "crashed", "silent_killed"] {
        ENGINE_EXITS.with_label_values(&[outcome]);
    }
    LazyLock::force(&ENGINE_RSS);
    LazyLock::force(&ENGINE_RSS_MAX);
    LazyLock::force(&ENGINE_CPU);
    for thread in SUPERVISED_THREADS {
        THREAD_PANICS.with_label_values(&[thread]);
    }
    LazyLock::force(&FEED_IDLE);
    LazyLock::force(&PUBLISH_LATE);
    LazyLock::force(&HISTORY_BYTES);
    LazyLock::force(&HISTORY_LIMIT);
    LazyLock::force(&HISTORY_MATCHES);
    for kind in ["bot", "human"] {
        HISTORY_EVICTIONS.with_label_values(&[kind]);
    }
    LazyLock::force(&HISTORY_EVICTED_BYTES);
    LazyLock::force(&HISTORY_OVER_LIMIT);
    for reason in ["closed", "error"] {
        FEEDS_LOST.with_label_values(&[reason]);
    }
    LazyLock::force(&HISTORY_WRITE_QUEUE);
    LazyLock::force(&HISTORY_WRITE_SECONDS);
    for state in ["queued", "running"] {
        COMPRESS_QUEUE.with_label_values(&[state]);
    }
    for outcome in ["ok", "gone", "error"] {
        COMPRESS_DONE.with_label_values(&[outcome]);
    }
    LazyLock::force(&COMPRESS_DURATION);
    for cache in ["summary", "pack", "thumb"] {
        for result in ["hit", "miss"] {
            CACHE_REQUESTS.with_label_values(&[cache, result]);
        }
    }
    for source in ["zip", "files"] {
        REPLAY_DOWNLOADS.with_label_values(&[source]);
    }
    for outcome in ["ok", "new_account", "failed"] {
        SIGNINS.with_label_values(&[outcome]);
    }
    LazyLock::force(&SIGNUPS);
    for outcome in PASSWORD_SIGNUPS {
        PASSWORD_SIGNUPS_TOTAL.with_label_values(&[outcome]);
    }
    for outcome in PASSWORD_SIGNINS {
        PASSWORD_SIGNINS_TOTAL.with_label_values(&[outcome]);
    }
    LazyLock::force(&SESSIONS_CREATED);
    LazyLock::force(&FEEDBACK);
    for switch in ADMIN_SWITCHES {
        ADMIN_SWITCH.with_label_values(&[switch]);
    }
    for kind in BAN_KINDS {
        BANS.with_label_values(&[kind]);
    }
    for action in BANNED_ACTIONS {
        BANNED_REFUSALS.with_label_values(&[action]);
    }
    for action in ADMIN_ACTIONS {
        ADMIN_ACTIONS_TOTAL.with_label_values(&[action]);
    }
    LazyLock::force(&CHALLENGE_GAMES);
    LazyLock::force(&CHALLENGE_CLAIMS);
    LazyLock::force(&CHALLENGE_ENTRIES);
}

/// The configured challenges' series, so each shows 0 before its first
/// game.
pub fn challenges_configured(slugs: &[&str]) {
    for slug in slugs {
        for outcome in CHALLENGE_OUTCOMES {
            CHALLENGE_GAMES.with_label_values(&[slug, outcome]);
        }
        CHALLENGE_CLAIMS.with_label_values(&[slug]);
        CHALLENGE_ENTRIES.with_label_values(&[slug]);
        for reason in ATTEMPT_REFUSALS {
            CHALLENGE_ATTEMPT_REFUSALS.with_label_values(&[slug, reason]);
        }
    }
}

/// `reason` is one of `ATTEMPT_REFUSALS`.
pub fn challenge_attempt_refused(slug: &str, reason: &'static str) {
    CHALLENGE_ATTEMPT_REFUSALS
        .with_label_values(&[slug, reason])
        .inc();
}

/// `outcome` is one of `CHALLENGE_OUTCOMES`.
pub fn challenge_game(slug: &str, outcome: &'static str) {
    CHALLENGE_GAMES.with_label_values(&[slug, outcome]).inc();
}

pub fn challenge_claims(slug: &str, count: usize) {
    CHALLENGE_CLAIMS
        .with_label_values(&[slug])
        .inc_by(count as u64);
}

pub fn challenge_entries(slug: &str, count: usize) {
    CHALLENGE_ENTRIES
        .with_label_values(&[slug])
        .set(i64::try_from(count).unwrap_or(i64::MAX));
}

pub fn encode() -> String {
    refresh_engines();
    let mut buf = Vec::new();
    // Writing into a Vec cannot fail; only a malformed family could, and
    // every family here is registered through the checked macros.
    if let Err(error) = TextEncoder::new().encode(&prometheus::gather(), &mut buf) {
        eprintln!("cannot encode the metrics: {error}");
    }
    String::from_utf8_lossy(&buf).into_owned()
}

/// A label from one of the server's own messages: their wording may change
/// without notice, a label should not carry spaces.
fn slug(text: &'static str) -> String {
    let mut slug = String::with_capacity(text.len());
    for c in text.chars() {
        if c.is_ascii_alphanumeric() {
            slug.push(c.to_ascii_lowercase());
        } else if !slug.ends_with('_') {
            slug.push('_');
        }
    }
    slug.trim_matches('_').to_string()
}

fn flag(value: bool) -> &'static str {
    if value { "true" } else { "false" }
}

pub fn setup_opened(kind: &'static str) {
    SETUPS_OPENED.with_label_values(&[kind]).inc();
}

pub fn setup_refused(reason: &'static str) {
    SETUPS_REFUSED.with_label_values(&[&slug(reason)]).inc();
}

pub fn setup_closed(reason: &'static str) {
    SETUPS_CLOSED.with_label_values(&[reason]).inc();
}

/// `reason` is one of `QUEUE_LEAVES`.
pub fn queue_left(reason: &'static str) {
    QUEUE_LEFT.with_label_values(&[reason]).inc();
}

/// A queued setup launched after `waited`; `estimate` is the first wait it
/// was shown, if any.
pub fn queue_launched(waited: Duration, estimate: Option<Duration>) {
    queue_left("launched");
    QUEUE_WAIT.observe(waited.as_secs_f64());
    if let Some(estimate) = estimate {
        QUEUE_ESTIMATE_ERROR.observe(waited.as_secs_f64() - estimate.as_secs_f64());
    }
}

/// `place` is a fixed name, such as "setup".
pub fn signin_offered(place: &'static str) {
    SIGNIN_OFFERS.with_label_values(&[place]).inc();
}

pub fn setup_signin() {
    SETUP_SIGNINS.inc();
}

pub fn game_started(demo: bool) {
    GAMES_STARTED.with_label_values(&[flag(demo)]).inc();
}

pub fn game_start_failed(reason: &'static str) {
    GAME_START_FAILED.with_label_values(&[&slug(reason)]).inc();
}

pub fn game_ended(reason: &'static str, demo: bool, wall: Option<Duration>, game: Duration) {
    let demo = flag(demo);
    GAMES_ENDED.with_label_values(&[&slug(reason), demo]).inc();
    if let Some(wall) = wall {
        GAME_DURATION
            .with_label_values(&[demo])
            .observe(wall.as_secs_f64());
    }
    GAME_TIME
        .with_label_values(&[demo])
        .observe(game.as_secs_f64());
}

/// Counts one websocket of `kind` while it lives, and what is sent on it.
pub struct SocketGuard {
    open: IntGauge,
    sent: IntCounter,
}

impl SocketGuard {
    pub fn new(kind: &'static str) -> Self {
        let open = WEBSOCKETS.with_label_values(&[kind]);
        open.inc();
        Self {
            open,
            sent: WEBSOCKET_SENT.with_label_values(&[kind]),
        }
    }

    pub fn sent(&self, bytes: usize) {
        self.sent.inc_by(bytes as u64);
    }
}

impl Drop for SocketGuard {
    fn drop(&mut self) {
        self.open.dec();
    }
}

pub fn socket_closed_by_server(reason: &'static str) {
    WEBSOCKET_REFUSED.with_label_values(&[&slug(reason)]).inc();
}

pub fn command_refused(reason: &'static str) {
    COMMAND_REFUSED.with_label_values(&[reason]).inc();
}

pub fn page_view(page: &'static str) {
    PAGE_VIEWS.with_label_values(&[page]).inc();
}

pub fn seat_disconnected() {
    SEAT_DISCONNECTS.inc();
}

pub fn seat_reconnected() {
    SEAT_RECONNECTS.inc();
}

pub fn beat(renderer: &str) {
    let renderer = RENDERERS
        .iter()
        .find(|known| known.eq_ignore_ascii_case(renderer))
        .unwrap_or(&"other");
    BEATS.with_label_values(&[renderer]).inc();
}

pub fn render_failed() {
    RENDER_FAILURES.inc();
}

/// A game page's load report: how it ended, at which stage, with which
/// renderer (the page's own name for it), after `seconds`, and the engine
/// download's speed when it came over the network.
pub fn boot(outcome: &str, stage: &str, renderer: &str, seconds: Option<f64>, kbps: Option<f64>) {
    let Some(outcome) = BOOT_OUTCOMES.iter().find(|known| **known == outcome) else {
        return;
    };
    let stage = BOOT_STAGES
        .iter()
        .find(|known| **known == stage)
        .unwrap_or(&"other");
    let renderer = match renderer.to_ascii_lowercase().as_str() {
        "webgpu" => "webgpu",
        "webgl" | "webgl2" => "webgl2",
        _ => "none",
    };
    BOOT_OUTCOME
        .with_label_values(&[stage, outcome, renderer])
        .inc();
    if *outcome == "done"
        && let Some(seconds) = seconds
    {
        BOOT_SECONDS.with_label_values(&[renderer]).observe(seconds);
    }
    if let Some(kbps) = kbps {
        DOWNLOAD_SPEED.observe(kbps);
    }
}

/// Counts every response by its route, so a websocket's upgrade and a
/// 404 are counted too.
pub struct Http;

/// When the request arrived, in its local cache.
struct Arrived(Instant);

#[rocket::async_trait]
impl Fairing for Http {
    fn info(&self) -> Info {
        Info {
            name: "metrics",
            kind: Kind::Request | Kind::Response,
        }
    }

    async fn on_request(&self, request: &mut Request<'_>, _: &mut Data<'_>) {
        request.local_cache(|| Arrived(Instant::now()));
    }

    async fn on_response<'r>(&self, request: &'r Request<'_>, response: &mut Response<'r>) {
        // The handler's name, not the URI: a URI carries match ids.
        let route = request
            .route()
            .and_then(|route| route.name.as_deref())
            .unwrap_or("none");
        let status = response.status().code.to_string();
        HTTP_REQUESTS.with_label_values(&[route, &status]).inc();
        let arrived = request.local_cache(|| Arrived(Instant::now()));
        HTTP_DURATION
            .with_label_values(&[route])
            .observe(arrived.0.elapsed().as_secs_f64());
    }
}

/// Holds an engine's pid in the scraped set while the engine runs.
pub struct EngineGuard(u32);

impl EngineGuard {
    pub fn new(pid: u32) -> Self {
        ENGINES
            .lock()
            .unwrap()
            .insert(pid, crate::engine_load::cpu(pid).unwrap_or_default());
        crate::engine_load::track(pid);
        ENGINES_RUNNING.inc();
        Self(pid)
    }
}

impl Drop for EngineGuard {
    fn drop(&mut self) {
        ENGINES.lock().unwrap().remove(&self.0);
        crate::engine_load::untrack(self.0);
        ENGINES_RUNNING.dec();
    }
}

pub fn engine_exited(outcome: &'static str) {
    ENGINE_EXITS.with_label_values(&[outcome]).inc();
}

pub fn thread_panic(thread: &'static str) {
    THREAD_PANICS.with_label_values(&[thread]).inc();
}

/// What an engine used after the last scrape before its exit is lost: the
/// process is reaped by then.
fn refresh_engines() {
    let mut engines = ENGINES.lock().unwrap();
    let (mut total, mut largest) = (0, 0);
    for (pid, seen) in engines.iter_mut() {
        if let Some(cpu) = crate::engine_load::cpu(*pid) {
            ENGINE_CPU.inc_by(cpu.saturating_sub(*seen).as_secs_f64());
            *seen = cpu;
        }
        let rss = crate::engine_load::rss(*pid).unwrap_or(0);
        total += rss;
        largest = largest.max(rss);
    }
    ENGINE_RSS.set(total);
    ENGINE_RSS_MAX.set(largest);
}

pub fn publish_late(late: Duration) {
    PUBLISH_LATE.observe(late.as_secs_f64());
}

pub fn history_size(bytes: u64, limit: u64, matches: usize) {
    HISTORY_BYTES.set(i64::try_from(bytes).unwrap_or(i64::MAX));
    HISTORY_LIMIT.set(i64::try_from(limit).unwrap_or(i64::MAX));
    HISTORY_MATCHES.set(i64::try_from(matches).unwrap_or(i64::MAX));
}

pub fn history_evicted(human: bool, bytes: u64) {
    let kind = if human { "human" } else { "bot" };
    HISTORY_EVICTIONS.with_label_values(&[kind]).inc();
    HISTORY_EVICTED_BYTES.inc_by(bytes);
}

pub fn feed_lost(reason: &'static str) {
    FEEDS_LOST.with_label_values(&[reason]).inc();
}

pub fn history_write_queued() {
    HISTORY_WRITE_QUEUE.inc();
}

pub fn history_write_done(took: Duration) {
    HISTORY_WRITE_QUEUE.dec();
    HISTORY_WRITE_SECONDS.observe(took.as_secs_f64());
}

pub fn history_over_limit() {
    HISTORY_OVER_LIMIT.inc();
}

pub fn compress_queue(queued: usize, running: usize) {
    COMPRESS_QUEUE
        .with_label_values(&["queued"])
        .set(i64::try_from(queued).unwrap_or(i64::MAX));
    COMPRESS_QUEUE
        .with_label_values(&["running"])
        .set(i64::try_from(running).unwrap_or(i64::MAX));
}

pub fn compress_done(outcome: &'static str) {
    COMPRESS_DONE.with_label_values(&[outcome]).inc();
}

pub fn compress_took(took: Duration) {
    COMPRESS_DURATION.observe(took.as_secs_f64());
}

pub fn cache(cache: &'static str, hit: bool) {
    let result = if hit { "hit" } else { "miss" };
    CACHE_REQUESTS.with_label_values(&[cache, result]).inc();
}

pub fn replay_download(source: &'static str) {
    REPLAY_DOWNLOADS.with_label_values(&[source]).inc();
}

pub fn signin(outcome: &'static str) {
    SIGNINS.with_label_values(&[outcome]).inc();
}

pub fn signup(outcome: &'static str) {
    SIGNUPS.with_label_values(&[&slug(outcome)]).inc();
}

/// `outcome` is one of `PASSWORD_SIGNUPS`.
pub fn password_signup(outcome: &'static str) {
    PASSWORD_SIGNUPS_TOTAL.with_label_values(&[outcome]).inc();
}

/// `outcome` is one of `PASSWORD_SIGNINS`.
pub fn password_signin(outcome: &'static str) {
    PASSWORD_SIGNINS_TOTAL.with_label_values(&[outcome]).inc();
}

pub fn session_created() {
    SESSIONS_CREATED.inc();
}

pub fn feedback(outcome: &'static str) {
    FEEDBACK.with_label_values(&[&slug(outcome)]).inc();
}

/// `switch` is one of `ADMIN_SWITCHES`.
pub fn admin_switch(switch: &'static str, on: bool) {
    ADMIN_SWITCH.with_label_values(&[switch]).set(i64::from(on));
}

/// `kind` is one of `BAN_KINDS`.
pub fn bans(kind: &'static str, count: usize) {
    BANS.with_label_values(&[kind])
        .set(i64::try_from(count).unwrap_or(i64::MAX));
}

/// `action` is one of `BANNED_ACTIONS`.
pub fn banned_refusal(action: &'static str) {
    BANNED_REFUSALS.with_label_values(&[action]).inc();
}

/// `action` is one of `ADMIN_ACTIONS`.
pub fn admin_action(action: &'static str) {
    ADMIN_ACTIONS_TOTAL.with_label_values(&[action]).inc();
}
