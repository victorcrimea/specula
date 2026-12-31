//! Accounts (ABUSE.md 8): a Discord sign-in names an account, whose
//! nickname is reserved and whose player id stands in for the `sv` cookie
//! as the seat identity, so a player is the same one on every device.
//!
//! The account is keyed on Discord's user id, never an email: a name or
//! address can change hands, the id cannot. Only the `identify` scope is
//! asked for.
//!
//! A nickname/password account has no outside identity to vouch for a
//! human, so only a browser that played an open challenge long enough
//! (`Challenges::qualifies`) may create one, which claims that result; it
//! cannot be recovered, as there is no email.

use std::collections::HashMap;
use std::collections::HashSet;
use std::collections::VecDeque;
use std::fmt::Write as _;
use std::net::IpAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::Mutex;
use std::time::Duration;
use std::time::Instant;
use std::time::SystemTime;

use argon2::Argon2;
use argon2::PasswordHash;
use argon2::PasswordHasher;
use argon2::PasswordVerifier;
use rand::Rng;
use rocket::Request;
use rocket::State;
use rocket::http::Cookie;
use rocket::http::CookieJar;
use rocket::http::SameSite;
use rocket::request::FromRequest;
use rocket::request::Outcome;
use rocket::response::Redirect;
use rocket::response::content::RawHtml;
use rocket::response::content::RawJson;
use rocket::response::status::BadRequest;
use rocket::tokio::sync::Semaphore;
use rusqlite::Connection;
use rusqlite::OptionalExtension;
use serde_json::Value;
use serde_json::json;

use crate::admin::Admin;
use crate::challenge::Challenges;
use crate::nickname::Nickname;
use crate::usage;
use crate::usage::Referrer;
use crate::usage::Usage;
use crate::web;

/// Read from the environment, not a flag, so it stays out of `ps`.
pub const SECRET_ENV: &str = "SPECULA_DISCORD_SECRET";

const SESSION_COOKIE: &str = "ss";
const STATE_COOKIE: &str = "so";
const PENDING_COOKIE: &str = "sp";
const DISCORD: &str = "discord";
const AUTHORIZE_URL: &str = "https://discord.com/oauth2/authorize";
const TOKEN_URL: &str = "https://discord.com/api/oauth2/token";
const ME_URL: &str = "https://discord.com/api/users/@me";

pub const REGISTERED: &str = "this nickname is registered; sign in or pick another";
const TAKEN: &str = "this nickname is taken";
const EXPIRED: &str = "the sign-in expired; sign in again";
const NOT_SIGNED_IN: &str = "not signed in";
const NOT_QUALIFIED: &str = "play an open challenge long enough first";
const BANNED: &str = "You are banned from this server.";
const BAD_PASSWORD: &str = "the password is too short or too long";
const WRONG: &str = "wrong nickname or password";
const THROTTLED: &str = "too many tries; wait and try again";
const PASSWORD_MAX_LEN: usize = 128;
/// Each Argon2 run takes about 19 MiB and a core for a moment, and the
/// failure throttle counts a try only once its hash is done, so a burst of
/// parallel tries would otherwise run hundreds at once.
const HASHES_AT_ONCE: usize = 4;
const FAILED: &str = "the account store failed";

pub struct Settings {
    pub db: PathBuf,
    pub client_id: String,
    pub secret: String,
    /// The site's own URL, which Discord sends the browser back to: behind
    /// Cloudflare the request does not tell its scheme.
    pub public_url: String,
}

/// None in every field when no Discord app is set up: then nobody is
/// signed in and every nickname is free, as before accounts.
pub struct Accounts {
    enabled: Option<Enabled>,
}

struct Enabled {
    db: Mutex<Connection>,
    client_id: String,
    secret: String,
    redirect_uri: String,
    secure: bool,
    agent: ureq::Agent,
    pending: Mutex<HashMap<String, Pending>>,
    /// Failed password sign-ins by address (`admin::subscriber`), so many
    /// names are not guessed fast from one. Not by nickname: anyone could
    /// then lock a player out by failing their name on purpose.
    failures: Mutex<HashMap<String, VecDeque<Instant>>>,
    /// Held from the qualifying check to the claim, so parallel requests
    /// cannot make two accounts of one challenge result.
    password_signups: Mutex<()>,
    /// `HASHES_AT_ONCE` permits; a try that finds none is refused rather
    /// than queued, so a flood cannot make honest tries wait behind it.
    hashing: Arc<Semaphore>,
    /// Every account's player id, so the `Player` guard can refuse an `sv`
    /// cookie set to one without an SQL query per anonymous request.
    players: Mutex<HashSet<String>>,
}

/// A Discord user with no account yet, between the sign-in and the
/// nickname they pick.
struct Pending {
    subject: String,
    suggested: Option<String>,
    /// The address's `subscriber`, for the per-address cap.
    ip: Option<IpAddr>,
    at: Instant,
}

