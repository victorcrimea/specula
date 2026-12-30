//! The server admin (D55, CHALLENGE.md 1): switches and bans that act at
//! once, without a restart or a redeploy, and `/admin`, the page that
//! flips them. Switches and bans are kept in the accounts database, so a
//! restart keeps them and its nightly backup covers them.
//!
//! The page is unlocked by `--admin-key`: the key form of `/admin` posts
//! it, and the server answers with a cookie holding a random session
//! token (kept in memory, so a restart signs everyone out), which every
//! admin request then carries. The key itself never is in an address or a
//! cookie. The cookie is SameSite=Strict, so another site cannot make an
//! admin's browser post to these routes. `/stats` has its own `Gate`.
//!
//! A wrong admin or stats key locks its address out of both for
//! `LOCKOUT`: no key, not even the right one, is checked from there
//! meanwhile, so a key cannot be guessed.

use std::collections::HashMap;
use std::hash::DefaultHasher;
use std::hash::Hasher;
use std::net::IpAddr;
use std::net::Ipv6Addr;
use std::path::Path;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::OnceLock;
use std::sync::RwLock;
use std::time::Duration;
use std::time::Instant;
use std::time::SystemTime;

use rocket::Request;
use rocket::State;
use rocket::form::Form;
use rocket::http::Cookie;
use rocket::http::CookieJar;
use rocket::http::Header;
use rocket::http::SameSite;
use rocket::http::Status;
use rocket::request::FromRequest;
use rocket::request::Outcome;
use rocket::response::Redirect;
use rocket::response::content::RawHtml;
use rocket::response::status::BadRequest;
use rusqlite::Connection;
use serde_json::json;

use crate::accounts::Accounts;
use crate::accounts::Player;
use crate::registry::MatchId;
use crate::registry::Registry;
use crate::usage::Referrer;
use crate::usage::Usage;
use crate::web;

const COOKIE: &str = "specula_admin";
/// Sessions a gate keeps; the oldest is dropped past it.
const MAX_SESSIONS: usize = 64;
const COOKIE_DAYS: i64 = 30;
const LOCKOUT: Duration = Duration::from_secs(60 * 60);
const ANONYMOUS_OFF: &str = "anonymous_off";
const NEW_GAMES_OFF: &str = "new_games_off";
/// A busy database (a backup copying it) is waited for this long.
const BUSY_TIMEOUT: Duration = Duration::from_secs(5);

/// What a ban names: a player id (an account's or an anonymous `sv`
/// cookie), a Discord user (added with an account's player id, so a
/// deleted and recreated account stays banned), or an address or range.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Player,
    Discord,
    Ip,
}

/// A player ban's value is the player's session credential, so the log
/// gets a digest that still pairs a ban with its unban.
fn logged(kind: Kind, value: &str) -> String {
    if kind != Kind::Player {
        return value.to_string();
    }
    let mut hasher = DefaultHasher::new();
    hasher.write(value.as_bytes());
    format!("{:08x}", hasher.finish() as u32)
}

impl Kind {
    fn name(self) -> &'static str {
        match self {
            Kind::Player => "player",
            Kind::Discord => "discord",
            Kind::Ip => "ip",
        }
    }

    fn parse(text: &str) -> Option<Kind> {
        [Kind::Player, Kind::Discord, Kind::Ip]
            .into_iter()
            .find(|kind| kind.name() == text)
    }
}

struct Ban {
    kind: Kind,
    value: String,
    note: String,
    created: i64,
    /// Parsed `value` of an IP ban.
    net: Option<Net>,
}

/// An address and how many of its leading bits a match must share.
#[derive(Clone, Copy)]
pub(crate) struct Net {
    addr: IpAddr,
    prefix: u8,
}

