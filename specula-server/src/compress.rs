//! Recompresses a finished match's history at brotli 11 on a pool of
//! `--compress-workers` threads, so that only `id` and `meta.json` stay
//! plain on disk. The live encoder writes at brotli 5 with a flush per
//! turn, which is what a viewer needs while the match runs; once it has
//! ended nothing reads that granularity, and the space is the scarcer
//! resource.
//!
//! Every step can be repeated, so a server stopped mid-job redoes the match
//! at its next start (`meta.json` says `"packed": true` only once all of it
//! is done).
//!
//! A pack is one brotli stream of varint count, count x {u64 key LE,
//! varint length}, then the bodies in key order. The index comes first so
//! that a startup scan decodes only the head. `data.pack.br` holds a
//! match's `data/` files by hash, which are too small for the 4 KiB a file
//! takes on disk. `summary.pack.br` holds its statistics captures by turn,
//! decoded: each is a near copy of the one before, which a stream of them
//! all compresses about 8 times better than each on its own.

use std::collections::HashMap;
use std::collections::HashSet;
use std::collections::VecDeque;
use std::fs;
use std::io;
use std::io::ErrorKind;
use std::io::Read;
use std::io::Write;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::Condvar;
use std::sync::Mutex;
use std::time::SystemTime;

use crate::history::History;
use crate::view::BROTLI_BUFFER_BYTES;

/// Segments are decoded in the browser, one decoder per stream; a larger
/// window would cost each 4 MiB more for little gain on 30 s of turns.
const SEGMENT_WINDOW: u32 = 22;
/// Cap preallocation from an untrusted count so a corrupt header cannot ask
/// for an enormous index.
const MAX_INDEX_PREALLOC: u64 = 1 << 20;
/// Only the server reads the pack, and its files repeat across the match.
const PACK_WINDOW: u32 = 24;

/// The matches waiting for a worker, in order; one match is worked on by
/// one worker at a time.
pub struct Queue {
    jobs: Mutex<Jobs>,
    ready: Condvar,
}

#[derive(Default)]
struct Jobs {
    queued: VecDeque<u64>,
    running: HashSet<u64>,
}

impl Jobs {
    fn gauge(&self) {
        crate::metrics::compress_queue(self.queued.len(), self.running.len());
    }
}

impl Queue {
    /// A match that has just ended: its viewers are the likeliest to come
    /// back for it.
    pub fn push_front(&self, match_id: u64) {
        let mut jobs = self.jobs.lock().unwrap();
        if !jobs.queued.contains(&match_id) {
            jobs.queued.push_front(match_id);
            jobs.gauge();
            self.ready.notify_one();
        }
    }

    pub fn push_back(&self, match_id: u64) {
        let mut jobs = self.jobs.lock().unwrap();
        if !jobs.queued.contains(&match_id) {
            jobs.queued.push_back(match_id);
            jobs.gauge();
            self.ready.notify_one();
        }
    }

    fn take(&self) -> u64 {
        let mut jobs = self.jobs.lock().unwrap();
        loop {
            let free = jobs
                .queued
                .iter()
                .position(|match_id| !jobs.running.contains(match_id));
            if let Some(index) = free {
                let match_id = jobs.queued.remove(index).unwrap();
                jobs.running.insert(match_id);
                jobs.gauge();
                return match_id;
            }
            jobs = self.ready.wait(jobs).unwrap();
        }
    }

    fn done(&self, match_id: u64) {
        let mut jobs = self.jobs.lock().unwrap();
        jobs.running.remove(&match_id);
        jobs.gauge();
        drop(jobs);
        // A job for the same match may have been queued meanwhile.
        self.ready.notify_all();
    }
}

