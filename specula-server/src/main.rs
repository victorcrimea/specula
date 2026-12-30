mod accounts;
mod actors;
mod admin;
mod catalog;
mod challenge;
mod chat;
mod classify;
mod compress;
mod config;
mod delta;
mod detail;
mod engine_load;
mod feed;
mod flare;
mod groups;
mod history;
mod lease;
mod limit;
mod metrics;
mod nickname;
mod observer;
mod pause;
mod play;
mod registry;
mod replay_zip;
mod score;
mod seats;
mod settings;
mod setup;
mod stop;
mod terrain;
mod thumb;
mod usage;
mod view;
mod web;
mod wire;

use std::collections::HashMap;
use std::collections::HashSet;
use std::fs::File;
use std::fs::TryLockError;
use std::io;
use std::io::BufReader;
use std::io::ErrorKind;
use std::os::unix::fs::FileTypeExt;
use std::os::unix::net::UnixListener;
use std::os::unix::net::UnixStream;
use std::panic::AssertUnwindSafe;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::Mutex;
use std::time::Duration;
use std::time::Instant;

use rocket::State;
use rocket::config::Shutdown as ShutdownConfig;
use rocket::fairing::AdHoc;
use rocket::fs::FileServer;
use rocket::futures::SinkExt;
use rocket::futures::StreamExt;
use rocket::http::ContentType;
use rocket::http::CookieJar;
use rocket::http::Header;
use rocket::tokio::sync::broadcast::Receiver;
use rocket::tokio::sync::broadcast::error::RecvError;
use rocket::tokio::time::MissedTickBehavior;
use rocket_ws::Channel;
use rocket_ws::WebSocket;
use rocket_ws::frame::CloseCode;
use rocket_ws::frame::CloseFrame;
use specula_assets::command::COMMAND_VERSION;
use specula_assets::command::Command as Order;
use specula_assets::command::GROUP_TAG;
use specula_assets::command::GroupContents;
use specula_assets::command::GroupSave;
use specula_assets::command::OBSERVERS_FULL;
use specula_assets::command::OBSERVERS_HIDDEN;
use specula_assets::command::SELECTION_DEFINE_TAG;
use specula_assets::command::SELECTION_USE_TAG;
use specula_assets::command::TAKEN_OVER;
use specula_assets::command::Tokened;

use crate::accounts::Accounts;
use crate::accounts::Player;
use crate::admin::Admin;
use crate::admin::AdminKey;
use crate::admin::ClientIp;
use crate::classify::Classifier;
use crate::config::Config;
use crate::config::FileConfig;
use crate::delta::DeltaMeter;
use crate::feed::Record;
use crate::history::History;
use crate::history::StoredReplay;
use crate::lease::Lease;
use crate::play::Play;
use crate::registry::DetailGuard;
use crate::registry::MatchId;
use crate::registry::Registry;
use crate::usage::Usage;
use crate::view::Hub;
use crate::view::Message;
use crate::view::SummaryBody;
use crate::view::View;

const USAGE: &str = "usage: specula-server [SOCKET] [--config FILE] \
                     [--observe HOST:PORT | [--slots N] \
                     [--registered-slots N] [--port-base PORT]] [--max-observers N] [--admin-key KEY] \
                     [--delay SECONDS] [--history DIR] [--history-limit SIZE] [--usage DIR] \
                     [--engine-dir DIR] [--stats-key KEY] [--metrics-address IP] \
                     [--metrics-port PORT] [--wall-limit MINUTES] \
                     [--game-limit MINUTES] [--allow-ai-only] [--demo] \
                     [--compress-workers N] [--accounts FILE] \
                     [--discord-client-id ID --public-url URL]\n       \
                     specula-server --write-example-config PATH";

#[rocket::main]
async fn main() {
    let launch = match parse_args() {
        Ok(launch) => launch,
        Err(error) => {
            eprintln!("{error}");
            eprintln!("{USAGE}");
            std::process::exit(2);
        }
    };
    let args = match launch {
        Launch::Run(args) => *args,
        Launch::WriteExample(path) => {
            if let Err(error) = FileConfig::write_example(&path) {
                eprintln!("{error}");
                std::process::exit(1);
            }
            println!("wrote the example config to {}", path.display());
            return;
        }
    };
    let Args {
        socket: path,
        observe,
        config,
        delay,
        history_dir,
        history_limit,
        usage_dir,
        stats_key,
        compress_workers,
        accounts,
        admin_db,
    } = args;
    // Startup takes every engine, pid file and socket under the socket base
    // for a dead server's leftovers, so a second server on the same base
    // would end the first one's games; it must refuse before touching any.
    // The lock is the OS's, so it is gone with the process, however it ends.
    let _instance_lock = match lock_socket_base(&path) {
        Ok(lock) => lock,
        Err(error) => {
            eprintln!("cannot lock {path}{INSTANCE_LOCK_SUFFIX}: {error}");
            std::process::exit(1);
        }
    };
    println!("viewers see the game {} s late", delay.as_secs());
    println!("{}", config.summary());
    let config = Arc::new(config);
    let history = if history_limit == 0 {
        println!("history off: only the current and the previous match are kept");
        None
    } else {
        match History::open(history_dir.clone(), history_limit) {
            Ok(history) => {
                println!("{}", history.summary());
                let history = Arc::new(Mutex::new(history));
                compress::start(compress_workers, &history);
                Some(history)
            }
            Err(error) => {
                eprintln!(
                    "cannot open the history in {}: {error}",
                    history_dir.display()
                );
                std::process::exit(1);
            }
        }
    };

    let usage = match Usage::open(usage_dir.clone(), stats_key) {
        Ok(usage) => {
            println!("{}", usage.summary());
            Arc::new(usage)
        }
        Err(error) => {
            eprintln!(
                "cannot open the usage log in {}: {error}",
                usage_dir.display()
            );
            std::process::exit(1);
        }
    };

    let accounts = match accounts {
        None => Accounts::off(),
        Some(settings) => {
            let db = settings.db.clone();
            match Accounts::open(settings) {
                Ok(accounts) => accounts,
                Err(error) => {
                    eprintln!("cannot open the accounts in {}: {error}", db.display());
                    std::process::exit(1);
                }
            }
        }
    };
    println!("{}", accounts.summary());

    if let Err(error) = std::fs::create_dir_all(&config.engine_dir) {
        eprintln!(
            "cannot create the engine dir {}: {error}",
            config.engine_dir.display()
        );
        std::process::exit(1);
    }
    println!("engine logs and caches in {}", config.engine_dir.display());

    // Only hosting sets games up; an observer needs none of it.
    let catalog = if config.slots == 0 {
        None
    } else {
        match catalog::data_dir().and_then(|root| {
            let mods = catalog::engine_mods()?;
            Ok((catalog::Catalog::load(&root, &mods)?, root))
        }) {
            Ok((catalog, root)) => {
                println!("{}", catalog.summary(&root));
                Some(catalog)
            }
            Err(error) => {
                eprintln!("cannot read the setup catalog: {error}");
                std::process::exit(1);
            }
        }
    };

    let supervised = observe.is_some();
    let broadcast = if config.slots == 0 {
        // A server older than the instance lock does not take it, so the
        // socket itself is asked whether anyone still listens on it.
        if UnixStream::connect(&path).is_ok() {
            eprintln!("another server is listening on {path}");
            std::process::exit(1);
        }
        if let Err(error) = remove_stale_socket(&path) {
            eprintln!("cannot remove stale socket {path}: {error}");
            std::process::exit(1);
        }
        let listener = match UnixListener::bind(&path) {
            Ok(listener) => listener,
            Err(error) => {
                eprintln!("cannot listen on {path}: {error}");
                std::process::exit(1);
            }
        };
        println!("waiting for an observer on {path}");
        let hub = registry::spawn_hub(delay, history.clone(), None);
        let feed_hub = Arc::clone(&hub);
        // The feed is blocking std I/O, so it gets its own thread rather
        // than a slot in Rocket's async runtime.
        std::thread::spawn(move || {
            run_supervised("accept_observers", || {
                accept_observers(&listener, &feed_hub)
            })
        });
        if let Some((host, port)) = observe {
            let supervisor_hub = Arc::clone(&hub);
            let socket = path.clone();
            let engine_dir = config.engine_dir.clone();
            std::thread::spawn(move || {
                observer::supervise(&host, &port, &socket, &engine_dir, &supervisor_hub)
            });
        }
        Some(hub)
    } else {
        // As `observer::supervise`: an engine an older server left behind,
        // and the matches' engines, which a dead server cannot list.
        observer::kill_recorded(&path);
        observer::kill_stale(&path);
        None
    };
    let registry = Arc::new(Registry::new(
        Arc::clone(&config),
        path.clone(),
        delay,
        history.clone(),
        broadcast,
        catalog,
        Arc::clone(&usage),
    ));
    let challenges = match challenge::Challenges::open(
        &config::tuning().challenges,
        registry.catalog().map(|(catalog, _)| catalog),
        &admin_db,
        accounts.enabled(),
        history,
        u32::try_from(delay.as_secs()).unwrap_or(u32::MAX),
    ) {
        Ok(challenges) => Arc::new(challenges),
        Err(error) => {
            eprintln!("{error}");
            std::process::exit(1);
        }
    };
    if let Some(summary) = challenges.summary() {
        println!("{summary}");
    }
    registry.set_challenges(Arc::clone(&challenges));
    let admin = match &config.admin_key {
        None => Admin::off(),
        Some(key) => match Admin::open(key.clone(), &admin_db, &registry) {
            Ok(admin) => admin,
            Err(error) => {
                eprintln!(
                    "cannot open the admin's bans in {}: {error}",
                    admin_db.display()
                );
                std::process::exit(1);
            }
        },
    };
    println!("{}", admin.summary(&registry));
    if config.slots > 0 {
        let watcher = Arc::clone(&registry);
        std::thread::spawn(move || run_supervised("watch_matches", || watcher.watch_matches()));
    }
    std::thread::spawn(|| crate::engine_load::sample_forever());
    if config.demo {
        let demos = Arc::clone(&registry);
        std::thread::spawn(move || run_supervised("run_demos", || demos.run_demos()));
    }

    serve_metrics(&registry);

    // Signals are `stop::watch`'s: Rocket's own handling would end the web
    // server, and with it every hosted match, on the first one.
    let figment = rocket::Config::figment().merge((
        "shutdown",
        ShutdownConfig {
            ctrlc: false,
            signals: HashSet::new(),
            ..ShutdownConfig::default()
        },
    ));
    // Unset keeps Rocket's own sources (ROCKET_* env, Rocket.toml), which
    // deployments already set the port with.
    let server = &config::tuning().server;
    let figment = if server.address.is_empty() {
        figment
    } else {
        figment.merge(("address", server.address.as_str()))
    };
    let figment = if server.port == 0 {
        figment
    } else {
        figment.merge(("port", server.port))
    };
    let ignited = rocket::custom(figment)
        .manage(Arc::clone(&registry))
        .manage(usage)
        .manage(config)
        .manage(Arc::new(accounts))
        .manage(Arc::new(admin))
        .manage(challenges)
        .manage(web::Pkg::default())
        .manage(web::AssetsSize::default())
        .manage(web::AtlasVersions::default())
        .mount(
            "/",
            rocket::routes![
                viewer,
                detail_viewer,
                match_page,
                match_map_page,
                play_status,
                new_status,
                lobby,
                match_thumb,
                match_replay,
                match_timeline,
                play_new,
                feedback,
                consent,
                stats_shot,
                setup_socket,
                chat_socket,
                play_action,
                claim_setup,
                play_kick,
                play_ban_member,
                observer_flare,
                play_viewer,
                play_detail_viewer,
                play_segment_file,
                play_detail_segment_file,
                play_terrain,
                play_data,
                play_command,
                play_summary,
                web::terrain,
                web::data,
                segment_file,
                detail_segment_file,
                match_info,
                match_uuid,
                match_summary,
                match_settings,
                match_copy,
                catalog_json,
                beat,
                stats,
                stats_login,
                web::index,
                web::page,
                web::pkg_file,
                web::asset,
                web::selection_atlas,
                web::icon_atlas,
                web::feedback_script,
                web::gui_file,
                web::lang_file,
                accounts::discord_start,
                accounts::discord_callback,
                accounts::signup_page,
                accounts::me,
                accounts::signup,
                accounts::signup_password,
                accounts::signin_password,
                accounts::signout,
                accounts::delete,
                admin::form,
                admin::login,
                admin::page,
                admin::state,
                admin::switch,
                admin::ban,
                admin::unban,
                admin::end,
                admin::kick,
                challenge::page,
                challenge::state,
                challenge::open_list,
                challenge::play,
                challenge::admin_remove
            ],
        )
        .mount("/", FileServer::from(config::web_root()))
        .attach(metrics::Http)
        .attach(AdHoc::on_response("Cache-Control", |_, response| {
            Box::pin(async move {
                // What is not named by its content (pages, the worker, the
                // pointers) keeps its name across builds, and a browser
                // left to guess may pair a new page with an old worker.
                if !response.headers().contains("Cache-Control") {
                    response.set_header(Header::new("Cache-Control", "no-cache"));
                }
            })
        }))
        .ignite()
        .await;
    // Ignited first, so the handler is in place before the server listens.
    let result = match ignited {
        Ok(rocket) => {
            rocket::tokio::spawn(stop::watch(
                Arc::clone(&registry),
                rocket.shutdown(),
                supervised.then(|| path.clone()),
            ));
            rocket.launch().await
        }
        Err(error) => Err(error),
    };
    if supervised {
        observer::kill_recorded(&path);
    }
    registry.kill_all();
    if let Err(error) = result {
        eprintln!("web server failed: {error}");
        std::process::exit(1);
    }
}

