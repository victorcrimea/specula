//! Every match's history on disk, kept under a size limit by deleting the
//! oldest matches. One directory per match, named by its UUID
//! (`/g/<uuid>`):
//!
//! - `id`: the stream's match id as 16 hex digits. Plain.
//! - `meta.json`: the lobby's record (`Meta`), and `"packed": true` once
//!   `compress.rs` is done with the match. Plain.
//! - `seg/<n>`, `detail/<n>`: the closed segments, as served: varint n, a
//!   brotli keyframe of n bytes, then the brotli frame of its deltas.
//!   Brotli 5 flushed per turn while live, brotli 11 once packed.
//! - `terrain-<id>.br`: the terrain resource, brotli 11, by terrain id as
//!   16 hex digits; while live also `terrain-<id>`, the plain file.
//! - `data/<hash>`: the kind 18 and 19 JSON, by hash as 16 hex digits,
//!   plain while live; once packed all in `data.pack.br` (`compress.rs`).
//! - `summary/<turn>.br`: every statistics capture shown to `/`, the brotli
//!   of its envelope, by turn as 8 hex digits. A later capture does not
//!   hold an earlier one's "now" sample, so each is kept. Once packed, all
//!   in `summary.pack.br`, decoded (`compress.rs`).
//! - `replay.zip`: a hosted match's replay as the engine wrote it, which
//!   vanilla 0 A.D. plays, zipped once when the engine hands it over.
//!   Older matches have `replay/commands.txt` and `replay/metadata.json`
//!   until packed.
//! - `commands-ai.txt.br`: the engine's un-baked replay log of a match whose
//!   engine-mod AI was baked into `replay.zip` as a human's commands; only
//!   a re-run with that mod reproduces it. Brotli, never served.
//! - `attributes.json.br`: the attributes the game started with (what the
//!   engine's `StartGame` got, plus a `specula` block with the observer
//!   mode and delay), for the Match Settings dialog and its copy. Brotli
//!   already, so packing leaves it alone. Older matches fall back to the
//!   replay's `start` line.
//! - `timeline.jsonl`: the public chat, flares and observer notifications
//!   by turn (M43), served; `timeline.jsonl.br` once packed.
//! - `chat-log.jsonl`: every chat line of every channel, for the operator to
//!   read on disk (`brotli -d` once packed to `chat-log.jsonl.br`); never
//!   served. A line appended to a packed match goes to a new plain file,
//!   which the match's next pack merges in.
//!
//! Each file but the two `.jsonl` ones is written under a `.tmp` name and
//! renamed, so a crash leaves no half file. The `.jsonl` files are appended
//! to a line at a time, so a reader skips a last line with no `\n`. Match
//! ids are nanosecond timestamps, so the smallest is the oldest. A
//! directory named by 16 hex digits is from before UUIDs and is given a new
//! UUID at open. Sizes are counted in whole 4 KiB blocks (`allocated`).

use std::collections::BTreeMap;
use std::collections::HashMap;
use std::collections::HashSet;
use std::fs;
use std::io;
use std::io::BufRead;
use std::io::ErrorKind;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::OnceLock;
use std::sync::mpsc;
use std::time::Instant;

use crate::compress::Queue;
use crate::registry::MatchId;

const TMP_SUFFIX: &str = ".tmp";
pub const TERRAIN_PREFIX: &str = "terrain-";
pub const BROTLI_SUFFIX: &str = ".br";
pub const SEGMENTS_DIR: &str = "seg";
pub const DETAIL_DIR: &str = "detail";
pub const DATA_DIR: &str = "data";
pub const DATA_PACK_FILE: &str = "data.pack.br";
pub const SUMMARY_DIR: &str = "summary";
pub const SUMMARY_PACK_FILE: &str = "summary.pack.br";
pub const REPLAY_DIR: &str = "replay";
const REPLAY_ZIP: &str = "replay.zip";
const COMMANDS_AI_FILE: &str = "commands-ai.txt.br";
const ATTRIBUTES_FILE: &str = "attributes.json.br";
/// What the engine writes it as, beside `commands.txt`.
pub const REPLAY_COMMANDS_AI: &str = "commands-ai.txt";
/// The allocation unit sizes are rounded to before a write.
const BLOCK: u64 = 4096;
/// Eviction leaves the store under this percentage of the limit so that
/// deletions come in batches rather than on every write.
const EVICT_TARGET_PERCENT: u64 = 90;
/// Vanilla lists a replay folder only with this file in it.
pub const REPLAY_COMMANDS: &str = "commands.txt";
pub const REPLAY_METADATA: &str = "metadata.json";
const ID_FILE: &str = "id";
const META_FILE: &str = "meta.json";
pub const TIMELINE_FILE: &str = "timeline.jsonl";
pub const CHAT_LOG_FILE: &str = "chat-log.jsonl";
/// A stored match without a `meta.json` is dated and sized from its files:
/// `SEGMENT_TURNS` turns of `TURN_SECS` per segment.
const SEGMENT_SECS: u32 = (crate::view::SEGMENT_TURNS as f64 * crate::view::TURN_SECS) as u32;

struct Stored {
    /// Names the directory.
    uuid: MatchId,
    bytes: u64,
    /// Visual segments; the detail stream is cut on the same turns.
    segments: usize,
    terrains: Vec<u64>,
    data: Vec<u64>,
    /// The turns of the stored captures, sorted.
    summaries: Vec<u32>,
    replay: bool,
    replay_zip: bool,
    /// `data/` is in `DATA_PACK_FILE`.
    data_packed: bool,
    /// `summary/` is in `SUMMARY_PACK_FILE`.
    summaries_packed: bool,
    /// `compress.rs` has been through the whole match.
    packed: bool,
    /// Read once, so the lobby's polls do not touch the disk per match.
    meta: Option<Meta>,
}

impl Stored {
    fn new(uuid: MatchId) -> Self {
        Stored {
            uuid,
            bytes: 0,
            segments: 0,
            terrains: Vec::new(),
            data: Vec::new(),
            summaries: Vec::new(),
            replay: false,
            replay_zip: false,
            data_packed: false,
            summaries_packed: false,
            packed: false,
            meta: None,
        }
    }

    /// A match with no record, or one stored before the start's record
    /// named the players, counts as bot-only.
    fn has_human(&self) -> bool {
        self.meta
            .as_ref()
            .is_some_and(|meta| !meta.demo && meta.players.iter().any(|player| !player.ai))
    }
}