impl Net {
    /// `1.2.3.4`, `1.2.3.0/24`, `2001:db8::1` or `2001:db8::/32`.
    pub(crate) fn parse(text: &str) -> Option<Net> {
        let (addr, prefix) = match text.trim().split_once('/') {
            Some((addr, prefix)) => (addr, Some(prefix.parse::<u8>().ok()?)),
            None => (text.trim(), None),
        };
        let parsed = addr.parse::<IpAddr>().ok()?;
        let bits = if parsed.is_ipv4() { 32 } else { 128 };
        let prefix = prefix.unwrap_or(bits);
        if prefix > bits {
            return None;
        }
        let addr = parsed.to_canonical();
        let prefix = if parsed.is_ipv6() && addr.is_ipv4() {
            prefix.checked_sub(96)?
        } else {
            prefix
        };
        Some(Net { addr, prefix })
    }

    pub(crate) fn contains(self, ip: IpAddr) -> bool {
        // A proxy may hand an IPv4 client on as IPv4-mapped IPv6.
        let shared = |a: u128, b: u128, bits: u32| {
            let prefix = u32::from(self.prefix);
            prefix == 0 || (a ^ b) >> (bits - prefix) == 0
        };
        match (self.addr, ip.to_canonical()) {
            (IpAddr::V4(net), IpAddr::V4(ip)) => {
                shared(u128::from(u32::from(net)), u128::from(u32::from(ip)), 32)
            }
            (IpAddr::V6(net), IpAddr::V6(ip)) => shared(u128::from(net), u128::from(ip), 128),
            _ => false,
        }
    }
}

/// A key-protected area: the key is posted once and traded for a random
/// session token in a cookie, so the key stays out of addresses, logs and
/// cookies.
pub struct Gate {
    /// None: the area is off.
    key: Option<String>,
    cookie: &'static str,
    path: &'static str,
    secure: bool,
    /// Token -> when it was issued. In memory: a restart signs out.
    sessions: Mutex<HashMap<String, Instant>>,
}

impl Gate {
    pub fn new(key: Option<String>, cookie: &'static str, path: &'static str) -> Gate {
        Gate {
            key,
            cookie,
            path,
            secure: crate::config::tuning()
                .accounts
                .public_url
                .starts_with("https://"),
            sessions: Mutex::new(HashMap::new()),
        }
    }

    pub fn on(&self) -> bool {
        self.key.is_some()
    }

    fn ttl() -> Duration {
        Duration::from_secs(COOKIE_DAYS as u64 * 24 * 3600)
    }

    /// Checks `given` (a wrong one locks the address out) and, if right,
    /// sets the session cookie.
    pub fn login(
        &self,
        admin: &Admin,
        ip: Option<IpAddr>,
        given: &str,
        cookies: &CookieJar<'_>,
    ) -> bool {
        if !admin.key_matches(ip, given, self.key.as_deref(), self.cookie) {
            return false;
        }
        let token = crate::accounts::token();
        {
            let mut sessions = self.sessions.lock().unwrap();
            sessions.retain(|_, issued| issued.elapsed() < Self::ttl());
            if sessions.len() >= MAX_SESSIONS
                && let Some(oldest) = sessions
                    .iter()
                    .min_by_key(|(_, issued)| **issued)
                    .map(|(token, _)| token.clone())
            {
                sessions.remove(&oldest);
            }
            sessions.insert(token.clone(), Instant::now());
        }
        cookies.add(
            Cookie::build((self.cookie, token))
                .path(self.path)
                .max_age(rocket::time::Duration::days(COOKIE_DAYS))
                .same_site(SameSite::Strict)
                .http_only(true)
                .secure(self.secure)
                .build(),
        );
        true
    }

    /// Whether the cookie holds a live session token. An unknown one (a
    /// restart forgot it) is not a guess: it is dropped, and costs nothing.
    pub fn authorized(&self, cookies: &CookieJar<'_>) -> bool {
        let Some(cookie) = cookies.get(self.cookie) else {
            return false;
        };
        let live = self
            .sessions
            .lock()
            .unwrap()
            .get(cookie.value())
            .is_some_and(|issued| issued.elapsed() < Self::ttl());
        if !live {
            cookies.remove(Cookie::build(self.cookie).path(self.path).build());
        }
        live
    }
}

/// Equal strings, without stopping at the first difference.
fn same(a: &str, b: &str) -> bool {
    a.len() == b.len()
        && a.bytes()
            .zip(b.bytes())
            .fold(0u8, |diff, (x, y)| diff | (x ^ y))
            == 0
}

