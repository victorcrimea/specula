//! The browser client's files where the plain file server is not enough:
//! baked assets and the selection atlas with the brotli copy their tools
//! write next to each, the wasm and its glue compressed here once per build, and the pages with
//! the current glue and wasm versions in their URLs, and the match terrain
//! with its brotli copy.
//!
//! A page names `./pkg/specula_web.js?v=GLUE` and
//! `./pkg/specula_web_bg.wasm?v=WASM`; the placeholders become a hash of
//! the file, so a cache in front of the server cannot pair a new wasm with
//! an old glue, and a `pkg/` file asked for by its current hash never
//! changes. A server that does not fill them in still serves working pages.
//!
//! The game page (`/g/<id>`, `index.html`) names `ASSETS_SIZE`, which becomes how much
//! the current bake can store in a viewer's browser, worked out once per bake, and
//! `WASM_SIZE`, the wasm's uncompressed size, for its download's bar. The game page
//! names `icons.bin?v=ICONS` (the map page names it too) and `selection.bin?v=SELECTION`,
//! which become a hash of each atlas, so a cache in front of the server cannot keep an
//! atlas a rebuilt client does not read. The game, lobby and setup pages name
//! `gui/session.css?v=SESSION` the same way; the textures and fonts it
//! names are named by their content. The pages name `feedback.js?v=FEEDBACK`
//! likewise.

use std::collections::HashMap;
use std::collections::HashSet;
use std::fs::Metadata;
use std::hash::DefaultHasher;
use std::hash::Hash;
use std::hash::Hasher;
use std::io::Cursor;
use std::io::Write;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::OnceLock;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;
use std::time::SystemTime;

use rocket::Request;
use rocket::Response;
use rocket::State;
use rocket::fs::NamedFile;
use rocket::http::ContentType;
use rocket::http::CookieJar;
use rocket::request::FromParam;
use rocket::request::FromRequest;
use rocket::request::Outcome;
use rocket::response;
use rocket::response::Redirect;
use rocket::response::Responder;
use rocket::response::content::RawHtml;
use specula_assets::files::file_list_name;
use specula_assets::files::hash_of_name;

use crate::admin::AdminKey;
use crate::registry::MatchId;
use crate::registry::Registry;
use crate::usage::Referrer;
use crate::usage::Usage;

const IMMUTABLE: &str = "public, max-age=31536000, immutable";
const REVALIDATE: &str = "no-cache";
const NO_STORE: &str = "no-store";
const GLUE: &str = "specula_web.js";
const WASM: &str = "specula_web_bg.wasm";
const GLUE_PLACEHOLDER: &str = "specula_web.js?v=GLUE";
const WASM_PLACEHOLDER: &str = "specula_web_bg.wasm?v=WASM";
const ASSETS_SIZE_PLACEHOLDER: &str = "ASSETS_SIZE";
const WASM_SIZE_PLACEHOLDER: &str = "WASM_SIZE";
/// specula-assets' `Kind::Portrait` file names, WebP images.
const PORTRAIT_PREFIX: &str = "portrait-";
const ICONS: &str = "icons.bin";
const SELECTION: &str = "selection.bin";
/// specula-tools' session-gui output, and the stylesheet naming the rest.
const GUI: &str = "gui";
const LANG: &str = "lang";
const LANGS: &str = "langs.txt";
const SESSION_CSS: &str = "gui/session.css";
const FEEDBACK: &str = "feedback.js";
/// Each versioned atlas under its page placeholder.
const ATLAS_PLACEHOLDERS: [(&str, &str); 4] = [
    ("icons.bin?v=ICONS", ICONS),
    ("selection.bin?v=SELECTION", SELECTION),
    ("gui/session.css?v=SESSION", SESSION_CSS),
    ("feedback.js?v=FEEDBACK", FEEDBACK),
];
/// Highest quality: a build or a terrain is compressed once and served
/// many times.
const BROTLI_QUALITY: u32 = 11;

/// Whether the request takes `Content-Encoding: br`.
pub struct AcceptsBrotli(bool);

impl AcceptsBrotli {
    pub fn accepts(&self) -> bool {
        self.0
    }
}

#[rocket::async_trait]
impl<'r> FromRequest<'r> for AcceptsBrotli {
    type Error = std::convert::Infallible;