/// What the lobby shows of a stored match (M40); written at the start and
/// again at the end, so a match cut short keeps the first.
#[derive(Clone)]
pub struct Meta {
    pub map_name: Option<String>,
    pub host: String,
    pub players: Vec<MetaPlayer>,
    pub duration_secs: u32,
    /// The map's preview file stem, for a card's picture.
    pub preview: Option<String>,
    /// Some player won or was defeated; None before this was recorded, and
    /// false when the match was cut short.
    pub decided: Option<bool>,
    pub winners: Vec<String>,
    /// False for a record from before the flag, whose `ai` is a guess.
    pub ai_known: bool,
    /// A `--demo` match, hidden from the lobby's replays unless asked for.
    pub demo: bool,
    /// The server admin ended it (D55), which its pages say.
    pub admin_ended: bool,
    /// The slug of the challenge it was an attempt at, for the lobby's
    /// badge.
    pub challenge: Option<String>,
}

/// Name, civ code and 0xRRGGBB colour of a player, gaia left out.
#[derive(Clone)]
pub struct MetaPlayer {
    pub name: String,
    pub civ: String,
    pub color: u32,
    pub ai: bool,
}

impl Meta {
    fn to_bytes(&self, packed: bool) -> Vec<u8> {
        serde_json::json!({
            "packed": packed,
            "map": self.map_name,
            "host": self.host,
            "players": self.players.iter()
                .map(|player| serde_json::json!([player.name, player.civ, player.color, player.ai]))
                .collect::<Vec<_>>(),
            "duration": self.duration_secs,
            "preview": self.preview,
            "decided": self.decided,
            "winners": self.winners,
            "demo": self.demo,
            "admin_ended": self.admin_ended,
            "challenge": self.challenge,
        })
        .to_string()
        .into_bytes()
    }

    fn from_bytes(bytes: &[u8]) -> Option<Meta> {
        let value: serde_json::Value = serde_json::from_slice(bytes).ok()?;
        let entries = value.get("players")?.as_array()?;
        let players = entries
            .iter()
            .filter_map(|entry| {
                Some(MetaPlayer {
                    name: entry.get(0)?.as_str()?.to_string(),
                    civ: entry.get(1)?.as_str()?.to_string(),
                    color: u32::try_from(entry.get(2)?.as_u64()?).ok()?,
                    ai: entry.get(3).and_then(|ai| ai.as_bool()).unwrap_or(false),
                })
            })
            .collect();
        Some(Meta {
            ai_known: entries.iter().all(|entry| entry.get(3).is_some()),
            map_name: value.get("map")?.as_str().map(str::to_string),
            host: value.get("host")?.as_str()?.to_string(),
            players,
            duration_secs: u32::try_from(value.get("duration")?.as_u64()?).ok()?,
            preview: value
                .get("preview")
                .and_then(|preview| preview.as_str())
                .map(str::to_string),
            decided: value.get("decided").and_then(|decided| decided.as_bool()),
            demo: value
                .get("demo")
                .and_then(|demo| demo.as_bool())
                .unwrap_or(false),
            admin_ended: value
                .get("admin_ended")
                .and_then(|ended| ended.as_bool())
                .unwrap_or(false),
            challenge: value
                .get("challenge")
                .and_then(|slug| slug.as_str())
                .map(str::to_string),
            winners: value
                .get("winners")
                .and_then(|winners| winners.as_array())
                .map(|winners| {
                    winners
                        .iter()
                        .filter_map(|name| name.as_str().map(str::to_string))
                        .collect()
                })
                .unwrap_or_default(),
        })
    }
}

/// A finished stored match as the lobby lists it.
pub struct StoredInfo {
    pub uuid: MatchId,
    pub started_ms: u64,
    pub duration_secs: u32,
    /// None for a match stored before M40.
    pub meta: Option<Meta>,
    pub replay: bool,
}

/// A match shorter than this with no recorded outcome did not finish, since
/// a match nobody played out is cut short within moments.
const RESOLVED_MIN_SECS: u32 = 120;

fn is_resolved(meta: Option<&Meta>, duration_secs: u32) -> bool {
    meta.is_some_and(|meta| {
        meta.decided
            .unwrap_or(duration_secs >= RESOLVED_MIN_SECS && !meta.players.is_empty())
    })
}

impl StoredInfo {
    /// Whether the match reached a result. A record from before the outcome
    /// was stored is judged by its length and players, since a match
    /// nobody played out is cut short within moments.
    pub fn resolved(&self) -> bool {
        is_resolved(self.meta.as_ref(), self.duration_secs)
    }
}

/// Where a data file is read from.
pub enum DataSource {
    File(PathBuf),
    /// The pack holding it, `compress::pack_entry`.
    Pack(PathBuf),
}

/// Where a statistics capture is read from.
pub enum SummarySource {
    /// The brotli envelope as served.
    File(PathBuf),
    /// The pack holding it by turn, `compress::summary_entry`.
    Pack(PathBuf, u32),
}

/// A stored vanilla replay.
pub enum StoredReplay {
    Zip(PathBuf),
    /// Stored before the zip was, by name, `REPLAY_COMMANDS` first; zipped
    /// per download until `compress.rs` zips it for good.
    Files(Vec<(&'static str, PathBuf)>),
}

pub struct History {
    dir: PathBuf,
    limit: u64,
    total: u64,
    matches: BTreeMap<u64, Stored>,
    /// The stream id of each stored match, for `/g/<uuid>`.
    by_uuid: HashMap<MatchId, u64>,
    /// By id and hash, the matches holding them: the same JSON and terrain
    /// recur across matches.
    terrains: HashMap<u64, Vec<u64>>,
    data: HashMap<u64, Vec<u64>>,
    /// Matches still being written, by any hub: one hub's write must not
    /// evict another's running match.
    live: HashSet<u64>,
    /// Matches a challenge board ranks (CHALLENGE.md 2): a disputed result
    /// must stay checkable, so the limit never evicts them.
    pinned: HashSet<u64>,
    /// The recompression workers' queue, if they run.
    queue: Option<Arc<Queue>>,
    /// Evicted directories, already renamed into `TRASH_DIR`, for the
    /// deleter thread: removing a big tree must not hold the lock.
    trash: mpsc::Sender<PathBuf>,
}

/// Under the history dir; its name is neither a uuid nor hex, so the scan
/// skips it.
const TRASH_DIR: &str = ".trash";

type WriteJob = Box<dyn FnOnce(&mut History) + Send>;

static WRITER: OnceLock<mpsc::Sender<(Arc<Mutex<History>>, WriteJob)>> = OnceLock::new();

/// Starts the one thread every history write of every hub goes through, in
/// order, so a hub's `state` lock never waits on the disk (the engine's feed
/// would stall behind it). Without it `submit` runs the job in place.
pub fn start_writer() {
    let (sender, receiver) = mpsc::channel::<(Arc<Mutex<History>>, WriteJob)>();
    if WRITER.set(sender).is_err() {
        return;
    }
    std::thread::spawn(move || {
        for (history, job) in receiver {
            let started = Instant::now();
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                job(&mut history.lock().unwrap());
            }));
            if result.is_err() {
                eprintln!("history writer: a job panicked, going on");
                crate::metrics::thread_panic("history_writer");
            }
            crate::metrics::history_write_done(started.elapsed());
        }
    });
}