#[rocket::get("/metrics")]
fn metrics_route(registry: &State<Arc<Registry>>) -> (ContentType, String) {
    registry.refresh_metrics();
    (ContentType::Plain, metrics::encode())
}

/// The endpoint is a side show: failing to bind it is reported and the
/// matches go on without it.
fn serve_metrics(registry: &Arc<Registry>) {
    let settings = &config::tuning().metrics;
    if settings.port == 0 {
        println!("metrics endpoint off");
        return;
    }
    let Ok(address) = settings.address.parse::<std::net::IpAddr>() else {
        eprintln!("metrics endpoint off: bad address {}", settings.address);
        return;
    };
    metrics::init();
    let port = settings.port;
    // Signals stay `stop::watch`'s here too, or the first one would stop
    // this server alone.
    let figment = rocket::Config::figment()
        .merge(("address", address))
        .merge(("port", port))
        .merge((
            "shutdown",
            ShutdownConfig {
                ctrlc: false,
                signals: HashSet::new(),
                ..ShutdownConfig::default()
            },
        ))
        .merge(("cli_colors", false))
        .merge(("log_level", rocket::config::LogLevel::Critical));
    let registry = Arc::clone(registry);
    rocket::tokio::spawn(async move {
        let launched = rocket::custom(figment)
            .manage(registry)
            .mount("/", rocket::routes![metrics_route])
            .launch()
            .await;
        if let Err(error) = launched {
            eprintln!("metrics endpoint on {address}:{port} failed: {error}");
        }
    });
    println!("metrics endpoint on http://{address}:{port}/metrics");
}

/// Runs `body` until it returns, again after each panic: these threads
/// enforce the limits, close setups and free memory, and a silent end would
/// leave the web server answering with nothing behind it.
fn run_supervised(thread: &'static str, body: impl Fn()) {
    while std::panic::catch_unwind(AssertUnwindSafe(&body)).is_err() {
        // The panic hook has already printed the message and location.
        eprintln!("{thread} thread panicked, restarting it");
        crate::metrics::thread_panic(thread);
        // A panic on every pass must not spin.
        std::thread::sleep(Duration::from_secs(1));
    }
}

fn accept_observers(listener: &UnixListener, hub: &Arc<Hub>) {
    // One observer at a time: each one is a whole match.
    for stream in listener.incoming() {
        match stream {
            Ok(stream) => {
                println!("observer connected");
                hub.start_feed();
                match serve(stream, hub, None) {
                    Ok(()) => println!("observer disconnected"),
                    Err(error) => eprintln!("observer feed failed: {error}"),
                }
                // Whether the host quit, the game was won or the observer
                // died, this match gets no more turns; a new observer starts
                // a new one.
                hub.end_match();
            }
            Err(error) => eprintln!("accept failed: {error}"),
        }
    }
}

#[rocket::get("/g/<id>/ws")]
fn viewer(
    id: MatchId,
    socket: WebSocket,
    registry: &State<Arc<Registry>>,
    usage: &State<Arc<Usage>>,
    cookies: &CookieJar<'_>,
    player: Player,
    admin: Option<AdminKey>,
) -> Option<Channel<'static>> {
    let hub = registry.resolve(id)?.hub?;
    // The admin watches without the delay and is never shut out (D55).
    if admin.is_some() {
        return Some(relay(socket, "observer", (), move || {
            hub.subscribe(View::Live)
        }));
    }
    if registry.hidden(id) {
        return Some(close_with(socket, OBSERVERS_HIDDEN, "hidden"));
    }
    let visitor = player.id.clone();
    let slot = match registry.observer_slot(id, visitor.as_deref(), player.ip) {
        Ok(slot) => slot,
        Err(reason) => return Some(close_with(socket, OBSERVERS_FULL, reason)),
    };
    let watch = usage.watch(cookies);
    let counted = hub.observer_guard();
    Some(relay(
        socket,
        "observer",
        (watch, counted, slot),
        move || hub.subscribe(View::Observer),
    ))
}

/// The detail stream, which viewers hold open only while they have
/// something selected.
#[rocket::get("/g/<id>/detail")]
fn detail_viewer(
    id: MatchId,
    socket: WebSocket,
    registry: &State<Arc<Registry>>,
    player: Player,
    admin: Option<AdminKey>,
) -> Option<Channel<'static>> {
    let hub = registry.resolve(id)?.hub?;
    let mut permit = None;
    let view = if admin.is_some() {
        View::Live
    } else if registry.hidden(id) {
        return Some(close_with(socket, OBSERVERS_HIDDEN, "hidden"));
    } else {
        // Each detail socket rides on one of the visitor's own `/ws`
        // sockets, or the cap on those would not bound these.
        match registry.detail_slot(id, player.id.as_deref()) {
            Ok(found) => permit = found,
            Err(()) => return Some(close_with(socket, OBSERVERS_FULL, "no observer")),
        }
        View::Observer
    };
    Some(relay_detail(socket, permit, move || {
        hub.subscribe_detail(view)
    }))
}

/// The match's page: the 3D page on the live stream for the visitor who
/// holds the seat, with the delay for anyone else; the client asks
/// `play/status` which it is. The same HTML for every visitor.
#[rocket::get("/g/<id>?<t>")]
#[allow(clippy::too_many_arguments)]
async fn match_page(
    t: Option<&str>,
    id: MatchId,
    registry: &State<Arc<Registry>>,
    pkg: &State<web::Pkg>,
    assets: &State<web::AssetsSize>,
    atlases: &State<web::AtlasVersions>,
    usage: &State<Arc<Usage>>,
    cookies: &CookieJar<'_>,
    referrer: usage::Referrer,
) -> Option<web::IndexPage> {
    // A setup is its own page (D13); one that closed says why.
    if registry.setup_page(id) {
        return web::render("setup.html", pkg, assets, atlases, usage, cookies, referrer)
            .await
            .map(web::IndexPage::Page);
    }
    let source = registry.resolve(id)?;
    // An ended match is its replay (D23), which the worker opens only from
    // a moment.
    if t.is_none() && source.replay_only() {
        return Some(web::IndexPage::Redirect(Box::new(
            rocket::response::Redirect::to(format!("/g/{id}?t=0")),
        )));
    }
    web::render("index.html", pkg, assets, atlases, usage, cookies, referrer)
        .await
        .map(web::IndexPage::Page)
}

#[rocket::get("/g/<id>/map?<t>")]
#[allow(clippy::too_many_arguments)]
async fn match_map_page(
    t: Option<&str>,
    id: MatchId,
    registry: &State<Arc<Registry>>,
    pkg: &State<web::Pkg>,
    assets: &State<web::AssetsSize>,
    atlases: &State<web::AtlasVersions>,
    usage: &State<Arc<Usage>>,
    cookies: &CookieJar<'_>,
    referrer: usage::Referrer,
) -> Option<web::IndexPage> {
    if registry.setup_page(id) {
        return Some(web::IndexPage::Redirect(Box::new(
            rocket::response::Redirect::to(format!("/g/{id}")),
        )));
    }
    let source = registry.resolve(id)?;
    // As for `match_page`.
    if t.is_none() && source.replay_only() {
        return Some(web::IndexPage::Redirect(Box::new(
            rocket::response::Redirect::to(format!("/g/{id}/map?t=0")),
        )));
    }
    web::render("map.html", pkg, assets, atlases, usage, cookies, referrer)
        .await
        .map(web::IndexPage::Page)
}

/// What the page reads about the visitor's seat in the match.
#[rocket::get("/g/<id>/play/status")]
fn play_status(id: MatchId, registry: &State<Arc<Registry>>, player: Player) -> Option<Json> {
    let visitor = player.id.clone();
    let status = match registry.hosted(id) {
        // A demo has no host to wait for, so its page must not warn that
        // the match ends when the host leaves.
        Some(found) => {
            let status = found.play.status(visitor.as_deref());
            play::Status {
                ai_only: status.ai_only && !found.demo,
                ..status
            }
        }
        // The broadcast has no seats, but the observer page still asks. A
        // dropped match has no seat routes left, only its rematch.
        None => {
            let rematch = registry.ended_owned(id, visitor.as_deref());
            if rematch.is_none() {
                registry.resolve(id)?;
            }
            play::Status {
                running: false,
                mine: false,
                defeated: false,
                watch: false,
                rematch: rematch.unwrap_or(false),
                ai_only: false,
                seat: None,
                limits: None,
                next: None,
                admin_ended: registry.admin_ended(id),
                admin_live: false,
                challenge: None,
            }
        }
    };
    let next = visitor
        .as_deref()
        .and_then(|visitor| registry.rematch_of(id, visitor));
    // What the admin's `/g/<id>` streams is live while a hub holds the
    // match; a stored match plays as for anyone.
    let admin_live = player.admin
        && registry
            .resolve(id)
            .is_some_and(|source| source.hub.is_some());
    let status = play::Status {
        limits: registry.limits(id),
        next,
        admin_live,
        challenge: registry.challenge_of(id),
        ..status
    };
    Some(Json(
        play::setup_json(&status),
        Header::new("Cache-Control", "no-store"),
    ))
}

