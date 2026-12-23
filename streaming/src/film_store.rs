//! The Film Store: the pieces of films that are here, on disk or waiting in memory to be
//! written, and the room there is for more.
//!
//! A film being open or closed makes no difference to its files (`film_file`): what arrived once
//! is there the next time. Films nobody has open give up their room when it is needed, the one
//! unused for longest first, its scrub picture bytes before anything watched.

use crate::film_file::{self, FilmFile, KeptFor};
use crate::pieces::{Held, Piece, PIECE};
use crate::streamer::{Shared, State};
use std::collections::{HashMap, HashSet};
use std::fs::{self, File};
use std::io;
use std::os::unix::fs::{FileExt, MetadataExt};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant, SystemTime};

/// What is written is made durable at least this often, and after this many pieces.
const SYNC_EVERY: Duration = Duration::from_secs(2);
const SYNC_PIECES: u32 = 64;
/// After the disk failed or ran out, films stay in memory this long before it is tried again.
const DISK_REST: Duration = Duration::from_secs(30);
/// With less room than this on the disk (64 MB), films play from memory.
const WORTH_WRITING: i64 = 256;
/// Parts of pieces kept after their downloads ended early, for each film.
const PARTS_KEPT: usize = 8;
/// A closed film keeps this much of its start and end when its scrub pictures go: opening it
/// again reads those.
const KEEP_HEAD: u64 = 4 << 20;
const KEEP_TAIL: u64 = 2 << 20;

/// A film's files.
pub(crate) struct Disk {
    map: Mutex<FilmFile>,
    /// The bytes themselves, read without waiting on the map.
    data: File,
}

impl Disk {
    fn map(&self) -> MutexGuard<'_, FilmFile> {
        self.map.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// Reads from byte `at` on. Every piece `buf` reaches into must be there.
    pub fn read(&self, at: u64, buf: &mut [u8]) -> io::Result<()> {
        self.data.read_exact_at(buf, at)
    }
}

/// A piece still arriving.
struct Part {
    bytes: Vec<u8>,
    /// When some of it came last.
    came: Instant,
}

/// The pieces of one open film.
pub(crate) struct Pieces {
    len: u64,
    /// Everything readable: on disk or in memory.
    pub held: Held,
    pub on_disk: Held,
    pub in_memory: Held,
    memory: HashMap<Piece, Arc<Vec<u8>>>,
    /// Pieces still arriving, readable as they grow.
    arriving: HashMap<Piece, Part>,
    /// Fetched only for scrub pictures, so the first to go once the film is closed.
    for_pictures: Held,
    watched_too: Vec<Piece>,
    to_drop: Vec<Piece>,
    /// Counts drops: a disk read that spans one is done again.
    pub drops: u64,
    pub disk: Option<Arc<Disk>>,
    unsynced: u32,
    synced: Instant,
}

impl Pieces {
    pub fn new(len: u64, disk: Option<FilmFile>) -> Pieces {
        let count = len.div_ceil(PIECE) as Piece;
        let (mut on_disk, mut for_pictures) = (Held::none(count), Held::none(count));
        let disk = disk.and_then(|f| {
            let data = f.data_file().try_clone().ok()?;
            for (i, &what) in f.raw_states().iter().enumerate() {
                if what != 0 {
                    on_disk.add(i as Piece);
                }
                if what == KeptFor::Pictures as u8 {
                    for_pictures.add(i as Piece);
                }
            }
            let map = Mutex::new(f);
            Some(Arc::new(Disk { map, data }))
        });
        Pieces {
            len,
            held: on_disk.clone(),
            on_disk,
            in_memory: Held::none(count),
            memory: HashMap::new(),
            arriving: HashMap::new(),
            for_pictures,
            watched_too: Vec::new(),
            to_drop: Vec::new(),
            drops: 0,
            disk,
            unsynced: 0,
            synced: Instant::now(),
        }
    }

    pub fn len_of(&self, piece: Piece) -> u64 {
        (self.len - piece as u64 * PIECE).min(PIECE)
    }