/// Runs `job` on the history writer thread, after every job submitted
/// before it.
pub fn submit(history: &Arc<Mutex<History>>, job: impl FnOnce(&mut History) + Send + 'static) {
    let Some(writer) = WRITER.get() else {
        job(&mut history.lock().unwrap());
        return;
    };
    crate::metrics::history_write_queued();
    if let Err(error) = writer.send((Arc::clone(history), Box::new(job))) {
        // Only if the thread is gone; the job is lost with the message.
        eprintln!("history writer is gone: {error}");
        crate::metrics::history_write_done(std::time::Duration::ZERO);
    }
}

fn start_deleter(dir: &Path) -> mpsc::Sender<PathBuf> {
    let (sender, receiver) = mpsc::channel::<PathBuf>();
    let trash = dir.join(TRASH_DIR);
    if let Err(error) = fs::create_dir_all(&trash) {
        eprintln!("history: cannot create {}: {error}", trash.display());
    }
    // Left by a run that stopped before its deleter finished.
    if let Ok(entries) = fs::read_dir(&trash) {
        for entry in entries.flatten() {
            let _ = sender.send(entry.path());
        }
    }
    std::thread::spawn(move || {
        for path in receiver {
            if let Err(error) = fs::remove_dir_all(&path) {
                eprintln!("cannot delete {}: {error}", path.display());
            }
        }
    });
    sender
}

impl History {
    pub fn open(dir: PathBuf, limit: u64) -> io::Result<Self> {
        fs::create_dir_all(&dir)?;
        let trash = start_deleter(&dir);
        let mut history = History {
            dir,
            limit,
            total: 0,
            matches: BTreeMap::new(),
            by_uuid: HashMap::new(),
            terrains: HashMap::new(),
            data: HashMap::new(),
            live: HashSet::new(),
            pinned: HashSet::new(),
            queue: None,
            trash,
        };
        // Listed before any migration renames a directory: a directory
        // renamed while it is read may be listed again under its new name.
        let entries = fs::read_dir(&history.dir)?.collect::<io::Result<Vec<_>>>()?;
        for entry in entries {
            match entry.file_type() {
                Ok(kind) if kind.is_dir() => {}
                Ok(_) => continue,
                Err(error) => {
                    eprintln!("history: cannot read {}: {error}", entry.path().display());
                    continue;
                }
            }
            let name = entry.file_name();
            let Some(name) = name.to_str() else {
                continue;
            };
            let path = entry.path();
            let (uuid, match_id, dir) = if let Some(uuid) = MatchId::parse(name) {
                let Some(match_id) = read_id(&path) else {
                    eprintln!("history: {} has no id file, skipped", path.display());
                    continue;
                };
                if history.matches.contains_key(&match_id) {
                    eprintln!("history: {} is a duplicate id, skipped", path.display());
                    continue;
                }
                (uuid, match_id, path)
            } else if let Some(match_id) = parse_hex(name) {
                let uuid = MatchId::new_v4();
                let new = history.dir.join(uuid.to_string());
                // One unmovable directory must not keep the server down.
                if let Err(error) = migrate(&path, &new, match_id) {
                    eprintln!("history: cannot migrate {}: {error}", path.display());
                    continue;
                }
                println!("history: match {match_id:016x} is now {uuid}");
                (uuid, match_id, new)
            } else {
                continue;
            };
            // One unreadable match must not keep the server down either.
            let mut stored = match scan_match(&dir, uuid) {
                Ok(stored) => stored,
                Err(error) => {
                    eprintln!("history: cannot read {}: {error}, skipped", dir.display());
                    continue;
                }
            };
            let meta = fs::read(dir.join(META_FILE)).ok();
            stored.packed = meta
                .as_ref()
                .and_then(|bytes| serde_json::from_slice::<serde_json::Value>(bytes).ok())
                .and_then(|value| value.get("packed")?.as_bool())
                .unwrap_or(false);
            stored.meta = meta
                .and_then(|bytes| Meta::from_bytes(&bytes))
                .map(|mut meta| {
                    guess_ai(&dir, &mut meta);
                    meta
                });
            history.add(match_id, stored);
        }
        history.gauge();
        Ok(history)
    }

    pub fn set_live(&mut self, match_id: u64, live: bool) {
        if live {
            self.live.insert(match_id);
        } else if self.live.remove(&match_id)
            && let Some(queue) = &self.queue
        {
            queue.push_front(match_id);
        }
    }

    /// Replaces the challenge boards' matches, which eviction skips.
    pub fn set_pinned(&mut self, pinned: HashSet<u64>) {
        self.pinned = pinned;
    }

    pub fn set_queue(&mut self, queue: Arc<Queue>) {
        self.queue = Some(queue);
    }

    /// The finished matches `compress.rs` has not been through, newest
    /// first. One with no `meta.json` is from before M40 and is left as it
    /// is, since the packed mark lives there.
    pub fn finished_unpacked(&self) -> Vec<u64> {
        self.matches
            .iter()
            .rev()
            .filter(|(id, stored)| {
                !self.live.contains(id) && !stored.packed && stored.meta.is_some()
            })
            .map(|(id, _)| *id)
            .collect()
    }