#[derive(Clone)]
pub struct Account {
    id: i64,
    /// 16 hex digits as the `sv` cookie, so every seat check takes it as is.
    /// That shape is also why `Accounts::visitor` refuses an `sv` cookie
    /// holding one: the id leaks (admin page, logs, backups) and would
    /// otherwise let anyone act as the account.
    pub player: String,
    pub nickname: Nickname,
}

impl Accounts {
    pub fn off() -> Accounts {
        Accounts { enabled: None }
    }

    pub fn open(settings: Settings) -> Result<Accounts, String> {
        if let Some(dir) = settings
            .db
            .parent()
            .filter(|dir| !dir.as_os_str().is_empty())
        {
            std::fs::create_dir_all(dir).map_err(|error| error.to_string())?;
        }
        let db = Connection::open(&settings.db).map_err(|error| error.to_string())?;
        db.execute_batch(
            "PRAGMA foreign_keys = ON;
             CREATE TABLE IF NOT EXISTS accounts (
                 id INTEGER PRIMARY KEY,
                 player TEXT NOT NULL UNIQUE,
                 nickname TEXT NOT NULL,
                 nickname_key TEXT NOT NULL UNIQUE,
                 created INTEGER NOT NULL
             );
             CREATE TABLE IF NOT EXISTS identities (
                 provider TEXT NOT NULL,
                 subject TEXT NOT NULL,
                 account INTEGER NOT NULL REFERENCES accounts(id) ON DELETE CASCADE,
                 PRIMARY KEY (provider, subject)
             );
             CREATE TABLE IF NOT EXISTS sessions (
                 token TEXT PRIMARY KEY,
                 account INTEGER NOT NULL REFERENCES accounts(id) ON DELETE CASCADE,
                 created INTEGER NOT NULL
             );
             CREATE TABLE IF NOT EXISTS passwords (
                 account INTEGER PRIMARY KEY REFERENCES accounts(id) ON DELETE CASCADE,
                 hash TEXT NOT NULL
             );",
        )
        .map_err(|error| error.to_string())?;
        let players = db
            .prepare("SELECT player FROM accounts")
            .and_then(|mut statement| {
                statement
                    .query_map([], |row| row.get::<_, String>(0))?
                    .collect::<Result<HashSet<_>, _>>()
            })
            .map_err(|error| error.to_string())?;
        let public_url = settings.public_url.trim_end_matches('/').to_string();
        let config = ureq::Agent::config_builder()
            .timeout_global(Some(crate::config::secs(
                crate::config::tuning().accounts.http_timeout_secs,
            )))
            .build();
        Ok(Accounts {
            enabled: Some(Enabled {
                db: Mutex::new(db),
                client_id: settings.client_id,
                secret: settings.secret,
                redirect_uri: format!("{public_url}/auth/discord/callback"),
                secure: public_url.starts_with("https://"),
                agent: ureq::Agent::new_with_config(config),
                pending: Mutex::new(HashMap::new()),
                failures: Mutex::new(HashMap::new()),
                password_signups: Mutex::new(()),
                hashing: Arc::new(Semaphore::new(HASHES_AT_ONCE)),
                players: Mutex::new(players),
            }),
        })
    }

    /// The anonymous visitor id in the `sv` cookie, none when it is an
    /// account's player id (which is no anonymous identity). For identity
    /// uses; usage logs stay on `usage::visitor`.
    pub fn visitor(&self, cookies: &CookieJar<'_>) -> Option<String> {
        let cookie = usage::visitor(cookies)?;
        if let Some(enabled) = &self.enabled
            && enabled.players.lock().unwrap().contains(&cookie)
        {
            eprintln!("accounts: ignored an sv cookie that is an account's player id");
            return None;
        }
        Some(cookie)
    }

    /// Sign-in is set up.
    pub fn enabled(&self) -> bool {
        self.enabled.is_some()
    }

    /// One line for the startup log.
    pub fn summary(&self) -> String {
        match &self.enabled {
            Some(enabled) => format!(
                "accounts on: Discord sign-in back to {}",
                enabled.redirect_uri
            ),
            None => "accounts off (no --discord-client-id)".to_string(),
        }
    }

    fn session(&self, token: &str) -> Option<Account> {
        let enabled = self.enabled.as_ref()?;
        if !is_token(token) {
            return None;
        }
        let since = now() - crate::config::tuning().accounts.session_days * 86_400;
        let db = enabled.db.lock().unwrap();
        let row = db
            .query_row(
                "SELECT a.id, a.player, a.nickname FROM sessions s
                 JOIN accounts a ON a.id = s.account
                 WHERE s.token = ?1 AND s.created > ?2",
                (token, since),
                |row| {
                    Ok((
                        row.get::<_, i64>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, String>(2)?,
                    ))
                },
            )
            .optional();
        let (id, player, nickname) = match row {
            Ok(row) => row?,
            Err(error) => {
                eprintln!("cannot read a session: {error}");
                return None;
            }
        };
        Some(Account {
            id,
            player,
            nickname: Nickname::parse(&nickname)?,
        })
    }