/// Starts the workers and queues every finished match not yet packed,
/// newest first. With no workers, nothing is recompressed.
pub fn start(workers: usize, history: &Arc<Mutex<History>>) {
    if workers == 0 {
        println!("history recompression off");
        return;
    }
    let queue = Arc::new(Queue {
        jobs: Mutex::new(Jobs::default()),
        ready: Condvar::new(),
    });
    let backlog = {
        let mut history = history.lock().unwrap();
        history.set_queue(Arc::clone(&queue));
        history.finished_unpacked()
    };
    println!(
        "history recompression: {workers} workers, {} matches queued",
        backlog.len()
    );
    for match_id in backlog {
        queue.push_back(match_id);
    }
    for index in 0..workers {
        let (queue, history) = (Arc::clone(&queue), Arc::clone(history));
        let spawned = std::thread::Builder::new()
            .name(format!("compress-{index}"))
            .spawn(move || {
                loop {
                    let match_id = queue.take();
                    match pack(&history, match_id) {
                        Ok(()) => crate::metrics::compress_done("ok"),
                        // Evicted meanwhile: the limit, not a fault.
                        Err(error) if error.to_string() == GONE => {
                            crate::metrics::compress_done("gone");
                        }
                        Err(error) => {
                            crate::metrics::compress_done("error");
                            eprintln!("cannot recompress match {match_id:016x}: {error}");
                        }
                    }
                    queue.done(match_id);
                }
            });
        if let Err(error) = spawned {
            eprintln!("cannot start a history recompression worker: {error}");
        }
    }
}

fn pack(history: &Mutex<History>, match_id: u64) -> io::Result<()> {
    let Some((dir, packed)) = history.lock().unwrap().pack_job(match_id) else {
        return Ok(());
    };
    let started = std::time::Instant::now();
    let before = history.lock().unwrap().match_bytes(match_id);
    if !packed {
        for sub in [crate::history::SEGMENTS_DIR, crate::history::DETAIL_DIR] {
            recompress_dir(history, match_id, &dir.join(sub), transcode_segment)?;
        }
        pack_data(history, match_id, &dir)?;
        pack_summaries(history, match_id, &dir)?;
        pack_terrains(history, match_id, &dir)?;
        pack_replay(history, match_id, &dir)?;
    }
    for name in [crate::history::TIMELINE_FILE, crate::history::CHAT_LOG_FILE] {
        pack_appended(history, match_id, name)?;
    }
    if !packed {
        history.lock().unwrap().set_packed(match_id)?;
        let after = history.lock().unwrap().match_bytes(match_id);
        crate::metrics::compress_took(started.elapsed());
        println!(
            "history: recompressed match {match_id:016x} in {:.1} s, {} -> {} bytes on disk",
            started.elapsed().as_secs_f32(),
            before.unwrap_or(0),
            after.unwrap_or(0)
        );
    }
    Ok(())
}

/// Rewrites every file of `dir` through `transcode`. A file that does not
/// decode is left as it is: it is served as stored either way.
fn recompress_dir(
    history: &Mutex<History>,
    match_id: u64,
    dir: &Path,
    transcode: impl Fn(&[u8]) -> io::Result<Vec<u8>>,
) -> io::Result<()> {
    let names = match fs::read_dir(dir) {
        Ok(entries) => entries
            .filter_map(|entry| entry.ok())
            .map(|entry| entry.path())
            .filter(|path| !path.to_string_lossy().ends_with(".tmp"))
            .collect::<Vec<_>>(),
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error),
    };
    for path in names {
        let bytes = fs::read(&path)?;
        let packed = match transcode(&bytes) {
            Ok(packed) => packed,
            Err(error) => {
                eprintln!("history: {} left as is: {error}", path.display());
                continue;
            }
        };
        if packed.len() >= bytes.len() {
            continue;
        }
        if !history.lock().unwrap().replace(match_id, &path, &packed)? {
            return Err(gone());
        }
    }
    Ok(())
}