pub struct Admin {
    /// Off when it holds no key: nothing can be banned or switched.
    admin: Gate,
    db: Option<Mutex<Connection>>,
    bans: RwLock<Vec<Ban>>,
    /// Addresses (`lockout_prefix`) that gave a wrong key, and since when.
    /// In memory: a restart forgives them, which an hour would anyway.
    lockouts: Mutex<HashMap<IpAddr, Instant>>,
}

impl Admin {
    pub fn off() -> Admin {
        Admin {
            admin: Gate::new(None, COOKIE, "/"),
            db: None,
            bans: RwLock::new(Vec::new()),
            lockouts: Mutex::new(HashMap::new()),
        }
    }

    /// Opens the bans and switches in `db`, the accounts' SQLite file,
    /// creating their tables, and applies the switches to `registry`.
    pub fn open(key: String, db: &Path, registry: &Arc<Registry>) -> Result<Admin, String> {
        if let Some(dir) = db.parent().filter(|dir| !dir.as_os_str().is_empty()) {
            std::fs::create_dir_all(dir).map_err(|error| error.to_string())?;
        }
        let connection = Connection::open(db).map_err(|error| error.to_string())?;
        connection
            .busy_timeout(BUSY_TIMEOUT)
            .map_err(|error| error.to_string())?;
        connection
            .execute_batch(
                "CREATE TABLE IF NOT EXISTS admin_switches (
                     name TEXT PRIMARY KEY,
                     value INTEGER NOT NULL
                 );
                 CREATE TABLE IF NOT EXISTS admin_bans (
                     kind TEXT NOT NULL,
                     value TEXT NOT NULL,
                     note TEXT NOT NULL,
                     created INTEGER NOT NULL,
                     PRIMARY KEY (kind, value)
                 );",
            )
            .map_err(|error| error.to_string())?;
        let switches = read_switches(&connection).map_err(|error| error.to_string())?;
        let bans = read_bans(&connection).map_err(|error| error.to_string())?;
        let on = |name: &str| switches.get(name).copied().unwrap_or(false);
        registry.set_anonymous_off(on(ANONYMOUS_OFF));
        registry.set_new_games_off(on(NEW_GAMES_OFF));
        crate::metrics::admin_switch("anonymous_play", on(ANONYMOUS_OFF));
        crate::metrics::admin_switch("new_games", on(NEW_GAMES_OFF));
        let admin = Admin {
            admin: Gate::new(Some(key), COOKIE, "/"),
            db: Some(Mutex::new(connection)),
            bans: RwLock::new(bans),
            lockouts: Mutex::new(HashMap::new()),
        };
        admin.count_bans();
        Ok(admin)
    }

    /// One line for the startup log.
    pub fn summary(&self, registry: &Registry) -> String {
        if !self.admin.on() {
            return "admin page off (no --admin-key)".to_string();
        }
        let mut switches = Vec::new();
        if registry.anonymous_off() {
            switches.push(", anonymous play off");
        }
        if registry.new_games_off() {
            switches.push(", new games paused");
        }
        format!(
            "admin page on at /admin, {} ban(s){}",
            self.bans.read().unwrap().len(),
            switches.concat()
        )
    }

    /// Whether a server-wide ban names `player` by id or address. The
    /// admin is never banned, so no ban, even of their own address, can
    /// lock them out.
    pub fn banned(&self, player: &Player) -> bool {
        !player.admin && self.names(player.id.as_deref().unwrap_or_default(), player.ip)
    }

    /// As `banned`, for a match member, whom the server knows by cookie
    /// and last address.
    pub fn names(&self, id: &str, ip: Option<IpAddr>) -> bool {
        let bans = self.bans.read().unwrap();
        bans.iter().any(|ban| match ban.kind {
            Kind::Player => !id.is_empty() && ban.value == id,
            Kind::Discord => false,
            Kind::Ip => ip.zip(ban.net).is_some_and(|(ip, net)| net.contains(ip)),
        })
    }

    pub fn discord_banned(&self, subject: &str) -> bool {
        let bans = self.bans.read().unwrap();
        bans.iter()
            .any(|ban| ban.kind == Kind::Discord && ban.value == subject)
    }

    /// Whether the admin cookie holds a live session token.
    pub fn authorized(&self, cookies: &CookieJar<'_>) -> bool {
        self.admin.authorized(cookies)
    }

    pub fn on(&self) -> bool {
        self.admin.on()
    }

    /// Posts the admin key; true if the session cookie was set.
    pub fn login(&self, ip: Option<IpAddr>, given: &str, cookies: &CookieJar<'_>) -> bool {
        self.admin.login(self, ip, given, cookies)
    }

    /// Whether `given` is `expected`, from an address not locked out; a
    /// mismatch locks the address out. `expected` None (that key is off)
    /// matches nothing.
    pub fn key_matches(
        &self,
        ip: Option<IpAddr>,
        given: &str,
        expected: Option<&str>,
        what: &str,
    ) -> bool {
        let prefix = ip.map(lockout_prefix);
        let mut lockouts = self.lockouts.lock().unwrap();
        lockouts.retain(|_, since| since.elapsed() < LOCKOUT);
        if prefix.is_some_and(|prefix| lockouts.contains_key(&prefix)) {
            return false;
        }
        if expected.is_some_and(|expected| same(expected, given)) {
            return true;
        }
        // With no address there is nothing to lock out; behind the tunnel
        // the header always names one.
        if let Some(prefix) = prefix {
            lockouts.insert(prefix, Instant::now());
            println!(
                "admin: wrong {what} from {prefix}, locked out for {} min",
                LOCKOUT.as_secs() / 60
            );
        }
        false
    }

    fn switch(&self, registry: &Arc<Registry>, name: &str, on: bool) -> Result<(), &'static str> {
        let label = match name {
            ANONYMOUS_OFF => "anonymous_play",
            NEW_GAMES_OFF => "new_games",
            _ => return Err("no such switch"),
        };
        let db = self.db.as_ref().ok_or("admin off")?;
        db.lock()
            .unwrap()
            .execute(
                "INSERT INTO admin_switches (name, value) VALUES (?1, ?2)
                 ON CONFLICT (name) DO UPDATE SET value = excluded.value",
                (name, on),
            )
            .map_err(|error| {
                eprintln!("cannot store an admin switch: {error}");
                "cannot store the switch"
            })?;
        if name == ANONYMOUS_OFF {
            registry.set_anonymous_off(on);
        } else {
            registry.set_new_games_off(on);
        }
        crate::metrics::admin_switch(label, on);
        crate::metrics::admin_action("switch");
        println!("admin: {name} {}", if on { "on" } else { "off" });
        Ok(())
    }

    fn add_ban(&self, kind: Kind, value: &str, note: &str) -> Result<(), &'static str> {
        let value = value.trim();
        let net = match kind {
            Kind::Ip => Some(Net::parse(value).ok_or("not an IP address or range")?),
            Kind::Player | Kind::Discord if value.is_empty() => return Err("nothing to ban"),
            Kind::Player | Kind::Discord => None,
        };
        let created = unix_now();
        let db = self.db.as_ref().ok_or("admin off")?;
        db.lock()
            .unwrap()
            .execute(
                "INSERT INTO admin_bans (kind, value, note, created) VALUES (?1, ?2, ?3, ?4)
                 ON CONFLICT (kind, value) DO UPDATE SET note = excluded.note",
                (kind.name(), value, note, created),
            )
            .map_err(|error| {
                eprintln!("cannot store a ban: {error}");
                "cannot store the ban"
            })?;
        let mut bans = self.bans.write().unwrap();
        match bans
            .iter_mut()
            .find(|ban| ban.kind == kind && ban.value == value)
        {
            Some(ban) => ban.note = note.to_string(),
            None => bans.push(Ban {
                kind,
                value: value.to_string(),
                note: note.to_string(),
                created,
                net,
            }),
        }
        drop(bans);
        self.count_bans();
        println!("admin: banned {} {}", kind.name(), logged(kind, value));
        Ok(())
    }

    fn remove_ban(&self, kind: Kind, value: &str) -> Result<(), &'static str> {
        let db = self.db.as_ref().ok_or("admin off")?;
        db.lock()
            .unwrap()
            .execute(
                "DELETE FROM admin_bans WHERE kind = ?1 AND value = ?2",
                (kind.name(), value),
            )
            .map_err(|error| {
                eprintln!("cannot remove a ban: {error}");
                "cannot remove the ban"
            })?;
        self.bans
            .write()
            .unwrap()
            .retain(|ban| !(ban.kind == kind && ban.value == value));
        self.count_bans();
        println!("admin: unbanned {} {}", kind.name(), logged(kind, value));
        Ok(())
    }

    fn count_bans(&self) {
        let bans = self.bans.read().unwrap();
        for kind in [Kind::Player, Kind::Discord, Kind::Ip] {
            crate::metrics::bans(
                kind.name(),
                bans.iter().filter(|ban| ban.kind == kind).count(),
            );
        }
    }

    fn state_json(&self, registry: &Registry) -> String {
        let bans: Vec<_> = self
            .bans
            .read()
            .unwrap()
            .iter()
            .map(|ban| {
                json!({
                    "kind": ban.kind.name(),
                    "value": ban.value,
                    "note": ban.note,
                    "created": ban.created,
                })
            })
            .collect();
        json!({
            "anonymous_off": registry.anonymous_off(),
            "new_games_off": registry.new_games_off(),
            "stopping": registry.stopping(),
            "bans": bans,
            "matches": registry.admin_json(|id, ip| self.names(id, ip)),
        })
        .to_string()
    }
}