    /// The match's directory and whether it is packed already; None once
    /// deleted or while live.
    pub fn pack_job(&self, match_id: u64) -> Option<(PathBuf, bool)> {
        if self.live.contains(&match_id) {
            return None;
        }
        let stored = self.matches.get(&match_id)?;
        Some((self.dir.join(stored.uuid.to_string()), stored.packed))
    }

    pub fn match_bytes(&self, match_id: u64) -> Option<u64> {
        self.matches.get(&match_id).map(|stored| stored.bytes)
    }

    /// Rewrites a file of a stored match; false if the match is gone, so
    /// that a write cannot bring its directory back.
    pub fn replace(&mut self, match_id: u64, path: &Path, bytes: &[u8]) -> io::Result<bool> {
        if !self.matches.contains_key(&match_id) {
            return Ok(false);
        }
        self.write(match_id, path, bytes, &[])?;
        Ok(true)
    }

    /// Writes the data pack, then drops `data/`; a reader sent to `data/`
    /// just before finds the pack on its retry.
    pub fn replace_data(
        &mut self,
        match_id: u64,
        pack: &[u8],
        hashes: Vec<u64>,
    ) -> io::Result<bool> {
        let Some(dir) = self.match_dir(match_id) else {
            return Ok(false);
        };
        self.write(match_id, &dir.join(DATA_PACK_FILE), pack, &[])?;
        if let Some(stored) = self.matches.get_mut(&match_id) {
            stored.data_packed = true;
            for hash in hashes {
                if let Err(index) = stored.data.binary_search(&hash) {
                    stored.data.insert(index, hash);
                    self.data.entry(hash).or_default().push(match_id);
                }
            }
        }
        self.remove_path(match_id, &dir.join(DATA_DIR))?;
        Ok(true)
    }

    /// Writes the summary pack, then drops `summary/`.
    pub fn replace_summaries(
        &mut self,
        match_id: u64,
        pack: &[u8],
        turns: Vec<u32>,
    ) -> io::Result<bool> {
        let Some(dir) = self.match_dir(match_id) else {
            return Ok(false);
        };
        self.write(match_id, &dir.join(SUMMARY_PACK_FILE), pack, &[])?;
        if let Some(stored) = self.matches.get_mut(&match_id) {
            stored.summaries_packed = true;
            stored.summaries = turns;
            stored.summaries.sort_unstable();
        }
        self.remove_path(match_id, &dir.join(SUMMARY_DIR))?;
        Ok(true)
    }

    pub fn replace_replay_zip(&mut self, match_id: u64, zip: &[u8]) -> io::Result<bool> {
        if !self.matches.contains_key(&match_id) {
            return Ok(false);
        }
        self.write_replay_zip(match_id, zip, &[])?;
        Ok(true)
    }

    /// Deletes a file or directory of a stored match, and its size from
    /// the count.
    pub fn remove_path(&mut self, match_id: u64, path: &Path) -> io::Result<()> {
        let size = disk_size(path);
        let removed = match fs::symlink_metadata(path) {
            Ok(metadata) if metadata.is_dir() => fs::remove_dir_all(path),
            Ok(_) => fs::remove_file(path),
            Err(error) if error.kind() == ErrorKind::NotFound => return Ok(()),
            Err(error) => Err(error),
        };
        // What was deleted before an error no longer counts either.
        let freed = size.saturating_sub(disk_size(path));
        if let Some(stored) = self.matches.get_mut(&match_id) {
            stored.bytes = stored.bytes.saturating_sub(freed);
        }
        self.total = self.total.saturating_sub(freed);
        self.gauge();
        removed
    }

    /// Marks the match packed in its `meta.json`, the last step of a pack.
    pub fn set_packed(&mut self, match_id: u64) -> io::Result<()> {
        let Some(stored) = self.matches.get_mut(&match_id) else {
            return Ok(());
        };
        stored.packed = true;
        let Some(meta) = stored.meta.clone() else {
            return Ok(());
        };
        let path = self.dir.join(stored.uuid.to_string()).join(META_FILE);
        self.write(match_id, &path, &meta.to_bytes(true), &[])
    }

    /// For the startup log.
    pub fn summary(&self) -> String {
        format!(
            "history in {}: {} matches, {} of {} bytes",
            self.dir.display(),
            self.matches.len(),
            self.total,
            self.limit
        )
    }

    fn gauge(&self) {
        crate::metrics::history_size(self.total, self.limit, self.matches.len());
    }

    fn add(&mut self, match_id: u64, stored: Stored) {
        self.total += stored.bytes;
        for id in &stored.terrains {
            self.terrains.entry(*id).or_default().push(match_id);
        }
        for hash in &stored.data {
            self.data.entry(*hash).or_default().push(match_id);
        }
        self.by_uuid.insert(stored.uuid, match_id);
        self.matches.insert(match_id, stored);
        self.gauge();
    }

    pub fn match_dir(&self, match_id: u64) -> Option<PathBuf> {
        self.matches
            .get(&match_id)
            .map(|stored| self.dir.join(stored.uuid.to_string()))
    }

    /// Names a new match's directory; every other write needs it first.
    /// `protect` as for the other writes.
    pub fn start_match(&mut self, match_id: u64, uuid: MatchId, protect: &[u64]) -> io::Result<()> {
        if self.matches.contains_key(&match_id) {
            return Ok(());
        }
        // Inserted before the write, so a failed id write still lets the
        // segments be stored (the directory is then skipped at the next open).
        self.matches.insert(match_id, Stored::new(uuid));
        self.by_uuid.insert(uuid, match_id);
        let path = self.dir.join(uuid.to_string()).join(ID_FILE);
        self.write(
            match_id,
            &path,
            format!("{match_id:016x}").as_bytes(),
            protect,
        )
    }

    /// Replaces the match's lobby record; a failure only costs the lobby
    /// its details.
    pub fn write_meta(&mut self, match_id: u64, meta: &Meta, protect: &[u64]) -> io::Result<()> {
        let Some(stored) = self.matches.get(&match_id) else {
            return Ok(());
        };
        let path = self.dir.join(stored.uuid.to_string()).join(META_FILE);
        let packed = stored.packed;
        self.write(match_id, &path, &meta.to_bytes(packed), protect)?;
        if let Some(stored) = self.matches.get_mut(&match_id) {
            stored.meta = Some(meta.clone());
        }
        Ok(())
    }