#[derive(rocket::Responder)]
#[response(content_type = "json")]
struct Json(String, Header<'static>);

/// A running match's thumbnail (M41), what an observer would see now.
#[rocket::get("/g/<id>/thumb")]
async fn match_thumb(id: MatchId, registry: &State<Arc<Registry>>) -> Option<Thumbnail> {
    let found = registry.hosted(id)?;
    let bytes = rocket::tokio::task::spawn_blocking(move || found.thumb_webp())
        .await
        .ok()??;
    Some(Thumbnail(
        bytes.to_vec(),
        Header::new("Cache-Control", "public, max-age=10"),
    ))
}

#[derive(rocket::Responder)]
#[response(content_type = "image/webp")]
struct Thumbnail(Vec<u8>, Header<'static>);

/// A hosted match's replay for vanilla 0 A.D., once observers have reached
/// its end, so the download gives nothing of the delay away.
#[rocket::get("/g/<id>/replay.zip")]
async fn match_replay(id: MatchId, registry: &State<Arc<Registry>>) -> Option<ReplayZip> {
    let source = registry.resolve(id)?;
    if !source.replay_only() {
        return None;
    }
    let (replay, started_ms) = source.replay()?;
    let folder = replay_zip::folder_name(started_ms, &id.to_string());
    let disposition = format!("attachment; filename=\"{folder}.zip\"");
    let files = match replay {
        StoredReplay::Zip(path) => {
            metrics::replay_download("zip");
            let bytes = rocket::tokio::fs::read(path).await.ok()?;
            return Some(ReplayZip(
                bytes,
                Header::new("Content-Disposition", disposition),
                Header::new("Cache-Control", "no-store"),
            ));
        }
        // From before the zip was stored, until the recompression reaches it.
        StoredReplay::Files(files) => {
            metrics::replay_download("files");
            files
        }
    };
    let bytes = rocket::tokio::task::spawn_blocking(move || {
        let mut read = Vec::with_capacity(files.len());
        for (name, path) in files {
            read.push((name, std::fs::read(path).ok()?));
        }
        let zipped = replay_zip::build(&folder, &read, started_ms / 1000);
        if let Err(error) = &zipped {
            eprintln!("cannot zip the replay of {folder}: {error}");
        }
        zipped.ok()
    })
    .await
    .ok()??;
    Some(ReplayZip(
        bytes,
        Header::new("Content-Disposition", disposition),
        Header::new("Cache-Control", "no-store"),
    ))
}

/// What a timeline request is answered with.
#[derive(rocket::Responder)]
enum Timeline {
    /// The finished timeline, which never changes.
    Final(web::Encoded<Vec<u8>>),
    Running(RunningTimeline),
}

/// The lines due so far; `X-Timeline-Until` is the `since` of the next
/// request.
#[derive(rocket::Responder)]
#[response(content_type = "application/x-ndjson")]
struct RunningTimeline(Vec<u8>, Header<'static>, Header<'static>);

/// A match's public chat, flares and observer notifications by turn (M43).
/// The chat log of every channel is never served.
#[rocket::get("/g/<id>/timeline.jsonl?<since>")]
async fn match_timeline(
    id: MatchId,
    since: Option<u64>,
    brotli: web::AcceptsBrotli,
    registry: &State<Arc<Registry>>,
    player: Player,
) -> Option<Timeline> {
    let source = registry.observable(id)?;
    // An active player's page never asks, and the lines include what
    // observers say that the players must not read while the game runs.
    if let Some(found) = registry.hosted(id)
        && found.state() != registry::MatchState::Ended
        && chat::viewer(&found, player.id.as_deref()).active
    {
        return None;
    }
    let ndjson = ContentType::new("application", "x-ndjson");
    if source.replay_only() && source.names_fixed_match() && since.is_none() {
        let (plain, packed) = source.timeline_paths()?;
        let use_brotli = packed.is_some() && (brotli.accepts() || plain.is_none());
        let path = match (packed, plain) {
            (Some(packed), _) if use_brotli => packed,
            (_, Some(plain)) => plain,
            _ => return None,
        };
        let mut bytes = rocket::tokio::fs::read(path).await.ok()?;
        // Only the brotli copy is left and the client cannot take it.
        let use_brotli = if use_brotli && !brotli.accepts() {
            bytes = rocket::tokio::task::spawn_blocking(move || compress::decompress(&bytes))
                .await
                .ok()?
                .ok()?;
            false
        } else {
            use_brotli
        };
        return Some(Timeline::Final(web::Encoded::new(
            bytes,
            ndjson,
            use_brotli,
            "public, max-age=31536000, immutable",
        )));
    }
    // Taken before the lines are read, so a line added meanwhile is still
    // ahead of the next request's `since`.
    let cutoff = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_millis() as u64);
    let from = since.unwrap_or(0);
    // Lines are not in due order: an observer's is due at once and may
    // follow a player's that is not, so a byte offset would lose one.
    let lines = match source.timeline_due(from, cutoff) {
        Some(lines) => lines,
        // Only a match the hub has let go of is read from its file.
        None => {
            let (plain, packed) = source.timeline_paths()?;
            rocket::tokio::task::spawn_blocking(move || {
                let bytes = match plain {
                    Some(plain) => std::fs::read(plain).ok()?,
                    None => compress::decompress(&std::fs::read(packed?).ok()?).ok()?,
                };
                let mut out = Vec::new();
                for line in bytes.split_inclusive(|byte| *byte == b'\n') {
                    if line.last() != Some(&b'\n') {
                        break;
                    }
                    let Ok(value) = serde_json::from_slice::<serde_json::Value>(line) else {
                        continue;
                    };
                    let due = value["due"].as_u64().unwrap_or(0);
                    if from <= due && due < cutoff {
                        out.extend_from_slice(line);
                    }
                }
                Some(out)
            })
            .await
            .ok()??
        }
    };
    Some(Timeline::Running(RunningTimeline(
        lines,
        Header::new("X-Timeline-Until", cutoff.to_string()),
        Header::new("Cache-Control", "no-store"),
    )))
}

#[derive(rocket::Responder)]
#[response(content_type = "application/zip")]
struct ReplayZip(Vec<u8>, Header<'static>, Header<'static>);

/// The lobby's lists (M40); a visitor's own game is in `/new`.
#[rocket::get("/lobby.json?<replays>&<unfinished>&<demo>")]
fn lobby(
    registry: &State<Arc<Registry>>,
    replays: Option<usize>,
    unfinished: Option<bool>,
    demo: Option<bool>,
) -> Option<Json> {
    if registry.broadcast().is_some() {
        return None;
    }
    Some(Json(
        registry.lobby_json(
            replays.unwrap_or(20).min(200),
            unfinished.unwrap_or(false),
            demo.unwrap_or(false),
        ),
        Header::new("Cache-Control", "no-store"),
    ))
}

/// The setup form's state: which game, if any, is the visitor's, and how
/// many setups wait for a slot. A setup needs no slot, so New game is open
/// to anyone.
#[rocket::get("/new")]
fn new_status(registry: &State<Arc<Registry>>, player: Player) -> Option<Json> {
    if registry.broadcast().is_some() {
        return None;
    }
    let own = player
        .id
        .clone()
        .and_then(|visitor| registry.own_hosted(&visitor));
    Some(Json(
        play::form_json(
            own,
            registry.latest_running(),
            registry.stopping(),
            registry.queue_length(),
            registry.new_games_off(),
            registry.anonymous_off() && player.account.is_none(),
        ),
        Header::new("Cache-Control", "no-store"),
    ))
}

/// What opening a setup for a visitor needs first, for `/new` and a copy:
/// play mode, no server ban, the visitor's cookie (the page set it when it
/// loaded) and the nickname they play under.
fn host_prelude(
    registry: &Registry,
    accounts: &Accounts,
    admin: &Admin,
    form: &HashMap<String, String>,
    player: &Player,
) -> Result<(String, nickname::Nickname), rocket::response::status::BadRequest<&'static str>> {
    let refuse = rocket::response::status::BadRequest;
    if registry.broadcast().is_some() {
        return Err(refuse("not in play mode"));
    }
    if admin.banned(player) {
        metrics::banned_refusal("host");
        return Err(refuse(SERVER_BAN_REASON));
    }
    let visitor = player.id.clone().ok_or(refuse("no visitor cookie"))?;
    let typed = form
        .get("nickname")
        .and_then(|name| nickname::Nickname::parse(name));
    let nickname = accounts.nickname_for(player, typed).map_err(refuse)?;
    Ok((visitor, nickname))
}

/// Opens a setup for the visitor (D13) and answers its UUID; the text says
/// why not. The form is the nickname only.
#[rocket::post("/new", data = "<form>")]
fn play_new(
    form: rocket::form::Form<HashMap<String, String>>,
    registry: &State<Arc<Registry>>,
    usage: &State<Arc<Usage>>,
    accounts: &State<Arc<Accounts>>,
    admin: &State<Arc<Admin>>,
    cookies: &CookieJar<'_>,
    player: Player,
) -> Result<String, rocket::response::status::BadRequest<&'static str>> {
    let refuse = rocket::response::status::BadRequest;
    let (visitor, nickname) = host_prelude(registry, accounts, admin, &form, &player)?;
    // A stale batch is the browser's, so it only means defaults, never a
    // refusal.
    let batch = form
        .get("settings")
        .and_then(|text| serde_json::from_str::<serde_json::Value>(text).ok())
        .filter(serde_json::Value::is_object);
    registry
        .open_setup(
            &visitor,
            nickname,
            None,
            batch.as_ref(),
            registry::Host {
                registered: player.account.is_some(),
                admin: player.admin,
                ip: challenge::attempt_ip(&player),
            },
            None,
        )
        .map(|id| {
            // The log keeps to the browser's id, which the consent is for.
            usage.setup(
                usage::visitor(cookies)
                    .filter(|_| usage::consented(cookies))
                    .as_deref(),
                &id.to_string(),
            );
            id.to_string()
        })
        .map_err(refuse)
}

/// Opens a setup from the settings match `mid` of game `id` started with,
/// for the visitor to host with no seat (Play this setup); `seeds` is
/// "same" or "new". Answers the new UUID; the text says why not.
#[rocket::post("/g/<id>/match/<mid>/copy", data = "<form>")]
#[allow(clippy::too_many_arguments)]
fn match_copy(
    id: MatchId,
    mid: &str,
    form: rocket::form::Form<HashMap<String, String>>,
    registry: &State<Arc<Registry>>,
    usage: &State<Arc<Usage>>,
    accounts: &State<Arc<Accounts>>,
    admin: &State<Arc<Admin>>,
    cookies: &CookieJar<'_>,
    player: Player,
) -> Result<String, rocket::response::status::BadRequest<&'static str>> {
    let refuse = rocket::response::status::BadRequest;
    let (visitor, nickname) = host_prelude(registry, accounts, admin, &form, &player)?;
    let mid = u64::from_str_radix(mid, 16).map_err(|_| refuse("no such match"))?;
    let same_seeds = match form.get("seeds").map(String::as_str) {
        Some("same") => true,
        Some("new") => false,
        _ => return Err(refuse("no seeds choice")),
    };
    registry
        .copy_setup(
            &visitor,
            nickname,
            id,
            mid,
            same_seeds,
            registry::Host {
                registered: player.account.is_some(),
                admin: player.admin,
                ip: challenge::attempt_ip(&player),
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
        .map_err(refuse)
}

/// The settings a match started with, for its Match Settings dialog. The
/// seeds are left out: vanilla's description does not show them either.
#[rocket::get("/g/<id>/match/<mid>/settings")]
fn match_settings(
    id: MatchId,
    mid: &str,
    registry: &State<Arc<Registry>>,
    admin: Option<AdminKey>,
) -> Option<Json> {
    registry.catalog()?;
    let admin = admin.is_some();
    let (mut attributes, live) = registry
        .watchable(id, admin)?
        .attributes(u64::from_str_radix(mid, 16).ok()?)?;
    if let Some(settings) = attributes["settings"].as_object_mut() {
        settings.remove("Seed");
        settings.remove("AISeed");
    }
    let observers = attributes
        .get("specula")
        .filter(|block| block.is_object())
        .map(|block| {
            serde_json::json!({
                "mode": block["observerMode"],
                "delay": block["delay"],
            })
        });
    let body = serde_json::json!({
        "attributes": attributes,
        "observers": observers,
        "copy": true,
        "same_seeds": !live || admin,
    });
    Some(Json(
        body.to_string(),
        Header::new("Cache-Control", "no-store"),
    ))
}

/// The setup catalog (maps, civs, AIs, ...) the setup socket sends first,
/// for the pages that describe a match's settings.
#[rocket::get("/catalog.json")]
fn catalog_json(registry: &State<Arc<Registry>>) -> Option<Json> {
    let (_, json) = registry.catalog()?;
    Some(Json(
        json.to_string(),
        Header::new("Cache-Control", "public, max-age=60"),
    ))
}

/// The player's page's Resign, Pause, Claim, End, Exit, Rematch and Flare,
/// for the visitor's game; the text says why not. A rematch answers the new
/// game's UUID, and Loaded (its first view is in) the start hold.
#[rocket::post("/g/<id>/play/<action>?<x>&<z>&<tab>")]
#[allow(clippy::too_many_arguments)]
fn play_action(
    id: MatchId,
    action: &str,
    x: Option<f32>,
    z: Option<f32>,
    tab: Option<&str>,
    registry: &State<Arc<Registry>>,
    admin: &State<Arc<Admin>>,
    player: Player,
) -> Result<String, rocket::response::status::BadRequest<&'static str>> {
    let refuse = rocket::response::status::BadRequest;
    let visitor = player.id.clone().ok_or(refuse("no visitor cookie"))?;
    // Also once the match is dropped, from the end screen left open.
    if action == "rematch" {
        if admin.banned(&player) {
            metrics::banned_refusal("host");
            return Err(refuse(SERVER_BAN_REASON));
        }
        return registry
            .rematch(
                &visitor,
                id,
                registry::Host {
                    registered: player.account.is_some(),
                    admin: player.admin,
                    ip: challenge::attempt_ip(&player),
                },
            )
            .map(|new| new.to_string())
            .map_err(refuse);
    }
    let found = registry.hosted(id).ok_or(refuse("not in play mode"))?;
    let play = &found.play;
    if !play.holds(&visitor, tab) {
        return Err(refuse(TAKEN_OVER_REASON));
    }
    match action {
        "resign" => play.resign(&visitor).map(|()| String::new()),
        "pause" => play.set_paused(&visitor, true).map(|()| String::new()),
        "resume" => play.set_paused(&visitor, false).map(|()| String::new()),
        "claim" => play.claim(&visitor).map(|()| String::new()),
        "loaded" => play.loaded(&visitor),
        "end" => play.end(&visitor).map(|()| String::new()),
        "flare" => match (x, z) {
            (Some(x), Some(z)) => play.flare(&visitor, x, z).map(|()| String::new()),
            _ => Err("no position"),
        },
        _ => Err("unknown action"),
    }
    .map_err(refuse)
}

/// A setup member who signed in from the setup page's offer, in another
/// tab: their membership moves from the browser's anonymous cookie, which
/// the request still carries, to the account.
#[rocket::post("/g/<id>/claim")]
fn claim_setup(
    id: MatchId,
    registry: &State<Arc<Registry>>,
    accounts: &State<Arc<accounts::Accounts>>,
    cookies: &CookieJar<'_>,
    player: Player,
) -> Result<(), rocket::response::status::BadRequest<&'static str>> {
    let refuse = rocket::response::status::BadRequest;
    let account = player.account.ok_or(refuse("not signed in"))?;
    let old = accounts
        .visitor(cookies)
        .ok_or(refuse("no visitor cookie"))?;
    registry
        .claim_account(id, &old, &account.player, account.nickname)
        .map_err(refuse)
}

/// The refusal of an action from a page that no longer holds the seat
/// (D64).
const TAKEN_OVER_REASON: &str = "This seat is controlled from another window";
/// The refusal of anything a server-wide ban (D55) forbids.
const SERVER_BAN_REASON: &str = "you are banned from this server";

/// An observer's flare, for the other observers only (D51).
#[rocket::post("/g/<id>/flare?<x>&<z>")]
fn observer_flare(
    id: MatchId,
    x: f32,
    z: f32,
    registry: &State<Arc<Registry>>,
    admin: &State<Arc<Admin>>,
    player: Player,
) -> Result<(), rocket::response::status::BadRequest<&'static str>> {
    let refuse = rocket::response::status::BadRequest;
    let visitor = player.id.clone().ok_or(refuse("no visitor cookie"))?;
    if admin.banned(&player) {
        metrics::banned_refusal("flare");
        return Err(refuse(SERVER_BAN_REASON));
    }
    let hub = registry
        .observable(id)
        .and_then(|found| found.hub)
        .ok_or(refuse("no match"))?;
    // The chat's nickname, if the visitor ever joined it; a broadcast has
    // no chat, so its observers are nameless.
    let name = registry
        .hosted(id)
        .and_then(|found| found.seats.nickname_of(&visitor));
    hub.flare_from_observer(
        &visitor,
        name.as_ref().map(nickname::Nickname::as_str),
        x,
        z,
    )
    .map_err(refuse)
}