    /// The Discord ids behind the account whose player id is `player`;
    /// empty for an anonymous visitor's cookie.
    pub fn discord_subjects(&self, player: &str) -> Vec<String> {
        let Some(enabled) = &self.enabled else {
            return Vec::new();
        };
        let db = enabled.db.lock().unwrap();
        let subjects = db
            .prepare(
                "SELECT i.subject FROM identities i
                 JOIN accounts a ON a.id = i.account
                 WHERE a.player = ?1 AND i.provider = ?2",
            )
            .and_then(|mut query| {
                query
                    .query_map((player, DISCORD), |row| row.get::<_, String>(0))?
                    .collect::<Result<Vec<String>, _>>()
            });
        subjects.unwrap_or_else(|error| {
            eprintln!("cannot read an account's identities: {error}");
            Vec::new()
        })
    }

    fn is_registered(&self, nickname: &Nickname) -> bool {
        let Some(enabled) = &self.enabled else {
            return false;
        };
        let db = enabled.db.lock().unwrap();
        let found = db
            .query_row(
                "SELECT 1 FROM accounts WHERE nickname_key = ?1",
                [key(nickname)],
                |_| Ok(()),
            )
            .optional();
        match found {
            Ok(found) => found.is_some(),
            Err(error) => {
                eprintln!("cannot look a nickname up: {error}");
                false
            }
        }
    }

    /// Whether `player`, anonymous with the `sv` cookie `cookie`, may create
    /// a nickname/password account now. The admin may without a result, to
    /// try it.
    pub fn password_signup(
        &self,
        challenges: &Challenges,
        player: &Player,
        cookie: Option<&str>,
    ) -> bool {
        let mins = crate::config::tuning().accounts.password_signup_mins;
        self.enabled.is_some()
            && mins > 0
            && player.account.is_none()
            && (player.admin
                || cookie.is_some_and(|cookie| {
                    challenges.qualifies(cookie, Duration::from_secs(u64::from(mins) * 60))
                }))
    }

    /// The name `player` joins under: an account's own whatever was typed,
    /// else the typed one unless an account holds it.
    pub fn nickname_for(
        &self,
        player: &Player,
        typed: Option<Nickname>,
    ) -> Result<Nickname, &'static str> {
        if let Some(account) = &player.account {
            return Ok(account.nickname.clone());
        }
        let typed = typed.ok_or("bad nickname")?;
        if self.is_registered(&typed) {
            return Err(REGISTERED);
        }
        Ok(typed)
    }
}

impl Enabled {
    fn cookie(&self, name: &'static str, value: String, minutes: i64) -> Cookie<'static> {
        Cookie::build((name, value))
            .path("/")
            .max_age(rocket::time::Duration::minutes(minutes))
            .same_site(SameSite::Lax)
            .http_only(true)
            .secure(self.secure)
            .build()
    }

    fn authorize_url(&self, state: &str) -> String {
        // `prompt=none` skips Discord's consent screen for a user who
        // already allowed the app.
        format!(
            "{AUTHORIZE_URL}?response_type=code&scope=identify&prompt=none&client_id={}&state={state}&redirect_uri={}",
            encode(&self.client_id),
            encode(&self.redirect_uri)
        )
    }

    /// Blocking: two requests to Discord.
    fn discord_user(&self, code: &str) -> Result<(String, Option<String>), String> {
        let form = [
            ("grant_type", "authorization_code"),
            ("code", code),
            ("redirect_uri", &self.redirect_uri),
            ("client_id", &self.client_id),
            ("client_secret", &self.secret),
        ];
        let token: Value = self
            .agent
            .post(TOKEN_URL)
            .send_form(form)
            .and_then(|mut response| response.body_mut().read_to_string())
            .map_err(|error| format!("token: {error}"))
            .and_then(|text| serde_json::from_str(&text).map_err(|error| error.to_string()))?;
        let access = token["access_token"]
            .as_str()
            .ok_or("token: no access_token")?;
        let me: Value = self
            .agent
            .get(ME_URL)
            .header("Authorization", &format!("Bearer {access}"))
            .call()
            .and_then(|mut response| response.body_mut().read_to_string())
            .map_err(|error| format!("user: {error}"))
            .and_then(|text| serde_json::from_str(&text).map_err(|error| error.to_string()))?;
        let id = me["id"].as_str().ok_or("user: no id")?.to_string();
        let name = me["username"].as_str().map(str::to_string);
        Ok((id, name))
    }

    fn account_of(&self, subject: &str) -> Result<Option<i64>, rusqlite::Error> {
        self.db
            .lock()
            .unwrap()
            .query_row(
                "SELECT account FROM identities WHERE provider = ?1 AND subject = ?2",
                (DISCORD, subject),
                |row| row.get(0),
            )
            .optional()
    }

    fn new_session(&self, account: i64) -> Result<String, rusqlite::Error> {
        let session = token();
        self.db.lock().unwrap().execute(
            "INSERT INTO sessions (token, account, created) VALUES (?1, ?2, ?3)",
            (&session, account, now()),
        )?;
        Ok(session)
    }

    fn sign_in(&self, cookies: &CookieJar<'_>, account: i64) -> Result<(), rusqlite::Error> {
        let session = self.new_session(account)?;
        crate::metrics::session_created();
        cookies.add(self.cookie(
            SESSION_COOKIE,
            session,
            crate::config::tuning().accounts.session_days * 24 * 60,
        ));
        Ok(())
    }

    fn create(&self, subject: &str, nickname: &Nickname) -> Result<i64, &'static str> {
        let mut db = self.db.lock().unwrap();
        let transaction = db.transaction().map_err(|_| FAILED)?;
        if is_taken(&transaction, nickname)? {
            return Err(TAKEN);
        }
        // A second tab may have finished the same sign-up first.
        let existing: Option<i64> = transaction
            .query_row(
                "SELECT account FROM identities WHERE provider = ?1 AND subject = ?2",
                (DISCORD, subject),
                |row| row.get(0),
            )
            .optional()
            .map_err(|_| FAILED)?;
        if let Some(account) = existing {
            return Ok(account);
        }
        let (account, player) = insert_account(&transaction, nickname)?;
        transaction
            .execute(
                "INSERT INTO identities (provider, subject, account) VALUES (?1, ?2, ?3)",
                (DISCORD, subject, account),
            )
            .map_err(|_| FAILED)?;
        transaction.commit().map_err(|_| FAILED)?;
        self.players.lock().unwrap().insert(player);
        Ok(account)
    }