    pub fn disk_bytes(&self) -> u64 {
        let all = self.on_disk.count() as u64 * PIECE;
        // The film's last piece is seldom a whole one.
        match self.on_disk.len().checked_sub(1) {
            Some(last) if self.on_disk.has(last) => all - PIECE + self.len_of(last),
            _ => all,
        }
    }

    /// Whole pieces and the parts of pieces, on their way or left lying.
    pub fn memory_bytes(&self) -> u64 {
        let parts = self.arriving.values().map(|p| p.bytes.len() as u64);
        self.in_memory.count() as u64 * PIECE + parts.sum::<u64>()
    }

    /// Lets go of parts whose downloads ended early, but for the last few: those are likely to
    /// be gone on with. `coming` says which pieces are being brought. Returns the bytes in the
    /// parts left lying.
    pub fn tidy_parts(&mut self, coming: impl Fn(Piece) -> bool) -> u64 {
        let lying = self.arriving.iter().filter(|(p, _)| !coming(**p));
        let mut lying: Vec<_> = lying
            .map(|(&p, part)| (part.came, p, part.bytes.len() as u64))
            .collect();
        lying.sort_unstable_by(|a, b| b.cmp(a));
        for (_, piece, _) in lying.drain(lying.len().min(PARTS_KEPT)..) {
            self.arriving.remove(&piece);
        }
        lying.iter().map(|(_, _, bytes)| bytes).sum()
    }

    /// How much of a piece has arrived.
    pub fn arrived(&self, piece: Piece) -> u64 {
        let part = self.arriving.get(&piece);
        part.map_or(0, |p| p.bytes.len() as u64)
    }

    /// Copies what memory has at byte `at`: a whole piece, or one still arriving.
    pub fn read_memory(&self, at: u64, buf: &mut [u8]) -> usize {
        let piece = (at / PIECE) as Piece;
        let from = (at % PIECE) as usize;
        let whole = self.memory.get(&piece).map(|b| b.as_slice());
        let part = || self.arriving.get(&piece).map(|p| p.bytes.as_slice());
        let Some(have) = whole.or_else(part).and_then(|b| b.get(from..)) else {
            return 0;
        };
        let n = have.len().min(buf.len());
        buf[..n].copy_from_slice(&have[..n]);
        n
    }

    /// Someone watched this piece: it is no longer there only for a picture.
    pub fn watched(&mut self, piece: Piece) {
        if self.for_pictures.has(piece) {
            self.for_pictures.remove(piece);
            if self.on_disk.has(piece) {
                self.watched_too.push(piece);
            }
        }
    }

    /// Bytes that came for byte `at` on. What is already here (another connection was faster)
    /// is passed over. True when a piece became whole.
    pub fn take(&mut self, mut at: u64, mut bytes: &[u8], picture: bool) -> bool {
        let mut whole = false;
        while !bytes.is_empty() {
            let piece = (at / PIECE) as Piece;
            let from = at % PIECE;
            let n = ((self.len_of(piece) - from) as usize).min(bytes.len());
            if !self.held.has(piece) {
                let came = Instant::now();
                let part = self.arriving.entry(piece).or_insert_with(|| Part {
                    bytes: Vec::new(),
                    came,
                });
                let have = part.bytes.len() as u64;
                if (from..from + n as u64).contains(&have) {
                    part.bytes
                        .extend_from_slice(&bytes[(have - from) as usize..n]);
                    part.came = came;
                }
                if self.arrived(piece) == self.len_of(piece) {
                    let part = self.arriving.remove(&piece);
                    let bytes = part.map(|p| p.bytes).unwrap_or_default();
                    self.memory.insert(piece, Arc::new(bytes));
                    self.in_memory.add(piece);
                    self.held.add(piece);
                    if picture {
                        self.for_pictures.add(piece);
                    }
                    whole = true;
                }
            }
            at += n as u64;
            bytes = &bytes[n..];
        }
        whole
    }