/// The host's kick of a seat from the diplomacy window (M29), with a ban
/// when `ban=true` (D54).
#[rocket::post("/g/<id>/play/kick/<player>?<ban>&<tab>")]
fn play_kick(
    id: MatchId,
    player: u8,
    ban: Option<bool>,
    tab: Option<&str>,
    registry: &State<Arc<Registry>>,
    caller: Player,
) -> Result<String, rocket::response::status::BadRequest<&'static str>> {
    let refuse = rocket::response::status::BadRequest;
    let visitor = caller.id.clone().ok_or(refuse("no visitor cookie"))?;
    let found = registry.hosted(id).ok_or(refuse("not in play mode"))?;
    if !found.play.holds(&visitor, tab) {
        return Err(refuse(TAKEN_OVER_REASON));
    }
    found
        .play
        .kick(&visitor, player, ban.unwrap_or(false))
        .map(|()| String::new())
        .map_err(refuse)
}

/// The host's ban of an observer member from the chat window (D54).
#[rocket::post("/g/<id>/play/ban_member/<member>?<tab>")]
fn play_ban_member(
    id: MatchId,
    member: usize,
    tab: Option<&str>,
    registry: &State<Arc<Registry>>,
    player: Player,
) -> Result<String, rocket::response::status::BadRequest<&'static str>> {
    let refuse = rocket::response::status::BadRequest;
    let visitor = player.id.clone().ok_or(refuse("no visitor cookie"))?;
    let found = registry.hosted(id).ok_or(refuse("not in play mode"))?;
    if !found.play.holds(&visitor, tab) {
        return Err(refuse(TAKEN_OVER_REASON));
    }
    found
        .play
        .ban_observer(&visitor, member)
        .map(|()| String::new())
        .map_err(refuse)
}

/// Sent on a setup socket that closes as it opens, or for a match that is
/// no setup any more.
/// What a socket the page only listens on may receive: control frames, and
/// a close reason of at most 123 bytes.
const QUIET_SOCKET_MAX: usize = 4 * 1024;
/// A setup request is one small JSON change.
const SETUP_SOCKET_MAX: usize = 16 * 1024;
/// The longest freehand line (`command::MAX_LINE` points, two varints of
/// at most 4 bytes each) with a full selection still fits, about 150 KiB.
const COMMAND_SOCKET_MAX: usize = 256 * 1024;

/// The library's default lets one message be 64 MiB, so a few sockets
/// could hold gigabytes of the server's memory.
fn capped(socket: WebSocket, max: usize) -> WebSocket {
    socket.config(rocket_ws::Config {
        max_message_size: Some(max),
        max_frame_size: Some(max),
        ..Default::default()
    })
}

fn done_channel(socket: WebSocket, text: String) -> Channel<'static> {
    capped(socket, QUIET_SOCKET_MAX).channel(move |mut stream| {
        Box::pin(async move {
            stream.send(rocket_ws::Message::text(text)).await?;
            Ok(())
        })
    })
}

/// Counts a visitor's socket in the room and, once they are a member, in
/// the seat table (U2); undone when the stream closes.
struct SetupGuard {
    found: Arc<registry::Match>,
    cookie: String,
    /// The member index the socket counts for, once they joined.
    counted: Option<usize>,
}

impl SetupGuard {
    /// A socket counts for its member once, however often they join.
    fn member(&mut self) {
        if self.counted.is_none() {
            self.counted = self.found.seats.connect(&self.cookie);
        }
    }

    /// The member signed in meanwhile and is now the account's (`claim`):
    /// this socket speaks for a cookie that is no longer theirs.
    fn moved(&self) -> bool {
        self.counted
            .is_some_and(|index| self.found.seats.index_of(&self.cookie) != Some(index))
    }
}

impl Drop for SetupGuard {
    fn drop(&mut self) {
        self.found.room.close_socket();
        if let Some(index) = self.counted {
            self.found.seats.disconnect(index);
        }
    }
}