    /// A new account signed in by `hash`, a PHC string; its id and player
    /// id.
    fn create_with_password(
        &self,
        nickname: &Nickname,
        hash: &str,
    ) -> Result<(i64, String), &'static str> {
        let mut db = self.db.lock().unwrap();
        let transaction = db.transaction().map_err(|_| FAILED)?;
        if is_taken(&transaction, nickname)? {
            return Err(TAKEN);
        }
        let (account, player) = insert_account(&transaction, nickname)?;
        transaction
            .execute(
                "INSERT INTO passwords (account, hash) VALUES (?1, ?2)",
                (account, hash),
            )
            .map_err(|_| FAILED)?;
        transaction.commit().map_err(|_| FAILED)?;
        self.players.lock().unwrap().insert(player.clone());
        Ok((account, player))
    }

    /// The account named `nickname` that has a password: its id, player
    /// id and hash.
    fn password_of(
        &self,
        nickname: &Nickname,
    ) -> Result<Option<(i64, String, String)>, &'static str> {
        self.db
            .lock()
            .unwrap()
            .query_row(
                "SELECT a.id, a.player, p.hash FROM accounts a
                 JOIN passwords p ON p.account = a.id
                 WHERE a.nickname_key = ?1",
                [key(nickname)],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .optional()
            .map_err(|error| {
                eprintln!("cannot read a password: {error}");
                FAILED
            })
    }

    /// Whether any of `keys` failed too often lately.
    fn throttled(&self, keys: &[String]) -> bool {
        let tuning = &crate::config::tuning().accounts;
        let window = Duration::from_secs(tuning.password_fail_window_mins * 60);
        let mut failures = self.failures.lock().unwrap();
        failures.retain(|_, times| {
            while times.front().is_some_and(|at| at.elapsed() >= window) {
                times.pop_front();
            }
            !times.is_empty()
        });
        keys.iter().any(|key| {
            failures
                .get(key)
                .is_some_and(|times| times.len() >= tuning.password_fail_limit)
        })
    }

    fn failed(&self, keys: Vec<String>) {
        let mut failures = self.failures.lock().unwrap();
        for key in keys {
            failures.entry(key).or_default().push_back(Instant::now());
        }
    }

    fn pending(&self, token: &str) -> Option<(String, Option<String>)> {
        let mut pending = self.pending.lock().unwrap();
        let limit =
            Duration::from_secs(crate::config::tuning().accounts.pending_minutes as u64 * 60);
        pending.retain(|_, entry| entry.at.elapsed() < limit);
        let entry = pending.get(token)?;
        Some((entry.subject.clone(), entry.suggested.clone()))
    }

    /// A repeat sign-in by the same Discord user replaces its earlier entry,
    /// so one login cannot fill the table; the refusal names the metric
    /// outcome.
    fn add_pending(
        &self,
        subject: String,
        suggested: Option<String>,
        ip: Option<IpAddr>,
    ) -> Result<String, &'static str> {
        let mut pending = self.pending.lock().unwrap();
        let limit =
            Duration::from_secs(crate::config::tuning().accounts.pending_minutes as u64 * 60);
        // First, so a user's own retry counts against neither cap.
        pending.retain(|_, entry| entry.at.elapsed() < limit && entry.subject != subject);
        if pending.len() >= crate::config::tuning().accounts.pending_max {
            return Err("pending_full");
        }
        if let Some(ip) = ip
            && pending
                .values()
                .filter(|entry| entry.ip == Some(ip))
                .count()
                >= crate::config::tuning().accounts.pending_per_ip
        {
            return Err("pending_ip");
        }
        let token = token();
        pending.insert(
            token.clone(),
            Pending {
                subject,
                suggested,
                ip,
                at: Instant::now(),
            },
        );
        Ok(token)
    }
}