fn read_switches(db: &Connection) -> rusqlite::Result<HashMap<String, bool>> {
    let mut query = db.prepare("SELECT name, value FROM admin_switches")?;
    query
        .query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, bool>(1)?))
        })?
        .collect()
}

fn read_bans(db: &Connection) -> rusqlite::Result<Vec<Ban>> {
    let mut query = db.prepare("SELECT kind, value, note, created FROM admin_bans")?;
    let rows = query.query_map([], |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, String>(2)?,
            row.get::<_, i64>(3)?,
        ))
    })?;
    let mut bans = Vec::new();
    for row in rows {
        let (kind, value, note, created) = row?;
        let Some(kind) = Kind::parse(&kind) else {
            eprintln!("admin: unknown ban kind {kind}, skipped");
            continue;
        };
        let net = match kind {
            Kind::Ip => match Net::parse(&value) {
                Some(net) => Some(net),
                None => {
                    eprintln!("admin: bad banned address {value}, skipped");
                    continue;
                }
            },
            Kind::Player | Kind::Discord => None,
        };
        bans.push(Ban {
            kind,
            value,
            note,
            created,
            net,
        });
    }
    Ok(bans)
}

fn unix_now() -> i64 {
    SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map_or(0, |since| {
            i64::try_from(since.as_secs()).unwrap_or(i64::MAX)
        })
}