    pub fn drop_piece(&mut self, piece: Piece) {
        self.held.remove(piece);
        self.for_pictures.remove(piece);
        self.memory.remove(&piece);
        self.in_memory.remove(piece);
        if self.on_disk.has(piece) {
            self.on_disk.remove(piece);
            self.drops += 1;
            self.to_drop.push(piece);
        }
    }

    /// A piece the disk could not give back: fetch it again.
    pub fn lost(&mut self, piece: Piece) {
        if self.on_disk.has(piece) {
            self.on_disk.remove(piece);
            if !self.in_memory.has(piece) {
                self.held.remove(piece);
            }
            self.to_drop.push(piece);
        }
    }
}

/// A film on disk that nobody has open.
pub(crate) struct Closed {
    pub stem: String,
    pub bytes: u64,
    pub used: SystemTime,
    /// Its scrub picture bytes are gone already.
    stripped: bool,
}

/// All films' room.
pub(crate) struct Room {
    pub dir: Option<PathBuf>,
    /// A dropped piece gives its room back at once. Not on every system.
    pub punch: bool,
    pub closed: Vec<Closed>,
    /// Files being opened, trimmed or deleted right now without the lock.
    pub busy: HashSet<String>,
    /// The disk failed or was full: what comes stays in memory until then.
    pub resting_until: Option<Instant>,
    pub trouble: Option<String>,
    free: (Option<Instant>, u64),
}

impl Room {
    pub fn new(dir: Option<&Path>) -> Room {
        let dir = dir.filter(|d| fs::create_dir_all(d).is_ok() && writable(d));
        Room {
            punch: dir.is_some_and(film_file::probe_punch_hole),
            closed: dir.map(scan).unwrap_or_default(),
            dir: dir.map(Path::to_path_buf),
            busy: HashSet::new(),
            resting_until: None,
            trouble: None,
            free: (None, 0),
        }
    }

    pub fn closed_bytes(&self) -> u64 {
        self.closed.iter().map(|c| c.bytes).sum()
    }

    /// Free space on the disk, asked at most once a second.
    pub fn free(&mut self) -> u64 {
        if self
            .free
            .0
            .is_none_or(|t| t.elapsed() > Duration::from_secs(1))
        {
            let dir = self.dir.as_deref();
            let free = dir.and_then(film_file::free_space).unwrap_or(u64::MAX);
            self.free = (Some(Instant::now()), free);
        }
        self.free.1
    }
}

/// Room for more pieces.
pub(crate) struct Space {
    /// Without dropping anything.
    pub free: i64,
    /// What films nobody has open would give back.
    pub closed: i64,
    /// Pieces go to disk. Otherwise they wait in memory, and there is little of that.
    pub on_disk: bool,
}

/// Bytes on disk of the open films that are only passing through: what is kept for good
/// doesn't count.
fn passing(s: &State) -> u64 {
    let films = s.films.values().filter(|f| !f.kept);
    films.map(|f| f.pieces.disk_bytes()).sum()
}

/// How much room there is now, in pieces.
pub(crate) fn space(shared: &Shared, s: &mut State) -> Space {
    let pieces = |bytes: u64| (bytes / PIECE) as i64;
    let jobs = &s.jobs;
    let mut lying = 0;
    let mut in_memory = 0;
    for (id, f) in &mut s.films {
        let coming = |p| jobs.iter().any(|j| j.film == *id && j.pieces.contains(&p));
        lying += f.pieces.tidy_parts(coming);
        in_memory += f.pieces.in_memory.count() as i64;
    }
    // What is on its way the Planner counts itself.
    in_memory += lying.div_ceil(PIECE) as i64;
    let resting = s.room.resting_until.is_some_and(|t| Instant::now() < t);
    let open: u64 = passing(s);
    if s.room.dir.is_some() && !resting {
        let closed = s.room.closed_bytes();
        let budget = pieces(shared.cfg.max_bytes) - pieces(open + closed);
        let disk = pieces(s.room.free()) - pieces(shared.cfg.min_free_bytes);
        let free = budget.min(disk) - in_memory;
        let loose = if s.room.punch { pieces(open) } else { 0 };
        if free + pieces(closed) + loose >= WORTH_WRITING {
            return Space {
                free,
                closed: pieces(closed),
                on_disk: true,
            };
        }
    }
    Space {
        free: pieces(shared.cfg.memory as u64).max(16) - in_memory,
        closed: 0,
        on_disk: false,
    }
}