/// Who a request is from: the account's player id when signed in, else
/// the `sv` cookie's.
pub struct Player {
    pub id: Option<String>,
    pub account: Option<Account>,
    /// As `[hosting] ip_header` names it, for the admin's IP bans.
    pub ip: Option<IpAddr>,
    /// Carries the admin cookie: no ban or admin switch holds them back.
    pub admin: bool,
}

#[rocket::async_trait]
impl<'r> FromRequest<'r> for Player {
    type Error = ();

    async fn from_request(request: &'r Request<'_>) -> Outcome<Self, ()> {
        let cookies = request.cookies();
        let accounts = request.rocket().state::<Arc<Accounts>>();
        let account = accounts
            .zip(cookies.get(SESSION_COOKIE))
            .and_then(|(accounts, cookie)| accounts.session(cookie.value()));
        let id = account
            .as_ref()
            .map(|account| account.player.clone())
            .or_else(|| match accounts {
                Some(accounts) => accounts.visitor(cookies),
                None => usage::visitor(cookies),
            });
        let ip = crate::admin::client_ip(request);
        let admin = request
            .rocket()
            .state::<Arc<Admin>>()
            .is_some_and(|admin| admin.authorized(cookies));
        Outcome::Success(Player {
            id,
            account,
            ip,
            admin,
        })
    }
}

#[rocket::get("/auth/discord")]
pub fn discord_start(accounts: &State<Arc<Accounts>>, cookies: &CookieJar<'_>) -> Option<Redirect> {
    let enabled = accounts.enabled.as_ref()?;
    let state = token();
    cookies.add(enabled.cookie(
        STATE_COOKIE,
        state.clone(),
        crate::config::tuning().accounts.state_minutes,
    ));
    Some(Redirect::to(enabled.authorize_url(&state)))
}

/// Discord's answer: an existing account is signed in, a new user goes on
/// to pick a nickname. A failure goes back to the lobby, which says so.
#[rocket::get("/auth/discord/callback?<code>&<state>")]
pub async fn discord_callback(
    code: Option<String>,
    state: Option<String>,
    accounts: &State<Arc<Accounts>>,
    admin: &State<Arc<Admin>>,
    cookies: &CookieJar<'_>,
    ip: crate::admin::ClientIp,
) -> Option<Redirect> {
    let failed = || {
        crate::metrics::signin("failed");
        Redirect::to("/?signin=failed")
    };
    let enabled = accounts.enabled.as_ref()?;
    let expected = cookies
        .get(STATE_COOKIE)
        .map(|cookie| cookie.value().to_string());
    cookies.remove(STATE_COOKIE);
    // The state ties the answer to this browser's own sign-in, so another
    // site cannot sign the visitor in to its account.
    let (Some(code), Some(state), Some(expected)) = (code, state, expected) else {
        return Some(failed());
    };
    if state != expected {
        return Some(failed());
    }
    let shared = Arc::clone(accounts.inner());
    let user = rocket::tokio::task::spawn_blocking(move || {
        shared
            .enabled
            .as_ref()
            .map(|enabled| enabled.discord_user(&code))
    })
    .await;
    let (subject, name) = match user {
        Ok(Some(Ok(user))) => user,
        Ok(Some(Err(error))) => {
            eprintln!("Discord sign-in failed: {error}");
            return Some(failed());
        }
        _ => return Some(failed()),
    };
    // Checked before the account, so deleting a banned account and signing
    // up again does not get round it.
    if !admin.authorized(cookies) && admin.discord_banned(&subject) {
        crate::metrics::banned_refusal("signin");
        return Some(Redirect::to("/?signin=banned"));
    }
    match enabled.account_of(&subject) {
        Ok(Some(account)) => {
            if let Err(error) = enabled.sign_in(cookies, account) {
                eprintln!("cannot open a session: {error}");
                return Some(failed());
            }
            crate::metrics::signin("ok");
            Some(Redirect::to("/"))
        }
        Ok(None) => {
            let suggested = name
                .and_then(|name| Nickname::parse(&name))
                .filter(|name| !accounts.is_registered(name))
                .map(|name| name.as_str().to_string());
            let ip = ip.0.map(crate::admin::subscriber);
            let token = match enabled.add_pending(subject, suggested, ip) {
                Ok(token) => token,
                Err(outcome) => {
                    crate::metrics::signin(outcome);
                    return Some(Redirect::to("/?signin=failed"));
                }
            };
            cookies.add(enabled.cookie(
                PENDING_COOKIE,
                token,
                crate::config::tuning().accounts.pending_minutes,
            ));
            crate::metrics::signin("new_account");
            Some(Redirect::to("/signup"))
        }
        Err(error) => {
            eprintln!("cannot look an identity up: {error}");
            Some(failed())
        }
    }
}