/// varint n, n bytes of a brotli keyframe, then the frame's brotli stream
/// (none if the segment closed with no delta); the client reads any brotli
/// stream there, so only the encoding changes.
fn transcode_segment(bytes: &[u8]) -> io::Result<Vec<u8>> {
    let (length, used) = read_varint(bytes)?;
    let keyframe = bytes
        .get(used..used + length as usize)
        .ok_or_else(|| invalid("keyframe cut short"))?;
    let frame = &bytes[used + length as usize..];
    let keyframe = compress(&decompress(keyframe)?, SEGMENT_WINDOW);
    let mut out = Vec::new();
    write_varint(&mut out, keyframe.len() as u64);
    out.extend_from_slice(&keyframe);
    if !frame.is_empty() {
        out.extend_from_slice(&compress(&decompress(frame)?, SEGMENT_WINDOW));
    }
    Ok(out)
}

/// Gathers `data/` and any earlier pack into one new pack.
fn pack_data(history: &Mutex<History>, match_id: u64, dir: &Path) -> io::Result<()> {
    let data_dir = dir.join(crate::history::DATA_DIR);
    let pack_path = dir.join(crate::history::DATA_PACK_FILE);
    let mut entries = read_pack(&pack_path)?;
    let files = match fs::read_dir(&data_dir) {
        Ok(files) => files.collect::<io::Result<Vec<_>>>()?,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error),
    };
    let mut known: HashSet<u64> = entries.iter().map(|(hash, _)| *hash).collect();
    for file in files {
        let name = file.file_name();
        let Some(hash) = name
            .to_str()
            .filter(|name| name.len() == 16)
            .and_then(|name| u64::from_str_radix(name, 16).ok())
        else {
            continue;
        };
        if known.insert(hash) {
            entries.push((hash, fs::read(file.path())?));
        }
    }
    let packed = build_pack(&mut entries);
    let hashes = entries.iter().map(|(hash, _)| *hash).collect();
    if !history
        .lock()
        .unwrap()
        .replace_data(match_id, &packed, hashes)?
    {
        return Err(gone());
    }
    Ok(())
}

/// Gathers `summary/` and any earlier pack into one new pack, decoded.
fn pack_summaries(history: &Mutex<History>, match_id: u64, dir: &Path) -> io::Result<()> {
    let summary_dir = dir.join(crate::history::SUMMARY_DIR);
    let mut entries = read_pack(&dir.join(crate::history::SUMMARY_PACK_FILE))?;
    let files = match fs::read_dir(&summary_dir) {
        Ok(files) => files.collect::<io::Result<Vec<_>>>()?,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error),
    };
    let mut known: HashSet<u64> = entries.iter().map(|(turn, _)| *turn).collect();
    for file in files {
        let name = file.file_name();
        let Some(turn) = name
            .to_str()
            .and_then(|name| name.strip_suffix(crate::history::BROTLI_SUFFIX))
            .filter(|turn| turn.len() == 8)
            .and_then(|turn| u32::from_str_radix(turn, 16).ok())
        else {
            continue;
        };
        if known.insert(u64::from(turn)) {
            entries.push((u64::from(turn), decompress(&fs::read(file.path())?)?));
        }
    }
    let packed = build_pack(&mut entries);
    let turns = entries.iter().map(|(turn, _)| *turn as u32).collect();
    if !history
        .lock()
        .unwrap()
        .replace_summaries(match_id, &packed, turns)?
    {
        return Err(gone());
    }
    Ok(())
}

/// A pack's entries; none if there is no pack.
fn read_pack(path: &Path) -> io::Result<Vec<(u64, Vec<u8>)>> {
    match fs::read(path) {
        Ok(bytes) => {
            let pack = Pack::parse(&decompress(&bytes)?)?;
            Ok(pack
                .index
                .iter()
                .map(|(key, range)| (*key, pack.bytes[range.0..range.1].to_vec()))
                .collect())
        }
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(Vec::new()),
        Err(error) => Err(error),
    }
}