enum Job {
    Drop(u64, Arc<Disk>, Vec<Piece>, bool),
    Write(u64, Arc<Disk>, Piece, Arc<Vec<u8>>, KeptFor),
    Sync(u64, Arc<Disk>, Vec<Piece>),
    /// The files of a film that was deleted while it was open.
    Delete(PathBuf, Closed),
}

/// The writer: copies arrived pieces to disk, drops what the Planner gave up, and lets a
/// closed film go once everything of it is written. It ends when no film is open.
pub(crate) fn writer(shared: Arc<Shared>) {
    loop {
        let job = {
            let mut s = shared.lock();
            loop {
                if let Some(job) = next_job(&shared, &mut s) {
                    break job;
                }
                if s.films.is_empty() {
                    s.writing = false;
                    return;
                }
                let wait = Duration::from_millis(500);
                s = shared.wait(&shared.write, s, wait);
            }
        };
        match job {
            Job::Drop(id, disk, pieces, punch) => {
                let idx: Vec<u64> = pieces.iter().map(|&p| p as u64).collect();
                let done = disk.map().evict_many(&idx, punch);
                let mut s = shared.lock();
                s.room.free.0 = None;
                if let Err(e) = done {
                    disk_failed(&mut s, id, &e);
                }
            }
            Job::Write(id, disk, piece, bytes, what) => {
                let done = match make_room(&shared, id, bytes.len() as u64) {
                    true => disk.map().write(piece as u64, &bytes, what),
                    false => Err(io::Error::other("it is full")),
                };
                let mut s = shared.lock();
                if let Err(e) = done {
                    disk_failed(&mut s, id, &e);
                } else if let Some(f) = s.films.get_mut(&id) {
                    let p = &mut f.pieces;
                    if p.memory.get(&piece).is_some_and(|b| Arc::ptr_eq(b, &bytes)) {
                        p.memory.remove(&piece);
                        p.in_memory.remove(piece);
                        p.on_disk.add(piece);
                        p.unsynced += 1;
                    } else {
                        // Dropped while it was being written.
                        p.to_drop.push(piece);
                    }
                }
            }
            Job::Delete(dir, film) => {
                let done = remove_files(&dir, &film.stem);
                let mut s = shared.lock();
                s.room.busy.remove(&film.stem);
                s.room.free.0 = None;
                if done.is_err() {
                    s.room.closed.push(film);
                }
            }
            Job::Sync(id, disk, watched) => {
                let done = {
                    let mut map = disk.map();
                    for p in watched {
                        map.keep_for(p as u64, KeptFor::Watching);
                    }
                    map.checkpoint()
                };
                if let Err(e) = done {
                    disk_failed(&mut shared.lock(), id, &e);
                }
            }
        }
        shared.arrived.notify_all();
    }
}