    async fn from_request(request: &'r Request<'_>) -> Outcome<Self, Self::Error> {
        let accepts = request.headers().get("Accept-Encoding").any(|value| {
            value.split(',').any(|coding| {
                let mut parts = coding.split(';');
                let name = parts.next().unwrap_or_default();
                if !name.trim().eq_ignore_ascii_case("br") {
                    return false;
                }
                // A zero quality is an explicit refusal.
                parts.all(|parameter| {
                    let Some((key, value)) = parameter.split_once('=') else {
                        return true;
                    };
                    !key.trim().eq_ignore_ascii_case("q")
                        || value
                            .trim()
                            .parse::<f32>()
                            .is_ok_and(|quality| quality > 0.0)
                })
            })
        });
        Outcome::Success(AcceptsBrotli(accepts))
    }
}

/// A page whose glue and wasm URLs are filled in; any other name forwards
/// to the file server. The listed names are also the ones the raw file server
/// must never serve, since they are rendered elsewhere.
pub struct Page(pub &'static str);

impl<'r> FromParam<'r> for Page {
    type Error = &'r str;

    fn from_param(param: &'r str) -> Result<Self, Self::Error> {
        [
            "index.html",
            "unit.html",
            "map.html",
            "lobby.html",
            "setup.html",
            "signup.html",
            "terms.html",
            // Served at each challenge's /<slug>, by `challenge::page`.
            "challenge.html",
            // Served only to the admin, by `admin::page`.
            "admin.html",
        ]
        .into_iter()
        .find(|page| *page == param)
        .map(Page)
        .ok_or(param)
    }
}

/// A body with the headers that say how to decode and keep it.
pub struct Encoded<B> {
    body: B,
    content_type: ContentType,
    brotli: bool,
    cache: &'static str,
}

impl<B> Encoded<B> {
    pub fn new(body: B, content_type: ContentType, brotli: bool, cache: &'static str) -> Self {
        Encoded {
            body,
            content_type,
            brotli,
            cache,
        }
    }
}

impl<'r, B: Responder<'r, 'static>> Responder<'r, 'static> for Encoded<B> {
    fn respond_to(self, request: &'r Request<'_>) -> response::Result<'static> {
        let mut response = self.body.respond_to(request)?;
        response.set_header(self.content_type);
        if self.brotli {
            response.set_raw_header("Content-Encoding", "br");
        }
        // Caches in between must not hand a brotli body to a client that
        // did not ask for one.
        response.set_raw_header("Vary", "Accept-Encoding");
        response.set_raw_header("Cache-Control", self.cache);
        Ok(response)
    }
}

/// Shared bytes as a response body, so a request does not copy the wasm.
#[derive(Clone)]
pub struct Shared(Arc<[u8]>);

impl AsRef<[u8]> for Shared {
    fn as_ref(&self) -> &[u8] {
        &self.0
    }
}

impl<'r> Responder<'r, 'static> for Shared {
    fn respond_to(self, _: &'r Request<'_>) -> response::Result<'static> {
        Response::build()
            .sized_body(self.0.len(), Cursor::new(self))
            .ok()
    }
}

/// One `pkg/` file as last read, with its hash and, once compressed, its
/// brotli copy.
struct Build {
    stamp: (SystemTime, u64),
    raw: Shared,
    hash: String,
    brotli: OnceLock<Shared>,
    compressing: AtomicBool,
}

/// `pkg/` files by name, reread when they change on disk.
#[derive(Default)]
pub struct Pkg {
    builds: Mutex<HashMap<String, Arc<Build>>>,
}

impl Pkg {
    async fn get(&self, name: &str) -> Option<Arc<Build>> {
        let path = crate::config::web_root().join("pkg").join(name);
        let metadata = rocket::tokio::fs::metadata(&path).await.ok()?;
        let stamp = stamp(&metadata)?;
        if let Some(build) = self.builds.lock().unwrap().get(name)
            && build.stamp == stamp
        {
            return Some(Arc::clone(build));
        }
        let raw = rocket::tokio::fs::read(&path).await.ok()?;
        let mut hasher = DefaultHasher::new();
        raw.hash(&mut hasher);
        let build = Arc::new(Build {
            stamp: (stamp.0, raw.len() as u64),
            raw: Shared(Arc::from(raw)),
            hash: hex(hasher),
            brotli: OnceLock::new(),
            compressing: AtomicBool::new(false),
        });
        let mut builds = self.builds.lock().unwrap();
        // Another request may have loaded the same file while this one read
        // it; keep its build so the compression it started stays.
        if let Some(existing) = builds.get(name)
            && existing.stamp == build.stamp
        {
            return Some(Arc::clone(existing));
        }
        builds.insert(name.to_string(), Arc::clone(&build));
        Some(build)
    }