#[rocket::get("/signup")]
pub async fn signup_page(
    pkg: &State<web::Pkg>,
    assets: &State<web::AssetsSize>,
    atlases: &State<web::AtlasVersions>,
    usage: &State<Arc<Usage>>,
    cookies: &CookieJar<'_>,
    referrer: Referrer,
) -> Option<RawHtml<String>> {
    web::render(
        "signup.html",
        pkg,
        assets,
        atlases,
        usage,
        cookies,
        referrer,
    )
    .await
}

/// The pages' view of the visitor: `enabled` when sign-in is offered, the
/// account's `nickname` when signed in, `pending` with a `suggested` name
/// between a new user's sign-in and their nickname.
#[rocket::get("/me")]
pub fn me(
    accounts: &State<Arc<Accounts>>,
    challenges: &State<Arc<crate::challenge::Challenges>>,
    player: Player,
    cookies: &CookieJar<'_>,
) -> RawJson<String> {
    let Some(enabled) = &accounts.enabled else {
        return RawJson(json!({ "enabled": false }).to_string());
    };
    if let Some(account) = &player.account {
        // Every page asks this after a sign-in, so the challenge results
        // the browser played anonymously go to the account here (the `sv`
        // cookie outlives the sign-in).
        if let Some(cookie) = accounts.visitor(cookies) {
            challenges.claim(&cookie, &account.player);
        }
        return RawJson(
            json!({ "enabled": true, "nickname": account.nickname.as_str() }).to_string(),
        );
    }
    let pending = cookies
        .get(PENDING_COOKIE)
        .and_then(|cookie| enabled.pending(cookie.value()));
    let password_signup =
        accounts.password_signup(challenges, &player, accounts.visitor(cookies).as_deref());
    let tuning = &crate::config::tuning().accounts;
    let mins = tuning.password_signup_mins;
    let min_len = tuning.password_min_len;
    RawJson(match pending {
        Some((_, suggested)) => json!({
            "enabled": true,
            "pending": true,
            "suggested": suggested,
            "password_signup": password_signup,
            "password_signup_mins": mins,
            "password_min_len": min_len,
        })
        .to_string(),
        None => json!({
            "enabled": true,
            "password_signup": password_signup,
            "password_signup_mins": mins,
            "password_min_len": min_len,
        })
        .to_string(),
    })
}

/// A new user's nickname, which creates the account and signs it in.
#[rocket::post("/signup", data = "<form>")]
pub fn signup(
    form: rocket::form::Form<HashMap<String, String>>,
    accounts: &State<Arc<Accounts>>,
    cookies: &CookieJar<'_>,
) -> Result<(), BadRequest<&'static str>> {
    let done = create_signed_in(&form, accounts, cookies);
    crate::metrics::signup(match &done {
        Ok(()) => "ok",
        Err(BadRequest(reason)) => reason,
    });
    done
}

fn create_signed_in(
    form: &HashMap<String, String>,
    accounts: &Accounts,
    cookies: &CookieJar<'_>,
) -> Result<(), BadRequest<&'static str>> {
    let enabled = accounts.enabled.as_ref().ok_or(BadRequest(NOT_SIGNED_IN))?;
    let token = cookies
        .get(PENDING_COOKIE)
        .map(|cookie| cookie.value().to_string())
        .ok_or(BadRequest(EXPIRED))?;
    let (subject, _) = enabled.pending(&token).ok_or(BadRequest(EXPIRED))?;
    let nickname = form
        .get("nickname")
        .and_then(|name| Nickname::parse(name))
        .ok_or(BadRequest("bad nickname"))?;
    let account = enabled.create(&subject, &nickname).map_err(BadRequest)?;
    enabled.pending.lock().unwrap().remove(&token);
    cookies.remove(PENDING_COOKIE);
    enabled.sign_in(cookies, account).map_err(|error| {
        eprintln!("cannot open a session: {error}");
        BadRequest(FAILED)
    })
}