fn trusted_proxy(ip: IpAddr) -> bool {
    static TRUSTED: OnceLock<Vec<Net>> = OnceLock::new();
    TRUSTED
        .get_or_init(|| {
            crate::config::tuning()
                .hosting
                .trusted_proxies
                .iter()
                .filter_map(|entry| Net::parse(entry))
                .collect()
        })
        .iter()
        .any(|net| net.contains(ip))
}

/// The visitor's address as `[hosting] ip_header` names it, when the
/// connection comes from a trusted proxy, else the connection's own:
/// behind the tunnel every connection is the tunnel's own, but a header
/// from anyone else is the client's own writing.
pub fn client_ip(request: &Request<'_>) -> Option<IpAddr> {
    let peer = request.remote().map(|remote| remote.ip().to_canonical());
    let header = &crate::config::tuning().hosting.ip_header;
    let Some(peer_ip) = peer.filter(|ip| trusted_proxy(*ip)) else {
        return peer;
    };
    if header.is_empty() {
        return peer;
    }
    let Some(value) = request.headers().get_one(header) else {
        return peer;
    };
    // Proxies append on the right, so only the right-most hop that is not
    // one of ours was not written by the client.
    for entry in value.rsplit(',') {
        let Ok(ip) = entry.trim().parse::<IpAddr>() else {
            return Some(peer_ip);
        };
        let ip = ip.to_canonical();
        if !trusted_proxy(ip) {
            return Some(ip);
        }
    }
    Some(peer_ip)
}