    /// The `limit` newest finished matches, and whether older ones remain;
    /// unless `unfinished`, only those with a result, so the limit counts
    /// the listed ones. Demo matches are left out unless `demo`.
    pub fn list(&self, limit: usize, unfinished: bool, demo: bool) -> (Vec<StoredInfo>, bool) {
        let mut finished = self
            .matches
            .iter()
            .rev()
            .filter(|(id, _)| !self.live.contains(id))
            .filter(|(_, stored)| {
                let duration_secs = stored.meta.as_ref().map_or_else(
                    || stored.segments as u32 * SEGMENT_SECS,
                    |meta| meta.duration_secs,
                );
                unfinished || is_resolved(stored.meta.as_ref(), duration_secs)
            })
            .filter(|(_, stored)| demo || !stored.meta.as_ref().is_some_and(|meta| meta.demo))
            .map(|(match_id, stored)| {
                let meta = stored.meta.clone();
                StoredInfo {
                    uuid: stored.uuid,
                    // Match ids are nanoseconds since the epoch.
                    started_ms: match_id / 1_000_000,
                    duration_secs: meta.as_ref().map_or_else(
                        || stored.segments as u32 * SEGMENT_SECS,
                        |meta| meta.duration_secs,
                    ),
                    meta,
                    replay: stored.replay,
                }
            });
        let listed = finished.by_ref().take(limit).collect();
        (listed, finished.next().is_some())
    }

    /// The game time of the `limit` newest finished matches a human played
    /// in, with `players` players (AIs included) or any number; for the
    /// launch queue's wait estimate.
    pub fn recent_human_lengths(&self, players: Option<usize>, limit: usize) -> Vec<u32> {
        self.matches
            .iter()
            .rev()
            .filter(|(id, stored)| !self.live.contains(id) && stored.has_human())
            .filter_map(|(_, stored)| stored.meta.as_ref())
            .filter(|meta| {
                meta.duration_secs > 0 && players.is_none_or(|count| meta.players.len() == count)
            })
            .map(|meta| meta.duration_secs)
            .take(limit)
            .collect()
    }

    /// Whether the server admin ended stored match `match_id`.
    pub fn admin_ended(&self, match_id: u64) -> bool {
        self.matches
            .get(&match_id)
            .and_then(|stored| stored.meta.as_ref())
            .is_some_and(|meta| meta.admin_ended)
    }

    /// The challenge stored match `match_id` was an attempt at.
    pub fn challenge(&self, match_id: u64) -> Option<String> {
        self.matches
            .get(&match_id)?
            .meta
            .as_ref()?
            .challenge
            .clone()
    }

    pub fn match_of(&self, uuid: MatchId) -> Option<u64> {
        self.by_uuid.get(&uuid).copied()
    }

    pub fn uuid_of(&self, match_id: u64) -> Option<MatchId> {
        self.matches.get(&match_id).map(|stored| stored.uuid)
    }

    /// `protect`: matches that must stay, besides `match_id` itself.
    pub fn write_segment(
        &mut self,
        match_id: u64,
        detail: bool,
        index: usize,
        bytes: &[u8],
        protect: &[u64],
    ) -> io::Result<()> {
        let dir = if detail { DETAIL_DIR } else { SEGMENTS_DIR };
        let path = self
            .match_dir(match_id)
            .ok_or_else(not_stored)?
            .join(dir)
            .join(index.to_string());
        self.write(match_id, &path, bytes, protect)?;
        if !detail && let Some(stored) = self.matches.get_mut(&match_id) {
            stored.segments = stored.segments.max(index + 1);
        }
        Ok(())
    }

    pub fn write_terrain(
        &mut self,
        match_id: u64,
        id: u64,
        bytes: &[u8],
        protect: &[u64],
    ) -> io::Result<()> {
        let path = self
            .match_dir(match_id)
            .ok_or_else(not_stored)?
            .join(format!("{TERRAIN_PREFIX}{id:016x}"));
        self.write(match_id, &path, bytes, protect)?;
        if let Some(stored) = self.matches.get_mut(&match_id)
            && !stored.terrains.contains(&id)
        {
            stored.terrains.push(id);
            self.terrains.entry(id).or_default().push(match_id);
        }
        Ok(())
    }

    /// The terrain's brotli copy, made long after the raw file.
    pub fn write_terrain_brotli(
        &mut self,
        match_id: u64,
        id: u64,
        bytes: &[u8],
        protect: &[u64],
    ) -> io::Result<()> {
        // The match may have been deleted while the copy was made.
        let Some(dir) = self.match_dir(match_id) else {
            return Ok(());
        };
        let path = dir.join(format!("{TERRAIN_PREFIX}{id:016x}{BROTLI_SUFFIX}"));
        self.write(match_id, &path, bytes, protect)
    }