/// A nickname/password account for a browser that qualified, which is
/// signed in and claims the browser's challenge results.
#[rocket::post("/signup/password", data = "<form>")]
pub async fn signup_password(
    form: rocket::form::Form<HashMap<String, String>>,
    accounts: &State<Arc<Accounts>>,
    challenges: &State<Arc<Challenges>>,
    admin: &State<Arc<Admin>>,
    player: Player,
    cookies: &CookieJar<'_>,
) -> Result<(), BadRequest<&'static str>> {
    let done = create_with_password(
        form.into_inner(),
        accounts,
        challenges,
        admin,
        player,
        cookies,
    )
    .await;
    crate::metrics::password_signup(match &done {
        Ok(()) => "ok",
        Err(BadRequest(NOT_QUALIFIED)) => "not_qualified",
        Err(BadRequest(BANNED)) => "banned",
        Err(BadRequest("bad nickname" | REGISTERED)) => "bad_nickname",
        Err(BadRequest(TAKEN)) => "taken",
        Err(BadRequest(BAD_PASSWORD)) => "bad_password",
        Err(_) => "failed",
    });
    done
}

async fn create_with_password(
    form: HashMap<String, String>,
    accounts: &Arc<Accounts>,
    challenges: &Challenges,
    admin: &Admin,
    player: Player,
    cookies: &CookieJar<'_>,
) -> Result<(), BadRequest<&'static str>> {
    let enabled = accounts.enabled.as_ref().ok_or(BadRequest(NOT_SIGNED_IN))?;
    if admin.banned(&player) {
        return Err(BadRequest(BANNED));
    }
    let cookie = accounts.visitor(cookies);
    if !accounts.password_signup(challenges, &player, cookie.as_deref()) {
        return Err(BadRequest(NOT_QUALIFIED));
    }
    let nickname = form
        .get("nickname")
        .and_then(|name| Nickname::parse(name))
        .ok_or(BadRequest("bad nickname"))?;
    let password = form.get("password").cloned().unwrap_or_default();
    let length = password.chars().count();
    if length < crate::config::tuning().accounts.password_min_len || length > PASSWORD_MAX_LEN {
        return Err(BadRequest(BAD_PASSWORD));
    }
    // Checked before the slow hash; `create_with_password` checks again.
    if accounts.is_registered(&nickname) {
        return Err(BadRequest(TAKEN));
    }
    let permit = Arc::clone(&enabled.hashing)
        .try_acquire_owned()
        .map_err(|_| BadRequest(THROTTLED))?;
    let hash = rocket::tokio::task::spawn_blocking(move || {
        let _permit = permit;
        Argon2::default()
            .hash_password(password.as_bytes())
            .map(|hash| hash.to_string())
    })
    .await
    .map_err(|_| BadRequest(FAILED))?
    .map_err(|error| {
        eprintln!("cannot hash a password: {error}");
        BadRequest(FAILED)
    })?;
    let _signups = enabled.password_signups.lock().unwrap();
    if !accounts.password_signup(challenges, &player, cookie.as_deref()) {
        return Err(BadRequest(NOT_QUALIFIED));
    }
    let (account, player_id) = enabled
        .create_with_password(&nickname, &hash)
        .map_err(BadRequest)?;
    println!("accounts: password account {} created", nickname.as_str());
    enabled.sign_in(cookies, account).map_err(|error| {
        eprintln!("cannot open a session: {error}");
        BadRequest(FAILED)
    })?;
    if let Some(cookie) = cookie {
        challenges.claim(&cookie, &player_id);
    }
    Ok(())
}

/// Signs a nickname/password account in. A wrong nickname and a wrong
/// password answer alike.
#[rocket::post("/signin/password", data = "<form>")]
pub async fn signin_password(
    form: rocket::form::Form<HashMap<String, String>>,
    accounts: &State<Arc<Accounts>>,
    admin: &State<Arc<Admin>>,
    player: Player,
    cookies: &CookieJar<'_>,
) -> Result<(), BadRequest<&'static str>> {
    let done = check_password(form.into_inner(), accounts, admin, player, cookies).await;
    crate::metrics::password_signin(match &done {
        Ok(()) => "ok",
        Err(BadRequest(WRONG)) => "wrong",
        Err(BadRequest(THROTTLED)) => "throttled",
        Err(BadRequest(BANNED)) => "banned",
        Err(_) => "failed",
    });
    done
}