    /// Empty when the file is missing, and `?v=` never matches a hash, so
    /// nothing is cached under it.
    async fn version(&self, name: &str) -> String {
        self.get(name)
            .await
            .map_or_else(String::new, |build| build.hash.clone())
    }

    /// The file's uncompressed size, 0 when it is missing.
    async fn size(&self, name: &str) -> u64 {
        self.get(name).await.map_or(0, |build| build.stamp.1)
    }
}

/// The brotli copy if it is ready; otherwise starts it, and the raw file
/// goes out meanwhile rather than holding the request for seconds.
fn compressed(build: &Arc<Build>) -> Option<Shared> {
    if let Some(brotli) = build.brotli.get() {
        return Some(brotli.clone());
    }
    if !build.compressing.swap(true, Ordering::Relaxed) {
        let build = Arc::clone(build);
        let task = rocket::tokio::task::spawn_blocking({
            let build = Arc::clone(&build);
            move || {
                let _ = build.brotli.set(Shared(Arc::from(compress(&build.raw.0))));
            }
        });
        rocket::tokio::task::spawn(async move {
            // A failed compression left no brotli; let a later request retry.
            if task.await.is_err() {
                build.compressing.store(false, Ordering::Relaxed);
            }
        });
    }
    None
}

pub fn compress(bytes: &[u8]) -> Vec<u8> {
    let mut writer = brotli::CompressorWriter::new(
        Vec::new(),
        crate::view::BROTLI_BUFFER_BYTES,
        BROTLI_QUALITY,
        crate::view::BROTLI_WINDOW_BITS,
    );
    // Writing to a Vec cannot fail.
    writer.write_all(bytes).unwrap();
    writer.into_inner()
}

/// The bytes the current bake's files take uncompressed, which is what
/// the client keeps in the Cache API, for the `assets.txt` it was summed
/// against.
#[derive(Default)]
pub struct AssetsSize {
    last: Mutex<Option<(String, u64)>>,
}

impl AssetsSize {
    /// Rereads only the pointer on each request, so a rebake under a
    /// running server is summed again.
    async fn get(&self) -> Option<u64> {
        let pointer = crate::config::web_root().join("assets.txt");
        let pointer = rocket::tokio::fs::read_to_string(pointer).await.ok()?;
        let pointer = pointer.trim().to_string();
        if let Some((summed, size)) = &*self.last.lock().unwrap()
            && *summed == pointer
        {
            return Some(*size);
        }
        let index = pointer.clone();
        let size = rocket::tokio::task::spawn_blocking(move || bake_size(&index))
            .await
            .ok()??;
        *self.last.lock().unwrap() = Some((pointer, size));
        Some(size)
    }
}

/// The hash an atlas's `?v=` names, of the file and its brotli copy as
/// both are served, by file name, reread when either changes on disk.
#[derive(Default)]
pub struct AtlasVersions {
    last: Mutex<HashMap<&'static str, (Vec<Stamp>, String)>>,
}

/// A file's modification time and length, `None` when it is missing.
type Stamp = Option<(SystemTime, u64)>;

/// What a cached read of a file is checked against.
fn stamp(metadata: &Metadata) -> Option<(SystemTime, u64)> {
    Some((metadata.modified().ok()?, metadata.len()))
}

/// The hash as the sixteen hex digits the `?v=` names carry.
fn hex(hasher: DefaultHasher) -> String {
    format!("{:016x}", hasher.finish())
}

impl AtlasVersions {
    /// Empty when the atlas is missing, as `Pkg::version`.
    async fn get(&self, name: &'static str) -> String {
        let path = crate::config::web_root().join(name);
        let files = [brotli_path(&path), path];
        let mut stamps = Vec::new();
        for file in &files {
            let metadata = rocket::tokio::fs::metadata(file).await.ok();
            stamps.push(metadata.as_ref().and_then(stamp));
        }
        if stamps[1].is_none() {
            return String::new();
        }
        if let Some((last, hash)) = self.last.lock().unwrap().get(name)
            && *last == stamps
        {
            return hash.clone();
        }
        let mut hasher = DefaultHasher::new();
        for file in &files {
            rocket::tokio::fs::read(file).await.ok().hash(&mut hasher);
        }
        let hash = hex(hasher);
        self.last
            .lock()
            .unwrap()
            .insert(name, (stamps, hash.clone()));
        hash
    }
}