/// What a wrong key locks out: an IPv6 site is often given a whole /48,
/// so a /64 of it would let an attacker move on to the next.
fn lockout_prefix(ip: IpAddr) -> IpAddr {
    match ip {
        IpAddr::V4(_) => ip,
        IpAddr::V6(v6) => IpAddr::V6(Ipv6Addr::from(
            u128::from(v6) & 0xffff_ffff_ffff_0000_0000_0000_0000_0000,
        )),
    }
}

/// The visitor's address, as `client_ip` finds it.
pub struct ClientIp(pub Option<IpAddr>);

#[rocket::async_trait]
impl<'r> FromRequest<'r> for ClientIp {
    type Error = ();

    async fn from_request(request: &'r Request<'_>) -> Outcome<Self, ()> {
        Outcome::Success(ClientIp(client_ip(request)))
    }
}

/// What limits count an address by: an IPv6 subscriber usually holds a
/// whole /64, so a single address of it would be no limit at all.
pub fn subscriber(ip: IpAddr) -> IpAddr {
    match ip {
        IpAddr::V4(_) => ip,
        IpAddr::V6(v6) => IpAddr::V6(Ipv6Addr::from(
            u128::from(v6) & 0xffff_ffff_ffff_ffff_0000_0000_0000_0000,
        )),
    }
}

/// An admin's request: the admin cookie holds the key. Anyone else gets
/// 404, as if the routes did not exist.
pub struct AdminKey;

#[rocket::async_trait]
impl<'r> FromRequest<'r> for AdminKey {
    type Error = ();

    async fn from_request(request: &'r Request<'_>) -> Outcome<Self, ()> {
        let authorized = request
            .rocket()
            .state::<Arc<Admin>>()
            .is_some_and(|admin| admin.authorized(request.cookies()));
        if authorized {
            Outcome::Success(AdminKey)
        } else {
            Outcome::Forward(Status::NotFound)
        }
    }
}

#[derive(rocket::Responder)]
#[response(content_type = "json")]
pub struct StateJson(String, Header<'static>);

#[derive(rocket::FromForm)]
pub struct KeyForm<'r> {
    pub key: &'r str,
}

/// The key form, shared by `/admin` and `/stats`: it posts to the page it
/// is on. Not cached, nor indexed.
pub async fn key_page(
    pkg: &web::Pkg,
    assets: &web::AssetsSize,
    atlases: &web::AtlasVersions,
    usage: &Usage,
    cookies: &CookieJar<'_>,
    referrer: Referrer,
) -> Option<AdminPage> {
    let html = web::render("key.html", pkg, assets, atlases, usage, cookies, referrer).await?;
    Some(AdminPage(html, Header::new("Cache-Control", "no-store")))
}

/// Without a session, `/admin` asks for the key; with the admin off it is
/// a 404.
#[rocket::get("/admin", rank = 3)]
pub async fn form(
    admin: &State<Arc<Admin>>,
    pkg: &State<web::Pkg>,
    assets: &State<web::AssetsSize>,
    atlases: &State<web::AtlasVersions>,
    usage: &State<Arc<Usage>>,
    cookies: &CookieJar<'_>,
    referrer: Referrer,
) -> Option<AdminPage> {
    if !admin.on() {
        return None;
    }
    key_page(pkg, assets, atlases, usage, cookies, referrer).await
}

/// A right key sets the session cookie; either way the page is asked for
/// again.
#[rocket::post("/admin", data = "<form>")]
pub fn login(
    form: Form<KeyForm<'_>>,
    admin: &State<Arc<Admin>>,
    cookies: &CookieJar<'_>,
    ip: ClientIp,
) -> Option<Redirect> {
    if !admin.on() {
        return None;
    }
    admin.login(ip.0, form.key, cookies);
    Some(Redirect::to("/admin"))
}