/// Sorted by key so that a summary follows the one it is most like, and
/// data files of a kind sit together.
fn build_pack(entries: &mut [(u64, Vec<u8>)]) -> Vec<u8> {
    entries.sort_by_key(|(key, _)| *key);
    let mut raw = Vec::new();
    write_varint(&mut raw, entries.len() as u64);
    for (key, body) in entries.iter() {
        raw.extend_from_slice(&key.to_le_bytes());
        write_varint(&mut raw, body.len() as u64);
    }
    for (_, body) in entries.iter() {
        raw.extend_from_slice(body);
    }
    compress(&raw, PACK_WINDOW)
}

/// Drops each terrain's plain file once its brotli copy is there.
fn pack_terrains(history: &Mutex<History>, match_id: u64, dir: &Path) -> io::Result<()> {
    for entry in fs::read_dir(dir)? {
        let path = entry?.path();
        let name = path
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("");
        let Some(id) = name.strip_prefix(crate::history::TERRAIN_PREFIX) else {
            continue;
        };
        if id.len() != 16 {
            continue;
        }
        let brotli = with_suffix(&path);
        if !brotli.is_file() {
            let packed = compress(&fs::read(&path)?, SEGMENT_WINDOW);
            if !history
                .lock()
                .unwrap()
                .replace(match_id, &brotli, &packed)?
            {
                return Err(gone());
            }
        }
        history.lock().unwrap().remove_path(match_id, &path)?;
    }
    Ok(())
}

/// A replay stored before the zip was: zipped once, and its files dropped.
fn pack_replay(history: &Mutex<History>, match_id: u64, dir: &Path) -> io::Result<()> {
    let replay_dir = dir.join(crate::history::REPLAY_DIR);
    let Ok(commands) = fs::read(replay_dir.join(crate::history::REPLAY_COMMANDS)) else {
        return Ok(());
    };
    let mut files = vec![(crate::history::REPLAY_COMMANDS, commands)];
    if let Ok(metadata) = fs::read(replay_dir.join(crate::history::REPLAY_METADATA)) {
        files.push((crate::history::REPLAY_METADATA, metadata));
    }
    let Some(uuid) = history.lock().unwrap().uuid_of(match_id) else {
        return Err(gone());
    };
    // Match ids are nanoseconds since the epoch.
    let started_ms = match_id / 1_000_000;
    let folder = crate::replay_zip::folder_name(started_ms, &uuid.to_string());
    let zip = crate::replay_zip::build(&folder, &files, started_ms / 1000)?;
    let mut history = history.lock().unwrap();
    if !history.replace_replay_zip(match_id, &zip)? {
        return Err(gone());
    }
    history.remove_path(match_id, &replay_dir)
}

/// Moves the lines appended to `name` into its brotli copy. Under the
/// history's lock, since a line may be appended meanwhile; these files are
/// small.
fn pack_appended(history: &Mutex<History>, match_id: u64, name: &str) -> io::Result<()> {
    let mut history = history.lock().unwrap();
    let Some(dir) = history.match_dir(match_id) else {
        return Err(gone());
    };
    let plain = dir.join(name);
    let lines = match fs::read(&plain) {
        Ok(lines) => lines,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error),
    };
    let brotli = with_suffix(&plain);
    let earlier = match fs::read(&brotli) {
        Ok(bytes) => decompress(&bytes)?,
        Err(error) if error.kind() == ErrorKind::NotFound => Vec::new(),
        Err(error) => return Err(error),
    };
    // A copy made before this pool, at the match's end, was of the plain
    // file then, which has only grown since; a copy made here holds the
    // lines before the plain file's.
    let mut all = if lines.starts_with(&earlier) {
        lines
    } else {
        let mut all = earlier;
        all.extend_from_slice(&lines);
        all
    };
    // A last line cut short by a crash would be read as whole once in the
    // middle of the file.
    if let Some(end) = all.iter().rposition(|byte| *byte == b'\n') {
        all.truncate(end + 1);
    } else {
        all.clear();
    }
    history.replace(match_id, &brotli, &compress(&all, SEGMENT_WINDOW))?;
    history.remove_path(match_id, &plain)
}