async fn check_password(
    form: HashMap<String, String>,
    accounts: &Arc<Accounts>,
    admin: &Admin,
    player: Player,
    cookies: &CookieJar<'_>,
) -> Result<(), BadRequest<&'static str>> {
    let enabled = accounts.enabled.as_ref().ok_or(BadRequest(NOT_SIGNED_IN))?;
    let nickname = form
        .get("nickname")
        .and_then(|name| Nickname::parse(name))
        .ok_or(BadRequest(WRONG))?;
    let password = form.get("password").cloned().unwrap_or_default();
    // With no address known, the nickname is the only thing left to count.
    let keys = vec![match player.ip {
        Some(ip) => format!("a:{}", crate::admin::subscriber(ip)),
        None => format!("n:{}", key(&nickname)),
    }];
    // The admin is never locked out, as no ban holds them back either.
    if !player.admin && enabled.throttled(&keys) {
        return Err(BadRequest(THROTTLED));
    }
    // Registered nicknames are public (boards, games), so answering at
    // once for one that is not leaks nothing.
    let Some((account, player_id, hash)) = enabled.password_of(&nickname).map_err(BadRequest)?
    else {
        enabled.failed(keys);
        return Err(BadRequest(WRONG));
    };
    if password.chars().count() > PASSWORD_MAX_LEN {
        enabled.failed(keys);
        return Err(BadRequest(WRONG));
    }
    // Not counted as a failure: the try was never checked.
    let permit = Arc::clone(&enabled.hashing)
        .try_acquire_owned()
        .map_err(|_| BadRequest(THROTTLED))?;
    let matches = rocket::tokio::task::spawn_blocking(move || {
        let _permit = permit;
        PasswordHash::new(&hash).is_ok_and(|hash| {
            Argon2::default()
                .verify_password(password.as_bytes(), &hash)
                .is_ok()
        })
    })
    .await
    .map_err(|_| BadRequest(FAILED))?;
    if !matches {
        enabled.failed(keys);
        return Err(BadRequest(WRONG));
    }
    // As a Discord sign-in checks its user, so a banned account stays out.
    if !player.admin && admin.names(&player_id, player.ip) {
        crate::metrics::banned_refusal("signin");
        return Err(BadRequest(BANNED));
    }
    enabled.sign_in(cookies, account).map_err(|error| {
        eprintln!("cannot open a session: {error}");
        BadRequest(FAILED)
    })
}

#[rocket::post("/signout")]
pub fn signout(accounts: &State<Arc<Accounts>>, cookies: &CookieJar<'_>) {
    if let (Some(enabled), Some(cookie)) = (&accounts.enabled, cookies.get(SESSION_COOKIE)) {
        let result = enabled
            .db
            .lock()
            .unwrap()
            .execute("DELETE FROM sessions WHERE token = ?1", [cookie.value()]);
        if let Err(error) = result {
            eprintln!("cannot close a session: {error}");
        }
    }
    cookies.remove(SESSION_COOKIE);
}

/// Removes the account with its sign-ins and sessions, freeing its
/// nickname.
#[rocket::post("/account/delete")]
pub fn delete(
    accounts: &State<Arc<Accounts>>,
    player: Player,
    cookies: &CookieJar<'_>,
) -> Result<(), BadRequest<&'static str>> {
    let enabled = accounts.enabled.as_ref().ok_or(BadRequest(NOT_SIGNED_IN))?;
    let account = player.account.ok_or(BadRequest(NOT_SIGNED_IN))?;
    enabled
        .db
        .lock()
        .unwrap()
        .execute("DELETE FROM accounts WHERE id = ?1", [account.id])
        .map_err(|error| {
            eprintln!("cannot delete an account: {error}");
            BadRequest(FAILED)
        })?;
    enabled.players.lock().unwrap().remove(&account.player);
    cookies.remove(SESSION_COOKIE);
    Ok(())
}

fn is_taken(
    transaction: &rusqlite::Transaction<'_>,
    nickname: &Nickname,
) -> Result<bool, &'static str> {
    transaction
        .query_row(
            "SELECT 1 FROM accounts WHERE nickname_key = ?1",
            [key(nickname)],
            |_| Ok(()),
        )
        .optional()
        .map(|found| found.is_some())
        .map_err(|_| FAILED)
}

/// The account row alone, with its id and player id; the caller adds how
/// it signs in.
fn insert_account(
    transaction: &rusqlite::Transaction<'_>,
    nickname: &Nickname,
) -> Result<(i64, String), &'static str> {
    let player = player_id();
    transaction
        .execute(
            "INSERT INTO accounts (player, nickname, nickname_key, created)
             VALUES (?1, ?2, ?3, ?4)",
            (&player, nickname.as_str(), key(nickname), now()),
        )
        .map_err(|error| {
            eprintln!("cannot create an account: {error}");
            FAILED
        })?;
    Ok((transaction.last_insert_rowid(), player))
}

/// XMPP names, as the vanilla lobby's, ignore case.
fn key(nickname: &Nickname) -> String {
    nickname.as_str().to_ascii_lowercase()
}

fn now() -> i64 {
    SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_secs() as i64)
}

fn hex(bytes: &[u8]) -> String {
    let mut text = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        let _ = write!(text, "{byte:02x}");
    }
    text
}

pub(crate) fn token() -> String {
    hex(&rand::thread_rng().r#gen::<[u8; 32]>())
}

fn is_token(text: &str) -> bool {
    text.len() == 64 && text.bytes().all(|byte| byte.is_ascii_hexdigit())
}

fn player_id() -> String {
    hex(&rand::thread_rng().r#gen::<[u8; 8]>())
}

fn encode(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for byte in text.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~') {
            out.push(char::from(byte));
        } else {
            let _ = write!(out, "%{byte:02X}");
        }
    }
    out
}