#[allow(clippy::too_many_arguments)]
#[rocket::get("/admin", rank = 2)]
pub async fn page(
    _admin: AdminKey,
    pkg: &State<web::Pkg>,
    assets: &State<web::AssetsSize>,
    atlases: &State<web::AtlasVersions>,
    usage: &State<Arc<Usage>>,
    cookies: &CookieJar<'_>,
    referrer: Referrer,
) -> Option<AdminPage> {
    let html = web::render("admin.html", pkg, assets, atlases, usage, cookies, referrer).await?;
    Some(AdminPage(html, Header::new("Cache-Control", "no-store")))
}

#[derive(rocket::Responder)]
pub struct AdminPage(RawHtml<String>, Header<'static>);

#[rocket::get("/admin/state.json")]
pub fn state(
    _admin: AdminKey,
    admin: &State<Arc<Admin>>,
    registry: &State<Arc<Registry>>,
) -> StateJson {
    StateJson(
        admin.state_json(registry),
        Header::new("Cache-Control", "no-store"),
    )
}

#[rocket::post("/admin/switch/<name>?<on>")]
pub fn switch(
    _admin: AdminKey,
    name: &str,
    on: bool,
    admin: &State<Arc<Admin>>,
    registry: &State<Arc<Registry>>,
) -> Result<(), BadRequest<&'static str>> {
    admin.switch(registry, name, on).map_err(BadRequest)
}

#[derive(rocket::FromForm)]
pub struct BanForm<'r> {
    kind: &'r str,
    value: &'r str,
    note: Option<&'r str>,
}

/// Bans and removes the banned from every setup and running match; a
/// player id that is an account's also bans its Discord user.
#[rocket::post("/admin/ban", data = "<form>")]
pub fn ban(
    _admin: AdminKey,
    form: Form<BanForm<'_>>,
    admin: &State<Arc<Admin>>,
    accounts: &State<Arc<Accounts>>,
    registry: &State<Arc<Registry>>,
) -> Result<String, BadRequest<&'static str>> {
    let kind = Kind::parse(form.kind).ok_or(BadRequest("no such kind"))?;
    let note = form.note.unwrap_or_default().trim();
    admin.add_ban(kind, form.value, note).map_err(BadRequest)?;
    if kind == Kind::Player {
        for subject in accounts.discord_subjects(form.value.trim()) {
            admin
                .add_ban(Kind::Discord, &subject, note)
                .map_err(BadRequest)?;
        }
    }
    crate::metrics::admin_action("ban");
    let swept = registry.admin_sweep(|id, ip| admin.names(id, ip));
    Ok(swept.to_string())
}

#[rocket::post("/admin/unban", data = "<form>")]
pub fn unban(
    _admin: AdminKey,
    form: Form<BanForm<'_>>,
    admin: &State<Arc<Admin>>,
) -> Result<(), BadRequest<&'static str>> {
    let kind = Kind::parse(form.kind).ok_or(BadRequest("no such kind"))?;
    admin
        .remove_ban(kind, form.value.trim())
        .map_err(BadRequest)?;
    crate::metrics::admin_action("unban");
    Ok(())
}

#[rocket::post("/admin/g/<id>/end")]
pub fn end(
    _admin: AdminKey,
    id: MatchId,
    registry: &State<Arc<Registry>>,
) -> Result<(), BadRequest<&'static str>> {
    registry.admin_end(id).map_err(BadRequest)?;
    crate::metrics::admin_action("end");
    println!("admin: ended match {id}");
    Ok(())
}

#[rocket::post("/admin/g/<id>/kick/<member>?<ban>")]
pub fn kick(
    _admin: AdminKey,
    id: MatchId,
    member: usize,
    ban: Option<bool>,
    registry: &State<Arc<Registry>>,
) -> Result<(), BadRequest<&'static str>> {
    let ban = ban.unwrap_or(false);
    registry.admin_kick(id, member, ban).map_err(BadRequest)?;
    crate::metrics::admin_action(if ban { "ban" } else { "kick" });
    Ok(())
}