    /// Appends one line to a match's `.jsonl` file, creating it.
    pub fn append_line(
        &mut self,
        match_id: u64,
        file: &'static str,
        line: &str,
        protect: &[u64],
    ) -> io::Result<()> {
        let path = self.match_dir(match_id).ok_or_else(not_stored)?.join(file);
        let incoming = BLOCK;
        if self.total + incoming > self.limit {
            self.evict(incoming, match_id, protect);
        }
        let before = disk_size(&path);
        // One write, so a concurrent reader sees a whole line or none.
        let mut bytes = Vec::with_capacity(line.len() + 1);
        bytes.extend_from_slice(line.as_bytes());
        bytes.push(b'\n');
        let mut handle = fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)?;
        io::Write::write_all(&mut handle, &bytes)?;
        let grown = disk_size(&path).saturating_sub(before);
        if let Some(stored) = self.matches.get_mut(&match_id) {
            stored.bytes += grown;
            // A line after the pack goes to a new plain file.
            if stored.packed
                && let Some(queue) = &self.queue
            {
                queue.push_back(match_id);
            }
        }
        self.total += grown;
        self.gauge();
        Ok(())
    }

    /// The plain timeline file and its brotli copy, whichever exist; None
    /// with neither.
    pub fn timeline_paths(&self, match_id: u64) -> Option<(Option<PathBuf>, Option<PathBuf>)> {
        let plain = self.match_dir(match_id)?.join(TIMELINE_FILE);
        let mut brotli = plain.as_os_str().to_owned();
        brotli.push(BROTLI_SUFFIX);
        let brotli = PathBuf::from(brotli);
        let brotli = brotli.is_file().then_some(brotli);
        let plain = plain.is_file().then_some(plain);
        if plain.is_none() && brotli.is_none() {
            return None;
        }
        Some((plain, brotli))
    }

    pub fn write_data(
        &mut self,
        match_id: u64,
        hash: u64,
        bytes: &[u8],
        protect: &[u64],
    ) -> io::Result<()> {
        if self
            .matches
            .get(&match_id)
            .is_some_and(|stored| stored.data.binary_search(&hash).is_ok())
        {
            return Ok(());
        }
        let path = self
            .match_dir(match_id)
            .ok_or_else(not_stored)?
            .join(DATA_DIR)
            .join(format!("{hash:016x}"));
        self.write(match_id, &path, bytes, protect)?;
        if let Some(stored) = self.matches.get_mut(&match_id)
            && let Err(index) = stored.data.binary_search(&hash)
        {
            stored.data.insert(index, hash);
            self.data.entry(hash).or_default().push(match_id);
        }
        Ok(())
    }

    pub fn write_summary(
        &mut self,
        match_id: u64,
        turn: u32,
        brotli: &[u8],
        protect: &[u64],
    ) -> io::Result<()> {
        let path = self
            .match_dir(match_id)
            .ok_or_else(not_stored)?
            .join(SUMMARY_DIR)
            .join(format!("{turn:08x}{BROTLI_SUFFIX}"));
        self.write(match_id, &path, brotli, protect)?;
        if let Some(stored) = self.matches.get_mut(&match_id)
            && let Err(index) = stored.summaries.binary_search(&turn)
        {
            stored.summaries.insert(index, turn);
        }
        Ok(())
    }

    /// The replay zip `Hub::store_replay` built, in the form `/g/<id>/replay.zip` serves.
    pub fn write_replay_zip(
        &mut self,
        match_id: u64,
        zip: &[u8],
        protect: &[u64],
    ) -> io::Result<()> {
        let path = self
            .match_dir(match_id)
            .ok_or_else(not_stored)?
            .join(REPLAY_ZIP);
        self.write(match_id, &path, zip, protect)?;
        if let Some(stored) = self.matches.get_mut(&match_id) {
            stored.replay = true;
            stored.replay_zip = true;
        }
        Ok(())
    }

    /// The un-baked command log, brotli compressed by the caller.
    pub fn write_commands_ai(
        &mut self,
        match_id: u64,
        packed: &[u8],
        protect: &[u64],
    ) -> io::Result<()> {
        let path = self
            .match_dir(match_id)
            .ok_or_else(not_stored)?
            .join(COMMANDS_AI_FILE);
        self.write(match_id, &path, packed, protect)
    }

    /// The start attributes as JSON, brotli compressed by the caller.
    pub fn write_attributes(
        &mut self,
        match_id: u64,
        packed: &[u8],
        protect: &[u64],
    ) -> io::Result<()> {
        let path = self
            .match_dir(match_id)
            .ok_or_else(not_stored)?
            .join(ATTRIBUTES_FILE);
        self.write(match_id, &path, packed, protect)
    }

    /// True from the match's first turn until viewers have seen its end.
    pub fn is_live(&self, match_id: u64) -> bool {
        self.live.contains(&match_id)
    }

    /// What the match started with: the stored attributes, else the first
    /// line of whichever replay log survives.
    pub fn attributes(&self, match_id: u64) -> Option<serde_json::Value> {
        let dir = self.match_dir(match_id)?;
        let first_line = |bytes: &[u8]| {
            let text = String::from_utf8_lossy(bytes);
            start_attributes(text.lines().next()?).map(without_gaia)
        };
        if let Some(json) = fs::read(dir.join(ATTRIBUTES_FILE))
            .ok()
            .and_then(|bytes| crate::compress::decompress(&bytes).ok())
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        {
            return Some(json);
        }
        if let Some(found) = fs::read(dir.join(COMMANDS_AI_FILE))
            .ok()
            .and_then(|bytes| crate::compress::decompress(&bytes).ok())
            .and_then(|bytes| first_line(&bytes))
        {
            return Some(found);
        }
        if let Some(found) = fs::File::open(dir.join(REPLAY_DIR).join(REPLAY_COMMANDS))
            .ok()
            .and_then(|file| {
                let mut first = String::new();
                std::io::BufReader::new(file).read_line(&mut first).ok()?;
                start_attributes(&first).map(without_gaia)
            })
        {
            return Some(found);
        }
        let zip = fs::read(dir.join(REPLAY_ZIP)).ok()?;
        let commands = crate::replay_zip::read_entry(&zip, "/commands.txt").ok()?;
        first_line(&commands)
    }

    /// None without a replay.
    pub fn replay(&self, match_id: u64) -> Option<StoredReplay> {
        let stored = self.matches.get(&match_id)?;
        if !stored.replay {
            return None;
        }
        let dir = self.match_dir(match_id)?;
        if stored.replay_zip {
            return Some(StoredReplay::Zip(dir.join(REPLAY_ZIP)));
        }
        let dir = dir.join(REPLAY_DIR);
        let mut files = vec![(REPLAY_COMMANDS, dir.join(REPLAY_COMMANDS))];
        let metadata = dir.join(REPLAY_METADATA);
        // The engine writes it only when asked before its stop.
        if metadata.is_file() {
            files.push((REPLAY_METADATA, metadata));
        }
        Some(StoredReplay::Files(files))
    }

    /// The file of the capture at or before `turn`; the last one for `None`.
    pub fn summary_at(&self, match_id: u64, turn: Option<u32>) -> Option<SummarySource> {
        let stored = self.matches.get(&match_id)?;
        let turn = match turn {
            Some(turn) => {
                let index = stored.summaries.partition_point(|known| *known <= turn);
                *stored.summaries.get(index.checked_sub(1)?)?
            }
            None => *stored.summaries.last()?,
        };
        let dir = self.match_dir(match_id)?;
        if stored.summaries_packed {
            return Some(SummarySource::Pack(dir.join(SUMMARY_PACK_FILE), turn));
        }
        Some(SummarySource::File(
            dir.join(SUMMARY_DIR)
                .join(format!("{turn:08x}{BROTLI_SUFFIX}")),
        ))
    }

    fn write(
        &mut self,
        match_id: u64,
        path: &Path,
        bytes: &[u8],
        protect: &[u64],
    ) -> io::Result<()> {
        // A rewrite replaces the file, so its old size no longer counts.
        let replaced = disk_size(path);
        let incoming = (bytes.len() as u64).div_ceil(BLOCK) * BLOCK;
        if (self.total + incoming).saturating_sub(replaced) > self.limit {
            self.evict(incoming.saturating_sub(replaced), match_id, protect);
        }
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        let mut tmp = path.as_os_str().to_owned();
        tmp.push(TMP_SUFFIX);
        fs::write(&tmp, bytes)?;
        fs::rename(&tmp, path)?;
        let written = disk_size(path);
        if let Some(stored) = self.matches.get_mut(&match_id) {
            stored.bytes = (stored.bytes + written).saturating_sub(replaced);
        }
        self.total = (self.total + written).saturating_sub(replaced);
        self.gauge();
        Ok(())
    }

    /// Deletes the oldest matches until `incoming` more bytes leave the
    /// store under 90% of the limit, so that deletions come in batches
    /// rather than on every write. Matches a human played in go last: a
    /// bot-only match can be rerun at will, a human's game cannot.
    fn evict(&mut self, incoming: u64, writing: u64, protect: &[u64]) {
        let target = self.limit / 100 * EVICT_TARGET_PERCENT;
        let mut oldest: Vec<u64> = self
            .matches
            .keys()
            .copied()
            .filter(|id| {
                *id != writing
                    && !protect.contains(id)
                    && !self.live.contains(id)
                    && !self.pinned.contains(id)
            })
            .collect();
        // Stable, so each group stays oldest first.
        oldest.sort_by_key(|id| self.matches.get(id).is_some_and(Stored::has_human));
        for match_id in oldest {
            if self.total + incoming <= target {
                return;
            }
            if let Some(stored) = self.matches.get(&match_id) {
                crate::metrics::history_evicted(stored.has_human(), stored.bytes);
            }
            self.remove(match_id);
        }
        if self.total + incoming > self.limit {
            crate::metrics::history_over_limit();
            eprintln!(
                "history over its limit: {} bytes in matches being shown or written, limit {}",
                self.total + incoming,
                self.limit
            );
        }
    }

    fn remove(&mut self, match_id: u64) {
        let Some(stored) = self.matches.remove(&match_id) else {
            return;
        };
        let path = self.dir.join(stored.uuid.to_string());
        self.by_uuid.remove(&stored.uuid);
        // Unindexed above and renamed here, so nothing reaches the files
        // while the deleter thread removes them.
        let moved = self.dir.join(TRASH_DIR).join(stored.uuid.to_string());
        let target = match fs::rename(&path, &moved) {
            Ok(()) => moved,
            Err(error) => {
                eprintln!("cannot move {} to the trash: {error}", path.display());
                path
            }
        };
        let _ = self.trash.send(target);
        self.total -= stored.bytes;
        unindex(&mut self.terrains, &stored.terrains, match_id);
        unindex(&mut self.data, &stored.data, match_id);
        self.gauge();
        println!(
            "history: deleted match {match_id:016x} ({} bytes), {} bytes kept",
            stored.bytes, self.total
        );
    }

    pub fn segment_count(&self, match_id: u64) -> Option<usize> {
        self.matches
            .get(&match_id)
            .map(|stored| stored.segments)
            .filter(|segments| *segments > 0)
    }

    pub fn segment_path(&self, match_id: u64, detail: bool, index: usize) -> Option<PathBuf> {
        if index >= self.segment_count(match_id)? {
            return None;
        }
        let dir = if detail { DETAIL_DIR } else { SEGMENTS_DIR };
        Some(self.match_dir(match_id)?.join(dir).join(index.to_string()))
    }

    /// The raw file's path and the brotli copy's; either may not exist: the
    /// copy is made seconds after the raw file, which is dropped once the
    /// match is packed.
    pub fn terrain_paths(&self, id: u64) -> Option<(PathBuf, PathBuf)> {
        let match_id = *self.terrains.get(&id)?.last()?;
        let raw = self
            .match_dir(match_id)?
            .join(format!("{TERRAIN_PREFIX}{id:016x}"));
        let mut brotli = raw.as_os_str().to_owned();
        brotli.push(BROTLI_SUFFIX);
        Some((raw, brotli.into()))
    }

    pub fn data_source(&self, hash: u64) -> Option<DataSource> {
        let match_id = *self.data.get(&hash)?.last()?;
        let dir = self.match_dir(match_id)?;
        if self.matches.get(&match_id)?.data_packed {
            return Some(DataSource::Pack(dir.join(DATA_PACK_FILE)));
        }
        Some(DataSource::File(
            dir.join(DATA_DIR).join(format!("{hash:016x}")),
        ))
    }
}