/// `index` is `assets/index-<hash>.bin`; its `files-<hash>.bin` lists the
/// hash of every file of the bake, so files of older bakes left in the
/// directory are not counted.
fn bake_size(index: &str) -> Option<u64> {
    let hash = hash_of_name(index.rsplit('/').next()?)?;
    let dir = crate::config::web_root().join("assets");
    let list = std::fs::read(dir.join(file_list_name(hash))).ok()?;
    let keep: HashSet<u64> = list
        .chunks_exact(8)
        .map(|chunk| u64::from_le_bytes(chunk.try_into().unwrap()))
        .collect();
    let mut size = 0;
    for entry in std::fs::read_dir(dir).ok()? {
        let Ok(entry) = entry else {
            continue;
        };
        if hash_of_name(&entry.file_name().to_string_lossy())
            .is_some_and(|hash| keep.contains(&hash))
            && let Ok(metadata) = entry.metadata()
        {
            size += metadata.len();
        }
    }
    Some(size)
}

/// Rounded up, so the page never promises less than is stored.
fn format_size(bytes: u64) -> String {
    if bytes >= 1_000_000_000 {
        format!("{:.1} GB", (bytes as f64 / 1e8).ceil() / 10.0)
    } else {
        format!("{} MB", bytes.div_ceil(1_000_000))
    }
}

/// A page, or a redirect to another.
#[derive(rocket::Responder)]
pub enum IndexPage {
    Page(RawHtml<String>),
    Redirect(Box<Redirect>),
}

/// `/`: the lobby.
#[rocket::get("/")]
pub async fn index(
    pkg: &State<Pkg>,
    assets: &State<AssetsSize>,
    atlases: &State<AtlasVersions>,
    usage: &State<Arc<Usage>>,
    cookies: &CookieJar<'_>,
    referrer: Referrer,
) -> Option<IndexPage> {
    render("lobby.html", pkg, assets, atlases, usage, cookies, referrer)
        .await
        .map(IndexPage::Page)
}

/// The pages with placeholders are rendered by their own routes; the file
/// server must not serve them raw.
#[rocket::get("/<page>")]
pub async fn page(
    page: Page,
    pkg: &State<Pkg>,
    assets: &State<AssetsSize>,
    atlases: &State<AtlasVersions>,
    usage: &State<Arc<Usage>>,
    cookies: &CookieJar<'_>,
    referrer: Referrer,
) -> Option<RawHtml<String>> {
    if page.0 != "unit.html" && page.0 != "terms.html" {
        return None;
    }
    render(page.0, pkg, assets, atlases, usage, cookies, referrer).await
}