fn next_job(shared: &Shared, s: &mut State) -> Option<Job> {
    let resting = s.room.resting_until.is_some_and(|t| Instant::now() < t);
    let punch = s.room.punch;
    let mut over = Vec::new();
    for (&id, f) in s.films.iter_mut() {
        if f.gone {
            if f.handles == 0 {
                over.push(id);
            }
            continue;
        }
        let p = &mut f.pieces;
        if let Some(disk) = p.disk.clone() {
            if !p.to_drop.is_empty() {
                return Some(Job::Drop(id, disk, std::mem::take(&mut p.to_drop), punch));
            }
            let changed = p.unsynced > 0 || !p.watched_too.is_empty();
            let due = p.unsynced >= SYNC_PIECES
                || p.synced.elapsed() >= SYNC_EVERY
                || (f.handles == 0 && p.in_memory.is_empty());
            if changed && due {
                p.unsynced = 0;
                p.synced = Instant::now();
                return Some(Job::Sync(id, disk, std::mem::take(&mut p.watched_too)));
            }
            let next = p.in_memory.first().filter(|_| !resting);
            if let Some((piece, bytes)) = next.and_then(|n| Some((n, p.memory.get(&n)?))) {
                let what = match p.for_pictures.has(piece) {
                    true => KeptFor::Pictures,
                    false => KeptFor::Watching,
                };
                return Some(Job::Write(id, disk, piece, bytes.clone(), what));
            }
        }
        if f.handles == 0 {
            over.push(id);
        }
    }
    for id in over {
        let Some(f) = s.films.remove(&id) else {
            continue;
        };
        if let Some(disk) = &f.pieces.disk {
            let closed = Closed {
                stem: f.key.file_stem(),
                bytes: f.pieces.disk_bytes(),
                used: SystemTime::now(),
                stripped: false,
            };
            if let Some(dir) = s.room.dir.clone().filter(|_| f.gone) {
                s.room.busy.insert(closed.stem.clone());
                return Some(Job::Delete(dir, closed));
            }
            disk.map().touch();
            s.room.closed.push(closed);
        }
        shared.arrived.notify_all();
    }
    None
}

fn disk_failed(s: &mut State, id: u64, e: &io::Error) {
    s.room.resting_until = Some(Instant::now() + DISK_REST);
    s.room.trouble = Some(e.to_string());
    let clock = s.clock();
    if let Some(f) = s.films.get_mut(&id) {
        let text = format!("the disk: {e}; playing on from memory");
        f.journal.note(clock, crate::journal::Kind::Trouble, text);
    }
    s.ask = true;
}

/// Lets go of films nobody has open until `need` more bytes of film `id` fit. False when
/// that's not enough. What is kept for good only has to fit on the disk.
fn make_room(shared: &Shared, id: u64, need: u64) -> bool {
    loop {
        let (dir, stem, strip) = {
            let mut s = shared.lock();
            let total = passing(&s) + s.room.closed_bytes();
            let kept = s.films.get(&id).is_some_and(|f| f.kept);
            let fits = (kept || total + need <= shared.cfg.max_bytes)
                && s.room.free() >= need + shared.cfg.min_free_bytes;
            if fits {
                return true;
            }
            let punch = s.room.punch;
            let s = &mut *s;
            let busy = &s.room.busy;
            let oldest = s
                .room
                .closed
                .iter_mut()
                .filter(|c| !busy.contains(&c.stem))
                .min_by_key(|c| (c.stripped || !punch, c.used));
            let Some(c) = oldest else { return false };
            let strip = punch && !c.stripped;
            c.stripped = true;
            let stem = c.stem.clone();
            if !strip {
                s.room.closed.retain(|c| c.stem != stem);
            }
            s.room.busy.insert(stem.clone());
            (s.room.dir.clone().unwrap_or_default(), stem, strip)
        };
        let data = dir.join(format!("{stem}.data"));
        if strip {
            let size = PIECE as usize;
            let _ = film_file::strip_closed(&dir, &stem, size, KEEP_HEAD, KEEP_TAIL);
        } else {
            let _ = remove_files(&dir, &stem);
        }
        let left = fs::metadata(&data).map_or(0, |m| m.blocks() * 512);
        let mut s = shared.lock();
        s.room.free.0 = None;
        s.room.busy.remove(&stem);
        if let Some(c) = s.room.closed.iter_mut().find(|c| c.stem == stem) {
            c.bytes = left;
        }
        drop(s);
        shared.arrived.notify_all();
    }
}

/// Deletes a closed film's files. True if there were any.
pub(crate) fn remove_files(dir: &Path, stem: &str) -> io::Result<bool> {
    let mut removed = false;
    for ext in ["map", "data"] {
        match fs::remove_file(dir.join(format!("{stem}.{ext}"))) {
            Ok(()) => removed = true,
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }
    }
    Ok(removed)
}