/// A file's size rounded up to whole blocks, a directory as one block.
/// Not `st_blocks`: ZFS reports a file just written as nearly empty until
/// its transaction group syncs, seconds later, and compresses what it
/// stores, so the count would neither match at write time nor at removal.
fn allocated(metadata: &fs::Metadata) -> u64 {
    if metadata.is_dir() {
        BLOCK
    } else {
        metadata.len().div_ceil(BLOCK) * BLOCK
    }
}

/// `allocated` of a file, or of a directory and everything in it; 0 if
/// missing.
fn disk_size(path: &Path) -> u64 {
    let Ok(metadata) = fs::symlink_metadata(path) else {
        return 0;
    };
    let mut size = allocated(&metadata);
    if metadata.is_dir()
        && let Ok(entries) = fs::read_dir(path)
    {
        for entry in entries.flatten() {
            size += disk_size(&entry.path());
        }
    }
    size
}

fn unindex(index: &mut HashMap<u64, Vec<u64>>, ids: &[u64], match_id: u64) {
    for id in ids {
        if let Some(matches) = index.get_mut(id) {
            matches.retain(|kept| *kept != match_id);
            if matches.is_empty() {
                index.remove(id);
            }
        }
    }
}

fn not_stored() -> io::Error {
    io::Error::new(ErrorKind::NotFound, "match not started in the history")
}

fn read_id(dir: &Path) -> Option<u64> {
    parse_hex(fs::read_to_string(dir.join(ID_FILE)).ok()?.trim())
}