fn escape_html(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

/// Substitutes every placeholder in one pass, so a page with many of them is
/// copied once instead of once per placeholder.
fn fill_placeholders(template: &str, replacements: &[(&str, String)]) -> String {
    let mut out = String::with_capacity(template.len());
    let mut rest = template;
    while let Some((at, placeholder, value)) = replacements
        .iter()
        .filter_map(|(placeholder, value)| {
            rest.find(placeholder)
                .map(|at| (at, *placeholder, value.as_str()))
        })
        .min_by_key(|(at, _, _)| *at)
    {
        out.push_str(&rest[..at]);
        out.push_str(value);
        rest = &rest[at + placeholder.len()..];
    }
    out.push_str(rest);
    out
}

pub async fn render(
    name: &'static str,
    pkg: &Pkg,
    assets: &AssetsSize,
    atlases: &AtlasVersions,
    usage: &Usage,
    cookies: &CookieJar<'_>,
    referrer: Referrer,
) -> Option<RawHtml<String>> {
    let path = crate::config::web_root().join(name);
    let html = rocket::tokio::fs::read_to_string(path).await.ok()?;
    usage.page(cookies, name, &referrer);
    crate::metrics::page_view(name);
    let glue = pkg.version(GLUE).await;
    let wasm = pkg.version(WASM).await;
    let mut replacements = vec![
        (GLUE_PLACEHOLDER, format!("{GLUE}?v={glue}")),
        (WASM_PLACEHOLDER, format!("{WASM}?v={wasm}")),
    ];
    if html.contains(WASM_SIZE_PLACEHOLDER) {
        let size = pkg.size(WASM).await;
        replacements.push((WASM_SIZE_PLACEHOLDER, size.to_string()));
    }
    if html.contains(ASSETS_SIZE_PLACEHOLDER) {
        // Without a bake the 3D page has nothing to store, but the text
        // must still read.
        let size = assets
            .get()
            .await
            .map_or_else(|| "a few GB".to_string(), format_size);
        replacements.push((ASSETS_SIZE_PLACEHOLDER, size));
    }
    if name == "terms.html" {
        let hosting = &crate::config::tuning().hosting;
        let operator = if hosting.operator_name.is_empty() {
            "the operator of this site".to_string()
        } else {
            escape_html(&hosting.operator_name)
        };
        let email = escape_html(&hosting.operator_email);
        let contact = if email.is_empty() {
            String::new()
        } else {
            format!(" by email at <a href=\"mailto:{email}\">{email}</a>")
        };
        replacements.push(("OPERATOR_NAME", operator));
        replacements.push(("OPERATOR_EMAIL", contact));
    }
    for (placeholder, name) in ATLAS_PLACEHOLDERS {
        if html.contains(placeholder) {
            let version = atlases.get(name).await;
            replacements.push((placeholder, format!("{name}?v={version}")));
        }
    }
    Some(RawHtml(fill_placeholders(&html, &replacements)))
}

#[rocket::get("/pkg/<name>?<v>")]
pub async fn pkg_file(
    name: &str,
    v: Option<&str>,
    accepts: AcceptsBrotli,
    pkg: &State<Pkg>,
) -> Option<Encoded<Shared>> {
    if !plain_name(name) {
        return None;
    }
    let build = pkg.get(name).await?;
    let brotli = if accepts.0 { compressed(&build) } else { None };
    // A stale version in the URL still gets the current file, but must
    // not be cached under that name. Nor must the raw file sent while the
    // brotli copy is still being made, or it would be kept for good.
    let compressing = accepts.0 && brotli.is_none();
    let cache = if v == Some(build.hash.as_str()) && !compressing {
        IMMUTABLE
    } else {
        REVALIDATE
    };
    let content_type = content_type_of(name);
    Some(Encoded {
        brotli: brotli.is_some(),
        body: brotli.unwrap_or_else(|| build.raw.clone()),
        content_type,
        cache,
    })
}

#[rocket::get("/g/<id>/terrain/<tid>")]
pub fn terrain(
    id: MatchId,
    tid: &str,
    accepts: AcceptsBrotli,
    registry: &State<Arc<Registry>>,
    admin: Option<AdminKey>,
) -> Option<Encoded<Shared>> {
    let source = registry.watchable(id, admin.is_some())?;
    let tid = u64::from_str_radix(tid, 16).ok()?;
    // Not content-addressed: it grows with the shown exploration.
    if let Some(partial) = source.explored_terrain(tid) {
        return Some(Encoded {
            brotli: false,
            body: Shared(partial),
            content_type: ContentType::Binary,
            cache: NO_STORE,
        });
    }
    let file = source.terrain(tid)?;
    let brotli = accepts.0.then(|| file.brotli.get()).flatten();
    // The id is a hash of the content, so a copy never goes stale, but the
    // raw file sent while the brotli copy is still being made must not be
    // kept for good.
    let cache = if accepts.0 && brotli.is_none() {
        REVALIDATE
    } else {
        IMMUTABLE
    };
    Some(Encoded {
        brotli: brotli.is_some(),
        body: Shared(brotli.cloned().unwrap_or_else(|| Arc::clone(&file.raw))),
        content_type: ContentType::Binary,
        cache,
    })
}

/// A kind 18 or 19 JSON the detail stream names by its hash.
#[rocket::get("/g/<id>/data/<hash>")]
pub fn data(
    id: MatchId,
    hash: &str,
    registry: &State<Arc<Registry>>,
    admin: Option<AdminKey>,
) -> Option<Encoded<Shared>> {
    let file = registry
        .watchable(id, admin.is_some())?
        .data(u64::from_str_radix(hash, 16).ok()?)?;
    Some(Encoded {
        brotli: false,
        body: Shared(file),
        content_type: ContentType::JSON,
        cache: IMMUTABLE,
    })
}

#[rocket::get("/assets/<name>")]
pub async fn asset(name: &str, accepts: AcceptsBrotli) -> Option<Encoded<NamedFile>> {
    if !plain_name(name) {
        return None;
    }
    // Baked assets are named by their content, so a copy never goes stale.
    // bake-assets leaves the brotli copy out when it would not be smaller.
    // Portraits are shown by an `<img>`, which wants an image type.
    let content_type = if name.starts_with(PORTRAIT_PREFIX) {
        ContentType::WEBP
    } else {
        ContentType::Binary
    };
    with_brotli(
        &crate::config::web_root().join("assets").join(name),
        accepts,
        IMMUTABLE,
        content_type,
    )
    .await
}

/// The selection overlay textures, with the brotli copy selection-atlas
/// writes next to them.
#[rocket::get("/selection.bin?<v>")]
pub async fn selection_atlas(
    v: Option<&str>,
    accepts: AcceptsBrotli,
    atlases: &State<AtlasVersions>,
) -> Option<Encoded<NamedFile>> {
    atlas(SELECTION, v, accepts, atlases, ContentType::Binary).await
}

/// The minimap icons.
#[rocket::get("/icons.bin?<v>")]
pub async fn icon_atlas(
    v: Option<&str>,
    accepts: AcceptsBrotli,
    atlases: &State<AtlasVersions>,
) -> Option<Encoded<NamedFile>> {
    atlas(ICONS, v, accepts, atlases, ContentType::Binary).await
}

/// The feedback form's script, which the pages reload only when it changes.
#[rocket::get("/feedback.js?<v>")]
pub async fn feedback_script(
    v: Option<&str>,
    accepts: AcceptsBrotli,
    atlases: &State<AtlasVersions>,
) -> Option<Encoded<NamedFile>> {
    atlas(FEEDBACK, v, accepts, atlases, ContentType::JavaScript).await
}

/// The session panels' stylesheet, kept for good only under its current
/// version, and the files it names, which are named by their content.
#[rocket::get("/gui/<name>?<v>")]
pub async fn gui_file(
    name: &str,
    v: Option<&str>,
    accepts: AcceptsBrotli,
    atlases: &State<AtlasVersions>,
) -> Option<Encoded<NamedFile>> {
    if !plain_name(name) {
        return None;
    }
    if Path::new(GUI).join(name) == Path::new(SESSION_CSS) {
        return atlas(SESSION_CSS, v, accepts, atlases, ContentType::CSS).await;
    }
    let content_type = content_type_of(name);
    with_brotli(
        &crate::config::web_root().join(GUI).join(name),
        accepts,
        IMMUTABLE,
        content_type,
    )
    .await
}

/// The translation tables, named by their content, and `langs.txt`, the
/// list that names them, which keeps its name across bakes.
#[rocket::get("/lang/<name>")]
pub async fn lang_file(name: &str, accepts: AcceptsBrotli) -> Option<Encoded<NamedFile>> {
    if !plain_name(name) {
        return None;
    }
    let (cache, content_type) = if name == LANGS {
        (REVALIDATE, ContentType::Plain)
    } else {
        (IMMUTABLE, ContentType::JSON)
    };
    with_brotli(
        &crate::config::web_root().join(LANG).join(name),
        accepts,
        cache,
        content_type,
    )
    .await
}

/// Atlas `name`, kept for good only under its current version, as a
/// `pkg/` file.
async fn atlas(
    name: &'static str,
    v: Option<&str>,
    accepts: AcceptsBrotli,
    atlases: &AtlasVersions,
    content_type: ContentType,
) -> Option<Encoded<NamedFile>> {
    let version = atlases.get(name).await;
    let cache = if !version.is_empty() && v == Some(version.as_str()) {
        IMMUTABLE
    } else {
        REVALIDATE
    };
    with_brotli(
        &crate::config::web_root().join(name),
        accepts,
        cache,
        content_type,
    )
    .await
}

/// `path`, or its brotli copy when the request takes one and it is there.
async fn with_brotli(
    path: &Path,
    accepts: AcceptsBrotli,
    cache: &'static str,
    content_type: ContentType,
) -> Option<Encoded<NamedFile>> {
    let compressed = if accepts.0 {
        NamedFile::open(brotli_path(path)).await.ok()
    } else {
        None
    };
    let brotli = compressed.is_some();
    let body = match compressed {
        Some(file) => file,
        None => NamedFile::open(path).await.ok()?,
    };
    Some(Encoded {
        body,
        content_type,
        brotli,
        cache,
    })
}

fn brotli_path(path: &Path) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(".br");
    PathBuf::from(name)
}

fn content_type_of(name: &str) -> ContentType {
    Path::new(name)
        .extension()
        .and_then(|ext| ContentType::from_extension(&ext.to_string_lossy()))
        .unwrap_or(ContentType::Binary)
}

/// One file name that stays inside its directory.
fn plain_name(name: &str) -> bool {
    !name.starts_with('.')
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"-_.".contains(&byte))
}