/// Moves a closed film's bytes to `to`, when all of them are here.
pub(crate) fn move_out(dir: &Path, key: &film_file::CacheKey, to: &Path) -> io::Result<bool> {
    let film = FilmFile::open(dir, key, PIECE as usize)?;
    if film.present() != film.pieces() {
        return Ok(false);
    }
    film.data_file().sync_all()?;
    let (data, map) = (
        film.data_path().to_path_buf(),
        film.map_path().to_path_buf(),
    );
    drop(film);
    if fs::rename(&data, to).is_err() {
        // Another disk.
        let copied = fs::copy(&data, to).and_then(|_| File::open(to)?.sync_all());
        if let Err(e) = copied {
            let _ = fs::remove_file(to);
            return Err(e);
        }
        fs::remove_file(&data)?;
    }
    let _ = fs::remove_file(map);
    Ok(true)
}

/// Can files be made in `dir`?
fn writable(dir: &Path) -> bool {
    let p = dir.join(format!(".write-probe-{}", std::process::id()));
    File::create_new(&p).is_ok() && fs::remove_file(&p).is_ok()
}

/// The films already in `dir`, tidying leftovers of a crash on the way.
fn scan(dir: &Path) -> Vec<Closed> {
    let mut out: Vec<Closed> = Vec::new();
    let Ok(entries) = fs::read_dir(dir) else {
        return out;
    };
    let mut maps = Vec::new();
    for e in entries.flatten() {
        let name = e.file_name().to_string_lossy().into_owned();
        // A configured folder can also hold files that aren't ours.
        let hash = name
            .strip_prefix("mc2-")
            .and_then(|n| n.rsplit_once('-'))
            .and_then(|(_, digest)| digest.split_once('.'))
            .map(|(hash, _)| hash);
        let ours = hash.is_some_and(|h| h.len() == 16 && h.bytes().all(|b| b.is_ascii_hexdigit()));
        if !ours || !e.file_type().is_ok_and(|t| t.is_file()) {
            continue;
        }
        if name.ends_with(".map.tmp") {
            let _ = fs::remove_file(e.path());
        } else if let Some(stem) = name.strip_suffix(".data") {
            let Ok(md) = e.metadata() else { continue };
            let used = fs::metadata(dir.join(format!("{stem}.map")))
                .and_then(|m| m.modified())
                .or_else(|_| md.modified())
                .unwrap_or(SystemTime::UNIX_EPOCH);
            out.push(Closed {
                stem: stem.to_string(),
                bytes: md.blocks() * 512,
                used,
                stripped: false,
            });
        } else if let Some(stem) = name.strip_suffix(".map") {
            maps.push(stem.to_string());
        }
    }
    for stem in maps {
        if !out.iter().any(|c| c.stem == stem) {
            let _ = fs::remove_file(dir.join(format!("{stem}.map")));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parts_left_lying_are_counted_and_only_the_last_few_stay() {
        let mut pieces = Pieces::new(100 * PIECE, None);
        for piece in 0..20 {
            pieces.take(piece * PIECE, &[7; 1000], false);
        }
        assert_eq!(pieces.memory_bytes(), 20_000);
        // One is being brought, and goes on where it was.
        let lying = pieces.tidy_parts(|p| p == 3);
        assert_eq!(lying, PARTS_KEPT as u64 * 1000);
        assert_eq!(pieces.memory_bytes(), lying + 1000);
        assert_eq!(pieces.arrived(3), 1000);
        assert_eq!((pieces.arrived(0), pieces.arrived(19)), (0, 1000));
        // One let go of comes again from its beginning, whole.
        assert!(pieces.take(0, &vec![8; PIECE as usize], false));
        let mut start = [0; 4];
        assert_eq!(pieces.read_memory(0, &mut start), 4);
        assert_eq!(start, [8; 4]);
    }
}