fn with_suffix(path: &Path) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(crate::history::BROTLI_SUFFIX);
    name.into()
}

const GONE: &str = "match deleted while recompressed";

fn gone() -> io::Error {
    io::Error::new(ErrorKind::NotFound, GONE)
}

fn invalid(message: &'static str) -> io::Error {
    io::Error::new(ErrorKind::InvalidData, message)
}

pub fn compress(bytes: &[u8], window: u32) -> Vec<u8> {
    compress_at(
        bytes,
        crate::config::tuning().history.compress_quality,
        window,
    )
}

fn compress_at(bytes: &[u8], quality: u32, window: u32) -> Vec<u8> {
    let mut writer =
        brotli::CompressorWriter::new(Vec::new(), BROTLI_BUFFER_BYTES, quality, window);
    // Writing to a Vec cannot fail.
    writer.write_all(bytes).unwrap();
    writer.into_inner()
}

pub fn decompress(bytes: &[u8]) -> io::Result<Vec<u8>> {
    let mut out = Vec::new();
    brotli::Decompressor::new(bytes, BROTLI_BUFFER_BYTES).read_to_end(&mut out)?;
    Ok(out)
}

fn write_varint(out: &mut Vec<u8>, mut value: u64) {
    while value >= 0x80 {
        out.push(value as u8 | 0x80);
        value >>= 7;
    }
    out.push(value as u8);
}

/// The value and the bytes it took.
fn read_varint(bytes: &[u8]) -> io::Result<(u64, usize)> {
    let mut value = 0u64;
    for (index, byte) in bytes.iter().enumerate().take(10) {
        value |= u64::from(byte & 0x7f) << (7 * index);
        if byte & 0x80 == 0 {
            return Ok((value, index + 1));
        }
    }
    Err(invalid("bad varint"))
}

fn read_varint_from(reader: &mut impl Read) -> io::Result<u64> {
    let mut value = 0u64;
    for index in 0..10 {
        let mut byte = [0u8];
        reader.read_exact(&mut byte)?;
        value |= u64::from(byte[0] & 0x7f) << (7 * index);
        if byte[0] & 0x80 == 0 {
            return Ok(value);
        }
    }
    Err(invalid("bad varint"))
}

/// The keys a pack holds, decoding only its index.
pub fn pack_keys(path: &Path) -> io::Result<Vec<u64>> {
    let mut reader = brotli::Decompressor::new(fs::File::open(path)?, BROTLI_BUFFER_BYTES);
    Ok(read_index(&mut reader)?
        .into_iter()
        .map(|(key, _)| key)
        .collect())
}

fn read_index(reader: &mut impl Read) -> io::Result<Vec<(u64, u64)>> {
    let count = read_varint_from(reader)?;
    let mut index = Vec::with_capacity(count.min(MAX_INDEX_PREALLOC) as usize);
    for _ in 0..count {
        let mut key = [0u8; 8];
        reader.read_exact(&mut key)?;
        index.push((u64::from_le_bytes(key), read_varint_from(reader)?));
    }
    Ok(index)
}

type SummaryKey = (PathBuf, u64, Option<SystemTime>, u32);

static SUMMARIES: Mutex<Vec<(SummaryKey, Arc<[u8]>)>> = Mutex::new(Vec::new());