/// The setup page's socket (M15): the catalog, then the whole state at
/// every change, and the visitor's requests back. Anything that is not the
/// visitor's to ask is dropped.
#[rocket::get("/g/<id>/setup")]
#[allow(clippy::too_many_arguments)]
fn setup_socket(
    id: MatchId,
    socket: WebSocket,
    registry: &State<Arc<Registry>>,
    usage: &State<Arc<Usage>>,
    accounts: &State<Arc<Accounts>>,
    admin: &State<Arc<Admin>>,
    cookies: &CookieJar<'_>,
    player: Player,
) -> Option<Channel<'static>> {
    if let Some(reason) = registry.closed_reason(id) {
        return Some(done_channel(socket, setup::closed_json(reason)));
    }
    let Some(found) = registry
        .hosted(id)
        .filter(|found| found.state() == registry::MatchState::Setup)
    else {
        // Launched, or on its way: the page reloads into the game.
        registry.resolve(id)?;
        return Some(done_channel(socket, r#"{"type":"launched"}"#.to_string()));
    };
    let cookie = player.id.clone()?;
    if admin.banned(&player) {
        metrics::banned_refusal("join");
        return Some(done_channel(socket, setup::kicked_json(true)));
    }
    if found.seats.is_banned(&cookie) {
        return Some(done_channel(socket, setup::kicked_json(true)));
    }
    let signed_in = player.account.is_some();
    found
        .seats
        .note(&cookie, player.ip, signed_in, player.admin);
    let kicks = found.seats.kicks_of(&cookie);
    let registry = Arc::clone(registry);
    let usage = Arc::clone(usage.inner());
    let accounts = Arc::clone(accounts.inner());
    // The log keeps to the browser's id, which the consent is for.
    let logged = usage::visitor(cookies).filter(|_| usage::consented(cookies));
    found.room.open_socket();
    let mut guard = SetupGuard {
        found: Arc::clone(&found),
        cookie: cookie.clone(),
        counted: None,
    };
    guard.member();
    Some(capped(socket, SETUP_SOCKET_MAX).channel(move |mut stream| {
        Box::pin(async move {
            let _counted = metrics::SocketGuard::new("setup");
            let mut changes = guard.found.room.subscribe();
            let Some((catalog, catalog_json)) = registry.catalog() else {
                return Ok(());
            };
            stream.send(rocket_ws::Message::text(catalog_json)).await?;
            loop {
                // The page reconnects at once, as the account.
                if guard.moved() {
                    stream
                        .send(rocket_ws::Message::text(r#"{"type":"moved"}"#))
                        .await?;
                    return Ok(());
                }
                if guard.found.seats.kicks_of(&cookie) != kicks {
                    let ban = guard.found.seats.is_banned(&cookie);
                    stream
                        .send(rocket_ws::Message::text(setup::kicked_json(ban)))
                        .await?;
                    return Ok(());
                }
                let (state, phase) =
                    guard
                        .found
                        .room
                        .state_json(&guard.found.seats, catalog, Some(&cookie));
                match phase {
                    // Nothing while launching: the next state is `launched`,
                    // or the setup open again.
                    setup::Phase::Launching => {}
                    setup::Phase::Open => stream.send(rocket_ws::Message::text(state)).await?,
                    setup::Phase::Launched | setup::Phase::Closed(_) => {
                        stream.send(rocket_ws::Message::text(state)).await?;
                        return Ok(());
                    }
                }
                // Until the next change; requests are served as they come.
                loop {
                    rocket::tokio::select! {
                        biased;
                        incoming = stream.next() => {
                            let Some(message) = incoming else {
                                return Ok(());
                            };
                            let rocket_ws::Message::Text(text) = message? else {
                                continue;
                            };
                            let request = match setup::parse(&text) {
                                Some(setup::Request::Join(typed)) => {
                                    match accounts.nickname_for(&player, Some(typed)) {
                                        Ok(name) => setup::Request::Join(name),
                                        Err(reason) => {
                                            let refused = serde_json::json!({ "type": "refused", "text": reason });
                                            stream
                                                .send(rocket_ws::Message::text(refused.to_string()))
                                                .await?;
                                            continue;
                                        }
                                    }
                                }
                                Some(request) => request,
                                None => continue,
                            };
                            let joined = matches!(request, setup::Request::Join(_));
                            let launch = matches!(request, setup::Request::Launch);
                            // The registry logs the start, which may come
                            // later, from the queue.
                            let result = if launch {
                                registry.launch_setup(id, &cookie, logged.as_deref()).map(|_| ())
                            } else {
                                registry.setup_request(id, &cookie, request)
                            };
                            if joined {
                                guard.member();
                                guard.found.seats.note(&cookie, player.ip, signed_in, player.admin);
                                if result.is_ok() {
                                    usage.join(logged.as_deref(), &id.to_string());
                                }
                            }
                            if let (true, Err(reason)) = (launch, result) {
                                let error = serde_json::json!({ "type": "error", "text": reason });
                                stream
                                    .send(rocket_ws::Message::text(error.to_string()))
                                    .await?;
                            } else if result == Err(registry::ANONYMOUS_SEAT_ERROR) {
                                // Unlike the room's own refusals, the page
                                // cannot tell this one beforehand.
                                let refused = serde_json::json!({ "type": "refused", "text": registry::ANONYMOUS_SEAT_ERROR });
                                stream
                                    .send(rocket_ws::Message::text(refused.to_string()))
                                    .await?;
                            }
                        }
                        changed = changes.changed() => {
                            if changed.is_err() {
                                return Ok(());
                            }
                            break;
                        }
                    }
                }
            }
        })
    }))
}

/// The match's chat (M31) from its setup to its end: the backlog this
/// visitor may read, then each new entry, which an unseated viewer gets
/// from a seat only after the delay (D49). Sending needs a member, and
/// `join` makes an observer one. The socket counts for nothing else: a
/// seat's presence stays with the setup and command sockets.
#[rocket::get("/g/<id>/chat")]
fn chat_socket(
    id: MatchId,
    socket: WebSocket,
    registry: &State<Arc<Registry>>,
    accounts: &State<Arc<Accounts>>,
    admin: &State<Arc<Admin>>,
    player: Player,
) -> Option<Channel<'static>> {
    let Some(found) = registry.hosted(id) else {
        // Dropped once ended, or a broadcast that has no chat: nothing more
        // comes either way.
        if registry.closed_reason(id).is_some() || registry.resolve(id).is_some() {
            return Some(done_channel(socket, r#"{"type":"closed"}"#.to_string()));
        }
        return None;
    };
    if admin.banned(&player) {
        metrics::banned_refusal("chat");
        return Some(done_channel(socket, r#"{"type":"closed"}"#.to_string()));
    }
    let cookie = player.id.clone();
    if let Some(cookie) = cookie.as_deref() {
        found
            .seats
            .note(cookie, player.ip, player.account.is_some(), player.admin);
    }
    let accounts = Arc::clone(accounts.inner());
    // Observers of a hidden match have no chat either; a defeated player
    // still holds a seat, so theirs goes on.
    if found.hidden()
        && !cookie
            .as_deref()
            .is_some_and(|cookie| found.seats.player_of(cookie).is_some())
    {
        return Some(done_channel(socket, r#"{"type":"closed"}"#.to_string()));
    }
    Some(capped(socket, chat::MAX_FRAME).channel(move |mut stream| {
        Box::pin(async move {
            let _presence = found.chat.present(cookie.as_deref());
            let _counted = metrics::SocketGuard::new("chat");
            let mut changes = found.chat.subscribe();
            // A member who signs in meanwhile becomes the account's (`claim`);
            // the page then reconnects as it.
            let member = cookie
                .as_deref()
                .and_then(|cookie| found.seats.index_of(cookie));
            stream
                .send(rocket_ws::Message::text(chat::you_json(
                    &found,
                    cookie.as_deref(),
                )))
                .await?;
            let mut cursor = 0u64;
            let mut pending: Vec<(Instant, String)> = Vec::new();
            let mut last_members = (0u64, None::<usize>);
            let mut live_sent = false;
            // A seat taken in the setup, a kick or a defeat changes the
            // members without a chat event, so they are polled.
            let mut tick = rocket::tokio::time::interval(Duration::from_secs(2));
            tick.set_missed_tick_behavior(MissedTickBehavior::Delay);
            loop {
                if member.is_some()
                    && cookie
                        .as_deref()
                        .and_then(|cookie| found.seats.index_of(cookie))
                        != member
                {
                    return Ok(());
                }
                // Read before taking, so an entry posted before the close is
                // among those taken.
                let closed = found.chat.is_closed();
                let viewer = chat::viewer(&found, cookie.as_deref());
                pending.extend(found.chat.take(&mut cursor, &viewer));
                let now = Instant::now();
                let mut held = Vec::new();
                for (due, json) in std::mem::take(&mut pending) {
                    if due <= now {
                        stream.send(rocket_ws::Message::text(json)).await?;
                    } else {
                        held.push((due, json));
                    }
                }
                pending = held;
                let shared = chat::shared_members(&found);
                let you = cookie
                    .as_deref()
                    .and_then(|cookie| found.seats.index_of(cookie));
                if (shared.version, you) != last_members {
                    stream
                        .send(rocket_ws::Message::text(chat::members_message(
                            &shared, you,
                        )))
                        .await?;
                    last_members = (shared.version, you);
                }
                // The page skips the backlog for its overlay and sound.
                if !live_sent {
                    live_sent = true;
                    stream
                        .send(rocket_ws::Message::text(r#"{"type":"live"}"#.to_string()))
                        .await?;
                }
                // A closed match still delivers what is held for the delay,
                // since its last messages are not yet due.
                if closed && pending.is_empty() {
                    stream
                        .send(rocket_ws::Message::text(r#"{"type":"closed"}"#.to_string()))
                        .await?;
                    return Ok(());
                }
                let wake = pending.iter().map(|(due, _)| *due).min();
                let wake_at = wake.unwrap_or(now);
                rocket::tokio::select! {
                    biased;
                    incoming = stream.next() => {
                        let Some(message) = incoming else {
                            return Ok(());
                        };
                        let rocket_ws::Message::Text(text) = message? else {
                            continue;
                        };
                        let Some(request) = chat::parse(&text) else {
                            continue;
                        };
                        // A signed-in member's name is the account's, whatever
                        // this browser had stored.
                        let request = match request {
                            chat::Request::Join(typed) => accounts
                                .nickname_for(&player, Some(typed))
                                .map(chat::Request::Join),
                            chat::Request::BadNickname if player.account.is_some() => accounts
                                .nickname_for(&player, None)
                                .map(chat::Request::Join),
                            other => Ok(other),
                        };
                        let request = match request {
                            Ok(request) => request,
                            Err(reason) => {
                                let refused = serde_json::json!({ "type": "error", "text": reason });
                                stream
                                    .send(rocket_ws::Message::text(refused.to_string()))
                                    .await?;
                                continue;
                            }
                        };
                        if let Some(reply) = chat::answer(&found, cookie.as_deref(), request) {
                            stream.send(rocket_ws::Message::text(reply)).await?;
                        }
                    }
                    changed = changes.changed() => {
                        if changed.is_err() {
                            return Ok(());
                        }
                    }
                    _ = rocket::tokio::time::sleep_until(
                        rocket::tokio::time::Instant::from_std(wake_at)
                    ), if wake.is_some() => {}
                    _ = tick.tick() => {}
                }
            }
        })
    }))
}

/// The stream of the visitor's seat: undelayed, and only what its player
/// sees. A visitor without a seat gets none.
fn seat_view(found: &registry::Match, player: &Player) -> Option<View> {
    let seat = found.play.seat(player.id.as_deref())?;
    Some(View::Seat(u32::from(seat)))
}

/// `seat_view` for a socket of the page `tab`, which now holds the seat
/// (D64); a page without a tab id gets none.
fn seat_stream(
    found: &registry::Match,
    player: &Player,
    tab: Option<&str>,
    kind: lease::Kind,
) -> Option<(View, Lease)> {
    let view = seat_view(found, player)?;
    let visitor = player.id.clone()?;
    let lease = found.play.claim_lease(&visitor, tab, kind)?;
    Some((view, lease))
}

#[rocket::get("/g/<id>/play/ws?<tab>")]
fn play_viewer(
    id: MatchId,
    tab: Option<&str>,
    socket: WebSocket,
    registry: &State<Arc<Registry>>,
    player: Player,
) -> Option<Channel<'static>> {
    let found = registry.hosted(id)?;
    let (view, lease) = seat_stream(&found, &player, tab, lease::Kind::View)?;
    let hub = Arc::clone(&found.hub);
    Some(relay_leased(socket, "play", lease, move || {
        hub.subscribe(view)
    }))
}

#[rocket::get("/g/<id>/play/detail?<tab>")]
fn play_detail_viewer(
    id: MatchId,
    tab: Option<&str>,
    socket: WebSocket,
    registry: &State<Arc<Registry>>,
    player: Player,
) -> Option<Channel<'static>> {
    let found = registry.hosted(id)?;
    let (view, lease) = seat_stream(&found, &player, tab, lease::Kind::Detail)?;
    let hub = Arc::clone(&found.hub);
    Some(relay_leased(socket, "play_detail", lease, move || {
        hub.subscribe_detail(view)
    }))
}

#[rocket::get("/g/<id>/play/match/<mid>/seg/<index>")]
fn play_segment_file(
    id: MatchId,
    mid: &str,
    index: usize,
    registry: &State<Arc<Registry>>,
    player: Player,
) -> Option<SegmentBytes> {
    let found = registry.hosted(id)?;
    let view = seat_view(&found, &player)?;
    segment_bytes(
        found
            .hub
            .segment(u64::from_str_radix(mid, 16).ok()?, index, view)?,
        true,
    )
}

#[rocket::get("/g/<id>/play/match/<mid>/detail/<index>")]
fn play_detail_segment_file(
    id: MatchId,
    mid: &str,
    index: usize,
    registry: &State<Arc<Registry>>,
    player: Player,
) -> Option<SegmentBytes> {
    let found = registry.hosted(id)?;
    let view = seat_view(&found, &player)?;
    segment_bytes(
        found
            .hub
            .detail_segment(u64::from_str_radix(mid, 16).ok()?, index, view)?,
        true,
    )
}

/// The seat's terrain as revealed so far (`terrain.rs`, kind 1); a later
/// revision than the keyframe names is as good, since reveals only add.
#[rocket::get("/g/<id>/play/terrain/<_tid>")]
fn play_terrain(
    id: MatchId,
    _tid: &str,
    registry: &State<Arc<Registry>>,
    player: Player,
) -> Option<SegmentBytes> {
    let found = registry.hosted(id)?;
    let View::Seat(player) = seat_view(&found, &player)? else {
        return None;
    };
    Some(SegmentBytes(
        found.hub.seat_terrain(player)?,
        Header::new("Cache-Control", "no-store"),
    ))
}

/// A `/data` file the seat's stream named.
#[rocket::get("/g/<id>/play/data/<hash>")]
fn play_data(
    id: MatchId,
    hash: &str,
    registry: &State<Arc<Registry>>,
    player: Player,
) -> Option<Json> {
    let found = registry.hosted(id)?;
    let view = seat_view(&found, &player)?;
    let json = found.hub.data(u64::from_str_radix(hash, 16).ok()?, view)?;
    Some(Json(
        String::from_utf8(json.to_vec()).ok()?,
        Header::new("Cache-Control", "no-store"),
    ))
}

/// The player's orders (`specula_assets::command`). The server first sends
/// the format version and the player number the visitor commands, 0 for
/// none, then the seat's starting camera (x and z, f32 LE) when the map
/// gives one. The seat is the one held when the socket opened: orders are
/// dropped once the visitor no longer holds it. Orders may name the socket's last selection
/// by token (`Tokened`), kept only for this connection.
#[rocket::get("/g/<id>/play/command?<tab>")]
fn play_command(
    id: MatchId,
    tab: Option<&str>,
    socket: WebSocket,
    registry: &State<Arc<Registry>>,
    usage: &State<Arc<Usage>>,
    cookies: &CookieJar<'_>,
    player: Player,
) -> Option<Channel<'static>> {
    let found = registry.hosted(id)?;
    if let Some(visitor) = player.id.as_deref() {
        found
            .seats
            .note(visitor, player.ip, player.account.is_some(), player.admin);
    }
    let play = Arc::clone(&found.play);
    let hub = Arc::clone(&found.hub);
    let usage = Arc::clone(usage.inner());
    // The log keeps to the browser's id, which the consent is for.
    let logged = usage::visitor(cookies).filter(|_| usage::consented(cookies));
    let visitor = player.id.clone();
    let tab = tab.map(str::to_string);
    let socket = capped(socket, COMMAND_SOCKET_MAX);
    Some(socket.channel(move |mut stream| {
        Box::pin(async move {
            let _counted = metrics::SocketGuard::new("command");
            // A seated page without a tab id commands nothing, or a copied
            // cookie could skip the one-page rule (D64).
            let mut lease = play.seat(visitor.as_deref()).and_then(|_| {
                play.claim_lease(visitor.as_deref()?, tab.as_deref(), lease::Kind::Command)
            });
            let bound = lease.as_ref().and(play.seat(visitor.as_deref()));
            // Only a socket bound to a seat counts against presence, and it
            // counts for as long as the loop below runs (M25).
            let _presence = bound
                .and(visitor.as_deref())
                .map(|cookie| play.present(cookie));
            let _seat = bound
                .and(logged.as_deref())
                .and_then(|logged| usage.seat(Some(logged), &id.to_string(), Arc::clone(&play)));
            // The token's list as the feed's ids, for this socket only, since
            // the page numbers its tokens per connection.
            let mut kept: Option<(u32, Vec<u32>)> = None;
            // One seat holds one command lease (D64), so a limit per socket
            // is a limit per seat.
            let mut rate =
                limit::Limiter::<()>::new(config::secs(config::tuning().game.order_scope_secs));
            let mut refused = CommandTally {
                id,
                rate: 0,
                malformed: 0,
                unknown: 0,
                run: 0,
            };
            // Before the snapshot, so a push in between is not missed.
            let mut pushes = play.group_pushes();
            let mut hello = vec![COMMAND_VERSION, bound.unwrap_or(0)];
            if let Some([x, z]) = bound.and_then(|seat| play.starting_camera(seat)) {
                hello.extend_from_slice(&x.to_le_bytes());
                hello.extend_from_slice(&z.to_le_bytes());
            }
            stream.send(rocket_ws::Message::binary(hello)).await?;
            if let (Some(seat), Some(cookie)) = (bound, visitor.as_deref()) {
                for contents in play.group_snapshot(cookie, seat) {
                    stream
                        .send(rocket_ws::Message::binary(contents.encode()))
                        .await?;
                }
            }
            loop {
                let message = rocket::tokio::select! {
                    () = taken_over(&mut lease) => return close_taken_over(&mut stream).await,
                    push = pushes.recv() => match push {
                        Ok(push) => {
                            if Some(push.seat) == bound
                                && Some(push.cookie.as_str()) == visitor.as_deref()
                            {
                                let contents = GroupContents {
                                    group: push.group,
                                    entities: push.handles,
                                };
                                stream
                                    .send(rocket_ws::Message::binary(contents.encode()))
                                    .await?;
                            }
                            continue;
                        }
                        Err(RecvError::Lagged(_)) => {
                            if let (Some(seat), Some(cookie)) = (bound, visitor.as_deref()) {
                                for contents in play.group_snapshot(cookie, seat) {
                                    stream
                                        .send(rocket_ws::Message::binary(contents.encode()))
                                        .await?;
                                }
                            }
                            continue;
                        }
                        Err(RecvError::Closed) => return Ok(()),
                    },
                    incoming = stream.next() => match incoming {
                        None => return Ok(()),
                        Some(message) => message?,
                    },
                };
                let rocket_ws::Message::Binary(bytes) = message else {
                    continue;
                };
                let Some(seat) = bound.filter(|seat| play.seat(visitor.as_deref()) == Some(*seat))
                else {
                    continue;
                };
                // Before any decode, so a flood costs the engine nothing.
                if !rate.allow(
                    &[((), config::tuning().game.orders_per_scope)],
                    Instant::now(),
                ) {
                    refused.rate += 1;
                    metrics::command_refused("rate");
                    // The page counts a sent list as kept; a dropped one
                    // must not leave an older list in its place.
                    if bytes.first() == Some(&SELECTION_DEFINE_TAG) {
                        kept = None;
                    }
                    continue;
                }
                // The page names entities by the seat's handles. Each keeps
                // its last id for the match, so the engine filters a stale
                // one; a handle never issued is no entity the seat was
                // shown, and drops the order.
                let to_feed = |ids: Vec<&mut u32>| {
                    ids.into_iter()
                        .all(|id| match hub.seat_entity(u32::from(seat), *id) {
                            Some(feed) => {
                                *id = feed;
                                true
                            }
                            None => false,
                        })
                };
                if bytes.first() == Some(&GROUP_TAG) {
                    match GroupSave::decode(&bytes) {
                        Ok(mut save) => {
                            // Unlike an order, a group with a few stale
                            // handles still means something, so those are
                            // left out instead of dropping the save.
                            save.entities.retain_mut(|id| {
                                match hub.seat_entity(u32::from(seat), *id) {
                                    Some(feed) => {
                                        *id = feed;
                                        true
                                    }
                                    None => false,
                                }
                            });
                            if let Some(cookie) = visitor.as_deref() {
                                play.save_group(cookie, seat, save);
                            }
                        }
                        Err(error) => {
                            if refused.malformed("control group", &error) {
                                return close_malformed(&mut stream).await;
                            }
                            continue;
                        }
                    }
                    refused.decoded();
                    continue;
                }
                if matches!(
                    bytes.first(),
                    Some(&SELECTION_DEFINE_TAG | &SELECTION_USE_TAG)
                ) {
                    match Tokened::decode(&bytes) {
                        Ok(Tokened::Define { token, mut command }) => {
                            // The page counts this as kept whatever happens
                            // here, so a refused list must not leave an
                            // older one in its place.
                            kept = None;
                            if to_feed(command.entity_ids_mut()) {
                                let ids = command.selection().cloned().unwrap_or_default();
                                kept = Some((token, ids));
                                play.send(seat, &command);
                            }
                        }
                        Ok(Tokened::Use {
                            token,
                            removed,
                            mut command,
                        }) => match &mut kept {
                            Some((kept_token, ids)) if *kept_token == token => {
                                // Before the order may be refused: the page
                                // has already shrunk its list.
                                let gone: HashSet<u32> = removed
                                    .iter()
                                    .filter_map(|handle| hub.seat_entity(u32::from(seat), *handle))
                                    .collect();
                                ids.retain(|id| !gone.contains(id));
                                // The selection is empty here, so only the
                                // other ids (a target, say) are handles.
                                if to_feed(command.entity_ids_mut()) {
                                    if let Some(selection) = command.selection_mut() {
                                        selection.clone_from(ids);
                                    }
                                    play.send(seat, &command);
                                }
                            }
                            _ => refused.unknown_token(token),
                        },
                        Err(error) => {
                            if refused.malformed("tokened order", &error) {
                                return close_malformed(&mut stream).await;
                            }
                            continue;
                        }
                    }
                    refused.decoded();
                    continue;
                }
                match Order::decode(&bytes) {
                    Ok(mut order) => {
                        refused.decoded();
                        // Commands.js acts on `cmd.entity` of these two
                        // without the ownership filter a selection gets, so
                        // the server is the only place that can refuse them.
                        let owned = match &order {
                            Order::Research { entity, .. }
                            | Order::StopProduction { entity, .. } => hub
                                .seat_entity(u32::from(seat), *entity)
                                .is_some_and(|feed| hub.owned_by(u32::from(seat), feed)),
                            _ => true,
                        };
                        if owned && to_feed(order.entity_ids_mut()) {
                            play.send(seat, &order);
                        }
                    }
                    Err(error) => {
                        if refused.malformed("command", &error) {
                            return close_malformed(&mut stream).await;
                        }
                    }
                }
            }
        })
    }))
}

/// `held` is dropped when the stream closes. `subscribe` gives None when
/// there is nothing to follow (`play/ws` of a match without a seat).
fn relay(
    socket: WebSocket,
    kind: &'static str,
    held: impl Send + 'static,
    subscribe: impl Fn() -> Option<(Vec<Message>, Receiver<Message>)> + Send + 'static,
) -> Channel<'static> {
    capped(socket, QUIET_SOCKET_MAX)
        .channel(move |stream| Box::pin(relay_loop(stream, kind, held, None, None, subscribe)))
}

/// `relay` for a detail stream, which ends (without a reason, so the page
/// retries) once its visitor's observer socket is gone.
fn relay_detail(
    socket: WebSocket,
    permit: Option<DetailGuard>,
    subscribe: impl Fn() -> Option<(Vec<Message>, Receiver<Message>)> + Send + 'static,
) -> Channel<'static> {
    capped(socket, QUIET_SOCKET_MAX).channel(move |stream| {
        Box::pin(relay_loop(
            stream,
            "observer_detail",
            (),
            None,
            permit,
            subscribe,
        ))
    })
}

/// `relay` for a seat's stream, which closes once another page or socket
/// takes the seat over (D64).
fn relay_leased(
    socket: WebSocket,
    kind: &'static str,
    lease: Lease,
    subscribe: impl Fn() -> Option<(Vec<Message>, Receiver<Message>)> + Send + 'static,
) -> Channel<'static> {
    capped(socket, QUIET_SOCKET_MAX)
        .channel(move |stream| Box::pin(relay_loop(stream, kind, (), Some(lease), None, subscribe)))
}

async fn relay_loop(
    mut stream: rocket_ws::stream::DuplexStream,
    kind: &'static str,
    held: impl Send + 'static,
    mut lease: Option<Lease>,
    mut permit: Option<DetailGuard>,
    subscribe: impl Fn() -> Option<(Vec<Message>, Receiver<Message>)> + Send + 'static,
) -> rocket_ws::result::Result<()> {
    let _held = held;
    let counted = metrics::SocketGuard::new(kind);
    let Some((mut first, mut receiver)) = subscribe() else {
        return Ok(());
    };
    loop {
        for message in first.drain(..) {
            counted.sent(message.len());
            stream.send(rocket_ws::Message::binary(&*message)).await?;
        }
        rocket::tokio::select! {
            () = taken_over(&mut lease) => return close_taken_over(&mut stream).await,
            () = detail_excess(&mut permit) => return Ok(()),
            broadcast = receiver.recv() => match broadcast {
                Ok(message) => {
                    counted.sent(message.len());
                    stream.send(rocket_ws::Message::binary(&*message)).await?;
                }
                // Missed deltas cannot be patched over; start again
                // from a fresh keyframe.
                Err(RecvError::Lagged(_)) => match subscribe() {
                    Some(again) => (first, receiver) = again,
                    None => return Ok(()),
                },
                Err(RecvError::Closed) => return Ok(()),
            },
            incoming = stream.next() => match incoming {
                None => return Ok(()),
                Some(Err(error)) => return Err(error),
                // Nothing is read from viewers yet; the stream is
                // polled only to notice the close.
                Some(Ok(_)) => {}
            },
        }
    }
}

/// Fires once the detail socket's observer socket went away; never
/// without a permit.
async fn detail_excess(permit: &mut Option<DetailGuard>) {
    if let Some(permit) = permit {
        permit.excess().await;
    }
    std::future::pending().await
}

/// Fires once another page or socket took the seat's slot over (D64);
/// never without a lease.
async fn taken_over(lease: &mut Option<Lease>) {
    if let Some(lease) = lease
        && (&mut lease.closed).await.is_ok()
    {
        return;
    }
    std::future::pending().await
}

/// Accepts the socket only to close it with `code`, so the page learns why;
/// a refused upgrade would look like a network error and be retried.
fn close_with(socket: WebSocket, code: u16, reason: &'static str) -> Channel<'static> {
    metrics::socket_closed_by_server(reason);
    capped(socket, QUIET_SOCKET_MAX).channel(move |mut stream| {
        Box::pin(async move {
            let frame = CloseFrame {
                code: CloseCode::from(code),
                reason: reason.into(),
            };
            stream.send(rocket_ws::Message::Close(Some(frame))).await
        })
    })
}

/// Tells a displaced page why its socket closes, so it does not reconnect
/// and take the seat straight back.
/// Past this many undecodable messages in a row the page is broken or
/// hostile; closing makes a honest page reconnect clean.
const MAX_MALFORMED_IN_A_ROW: u32 = 16;

/// What one command socket refused, printed once when it closes so a flood
/// does not fill the journal with a line per message.
struct CommandTally {
    id: MatchId,
    rate: u32,
    malformed: u32,
    unknown: u32,
    run: u32,
}

impl CommandTally {
    /// True when the socket should close. Only the first is logged.
    fn malformed(&mut self, what: &str, error: &dyn std::fmt::Display) -> bool {
        metrics::command_refused("malformed");
        if self.malformed == 0 {
            eprintln!("bad {what} from the player: {error}");
        }
        self.malformed += 1;
        self.run += 1;
        self.run >= MAX_MALFORMED_IN_A_ROW
    }

    fn decoded(&mut self) {
        self.run = 0;
    }

    /// A stale Define or a rate-dropped one leads here legitimately, so it
    /// is neither malformed nor a reason to close.
    fn unknown_token(&mut self, token: u32) {
        if self.unknown == 0 {
            eprintln!("order with an unknown selection token {token}");
        }
        self.unknown += 1;
    }
}

impl Drop for CommandTally {
    fn drop(&mut self) {
        if self.rate + self.malformed + self.unknown > 0 {
            eprintln!(
                "match {}: command socket refused {} orders over the rate, {} malformed, {} with an unknown token",
                self.id, self.rate, self.malformed, self.unknown
            );
        }
    }
}

async fn close_malformed(
    stream: &mut rocket_ws::stream::DuplexStream,
) -> rocket_ws::result::Result<()> {
    metrics::socket_closed_by_server("malformed orders");
    let frame = CloseFrame {
        code: CloseCode::Policy,
        reason: "malformed orders".into(),
    };
    stream.send(rocket_ws::Message::Close(Some(frame))).await
}

async fn close_taken_over(
    stream: &mut rocket_ws::stream::DuplexStream,
) -> rocket_ws::result::Result<()> {
    metrics::socket_closed_by_server("taken over");
    let frame = CloseFrame {
        code: CloseCode::from(TAKEN_OVER),
        reason: "taken over".into(),
    };
    stream.send(rocket_ws::Message::Close(Some(frame))).await
}

#[derive(rocket::Responder)]
#[response(content_type = "binary")]
struct SegmentBytes(Vec<u8>, Header<'static>);

#[rocket::get("/g/<id>/match/<mid>/seg/<index>")]
fn segment_file(
    id: MatchId,
    mid: &str,
    index: usize,
    registry: &State<Arc<Registry>>,
    admin: Option<AdminKey>,
) -> Option<SegmentBytes> {
    let source = registry.watchable(id, admin.is_some())?;
    // A shared cache must not hand the admin's undelayed segment on.
    segment_bytes(
        source.segment(u64::from_str_radix(mid, 16).ok()?, index, false)?,
        source.view() == View::Live,
    )
}

#[rocket::get("/g/<id>/match/<mid>/detail/<index>")]
fn detail_segment_file(
    id: MatchId,
    mid: &str,
    index: usize,
    registry: &State<Arc<Registry>>,
    admin: Option<AdminKey>,
) -> Option<SegmentBytes> {
    let source = registry.watchable(id, admin.is_some())?;
    // A shared cache must not hand the admin's undelayed segment on.
    segment_bytes(
        source.segment(u64::from_str_radix(mid, 16).ok()?, index, true)?,
        source.view() == View::Live,
    )
}

/// "<match hex> <segments> <live 0|1>" of the match the hub shows, as
/// `view.rs` describes.
#[rocket::get("/g/<id>/info")]
fn match_info(
    id: MatchId,
    registry: &State<Arc<Registry>>,
    usage: &State<Arc<Usage>>,
    cookies: &CookieJar<'_>,
    admin: Option<AdminKey>,
) -> Option<MatchInfo> {
    let (shown, segments, live) = registry.watchable(id, admin.is_some())?.info()?;
    usage.replay(cookies, &id.to_string());
    Some(MatchInfo(
        format!("{shown:016x} {segments} {}", u8::from(live)),
        // The open match grows a segment every 30 s.
        Header::new("Cache-Control", "no-store"),
    ))
}

/// The UUID of match `mid` as shown under `id`, for the page's Copy link:
/// the broadcast shows many matches under one UUID.
#[rocket::get("/g/<id>/match/<mid>/uuid")]
fn match_uuid(id: MatchId, mid: &str, registry: &State<Arc<Registry>>) -> Option<MatchInfo> {
    let source = registry.observable(id)?;
    let uuid = source.uuid_of(u64::from_str_radix(mid, 16).ok()?, id)?;
    Some(MatchInfo(
        uuid.to_string(),
        // The pair never changes.
        Header::new("Cache-Control", "public, max-age=31536000, immutable"),
    ))
}

#[derive(rocket::Responder)]
#[response(content_type = "text")]
struct MatchInfo(String, Header<'static>);

/// The envelope the summary routes answer: the capture's turn, whether it
/// is the final one, whether the alliances have followed the teams so far
/// (`Hub::teams_held`), and the engine's JSON as it is.
pub(crate) fn summary_envelope(
    turn: u32,
    is_final: bool,
    teams_held: bool,
    metadata: &[u8],
) -> Option<Vec<u8>> {
    std::str::from_utf8(metadata).ok()?;
    let mut body =
        format!("{{\"turn\":{turn},\"final\":{is_final},\"teamsHeld\":{teams_held},\"metadata\":")
            .into_bytes();
    body.extend_from_slice(metadata);
    body.push(b'}');
    Some(body)
}

/// An envelope as the response body, shared with the entry that holds it
/// rather than copied for each request.
struct SharedBytes(Arc<[u8]>);

impl AsRef<[u8]> for SharedBytes {
    fn as_ref(&self) -> &[u8] {
        &self.0
    }
}

impl<'r> rocket::response::Responder<'r, 'static> for SharedBytes {
    fn respond_to(self, _: &'r rocket::Request<'_>) -> rocket::response::Result<'static> {
        rocket::Response::build()
            .sized_body(self.0.len(), std::io::Cursor::new(self))
            .ok()
    }
}

/// Serves an envelope, compressed when the client takes brotli and the
/// stored copy is.
fn summary_response(body: SummaryBody, accepts: bool) -> Option<web::Encoded<SharedBytes>> {
    let brotli = body.brotli && accepts;
    let bytes: Arc<[u8]> = if body.brotli && !accepts {
        // A client without brotli is rare; the decode must not hold up the
        // runtime's other requests meanwhile.
        rocket::tokio::task::block_in_place(|| {
            let mut reader = brotli::Decompressor::new(&body.bytes[..], 4096);
            let mut bytes = Vec::new();
            std::io::Read::read_to_end(&mut reader, &mut bytes).ok()?;
            Some(Arc::from(bytes))
        })?
    } else {
        body.bytes
    };
    Some(web::Encoded::new(
        SharedBytes(bytes),
        ContentType::JSON,
        brotli,
        "no-store",
    ))
}

/// The statistics summary of a match as `/` may see it, which trails the
/// game by `--delay` like the stream.
#[rocket::get("/g/<id>/match/<mid>/summary?<turn>")]
fn match_summary(
    id: MatchId,
    mid: &str,
    turn: Option<u32>,
    accepts: web::AcceptsBrotli,
    registry: &State<Arc<Registry>>,
    admin: Option<AdminKey>,
) -> Option<web::Encoded<SharedBytes>> {
    let summary = registry
        .watchable(id, admin.is_some())?
        .summary(u64::from_str_radix(mid, 16).ok()?, turn)?;
    summary_response(summary, accepts.accepts())
}

/// The statistics summary for the visitor's seat, undelayed: the seat's own
/// view while the game goes on, every player once it is over.
#[rocket::get("/g/<id>/play/summary?<turn>")]
fn play_summary(
    id: MatchId,
    turn: Option<u32>,
    accepts: web::AcceptsBrotli,
    registry: &State<Arc<Registry>>,
    player: Player,
) -> Option<web::Encoded<SharedBytes>> {
    let summary = match registry.hosted(id) {
        Some(found) => found.play.summary(player.id.as_deref(), turn)?,
        // A dropped match has no seats left; what `/` serves of it is no
        // longer ahead of anyone.
        None => registry.resolve(id)?.own_summary(turn)?,
    };
    summary_response(summary, accepts.accepts())
}

/// The client's heartbeat, a `sendBeacon` from `usage.rs` there.
#[rocket::post("/beat", data = "<body>")]
fn beat(body: String, usage: &State<Arc<Usage>>, cookies: &CookieJar<'_>, ip: ClientIp) {
    usage.beat(cookies, ip.0, &body);
}

/// The cookie notice's answer: "1" allows usage logging, anything else
/// declines.
#[rocket::post("/consent", data = "<body>")]
fn consent(body: String, usage: &State<Arc<Usage>>, cookies: &CookieJar<'_>) {
    usage.set_consent(cookies, body.trim() == "1");
}

/// The feedback form's body (`Usage::feedback`); the reason is for the
/// visitor, whose page shows it.
#[rocket::post("/feedback", data = "<body>")]
async fn feedback(
    body: rocket::Data<'_>,
    usage: &State<Arc<Usage>>,
    cookies: &CookieJar<'_>,
) -> Result<(), rocket::response::status::BadRequest<&'static str>> {
    // Before the read, so that refused posts are never buffered.
    if let Err(reason) = usage.feedback_admit(cookies) {
        metrics::feedback(reason);
        return Err(rocket::response::status::BadRequest(reason));
    }
    let bytes = body
        // The header's length prefix and the most the header and the
        // screenshot may take, rounded up.
        .open(rocket::data::ToByteUnit::bytes(
            (4 + usage::FEEDBACK_HEADER_MAX + crate::config::tuning().feedback.shot_max_bytes)
                as u64,
        ))
        .into_bytes()
        .await
        .map_err(|_| {
            metrics::feedback("cannot read the feedback");
            rocket::response::status::BadRequest("cannot read the feedback")
        })?;
    if !bytes.is_complete() {
        metrics::feedback("feedback too large");
        return Err(rocket::response::status::BadRequest("feedback too large"));
    }
    let sent = usage.feedback(cookies, &bytes);
    metrics::feedback(sent.err().unwrap_or("ok"));
    sent.map_err(rocket::response::status::BadRequest)
}

/// For the operator only, as `/stats`.
#[rocket::get("/stats/shot/<name>")]
async fn stats_shot(
    name: &str,
    usage: &State<Arc<Usage>>,
    cookies: &CookieJar<'_>,
) -> Option<(rocket::http::ContentType, rocket::fs::NamedFile)> {
    if !usage.authorized(cookies) {
        return None;
    }
    let file = rocket::fs::NamedFile::open(usage.shot_path(name)?)
        .await
        .ok()?;
    Some((rocket::http::ContentType::JPEG, file))
}

#[derive(rocket::Responder)]
enum StatsReply {
    Report(MatchInfo),
    Form(admin::AdminPage),
}

/// For the operator only: without the stats session, the key form (404
/// when `--stats-key` is off); with `feedback`, the feedback people sent
/// instead of the usage.
#[allow(clippy::too_many_arguments)]
#[rocket::get("/stats?<feedback>")]
async fn stats(
    feedback: Option<&str>,
    usage: &State<Arc<Usage>>,
    pkg: &State<web::Pkg>,
    assets: &State<web::AssetsSize>,
    atlases: &State<web::AtlasVersions>,
    cookies: &CookieJar<'_>,
    referrer: usage::Referrer,
) -> Option<StatsReply> {
    if !usage.stats_on() {
        return None;
    }
    if !usage.authorized(cookies) {
        let page = admin::key_page(pkg, assets, atlases, usage, cookies, referrer).await?;
        return Some(StatsReply::Form(page));
    }
    Some(StatsReply::Report(MatchInfo(
        if feedback.is_some() {
            usage.feedback_report()
        } else {
            usage.report()
        },
        // Nor kept by Cloudflare, which would show it without a session.
        Header::new("Cache-Control", "no-store"),
    )))
}

/// A right key sets the stats session cookie; either way the report is
/// asked for again.
#[rocket::post("/stats?<feedback>", data = "<form>")]
fn stats_login(
    feedback: Option<&str>,
    form: rocket::form::Form<admin::KeyForm<'_>>,
    usage: &State<Arc<Usage>>,
    admin: &State<Arc<Admin>>,
    cookies: &CookieJar<'_>,
    ip: ClientIp,
) -> Option<rocket::response::Redirect> {
    if !usage.stats_on() {
        return None;
    }
    usage.login(admin, ip.0, form.key, cookies);
    Some(rocket::response::Redirect::to(if feedback.is_some() {
        "/stats?feedback=1"
    } else {
        "/stats"
    }))
}

/// `private`: a seat's segment depends on the cookie, which a shared cache
/// must not hand on (D26).
fn segment_bytes((bytes, closed): (Message, bool), private: bool) -> Option<SegmentBytes> {
    // The match id is in the URL, so a closed segment never changes; the
    // open one grows every turn.
    let cache = if closed {
        let scope = if private { "private" } else { "public" };
        Header::new(
            "Cache-Control",
            format!("{scope}, max-age=31536000, immutable"),
        )
    } else {
        Header::new("Cache-Control", "no-store")
    };
    Some(SegmentBytes(bytes.to_vec(), cache))
}

struct Args {
    socket: String,
    observe: Option<(String, String)>,
    config: Config,
    delay: Duration,
    history_dir: PathBuf,
    /// 0: no history.
    history_limit: u64,
    usage_dir: PathBuf,
    stats_key: Option<String>,
    /// Threads recompressing finished matches; 0: none.
    compress_workers: usize,
    /// None: no sign-in.
    accounts: Option<accounts::Settings>,
    /// The accounts' SQLite file, which holds the admin's bans and switches
    /// even with accounts off.
    admin_db: PathBuf,
}

enum Launch {
    Run(Box<Args>),
    WriteExample(PathBuf),
}

/// What the command line gave; each set field replaces the file's value.
#[derive(Default)]
struct Flags {
    config: Option<PathBuf>,
    write_example: Option<PathBuf>,
    socket: Option<String>,
    observe: Option<String>,
    slots: Option<u16>,
    registered_slots: Option<i32>,
    port_base: Option<u16>,
    max_observers: Option<u32>,
    admin_key: Option<String>,
    delay: Option<u32>,
    history_dir: Option<PathBuf>,
    history_limit: Option<String>,
    usage_dir: Option<PathBuf>,
    engine_dir: Option<PathBuf>,
    mods: Vec<PathBuf>,
    stats_key: Option<String>,
    metrics_address: Option<String>,
    metrics_port: Option<u16>,
    wall_limit: Option<u32>,
    game_limit: Option<u32>,
    ai_only: bool,
    demo: bool,
    compress_workers: Option<usize>,
    accounts_db: Option<PathBuf>,
    discord_client_id: Option<String>,
    public_url: Option<String>,
}

/// `[SOCKET] [--config FILE] [--observe HOST:PORT | [--slots N]
/// [--port-base PORT]] [--max-observers N] [--admin-key KEY]
/// [--delay SECONDS] [--history DIR] [--history-limit SIZE] [--usage DIR]
/// [--engine-dir DIR] [--mod DIR]... [--stats-key KEY] [--metrics-address IP]
/// [--metrics-port PORT] [--wall-limit MINUTES]
/// [--game-limit MINUTES] [--compress-workers N] [--accounts FILE]
/// [--discord-client-id ID --public-url URL]`, in any order, or
/// `--write-example-config PATH`.
fn parse_flags() -> Result<Flags, String> {
    let mut flags = Flags::default();
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        if arg == "--config" {
            flags.config = Some(args.next().ok_or("--config needs FILE")?.into());
        } else if arg == "--write-example-config" {
            flags.write_example = Some(
                args.next()
                    .ok_or("--write-example-config needs PATH")?
                    .into(),
            );
        } else if arg == "--delay" {
            let seconds = args.next().ok_or("--delay needs SECONDS")?;
            flags.delay = Some(
                seconds
                    .parse::<u32>()
                    .map_err(|_| format!("--delay {seconds}: expected whole seconds"))?,
            );
        } else if arg == "--wall-limit" || arg == "--game-limit" {
            let minutes = args.next().ok_or_else(|| format!("{arg} needs MINUTES"))?;
            let minutes = minutes
                .parse::<u32>()
                .ok()
                .filter(|&minutes| minutes > 0)
                .ok_or_else(|| format!("{arg} {minutes}: expected whole minutes, at least 1"))?;
            if arg == "--wall-limit" {
                flags.wall_limit = Some(minutes);
            } else {
                flags.game_limit = Some(minutes);
            }
        } else if arg == "--allow-ai-only" {
            flags.ai_only = true;
        } else if arg == "--demo" {
            flags.demo = true;
        } else if arg == "--history" {
            flags.history_dir = Some(args.next().ok_or("--history needs DIR")?.into());
        } else if arg == "--history-limit" {
            let size = args.next().ok_or("--history-limit needs SIZE")?;
            if history::parse_size(&size).is_none() {
                return Err(format!(
                    "--history-limit {size}: expected bytes or a size such as 500M or 1G"
                ));
            }
            flags.history_limit = Some(size);
        } else if arg == "--compress-workers" {
            let n = args.next().ok_or("--compress-workers needs N")?;
            flags.compress_workers =
                Some(n.parse().map_err(|_| {
                    format!("--compress-workers {n}: expected a number of threads")
                })?);
        } else if arg == "--engine-dir" {
            flags.engine_dir = Some(args.next().ok_or("--engine-dir needs DIR")?.into());
        } else if arg == "--mod" {
            flags
                .mods
                .push(args.next().ok_or("--mod needs DIR")?.into());
        } else if arg == "--accounts" {
            flags.accounts_db = Some(args.next().ok_or("--accounts needs FILE")?.into());
        } else if arg == "--discord-client-id" {
            let id = args.next().filter(|id| !id.is_empty());
            flags.discord_client_id = Some(id.ok_or("--discord-client-id needs ID")?);
        } else if arg == "--public-url" {
            let url = args.next().filter(|url| url.starts_with("http"));
            flags.public_url =
                Some(url.ok_or("--public-url needs a URL such as https://example.org")?);
        } else if arg == "--usage" {
            flags.usage_dir = Some(args.next().ok_or("--usage needs DIR")?.into());
        } else if arg == "--stats-key" {
            let key = args.next().filter(|key| !key.is_empty());
            flags.stats_key = Some(key.ok_or("--stats-key needs KEY")?);
        } else if arg == "--metrics-address" {
            let address = args.next().ok_or("--metrics-address needs IP")?;
            address
                .parse::<std::net::IpAddr>()
                .map_err(|_| format!("--metrics-address {address}: expected an IP address"))?;
            flags.metrics_address = Some(address);
        } else if arg == "--metrics-port" {
            let port = args.next().ok_or("--metrics-port needs PORT")?;
            flags.metrics_port = Some(
                port.parse()
                    .map_err(|_| format!("--metrics-port {port}: expected a port, 0 for off"))?,
            );
        } else if arg == "--admin-key" {
            let key = args.next().filter(|key| !key.is_empty());
            flags.admin_key = Some(key.ok_or("--admin-key needs KEY")?);
        } else if arg == "--slots" {
            let n = args.next().ok_or("--slots needs N")?;
            flags.slots = Some(
                n.parse()
                    .map_err(|_| format!("--slots {n}: expected a number of matches"))?,
            );
        } else if arg == "--registered-slots" {
            let n = args.next().ok_or("--registered-slots needs N")?;
            flags.registered_slots = Some(n.parse().map_err(|_| {
                format!("--registered-slots {n}: expected a number of slots, -1 for half")
            })?);
        } else if arg == "--port-base" {
            let port = args.next().ok_or("--port-base needs PORT")?;
            flags.port_base = Some(
                port.parse()
                    .map_err(|_| format!("--port-base {port}: expected a port"))?,
            );
        } else if arg == "--max-observers" {
            let n = args.next().ok_or("--max-observers needs N")?;
            flags.max_observers = Some(
                n.parse()
                    .map_err(|_| format!("--max-observers {n}: expected a number of observers"))?,
            );
        } else if arg == "--observe" {
            let target = args.next().ok_or("--observe needs HOST:PORT")?;
            target
                .rsplit_once(':')
                .filter(|(host, port)| !host.is_empty() && port.parse::<u16>().is_ok())
                .ok_or_else(|| format!("--observe {target}: expected HOST:PORT"))?;
            flags.observe = Some(target);
        } else if arg == "--play" || arg == "--play-port" {
            return Err(format!(
                "{arg} is gone: hosting is on by default, --slots 0 turns it off"
            ));
        } else if flags.socket.is_none() && !arg.starts_with("--") {
            flags.socket = Some(arg);
        } else {
            return Err(format!("unexpected argument {arg}"));
        }
    }
    // Both would feed the one socket.
    if flags.observe.is_some()
        && (flags.slots.is_some() || flags.port_base.is_some() || flags.registered_slots.is_some())
    {
        return Err("--observe excludes --slots, --registered-slots and --port-base".to_string());
    }
    Ok(flags)
}

impl Flags {
    fn apply(self, file: &mut FileConfig) {
        fn set<T>(field: &mut T, flag: Option<T>) {
            if let Some(value) = flag {
                *field = value;
            }
        }
        set(&mut file.server.socket, self.socket);
        set(&mut file.server.observe, self.observe);
        set(&mut file.server.engine_dir, self.engine_dir);
        set(
            &mut file.engine.mods,
            (!self.mods.is_empty()).then_some(self.mods),
        );
        set(&mut file.hosting.slots, self.slots);
        set(&mut file.hosting.registered_slots, self.registered_slots);
        set(&mut file.hosting.port_base, self.port_base);
        set(&mut file.hosting.max_observers, self.max_observers);
        set(&mut file.hosting.admin_key, self.admin_key);
        set(&mut file.hosting.delay_secs, self.delay);
        set(&mut file.hosting.wall_limit_minutes, self.wall_limit);
        set(&mut file.hosting.game_limit_minutes, self.game_limit);
        file.hosting.allow_ai_only |= self.ai_only;
        file.demo.enabled |= self.demo;
        set(&mut file.history.dir, self.history_dir);
        set(&mut file.history.limit, self.history_limit);
        set(&mut file.history.compress_workers, self.compress_workers);
        set(&mut file.usage.dir, self.usage_dir);
        set(&mut file.usage.stats_key, self.stats_key);
        set(&mut file.metrics.address, self.metrics_address);
        set(&mut file.metrics.port, self.metrics_port);
        set(&mut file.accounts.db, self.accounts_db);
        set(&mut file.accounts.discord_client_id, self.discord_client_id);
        set(&mut file.accounts.public_url, self.public_url);
    }
}

fn non_empty(text: &str) -> Option<String> {
    (!text.is_empty()).then(|| text.to_string())
}

fn parse_args() -> Result<Launch, String> {
    let mut flags = parse_flags()?;
    if let Some(path) = flags.write_example.take() {
        return Ok(Launch::WriteExample(path));
    }
    let mut file = match flags.config.take() {
        Some(path) => {
            println!("config {}", path.display());
            FileConfig::load(&path)?
        }
        None if Path::new(config::DEFAULT_CONFIG_PATH).exists() => {
            println!("config {}", config::DEFAULT_CONFIG_PATH);
            FileConfig::load(Path::new(config::DEFAULT_CONFIG_PATH))?
        }
        None => FileConfig::default(),
    };
    flags.apply(&mut file);
    file.validate()?;
    let human = file.slots().saturating_sub(u16::from(file.demo.enabled));
    if file.accounts.discord_client_id.is_empty()
        && (file.hosting.registered_slots > 0
            || (file.hosting.registered_slots == -1 && human >= 2))
    {
        println!("no slots kept for signed-in players: accounts are off (no --discord-client-id)");
    }
    let accounts = match non_empty(&file.accounts.discord_client_id) {
        None => None,
        Some(client_id) => Some(accounts::Settings {
            db: file.accounts.db.clone(),
            client_id,
            secret: std::env::var(accounts::SECRET_ENV)
                .ok()
                .filter(|secret| !secret.is_empty())
                .or_else(|| non_empty(&file.accounts.discord_secret))
                .ok_or_else(|| {
                    format!(
                        "--discord-client-id needs the app's secret in {} or [accounts] discord_secret",
                        accounts::SECRET_ENV
                    )
                })?,
            public_url: non_empty(&file.accounts.public_url)
                .ok_or("--discord-client-id needs --public-url")?,
        }),
    };
    let engine_dir = std::path::absolute(&file.server.engine_dir)
        .map_err(|error| format!("--engine-dir {}: {error}", file.server.engine_dir.display()))?;
    let hosting = &file.hosting;
    let args = Args {
        socket: file.server.socket.clone(),
        observe: file.observe(),
        config: Config {
            slots: file.slots(),
            registered_slots: file.registered_slots(),
            port_base: hosting.port_base,
            max_observers: hosting.max_observers,
            observers_per_ip: hosting.observers_per_ip,
            admin_key: non_empty(&hosting.admin_key),
            engine_dir,
            wall_limit: Duration::from_secs(u64::from(hosting.wall_limit_minutes) * 60),
            game_limit: Duration::from_secs(u64::from(hosting.game_limit_minutes) * 60),
            ai_only: hosting.allow_ai_only,
            challenge_attempts_per_hour: hosting.challenge_attempts_per_hour,
            max_open_setups: hosting.max_open_setups,
            registered_open_setups: if accounts.is_some() {
                hosting.registered_open_setups
            } else {
                0
            },
            open_setups_per_ip: hosting.open_setups_per_ip,
            demo: file.demo.enabled,
        },
        delay: Duration::from_secs(u64::from(hosting.delay_secs)),
        history_dir: file.history.dir.clone(),
        history_limit: history::parse_size(&file.history.limit).unwrap_or(0),
        usage_dir: file.usage.dir.clone(),
        stats_key: non_empty(&file.usage.stats_key),
        compress_workers: file.history.compress_workers,
        accounts,
        admin_db: file.accounts.db.clone(),
    };
    config::set_tuning(file);
    Ok(Launch::Run(Box::new(args)))
}

// Only a socket is removed, so a mistyped path cannot delete a real file.
/// Appended to the socket base; `kill_stale` skips it, as "lock" is no
/// match id.
const INSTANCE_LOCK_SUFFIX: &str = ".lock";

/// Holds `<socket>.lock` exclusively while the returned file stays open,
/// or fails with `WouldBlock` when another server holds it.
fn lock_socket_base(socket: &str) -> io::Result<File> {
    let file = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .open(format!("{socket}{INSTANCE_LOCK_SUFFIX}"))?;
    match file.try_lock() {
        Ok(()) => Ok(file),
        Err(TryLockError::WouldBlock) => Err(io::Error::new(
            ErrorKind::WouldBlock,
            "another server uses this socket base",
        )),
        Err(TryLockError::Error(error)) => Err(error),
    }
}

pub(crate) fn remove_stale_socket(path: &str) -> io::Result<()> {
    match std::fs::symlink_metadata(path) {
        Ok(metadata) if metadata.file_type().is_socket() => std::fs::remove_file(path),
        Ok(_) => Err(io::Error::new(
            ErrorKind::AlreadyExists,
            "exists and is not a socket",
        )),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error),
    }
}

/// Whether `SPECULA_LOG=trace` asks for the per-window entity and wire
/// statistics, which only matter while tuning the encoding.
fn trace_enabled() -> bool {
    std::env::var(TRACE_ENV).is_ok_and(|level| level.eq_ignore_ascii_case("trace"))
}

const TRACE_ENV: &str = "SPECULA_LOG";

pub(crate) fn serve(
    stream: UnixStream,
    hub: &Arc<Hub>,
    play: Option<&Arc<Play>>,
) -> io::Result<()> {
    let mut reader = BufReader::new(stream);
    let version = feed::read_header(&mut reader)?;
    let mut templates = HashMap::new();
    let mut details = feed::Details::default();
    // The meter compresses every turn twice over, so the statistics are
    // not even gathered unless asked for.
    let mut stats = trace_enabled().then(|| (Classifier::default(), DeltaMeter::new()));
    while let Some(record) = feed::read_record(&mut reader, version)? {
        match record {
            Record::Template {
                index,
                name,
                icon,
                player_color,
            } => {
                hub.add_template(index, name.clone())?;
                templates.insert(index, name);
                if let Some(icon) = icon {
                    hub.set_template_icon(index, icon);
                }
                if player_color {
                    hub.set_template_player_color(index);
                }
            }
            Record::Map { size, speed } => hub.set_map(size, speed),
            Record::Players(players) => hub.set_players(players),
            Record::Territory(territory) => hub.set_territory(territory),
            Record::Sounds(sounds) => hub.set_sounds(sounds),
            Record::Projectiles { launches, removals } => hub.set_projectiles(launches, removals),
            Record::String { index, text } => hub.add_string(index, text)?,
            Record::VariantSet { index, pairs } => hub.add_variant_set(index, pairs)?,
            Record::VariableSet { index, pairs } => hub.add_variable_set(index, pairs)?,
            Record::TemplateDetails {
                index,
                details: template,
            } => hub.set_template_details(index, *template)?,
            Record::Details { changed, gone } => details.apply(changed, gone),
            Record::ProductionList { index, items } => details.add_list(index, items),
            Record::Renames(renames) => details.set_renames(renames),
            Record::Data { key, json } => details.set_data(key, hub.add_data(json)),
            Record::Stats { index, json } => details.set_stats(index, hub.add_data(json)),
            Record::PlayerGui(player_gui) => details.set_player_gui(player_gui),
            Record::Los { side, players } => hub.set_los(side, players),
            Record::Summary(summary) => {
                hub.set_summary(summary.turn, summary.is_final, Arc::clone(&summary.full));
                if let Some(play) = play {
                    play.set_summary(summary);
                }
            }
            Record::Pause(players) => hub.set_pause(&players),
            Record::Notifications(notes) => hub.notify(&notes),
            Record::Events(json) => hub.notify_events(&json),
            Record::TimeNotifications(notes) => hub.set_time_notifications(notes),
            Record::ControlGroups(groups) => hub.set_control_groups(&groups),
            Record::KeepAlive => hub.feed_alive(),
            Record::SimTime(microseconds) => hub.set_sim_time(microseconds),
            Record::MetadataSaved => {
                if let Some(play) = play {
                    play.metadata_saved();
                }
            }
            Record::InitAttributes(json) => {
                hub.set_lock_teams(&json);
                hub.set_waves(&json);
                hub.set_init_attributes(stored_attributes(&json, play.map(|play| &**play)));
                // The broadcast has no game to compare with.
                if let Some(play) = play {
                    play.check_attributes(&json);
                }
            }
            Record::Economy(economy) => {
                hub.set_economy(&economy);
                details.set_economy(economy);
            }
            Record::Terrain(terrain) => {
                let resource = terrain::encode(&terrain);
                println!(
                    "terrain {:016x}: {} tiles per side, {} textures ({} unknown), {} bytes",
                    resource.id,
                    terrain.tiles_per_side,
                    terrain.textures.len(),
                    resource.unknown,
                    resource.bytes.len()
                );
                hub.set_terrain(resource.id, resource.bytes, Arc::from(terrain));
            }
            Record::Turn { turn, entities } => {
                hub.publish(turn, &entities, &details)?;
                // Before `end_turn` clears the renames.
                if let Some(play) = play {
                    play.update_groups(&entities, &details);
                }
                details.end_turn();
                if let Some((classifier, meter)) = &mut stats {
                    if let Some(summary) = classifier.observe(turn, &entities) {
                        println!("{summary}, {} templates", templates.len());
                    }
                    if let Some(summary) = meter.observe(turn, &entities)? {
                        println!("{summary}");
                    }
                }
            }
        }
    }
    Ok(())
}

/// The init attributes as the match's history keeps them: in the form a
/// setup is opened from, so without the gaia slot the engine puts first in
/// `PlayerData`, and with the observers' mode and delay the engine does not
/// know.
fn stored_attributes(json: &[u8], play: Option<&play::Play>) -> Vec<u8> {
    let Ok(mut attributes) = serde_json::from_slice::<serde_json::Value>(json) else {
        return json.to_vec();
    };
    if let Some(players) = attributes["settings"]["PlayerData"].as_array_mut()
        && players.first().is_some_and(serde_json::Value::is_null)
    {
        players.remove(0);
    }
    if let Some(observers) = play.and_then(play::Play::observers) {
        attributes["specula"] = serde_json::json!({
            "observerMode": observers.mode.name(),
            "delay": observers.delay_secs,
        });
    }
    serde_json::to_vec(&attributes).unwrap_or_else(|_| json.to_vec())
}