/// The id file goes in first, so a crash between the two steps leaves a
/// legacy directory that migrates again at the next start.
fn migrate(old: &Path, new: &Path, match_id: u64) -> io::Result<()> {
    let path = old.join(ID_FILE);
    let mut tmp = path.as_os_str().to_owned();
    tmp.push(TMP_SUFFIX);
    fs::write(&tmp, format!("{match_id:016x}"))?;
    fs::rename(&tmp, &path)?;
    fs::rename(old, new)
}

fn parse_hex(name: &str) -> Option<u64> {
    (name.len() == 16)
        .then(|| u64::from_str_radix(name, 16).ok())
        .flatten()
}

fn parse_turn(name: &str) -> Option<u32> {
    (name.len() == 8)
        .then(|| u32::from_str_radix(name, 16).ok())
        .flatten()
}

/// Sizes and names one match directory; a `.tmp` file a crash left behind
/// is deleted.
fn scan_match(dir: &Path, uuid: MatchId) -> io::Result<Stored> {
    let mut stored = Stored::new(uuid);
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let name = entry.file_name();
        let name = name.to_string_lossy();
        let path = entry.path();
        if entry.file_type()?.is_dir() {
            // As `disk_size` counts it when the directory is removed.
            let Some(metadata) = unless_gone(entry.metadata())? else {
                continue;
            };
            stored.bytes += allocated(&metadata);
            let Some(files) = unless_gone(fs::read_dir(&path))? else {
                continue;
            };
            for file in files {
                let file = file?;
                let file_name = file.file_name();
                let file_name = file_name.to_string_lossy();
                if file_name.ends_with(TMP_SUFFIX) {
                    let _ = fs::remove_file(file.path());
                    continue;
                }
                let Some(metadata) = unless_gone(file.metadata())? else {
                    continue;
                };
                stored.bytes += allocated(&metadata);
                match &*name {
                    SEGMENTS_DIR => {
                        if let Ok(index) = file_name.parse::<usize>() {
                            stored.segments = stored.segments.max(index + 1);
                        }
                    }
                    DATA_DIR => stored.data.extend(parse_hex(&file_name)),
                    SUMMARY_DIR => {
                        if let Some(turn) =
                            file_name.strip_suffix(BROTLI_SUFFIX).and_then(parse_turn)
                        {
                            stored.summaries.push(turn);
                        }
                    }
                    REPLAY_DIR if file_name == REPLAY_COMMANDS => stored.replay = true,
                    _ => {}
                }
            }
            continue;
        }
        if name.ends_with(TMP_SUFFIX) {
            let _ = fs::remove_file(&path);
            continue;
        }
        let Some(metadata) = unless_gone(entry.metadata())? else {
            continue;
        };
        stored.bytes += allocated(&metadata);
        let terrain = name
            .strip_prefix(TERRAIN_PREFIX)
            .map(|id| id.strip_suffix(BROTLI_SUFFIX).unwrap_or(id));
        if let Some(id) = terrain.and_then(parse_hex)
            && !stored.terrains.contains(&id)
        {
            stored.terrains.push(id);
        }
        if name == DATA_PACK_FILE {
            match crate::compress::pack_keys(&path) {
                Ok(hashes) => {
                    stored.data_packed = true;
                    stored.data.extend(hashes);
                }
                Err(error) => eprintln!("history: cannot read {}: {error}", path.display()),
            }
        }
        if name == SUMMARY_PACK_FILE {
            match crate::compress::pack_keys(&path) {
                Ok(turns) => {
                    stored.summaries_packed = true;
                    stored
                        .summaries
                        .extend(turns.into_iter().map(|turn| turn as u32));
                }
                Err(error) => eprintln!("history: cannot read {}: {error}", path.display()),
            }
        }
        if name == REPLAY_ZIP {
            stored.replay = true;
            stored.replay_zip = true;
        }
    }
    stored.data.sort_unstable();
    stored.data.dedup();
    stored.summaries.sort_unstable();
    stored.summaries.dedup();
    Ok(stored)
}

/// None for a file deleted between its listing and this call: a tool
/// cleaning the history while the server starts is not an error.
fn unless_gone<T>(result: io::Result<T>) -> io::Result<Option<T>> {
    match result {
        Ok(value) => Ok(Some(value)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

/// `1G`, `500M`, `64K` (binary) or plain bytes.
pub fn parse_size(text: &str) -> Option<u64> {
    let (digits, shift) = match text.chars().last()?.to_ascii_uppercase() {
        'K' => (&text[..text.len() - 1], 10),
        'M' => (&text[..text.len() - 1], 20),
        'G' => (&text[..text.len() - 1], 30),
        'T' => (&text[..text.len() - 1], 40),
        _ => (text, 0),
    };
    digits.parse::<u64>().ok()?.checked_mul(1 << shift)
}

/// The attributes in a replay log's `start` line.
fn start_attributes(line: &str) -> Option<serde_json::Value> {
    serde_json::from_str(line.trim_end().strip_prefix("start ")?).ok()
}

/// A replay's attributes may carry the engine's null gaia slot first in
/// `PlayerData`, which a setup is not opened with.
fn without_gaia(mut attributes: serde_json::Value) -> serde_json::Value {
    if let Some(players) = attributes["settings"]["PlayerData"].as_array_mut()
        && players.first().is_some_and(serde_json::Value::is_null)
    {
        players.remove(0);
    }
    attributes
}

/// A record from before the AI flag: the replay's start settings say which
/// slots had a bot; without a replay, whoever is not the host is taken for
/// one, since a hosted match is mostly the host against bots.
fn guess_ai(dir: &Path, meta: &mut Meta) {
    if meta.ai_known {
        return;
    }
    let bots: Option<Vec<bool>> = fs::File::open(dir.join(REPLAY_DIR).join(REPLAY_COMMANDS))
        .ok()
        .and_then(|file| {
            let mut first = String::new();
            std::io::BufReader::new(file).read_line(&mut first).ok()?;
            let start = start_attributes(&first)?;
            Some(
                start
                    .get("settings")?
                    .get("PlayerData")?
                    .as_array()?
                    .iter()
                    .map(|slot| {
                        slot.get("AI")
                            .and_then(|ai| ai.as_str())
                            .is_some_and(|ai| !ai.is_empty())
                    })
                    .collect(),
            )
        });
    let host = meta.host.clone();
    for (index, player) in meta.players.iter_mut().enumerate() {
        player.ai = match &bots {
            Some(bots) => bots.get(index).copied().unwrap_or(false),
            None => player.name != host,
        };
    }
}