/// The capture of `turn` from a summary pack, brotli as served. The pack
/// decodes to about 100 MB for a long match, so it is streamed up to the
/// capture rather than held; that takes well under 0.1 s.
pub fn summary_entry(path: &Path, turn: u32) -> Option<Arc<[u8]>> {
    let metadata = fs::metadata(path).ok()?;
    let key = (
        path.to_path_buf(),
        metadata.len(),
        metadata.modified().ok(),
        turn,
    );
    {
        let mut cache = SUMMARIES.lock().unwrap();
        if let Some(at) = cache.iter().position(|(known, _)| *known == key) {
            let entry = cache.remove(at);
            let bytes = Arc::clone(&entry.1);
            cache.push(entry);
            crate::metrics::cache("summary", true);
            return Some(bytes);
        }
    }
    crate::metrics::cache("summary", false);
    let mut reader = brotli::Decompressor::new(fs::File::open(path).ok()?, BROTLI_BUFFER_BYTES);
    let index = read_index(&mut reader).ok()?;
    let mut skip = 0u64;
    let mut length = None;
    for (known, size) in index {
        if known == u64::from(turn) {
            length = Some(size);
            break;
        }
        skip += size;
    }
    let length = length?;
    io::copy(&mut (&mut reader).take(skip), &mut io::sink()).ok()?;
    let mut raw = Vec::with_capacity(length as usize);
    (&mut reader).take(length).read_to_end(&mut raw).ok()?;
    if raw.len() as u64 != length {
        return None;
    }
    let bytes: Arc<[u8]> = compress_at(
        &raw,
        crate::config::tuning().history.serve_quality,
        SEGMENT_WINDOW,
    )
    .into();
    let mut cache = SUMMARIES.lock().unwrap();
    if cache.len() >= crate::config::tuning().history.summary_cache {
        cache.remove(0);
    }
    cache.push((key, Arc::clone(&bytes)));
    Some(bytes)
}

struct Pack {
    bytes: Vec<u8>,
    /// By hash, the body's range in `bytes`.
    index: HashMap<u64, (usize, usize)>,
}

impl Pack {
    fn parse(raw: &[u8]) -> io::Result<Pack> {
        let (count, mut at) = read_varint(raw)?;
        let mut lengths = Vec::with_capacity(count.min(MAX_INDEX_PREALLOC) as usize);
        for _ in 0..count {
            let hash = raw
                .get(at..at + 8)
                .ok_or_else(|| invalid("pack index cut short"))?;
            let hash = u64::from_le_bytes(hash.try_into().unwrap());
            let (length, used) = read_varint(&raw[at + 8..])?;
            at += 8 + used;
            lengths.push((hash, length as usize));
        }
        let mut index = HashMap::with_capacity(lengths.len());
        for (hash, length) in lengths {
            if at + length > raw.len() {
                return Err(invalid("pack body cut short"));
            }
            index.insert(hash, (at, at + length));
            at += length;
        }
        Ok(Pack {
            bytes: raw.to_vec(),
            index,
        })
    }
}

/// Keyed by path, size and mtime: a pack is rewritten when lines are
/// merged in, under the same name.
type PackKey = (PathBuf, u64, Option<SystemTime>);

static PACKS: Mutex<Vec<(PackKey, Arc<Pack>)>> = Mutex::new(Vec::new());

/// One file of a pack, decoding the pack unless it was decoded lately.
pub fn pack_entry(path: &Path, hash: u64) -> Option<Arc<[u8]>> {
    let metadata = fs::metadata(path).ok()?;
    let key = (path.to_path_buf(), metadata.len(), metadata.modified().ok());
    let cached = {
        let mut packs = PACKS.lock().unwrap();
        packs.iter().position(|(known, _)| *known == key).map(|at| {
            // Most recently used last.
            let entry = packs.remove(at);
            let pack = Arc::clone(&entry.1);
            packs.push(entry);
            pack
        })
    };
    crate::metrics::cache("pack", cached.is_some());
    let pack = match cached {
        Some(pack) => pack,
        None => {
            let pack = Arc::new(Pack::parse(&decompress(&fs::read(path).ok()?).ok()?).ok()?);
            let mut packs = PACKS.lock().unwrap();
            packs.retain(|(known, _)| known.0 != key.0);
            if packs.len() >= crate::config::tuning().history.pack_cache {
                packs.remove(0);
            }
            packs.push((key, Arc::clone(&pack)));
            pack
        }
    };
    let (start, end) = *pack.index.get(&hash)?;
    Some(pack.bytes[start..end].into())
}
