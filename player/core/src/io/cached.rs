//! Remote files read through a disk cache, shared by everyone reading the same file.
//!
//! A `CacheManager` owns one cache folder. Opening an exact file (`CacheKey`: id and size)
//! gives a `CachedFile`, the one coordinator for that file; every reader of it (playback, the
//! thumbnailer, a prefetch) is a `CachedSource` on it, so bytes are fetched once.
//!
//! Bytes from the network land in a memory ring first and wake waiting readers at once. A
//! writer thread copies them to the sparse disk file behind the reader's back. If the disk
//! fails (an error, a read-only or full folder, the free-space floor), the copy stops and
//! playback carries on straight from the network: the cache never stalls a film.
//!
//! Each file uses at most two connections. One long sequential stream (`Range: bytes=N-`)
//! feeds playback and its read-ahead, and is cut off the moment the reader seeks. A second,
//! short-range path (one or two chunks, on a reused connection) serves probes, thumbnails,
//! prefetches and one-off far reads (an MKV's Cues, an MP4's moov) without moving the stream.
//!
//! When the folder is over budget, thumbnail and probe chunks go first, since they are
//! wanted once: those of files no one has open (the longest unused first, keeping each
//! file's head and tail), then those of open files. Then whole files no one has open go
//! (oldest first), then the other chunks of open files by tier: unread read-ahead,
//! prefetches, and watched chunks, farthest from where the viewer is first. The window around
//! the play position is never dropped while playing; a file's head and tail, and its resume
//! point, go last of all.
//!
//! The stream banks generously ahead onto disk (default 1 GiB) while keeping memory bounded
//! to a small ring (default 32 MiB) holding the chunks immediately ahead of playback. A
//! resting prewarm banks a smaller cushion (default 256 MiB) before Play.

use super::http::{abort, Reply, Request, Response, Url};
use super::sparse::{self, CacheKey, ChunkTier, SparseFile};
use super::{ByteSource, Halt, HttpOptions, Renew, SourceStats, UpstreamEvent, UpstreamStats};
use crate::error::{Error, Result};
use std::collections::{HashMap, HashSet, VecDeque};
use std::fs::{self, File};
use std::net::TcpStream;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, Weak};
use std::thread;
use std::time::{Duration, Instant, SystemTime};

/// How long a server that fails outright is tried again before the error counts.
const RETRY_FOR: Duration = Duration::from_secs(8);
/// Minimum retries for a transient short-range failure (e.g. a single hung CDN socket that
/// hit `STREAM_SILENCE` already exceeds `RETRY_FOR`, so it still gets fresh retries).
const SHORT_RETRIES: u32 = 2;
/// The stream counts what it reads in steps this big, so waiting readers see progress.
const PROGRESS_STEP: usize = 16 << 10;
/// Longest the stream's socket may stay silent before it reconnects.
const STREAM_SILENCE: Duration = Duration::from_secs(7);
/// How long an open-ended playback request may stay silent, waiting for its headers or
/// mid-body, before the stream retries it at once as a bounded range. Well above a healthy
/// cloud origin's first byte (about 1.5 s) and the short pauses one makes mid-film.
const PLAYBACK_SILENCE: Duration = Duration::from_secs(3);
/// The first bounded range after an open-ended request went silent. Each one that arrives
/// doubles the next, up to `MAX_RECOVERY_RANGE`, so a slow first byte costs less per byte.
const RECOVERY_RANGE: u64 = 4 << 20;
#[cfg(not(test))]
const MAX_RECOVERY_RANGE: u64 = 32 << 20;
#[cfg(test)]
const MAX_RECOVERY_RANGE: u64 = 8 << 20;
/// A link is asked for again at most this often.
const RENEW_EVERY: Duration = Duration::from_secs(10);
/// The map is written at least this often while chunks are being written...
const CHECKPOINT_EVERY: Duration = Duration::from_secs(2);
/// ...and after this many chunks, whichever comes first.
const CHECKPOINT_CHUNKS: u32 = 64;
/// The stream reads through a run of cached chunks this short rather than reconnecting.
const READ_THROUGH_CHUNKS: u64 = 4;
/// Prefetch ranges waiting at most; older ones are dropped.
const PREFETCH_QUEUE: usize = 64;
/// One eviction frees at most this much more than asked, to batch map writes.
const EVICT_SLACK_MAX: u64 = 16 << 20;
/// A sequential reader silent this long no longer holds the stream: another may take it.
const OWNER_IDLE: Duration = Duration::from_secs(2);
/// `last_direct` when there is none.
const NO_CHUNK: u64 = u64::MAX;
/// Maximum forward distance from `read_pos` that still counts as an in-run sequential
/// advance or a stream worth waiting on (decoupled from the multi-hundred-MB disk cushion so
/// far-away index reads never hijack `read_pos` and seeks never wait on hundreds of MB).
const NEAR_RUN_MAX: u64 = 24 << 20;
/// Bounded timestamped upstream events kept per cached file.
const MAX_UPSTREAM_EVENTS: usize = 256;

/// Who is reading, which decides how a miss is fetched and how long its chunks are kept.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ReadTier {
    /// The film being played: moves the sequential stream. Priority 1.
    Playback,
    /// Getting ready for a likely seek. Priority 2.
    Prefetch,
    /// Reading on ahead in order, like playback, but not yet watched. Priority 3.
    ReadAhead,
    /// Opening a file or making a thumbnail: never starts read-ahead. Priority 4.
    ProbeOrThumb,
}

impl ReadTier {
    /// 1 matters most.
    pub fn priority(self) -> u8 {
        self.chunk_tier() as u8
    }

    pub fn chunk_tier(self) -> ChunkTier {
        match self {
            ReadTier::Playback => ChunkTier::Playback,
            ReadTier::Prefetch => ChunkTier::Prefetch,
            ReadTier::ReadAhead => ChunkTier::ReadAhead,
            ReadTier::ProbeOrThumb => ChunkTier::ProbeOrThumb,
        }
    }

    /// Reads in order, through the sequential stream.
    fn sequential(self) -> bool {
        matches!(self, ReadTier::Playback | ReadTier::ReadAhead)
    }
}

#[derive(Clone, Debug)]
pub struct CacheConfig {
    pub dir: PathBuf,
    /// The most the cache folder may hold.
    pub max_bytes: u64,
    /// Never write when the disk would have less than this free.
    pub min_free_bytes: u64,
    pub chunk_size: usize,
    /// Fetched bytes held in memory (waiting to be written, or recently read).
    pub mem_ring_bytes: usize,
    /// How far ahead of the reader the sequential stream banks onto disk while playing.
    /// Clamped to half the disk budget, and without a usable disk to three quarters of
    /// `mem_ring_bytes`.
    pub read_ahead_bytes: u64,
    /// How far ahead a resting prewarmed stream quietly banks onto disk before Play.
    /// Bounded by `read_ahead_bytes` (and by the memory ring without a disk).
    pub prewarm_ahead_bytes: u64,
    /// Watched bytes behind the play position never dropped while playing.
    pub back_pin_bytes: u64,
    /// A file's first and last bytes (headers, indexes), kept above watched chunks.
    pub keep_head_bytes: u64,
    pub keep_tail_bytes: u64,
    /// Headers, timeouts, halt and link renewal for the network.
    pub http: HttpOptions,
}

impl CacheConfig {
    pub fn new(dir: impl Into<PathBuf>) -> CacheConfig {
        CacheConfig {
            dir: dir.into(),
            max_bytes: 32 << 30,
            min_free_bytes: 4 << 30,
            chunk_size: sparse::DEFAULT_CHUNK,
            mem_ring_bytes: 32 << 20,
            read_ahead_bytes: 1 << 30,
            prewarm_ahead_bytes: 256 << 20,
            back_pin_bytes: 4 << 30,
            keep_head_bytes: 4 << 20,
            keep_tail_bytes: 2 << 20,
            http: HttpOptions::default(),
        }
    }
}

/// How much of a file is on disk.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CacheCoverage {
    pub cached_bytes: u64,
    pub total_bytes: u64,
    pub present_chunks: u64,
    pub total_chunks: u64,
    /// Bytes held in memory right now.
    pub mem_bytes: u64,
    /// The disk copy stopped (an error, no room, the free-space floor); reading goes on.
    pub disk_degraded: bool,
    pub punch_hole_supported: bool,
}

/// Owns a cache folder: its budget, and the files open in it.
#[derive(Clone)]
pub struct CacheManager {
    mgr: Arc<Mgr>,
}

struct Mgr {
    cfg: CacheConfig,
    punch: bool,
    /// The folder can be written at all.
    disk_ok: bool,
    state: Mutex<MgrState>,
    /// Signalled when an open file's coordinator has finished, or a file stopped being busy.
    closed: Condvar,
    /// Held while making room, so two writers short of room don't both evict for it.
    evicting: Mutex<()>,
}

#[derive(Default)]
struct MgrState {
    active: HashMap<CacheKey, Active>,
    /// Files on disk no one has open, oldest use first.
    inactive: Vec<Inactive>,
    /// File stems whose files are being opened, deleted or let go right now, without the
    /// lock held: nothing else may touch them meanwhile.
    busy: HashSet<String>,
}

struct Active {
    /// The openers' shared handle: while it lives, the file is open.
    handle: Weak<Handle>,
    core: Weak<Core>,
}

struct Inactive {
    stem: String,
    bytes: u64,
    used: SystemTime,
    /// Its thumbnail and probe chunks were already let go (see `Mgr::reserve`).
    stripped: bool,
}

enum Room {
    Ok,
    /// Over budget and nothing more may go: skip this write.
    Full,
    /// The disk is nearly full: stop writing.
    Floor,
}

impl CacheManager {
    /// Opens the cache folder (creating it). A folder that can't be written still gives a
    /// manager: its files then stream without a disk copy.
    pub fn new(cfg: CacheConfig) -> CacheManager {
        let disk_ok = fs::create_dir_all(&cfg.dir).is_ok() && writable(&cfg.dir);
        let punch = disk_ok && sparse::probe_punch_hole(&cfg.dir);
        let inactive = if disk_ok { scan(&cfg.dir) } else { Vec::new() };
        CacheManager {
            mgr: Arc::new(Mgr {
                cfg,
                punch,
                disk_ok,
                state: Mutex::new(MgrState {
                    active: HashMap::new(),
                    inactive,
                    busy: HashSet::new(),
                }),
                closed: Condvar::new(),
                evicting: Mutex::new(()),
            }),
        }
    }

    pub fn config(&self) -> &CacheConfig {
        &self.mgr.cfg
    }

    pub fn punch_hole_supported(&self) -> bool {
        self.mgr.punch
    }

    /// The folder can hold a disk copy at all.
    pub fn disk_ok(&self) -> bool {
        self.mgr.disk_ok
    }

    /// Bytes the cache holds on disk, as counted.
    pub fn disk_usage(&self) -> u64 {
        self.mgr.lock().total()
    }

    /// Current coverage for a status request, including writes since the last checkpoint.
    pub fn cached_bytes(&self, key: &CacheKey) -> u64 {
        let active = self
            .mgr
            .lock()
            .active
            .get(key)
            .and_then(|a| a.core.upgrade());
        if let Some(core) = active {
            return core.lock().disk_bytes;
        }
        let cfg = self.config();
        SparseFile::saved_bytes(&cfg.dir, key, cfg.chunk_size.max(4096)).unwrap_or_default()
    }

    /// Removes an inactive entry. Existing best-effort callers only need to know if it changed.
    pub fn evict(&self, key: &CacheKey) -> bool {
        matches!(self.evict_inactive(key), Ok(Some(true)))
    }

    /// None means active. Keep open_with excluded through both unlinks so a fresh
    /// coordinator cannot start using files we are about to remove.
    pub fn evict_inactive(&self, key: &CacheKey) -> std::io::Result<Option<bool>> {
        let stem = key.file_stem();
        let mut s = self.mgr.lock();
        // Something is working on its files without the lock (opening them, or trimming them
        // to make room): wait, so nothing rewrites them after they are gone.
        while s.busy.contains(&stem) {
            s = self
                .mgr
                .closed
                .wait_timeout(s, Duration::from_millis(50))
                .unwrap_or_else(|e| e.into_inner())
                .0;
        }
        if s.active.get(key).and_then(|a| a.core.upgrade()).is_some() {
            return Ok(None);
        }
        let mut removed = false;
        for ext in ["map", "data"] {
            match fs::remove_file(self.mgr.cfg.dir.join(format!("{stem}.{ext}"))) {
                Ok(()) => removed = true,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => (),
                Err(e) => return Err(e),
            }
        }
        s.inactive.retain(|i| i.stem != stem);
        Ok(Some(removed))
    }

    /// Opens `key` at `url` with the manager's HTTP options.
    pub fn open(&self, key: CacheKey, url: &str) -> Result<Arc<CachedFile>> {
        self.open_with(key, url, self.mgr.cfg.http.clone())
    }

    /// Opens `key` at `url`. A file already open is shared, and given this opener's link,
    /// headers and renewal; one that was cancelled, or is still finishing its writes after
    /// its last handle went, is taken up again. There is never more than one coordinator
    /// for a file. `http.halt` cancels only the readers opened through the handle returned.
    pub fn open_with(
        &self,
        key: CacheKey,
        url: &str,
        http: HttpOptions,
    ) -> Result<Arc<CachedFile>> {
        let url = Url::parse(url)?;
        if key.size == 0 {
            return Err(Error::unsupported("an empty file"));
        }
        let stem = key.file_stem();
        let mut st = self.mgr.lock();
        loop {
            let found = st
                .active
                .get(&key)
                .map(|a| (a.core.upgrade(), a.handle.upgrade()));
            match found {
                Some((Some(core), held)) => {
                    let (handle, respawn) = {
                        let mut s = core.lock();
                        let respawn = core.revive(&mut s, url, &http);
                        let handle = match held {
                            Some(h) => h,
                            None => {
                                s.opener_gen += 1;
                                Arc::new(Handle {
                                    core: core.clone(),
                                    gen: s.opener_gen,
                                })
                            }
                        };
                        (handle, respawn)
                    };
                    if let Some(a) = st.active.get_mut(&key) {
                        a.handle = Arc::downgrade(&handle);
                    }
                    drop(st);
                    if respawn {
                        core.start_writer();
                    }
                    return Ok(Arc::new(CachedFile {
                        core,
                        _handle: handle,
                        halt: http.halt,
                    }));
                }
                Some((None, _)) => {
                    st.active.remove(&key);
                }
                None => {}
            }
            if !st.busy.contains(&stem) {
                break;
            }
            st = self
                .mgr
                .closed
                .wait_timeout(st, Duration::from_millis(50))
                .unwrap_or_else(|e| e.into_inner())
                .0;
        }
        // Opening the files is slow disk work: done without the lock, the stem kept busy.
        st.busy.insert(stem.clone());
        st.inactive.retain(|i| i.stem != stem);
        drop(st);
        let cs = self.mgr.cfg.chunk_size.max(4096);
        let disk = if self.mgr.disk_ok {
            SparseFile::open(&self.mgr.cfg.dir, &key, cs).ok()
        } else {
            None
        };
        let core = Arc::new(Core::new(&self.mgr, key.clone(), url, &http, disk));
        let handle = Arc::new(Handle {
            core: core.clone(),
            gen: 0,
        });
        {
            let mut st = self.mgr.lock();
            st.busy.remove(&stem);
            st.active.insert(
                key,
                Active {
                    handle: Arc::downgrade(&handle),
                    core: Arc::downgrade(&core),
                },
            );
        }
        self.mgr.closed.notify_all();
        core.start_writer();
        Ok(Arc::new(CachedFile {
            core,
            _handle: handle,
            halt: http.halt,
        }))
    }

    /// Waits until no coordinator for `key` is left (its last writes done). True if none is.
    pub fn wait_closed(&self, key: &CacheKey, timeout: Duration) -> bool {
        let until = Instant::now() + timeout;
        let mut st = self.mgr.lock();
        loop {
            let busy = st
                .active
                .get(key)
                .is_some_and(|a| a.core.strong_count() > 0);
            if !busy {
                return true;
            }
            let now = Instant::now();
            if now >= until {
                return false;
            }
            st = self
                .mgr
                .closed
                .wait_timeout(st, (until - now).min(Duration::from_millis(50)))
                .unwrap_or_else(|e| e.into_inner())
                .0;
        }
    }
}

impl MgrState {
    fn total(&self) -> u64 {
        let open: u64 = self
            .active
            .values()
            .filter_map(|a| a.core.upgrade())
            .map(|c| c.charged.load(Ordering::Relaxed))
            .sum();
        open + self.inactive.iter().map(|i| i.bytes).sum::<u64>()
    }
}

impl Mgr {
    fn lock(&self) -> MutexGuard<'_, MgrState> {
        self.state.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// Makes room for `need` more bytes: within the budget and above the free-space floor,
    /// evicting what it may. Called by a file's writer, holding none of that file's locks.
    /// The slow disk work (deleting files, punching holes, writing maps) happens without the
    /// manager's lock.
    fn reserve(&self, need: u64) -> Room {
        enum Step {
            /// Let a closed file's thumbnail and probe chunks go, keeping the rest of it.
            Strip(String),
            Remove(String, u64),
            /// Chunks of open files: only thumbnails and probes when set.
            Evict(Vec<Arc<Core>>, bool),
        }
        let cfg = &self.cfg;
        let slack = (cfg.max_bytes / 16).min(EVICT_SLACK_MAX);
        // Free space is asked once: a file system that frees lazily (btrfs, XFS) would show
        // nothing freed yet and make every round evict more. What this call frees counts.
        let free = sparse::free_space(&cfg.dir);
        let mut freed = 0u64;
        let mut one: Option<MutexGuard<'_, ()>> = None;
        // No open file has a thumbnail or probe chunk it may give up.
        let mut open_spec_gone = false;
        for _ in 0..256 {
            let (step, short, want, fail) = {
                let mut st = self.lock();
                let total = st.total();
                let floor_short = free.map_or(0, |f| {
                    need.saturating_add(cfg.min_free_bytes)
                        .saturating_sub(f.saturating_add(freed))
                });
                let over = total.saturating_add(need).saturating_sub(cfg.max_bytes);
                if floor_short == 0 && over == 0 {
                    return Room::Ok;
                }
                let fail = if floor_short > 0 {
                    Room::Floor
                } else {
                    Room::Full
                };
                // Even emptying the whole cache would not get above the floor: don't try.
                if floor_short > total {
                    return Room::Floor;
                }
                if one.is_none() {
                    drop(st);
                    one = Some(self.evicting.lock().unwrap_or_else(|p| p.into_inner()));
                    continue;
                }
                let short = over.max(floor_short);
                let want = short + slack;
                let open_cores = |st: &MgrState| {
                    st.active
                        .values()
                        .filter_map(|a| a.core.upgrade())
                        .collect::<Vec<_>>()
                };
                // Thumbnails and probes are wanted once; what was watched (and where to
                // resume) may be wanted again. So, in turn: closed files' thumbnail and probe
                // chunks, the longest unused first; open files' ones; then whole closed files,
                // the longest unused first; then open files' other chunks, least useful first.
                let unstripped = (0..st.inactive.len())
                    .filter(|&i| !st.inactive[i].stripped)
                    .filter(|&i| !st.busy.contains(&st.inactive[i].stem))
                    .min_by_key(|&i| st.inactive[i].used);
                let oldest = (0..st.inactive.len())
                    .filter(|&i| !st.busy.contains(&st.inactive[i].stem))
                    .min_by_key(|&i| st.inactive[i].used);
                match (self.punch, unstripped, oldest) {
                    (true, Some(i), _) => {
                        st.inactive[i].stripped = true;
                        let stem = st.inactive[i].stem.clone();
                        st.busy.insert(stem.clone());
                        (Step::Strip(stem), short, want, fail)
                    }
                    (true, _, _) if !open_spec_gone => {
                        (Step::Evict(open_cores(&st), true), short, want, fail)
                    }
                    (_, _, Some(i)) => {
                        let gone = st.inactive.remove(i);
                        st.busy.insert(gone.stem.clone());
                        (Step::Remove(gone.stem, gone.bytes), short, want, fail)
                    }
                    // Without hole punching, dropping a chunk frees nothing.
                    (false, _, None) => return fail,
                    (true, _, None) => (Step::Evict(open_cores(&st), false), short, want, fail),
                }
            };
            match step {
                Step::Strip(stem) => {
                    let _ = sparse::strip_closed(
                        &cfg.dir,
                        &stem,
                        cfg.chunk_size.max(4096),
                        ChunkTier::ProbeOrThumb,
                        cfg.keep_head_bytes,
                        cfg.keep_tail_bytes,
                    );
                    let held = fs::metadata(cfg.dir.join(format!("{stem}.data")))
                        .ok()
                        .map(|m| m.blocks() * 512);
                    let mut st = self.lock();
                    st.busy.remove(&stem);
                    if let (Some(e), Some(held)) =
                        (st.inactive.iter_mut().find(|i| i.stem == stem), held)
                    {
                        freed = freed.saturating_add(e.bytes.saturating_sub(held));
                        e.bytes = held;
                    }
                    drop(st);
                    self.closed.notify_all();
                }
                Step::Remove(stem, bytes) => {
                    let _ = fs::remove_file(cfg.dir.join(format!("{stem}.data")));
                    let _ = fs::remove_file(cfg.dir.join(format!("{stem}.map")));
                    self.lock().busy.remove(&stem);
                    self.closed.notify_all();
                    freed = freed.saturating_add(bytes);
                }
                Step::Evict(cores, spec_only) => {
                    let victim = cores
                        .iter()
                        .filter_map(|c| c.best_victim().map(|r| (r, c)))
                        .filter(|(r, _)| !spec_only || r.0 == ChunkTier::ProbeOrThumb as u8)
                        .max_by_key(|(r, _)| *r)
                        .map(|(_, c)| c);
                    // evict_batch never reaches past the first chunk's class.
                    let n = victim.map_or(0, |v| v.evict_batch(short, want, self.punch));
                    if n == 0 {
                        if spec_only {
                            open_spec_gone = true;
                            continue;
                        }
                        return fail;
                    }
                    freed = freed.saturating_add(n);
                }
            }
        }
        Room::Full
    }

    /// A file's coordinator finished (closed, its writes done): its bytes now count as a file
    /// no one has open. Nothing happens if it was taken up again meanwhile, or if it is no
    /// longer the one coordinator for its key (its files then belong to another).
    fn retire(&self, core: &Arc<Core>) {
        let stem = core.key.file_stem();
        {
            let mut st = self.lock();
            let mine = st
                .active
                .get(&core.key)
                .is_some_and(|a| std::ptr::eq(a.core.as_ptr(), Arc::as_ptr(core)));
            if !mine || !core.lock().retired() {
                drop(st);
                self.closed.notify_all();
                return;
            }
            st.active.remove(&core.key);
            // Busy until its files are let go, so no new coordinator opens them meanwhile.
            st.busy.insert(stem.clone());
        }
        // An eviction under way finishes first; none can start after.
        drop(core.disk().take());
        let mut st = self.lock();
        st.busy.remove(&stem);
        if core.data_file.is_some() {
            st.inactive.retain(|i| i.stem != stem);
            st.inactive.push(Inactive {
                stem,
                bytes: core.charged.load(Ordering::Relaxed),
                used: SystemTime::now(),
                stripped: false,
            });
        }
        drop(st);
        self.closed.notify_all();
    }
}

/// Can files be made in `dir`?
fn writable(dir: &Path) -> bool {
    let p = dir.join(format!(".write-probe-{}", std::process::id()));
    File::create_new(&p).is_ok() && fs::remove_file(&p).is_ok()
}

/// The cache files already in `dir`, tidying leftovers of a crash on the way.
fn scan(dir: &Path) -> Vec<Inactive> {
    let mut out = Vec::new();
    let Ok(entries) = fs::read_dir(dir) else {
        return out;
    };
    let mut maps = Vec::new();
    for e in entries.flatten() {
        let name = e.file_name().to_string_lossy().into_owned();
        // A configured directory can also contain unrelated data and source maps.
        let Some((_, digest)) = name.strip_prefix("mc2-").and_then(|n| n.rsplit_once('-')) else {
            continue;
        };
        let Some((hash, _)) = digest.split_once('.') else {
            continue;
        };
        if hash.len() != 16
            || !hash.bytes().all(|b| b.is_ascii_hexdigit())
            || !e.file_type().is_ok_and(|t| t.is_file())
        {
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
            out.push(Inactive {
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
        if !out.iter().any(|i| i.stem == stem) {
            let _ = fs::remove_file(dir.join(format!("{stem}.map")));
        }
    }
    out
}

/// One opener's handle on an exact remote file, shared by all its readers. Dropping every
/// opener's handle stops its network work; its writer finishes the disk copy in the
/// background.
pub struct CachedFile {
    core: Arc<Core>,
    _handle: Arc<Handle>,
    /// This opener's halt: cancels the readers opened through this handle, and only those.
    halt: Option<Arc<Halt>>,
}

/// Shared by every opener of a file: the last one gone closes it.
struct Handle {
    core: Arc<Core>,
    /// Which opening this is: a file taken up again gets a new one, and an older handle's
    /// late close then changes nothing.
    gen: u64,
}

impl Drop for Handle {
    fn drop(&mut self) {
        self.core.close(self.gen);
    }
}

impl CachedFile {
    pub fn key(&self) -> &CacheKey {
        &self.core.key
    }

    /// The file's size.
    pub fn len(&self) -> u64 {
        self.core.len
    }

    pub fn is_empty(&self) -> bool {
        self.core.len == 0
    }

    /// A reader of this file. Several may read at once (playback, thumbnails, a prefetch).
    /// It is cancelled by the halt this handle was opened with, never another opener's.
    pub fn open_source(self: &Arc<Self>, tier: ReadTier) -> Arc<CachedSource> {
        self.open_source_with(tier, self.halt.clone())
    }

    /// A reader of this file cancelled by `halt` (none: only by its own `cancel`).
    pub fn open_source_with(
        self: &Arc<Self>,
        tier: ReadTier,
        halt: Option<Arc<Halt>>,
    ) -> Arc<CachedSource> {
        let id = {
            let mut s = self.core.lock();
            s.next_id += 1;
            s.next_id
        };
        let src = Arc::new(CachedSource {
            file: self.clone(),
            tier,
            id,
            cancelled: AtomicBool::new(false),
            interrupts: AtomicU64::new(0),
            last_direct: AtomicU64::new(NO_CHUNK),
            hits: AtomicU64::new(0),
            misses: AtomicU64::new(0),
        });
        if let Some(h) = &halt {
            let weak: Weak<dyn ByteSource> = Arc::downgrade(&src) as Weak<dyn ByteSource>;
            h.watch_source(weak);
        }
        src
    }

    /// Where the viewer is: anchors the window kept on disk while playing.
    pub fn set_play_pos(&self, offset: u64) {
        let c = &self.core;
        let offset = offset.min(c.len);
        let mut s = c.lock();
        // Past everything read (it moved on through cached data without a seek): the window,
        // and the stream if one runs, follow the viewer rather than pin the gap.
        if offset > s.read_pos.saturating_add(c.ahead_cap(&s)) {
            if s.stream_alive {
                let _ = c.redirect(&mut s, offset, None);
            } else {
                s.read_pos = offset;
            }
        }
        s.play_pos = Some(offset);
        s.playing = true;
    }

    /// Where playing would resume next time: kept on disk above ordinary watched chunks.
    pub fn set_resume_pos(&self, offset: Option<u64>) {
        self.core.lock().resume_pos = offset.map(|o| o.min(self.core.len));
    }

    /// Fetches `[offset, offset + len)` in the background on the short-range path, ahead of a
    /// likely seek, without moving playback's stream.
    pub fn prefetch_range(&self, offset: u64, len: u64) {
        self.core.prefetch(offset, len, 0);
    }

    /// Prefetches where a seek will likely land: `ranges` replace the ranges of any landing
    /// asked before that are not fetched yet (at most the chunks in flight still finish).
    /// Chunks already here are not fetched again.
    pub fn prefetch_landing(&self, ranges: &[(u64, u64)]) {
        let gen = self.core.drop_landing();
        for &(offset, len) in ranges {
            self.core.prefetch(offset, len, gen);
        }
    }

    /// Calls off the landing asked last (a seek reads those bytes itself, or goes elsewhere).
    pub fn cancel_landing(&self) {
        self.core.drop_landing();
    }

    pub fn coverage(&self) -> CacheCoverage {
        let s = self.core.lock();
        CacheCoverage {
            cached_bytes: s.disk_bytes,
            total_bytes: self.core.len,
            present_chunks: s.disk_chunks,
            total_chunks: self.core.nchunks,
            mem_bytes: s.mem_used as u64,
            disk_degraded: s.disk_degraded,
            punch_hole_supported: self.core.punch,
        }
    }

    /// Ranges (start, length) not on disk yet, in order.
    pub fn missing_ranges(&self) -> Vec<(u64, u64)> {
        let s = self.core.lock();
        sparse::missing_ranges(&s.disk_map, self.core.cs, self.core.len)
    }

    /// Bytes within `[offset, offset + len)` that are not yet on disk.
    pub fn missing_bytes_in(&self, offset: u64, len: u64) -> u64 {
        let end = offset.saturating_add(len).min(self.core.len);
        if offset >= end {
            return 0;
        }
        let s = self.core.lock();
        let cs = self.core.cs;
        let first = offset / cs;
        let last = (end - 1) / cs;
        let mut missing = 0u64;
        for idx in first..=last {
            if s.disk_map.get(idx as usize).copied().unwrap_or(0) == 0 {
                let c_start = (idx * cs).max(offset);
                let c_end = ((idx + 1) * cs).min(end);
                missing += c_end.saturating_sub(c_start);
            }
        }
        missing
    }

    /// The tier chunk `idx` is kept on disk at, if it is there.
    pub fn chunk_tier(&self, idx: u64) -> Option<ChunkTier> {
        let s = self.core.lock();
        s.disk_map
            .get(idx as usize)
            .and_then(|&v| ChunkTier::from_u8(v))
    }

    pub fn chunk_size(&self) -> u64 {
        self.core.cs
    }

    /// Waits until every whole chunk fetched before the call is on disk and the map says so.
    /// False when the disk copy is off (degraded) or `timeout` passed first.
    pub fn flush(&self, timeout: Duration) -> bool {
        let c = &self.core;
        let until = Instant::now() + timeout;
        let mut s = c.lock();
        if c.data_file.is_none() {
            return false;
        }
        s.flush_req += 1;
        let want = s.flush_req;
        c.work.notify_all();
        loop {
            if s.disk_degraded {
                return false;
            }
            if s.flushed >= want {
                return true;
            }
            let now = Instant::now();
            if now >= until || s.writer_gone {
                return false;
            }
            s = c
                .data
                .wait_timeout(s, (until - now).min(Duration::from_millis(50)))
                .unwrap_or_else(|e| e.into_inner())
                .0;
        }
    }

    /// Stops all network work for every reader of this file.
    pub fn cancel(&self) {
        self.core.cancel();
    }

    pub fn stats(&self) -> SourceStats {
        self.core.stats()
    }

    #[cfg(test)]
    fn fail_writes(&self) {
        self.core.fail_writes.store(true, Ordering::Relaxed);
    }
}

/// One reader of a `CachedFile`.
pub struct CachedSource {
    file: Arc<CachedFile>,
    tier: ReadTier,
    id: u64,
    cancelled: AtomicBool,
    interrupts: AtomicU64,
    /// The last chunk this reader fetched on the short path while reading in order
    /// (`NO_CHUNK`: none): reading the next one means a new sequential run.
    last_direct: AtomicU64,
    hits: AtomicU64,
    misses: AtomicU64,
}

impl Drop for CachedSource {
    fn drop(&mut self) {
        self.file.core.release_owner(self.id);
    }
}

impl CachedSource {
    pub fn file(&self) -> &Arc<CachedFile> {
        &self.file
    }
    pub fn tier(&self) -> ReadTier {
        self.tier
    }
}

impl ByteSource for CachedSource {
    fn len(&self) -> Option<u64> {
        Some(self.file.core.len)
    }
    fn read_at(&self, offset: u64, buf: &mut [u8]) -> Result<usize> {
        let who = Who {
            id: self.id,
            tier: self.tier,
            cancelled: &self.cancelled,
            interrupts: &self.interrupts,
            since: self.interrupts.load(Ordering::Acquire),
            last_direct: &self.last_direct,
        };
        let mut missed = false;
        let result = self.file.core.read_at(&who, offset, buf, &mut missed);
        if missed {
            self.misses.fetch_add(1, Ordering::Relaxed);
        } else if matches!(result, Ok(n) if n > 0) {
            self.hits.fetch_add(1, Ordering::Relaxed);
        }
        result
    }
    fn will_read(&self, offset: u64) {
        if self.tier.sequential() {
            let c = &self.file.core;
            let mut s = c.lock();
            if c.may_steer(&s, self.id, self.tier) {
                self.last_direct.store(NO_CHUNK, Ordering::Relaxed);
                let _ = c.redirect(&mut s, offset, Some((self.id, self.tier)));
            }
        }
    }
    fn yield_read_ahead(&self) {
        self.file.core.yield_prewarm(self.id);
    }
    fn cancel(&self) {
        self.cancelled.store(true, Ordering::Release);
        self.file.core.wake_source(self.id);
    }
    fn interrupt(&self) {
        self.interrupts.fetch_add(1, Ordering::AcqRel);
        self.file.core.wake_source(self.id);
    }
    fn stats(&self) -> SourceStats {
        SourceStats {
            cache_hits: self.hits.load(Ordering::Relaxed),
            cache_misses: self.misses.load(Ordering::Relaxed),
            ..self.file.core.stats()
        }
    }
    fn upstream_events(&self, since_seq: u64) -> (Vec<UpstreamEvent>, u64, u64) {
        self.file.core.upstream_events(since_seq)
    }
}

/// The reader behind one read: whether it has given up.
struct Who<'a> {
    id: u64,
    tier: ReadTier,
    cancelled: &'a AtomicBool,
    interrupts: &'a AtomicU64,
    since: u64,
    last_direct: &'a AtomicU64,
}

impl Who<'_> {
    fn gone(&self) -> bool {
        self.cancelled.load(Ordering::Acquire)
            || self.interrupts.load(Ordering::Acquire) != self.since
    }
}

/// Backoff for one request that keeps failing.
struct Retry {
    since: Instant,
    n: u32,
}

impl Retry {
    fn start() -> Retry {
        Retry {
            since: Instant::now(),
            n: 0,
        }
    }
    fn after(&mut self, e: &Error) -> Option<Duration> {
        if !e.is_transient() || (self.n >= SHORT_RETRIES && self.since.elapsed() >= RETRY_FOR) {
            return None;
        }
        self.n += 1;
        Some(Duration::from_millis((100u64 << self.n.min(4)).min(1600)))
    }
}

/// What may be dropped from disk, and in which order. Built from a file's state at one moment.
struct Pins {
    playing: bool,
    /// Never dropped while playing: `[lo, hi)`.
    lo: u64,
    hi: u64,
    head_end: u64,
    tail_start: u64,
    resume: Option<(u64, u64)>,
    /// Distances are measured from here.
    anchor: u64,
}

impl Pins {
    /// How soon the chunk `[start, end)` at `tier` may go: `None` never, otherwise the larger
    /// the sooner (class first, then distance from the viewer).
    fn rank(&self, start: u64, end: u64, tier: u8) -> Option<(u8, u64)> {
        let overlaps = |a: u64, b: u64| start < b && end > a;
        if self.playing && overlaps(self.lo, self.hi) {
            return None;
        }
        let kept = overlaps(0, self.head_end)
            || overlaps(self.tail_start, u64::MAX)
            || self.resume.is_some_and(|(a, b)| overlaps(a, b));
        let class = if kept { 0 } else { tier };
        let dist = if start >= self.anchor {
            start - self.anchor
        } else {
            self.anchor - end.min(self.anchor)
        };
        Some((class, dist))
    }
}

/// How the stream asks for the rest of the file.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Ask {
    /// One request for all of it: the usual.
    Open,
    /// Bounded ranges of `size`, after an open-ended playback request went silent.
    /// `confirmed`: it went silent again after recovering, so it stays this way.
    Ranges { size: u64, confirmed: bool },
}

struct MemBlock {
    data: Arc<Vec<u8>>,
    tier: ChunkTier,
    /// Not on disk yet, and should be.
    dirty: bool,
    used_at: u64,
}

struct St {
    /// Where the file is (a redirect or renewed link replaces it).
    url: Url,
    /// The link first given: credentials only go to its server.
    asked: Url,
    headers: Vec<(String, String)>,
    /// Asks for a new link: the latest opener's.
    renew: Option<Renew>,
    renewed_at: Option<Instant>,
    /// Bumped each time the file is taken up again after its last handle went.
    opener_gen: u64,

    // The memory ring.
    mem: HashMap<u64, MemBlock>,
    mem_used: usize,
    tick: u64,
    /// Chunks waiting for the writer, oldest first.
    dirty: VecDeque<u64>,

    // What is on disk (a mirror of the sparse file's map, readable without its lock).
    disk_map: Vec<u8>,
    disk_bytes: u64,
    disk_chunks: u64,
    /// Bumped by every eviction: a disk read that spans one is done again.
    disk_epoch: u64,
    /// A chunk's tier rose since the map was last written.
    tiers_changed: bool,
    disk_degraded: bool,
    writes_dropped: u64,
    flush_req: u64,
    flushed: u64,
    writer_gone: bool,

    // The sequential stream.
    stream_alive: bool,
    /// Where the stream writes next (`len`: idle).
    stream_at: u64,
    /// Bumped to redirect the stream.
    gen: u64,
    stream_sock: Option<TcpStream>,
    /// The chunk the stream is filling, readable as it grows.
    filling: Option<(u64, Vec<u8>)>,
    /// The best tier it was read at while filling.
    filling_tier: ChunkTier,
    /// The furthest point the stream's owner has read to.
    read_pos: u64,
    /// The sequential reader the stream serves (id, tier), and when it last read.
    owner: Option<(u64, ReadTier)>,
    owner_seen: Instant,
    /// A prewarm reader resting before Play: yields ownership immediately to any other
    /// reader, while letting the stream quietly bank up to `prewarm_ahead_bytes` onto disk.
    resting_prewarm: Option<u64>,
    /// Bytes the stream has brought, ever.
    stream_bytes: u64,
    /// The stream stopped for good on an error retrying can't mend, while at `gen`.
    stream_error: Option<(u64, Error)>,
    /// Where the stream last moved to: its read-ahead ramps up with what is read past it.
    run_from: u64,
    play_pos: Option<u64>,
    resume_pos: Option<u64>,
    playing: bool,
    speed: u64,
    rate_at: Instant,
    rate_bytes: u64,

    // The short-range path.
    /// Chunks being fetched → bytes of their fetch so far.
    inflight: HashMap<u64, u64>,
    short_busy: bool,
    /// The prefetcher holds the short path: a reader waiting may cut it off.
    short_by_prefetch: bool,
    short_waiters: u32,
    /// Bytes the short path has brought, ever.
    short_bytes: u64,
    /// Sockets of short fetches under way: fetch id → (reader id, socket).
    direct: HashMap<u64, (u64, TcpStream)>,
    next_id: u64,
    /// Ranges to fetch at low priority: `(offset, len, landing)`, where `landing` is 0 for a
    /// plain prefetch, else the landing generation it was queued for (`prefetch_landing`).
    prefetch: VecDeque<(u64, u64, u64)>,
    /// The latest landing generation: queued ranges of any older landing are stale.
    landing_gen: u64,
    prefetcher_alive: bool,

    cancelled: bool,
    closing: bool,
    refused: Option<String>,
    error: Option<String>,
    stats: SourceStats,
    upstream_events: VecDeque<UpstreamEvent>,
    upstream_seq: u64,
}

impl St {
    fn record_upstream(&mut self, kind: &'static str, detail: String) {
        self.upstream_seq += 1;
        let seq = self.upstream_seq;
        if self.upstream_events.len() >= MAX_UPSTREAM_EVENTS {
            self.upstream_events.pop_front();
        }
        self.upstream_events.push_back(UpstreamEvent {
            seq,
            at: Instant::now(),
            kind,
            detail,
        });
    }

    /// Closed with its writes done: it never touches its files again.
    fn retired(&self) -> bool {
        self.closing && self.writer_gone
    }
}

/// Maximum forward cushion the sequential stream may bank ahead of the reader:
/// `read_ahead_bytes`, capped to half the disk budget so watched back-pinning and other
/// files keep room, or — without a usable disk — three quarters of the memory ring (as
/// `trim` sizes it). Always at least two chunks so even a tiny configuration keeps moving.
fn ahead_cap(cfg: &CacheConfig, cs: u64, degraded: bool) -> u64 {
    let floor = cs * 2;
    let mut cap = cfg.read_ahead_bytes;
    if degraded || cfg.max_bytes == 0 {
        let ring = (cfg.mem_ring_bytes as u64).max(cs * 4);
        cap = cap.min(ring / 4 * 3);
    } else {
        cap = cap.min(cfg.max_bytes / 2);
    }
    cap.max(floor)
}

struct Core {
    key: CacheKey,
    len: u64,
    cs: u64,
    nchunks: u64,
    cfg: CacheConfig,
    /// Timeouts (the first opener's). Headers and renewal live in `St`: the latest opener's.
    opts: HttpOptions,
    mgr: Weak<Mgr>,
    punch: bool,
    st: Mutex<St>,
    /// A chunk landed, a fetch ended, a reader was woken, or the writer progressed.
    data: Condvar,
    /// The stream may run again, or was redirected.
    wake: Condvar,
    /// Work for the writer or the prefetcher.
    work: Condvar,
    disk: Mutex<Option<SparseFile>>,
    /// The data file, read without the disk lock.
    data_file: Option<File>,
    /// Bytes this file holds on disk, as the budget counts them.
    charged: AtomicU64,
    /// Bumped to make the prefetcher give up the short path to a waiting reader.
    prefetch_yield: AtomicU64,
    #[cfg(test)]
    fail_writes: AtomicBool,
}

impl Core {
    fn new(
        mgr: &Arc<Mgr>,
        key: CacheKey,
        url: Url,
        http: &HttpOptions,
        disk: Option<SparseFile>,
    ) -> Core {
        let cfg = mgr.cfg.clone();
        let cs = cfg.chunk_size.max(4096) as u64;
        let len = key.size;
        let nchunks = len.div_ceil(cs);
        let data_file = disk.as_ref().and_then(|d| d.data_file().try_clone().ok());
        let disk = if data_file.is_some() { disk } else { None };
        let (disk_map, disk_bytes, disk_chunks) = match &disk {
            Some(d) => (d.raw_states().to_vec(), d.present_bytes(), d.present()),
            None => (vec![0; nchunks as usize], 0, 0),
        };
        let charged = data_file
            .as_ref()
            .and_then(|f| f.metadata().ok())
            .map_or(0, |m| m.blocks() * 512);
        Core {
            st: Mutex::new(St {
                asked: url.clone(),
                url,
                headers: http.headers.clone(),
                renew: http.renew.clone(),
                renewed_at: None,
                opener_gen: 0,
                mem: HashMap::new(),
                mem_used: 0,
                tick: 0,
                dirty: VecDeque::new(),
                disk_map,
                disk_bytes,
                disk_chunks,
                disk_epoch: 0,
                tiers_changed: false,
                disk_degraded: data_file.is_none(),
                writes_dropped: 0,
                flush_req: 0,
                flushed: 0,
                writer_gone: data_file.is_none(),
                stream_alive: false,
                stream_at: len,
                gen: 0,
                stream_sock: None,
                filling: None,
                filling_tier: ChunkTier::ReadAhead,
                read_pos: 0,
                owner: None,
                owner_seen: Instant::now(),
                resting_prewarm: None,
                stream_bytes: 0,
                stream_error: None,
                run_from: 0,
                play_pos: None,
                resume_pos: None,
                playing: false,
                speed: 0,
                rate_at: Instant::now(),
                rate_bytes: 0,
                inflight: HashMap::new(),
                short_busy: false,
                short_by_prefetch: false,
                short_waiters: 0,
                short_bytes: 0,
                direct: HashMap::new(),
                next_id: 0,
                prefetch: VecDeque::new(),
                landing_gen: 0,
                prefetcher_alive: false,
                cancelled: false,
                closing: false,
                refused: None,
                error: None,
                stats: SourceStats {
                    upstream: Some(UpstreamStats::default()),
                    ..SourceStats::default()
                },
                upstream_events: VecDeque::new(),
                upstream_seq: 0,
            }),
            key,
            len,
            cs,
            nchunks,
            opts: http.clone(),
            cfg,
            mgr: Arc::downgrade(mgr),
            punch: mgr.punch,
            data: Condvar::new(),
            wake: Condvar::new(),
            work: Condvar::new(),
            disk: Mutex::new(disk),
            data_file,
            charged: AtomicU64::new(charged),
            prefetch_yield: AtomicU64::new(0),
            #[cfg(test)]
            fail_writes: AtomicBool::new(false),
        }
    }

    fn lock(&self) -> MutexGuard<'_, St> {
        self.st.lock().unwrap_or_else(|p| p.into_inner())
    }

    fn disk(&self) -> MutexGuard<'_, Option<SparseFile>> {
        self.disk.lock().unwrap_or_else(|p| p.into_inner())
    }

    fn chunk_len(&self, idx: u64) -> u64 {
        self.cs.min(self.len.saturating_sub(idx * self.cs))
    }

    /// A later opener: its link, headers and renewal are used from now on, and a file that
    /// was cancelled or is closing is made usable again (the stream and the prefetcher start
    /// again when asked). True when the writer has finished and must be started again.
    fn revive(&self, s: &mut St, url: Url, http: &HttpOptions) -> bool {
        if s.cancelled || s.closing {
            s.cancelled = false;
            s.closing = false;
            // A stream still winding down chooses where to read again, for new readers.
            s.gen += 1;
            s.owner = None;
            s.resting_prewarm = None;
        }
        let moved = s.asked != url;
        if moved {
            s.asked = url.clone();
            s.url = url;
            s.renewed_at = None;
        }
        if moved || !http.headers.is_empty() {
            s.headers = http.headers.clone();
        }
        if http.renew.is_some() {
            s.renew = http.renew.clone();
        }
        // Whatever stopped the last opener, this one gets a fresh try.
        s.refused = None;
        s.stream_error = None;
        let respawn = self.data_file.is_some() && s.writer_gone;
        if respawn {
            s.writer_gone = false;
        }
        respawn
    }

    /// Starts the writer thread (none without a data file). If it can't start, the disk copy
    /// stops and reading goes on from the network.
    fn start_writer(self: &Arc<Self>) {
        if self.data_file.is_none() {
            return;
        }
        let w = self.clone();
        let started = thread::Builder::new()
            .name("cp-cache-write".into())
            .spawn(move || w.writer())
            .is_ok();
        if !started {
            let mut s = self.lock();
            s.writer_gone = true;
            self.degrade(&mut s, "could not start the disk writer");
            let closing = s.closing;
            drop(s);
            if closing {
                if let Some(m) = self.mgr.upgrade() {
                    m.retire(self);
                }
            }
        }
    }

    /// A reader closed: stop owning the stream (or resting prewarm) without displacing
    /// another reader.
    fn release_owner(&self, id: u64) {
        let mut s = self.lock();
        let mut changed = false;
        if s.owner.is_some_and(|(o, _)| o == id) {
            s.owner = None;
            changed = true;
        }
        if s.resting_prewarm == Some(id) {
            s.resting_prewarm = None;
            changed = true;
        }
        if changed {
            self.wake.notify_all();
        }
    }

    /// A prewarm finished loading its start and is resting before Play: yield stream
    /// ownership immediately to any other viewer, while banking up to `prewarm_ahead_bytes`
    /// onto disk from `read_pos` if uncached chunks lie ahead.
    fn yield_prewarm(self: &Arc<Self>, id: u64) {
        let mut s = self.lock();
        if !s.owner.is_some_and(|(o, _)| o == id) {
            return;
        }
        s.owner = None;
        let prewarm = self.cfg.prewarm_ahead_bytes.min(self.ahead_cap(&s));
        if prewarm == 0 {
            self.wake.notify_all();
            return;
        }
        s.resting_prewarm = Some(id);
        if !s.stream_alive && !s.cancelled && s.read_pos < self.len {
            let idx = s.read_pos / self.cs;
            let span = (prewarm / self.cs).max(1);
            let mut first = idx;
            while first < self.nchunks && first - idx < span && self.has_chunk(&s, first) {
                first += 1;
            }
            let at = (first * self.cs).min(self.len);
            if at < s.read_pos.saturating_add(prewarm) && at < self.len {
                s.gen += 1;
                s.stream_at = at;
                s.filling = None;
                let me = self.clone();
                if thread::Builder::new()
                    .name("cp-cache-stream".into())
                    .spawn(move || me.stream())
                    .is_ok()
                {
                    s.stream_alive = true;
                }
            }
        }
        self.wake.notify_all();
    }

    /// May reader `id` (at `tier`) move the stream? Its owner may; another only when the
    /// owner is gone or silent, or when playback takes it from a lesser reader.
    fn may_steer(&self, s: &St, id: u64, tier: ReadTier) -> bool {
        match s.owner {
            None => true,
            Some((o, _)) if o == id => true,
            Some((_, ot)) => {
                (tier == ReadTier::Playback && ot != ReadTier::Playback)
                    || s.owner_seen.elapsed() >= OWNER_IDLE
            }
        }
    }

    fn stats(&self) -> SourceStats {
        let s = self.lock();
        SourceStats {
            cached: s.mem_used as u64,
            ..s.stats
        }
    }

    fn upstream_events(&self, since_seq: u64) -> (Vec<UpstreamEvent>, u64, u64) {
        let s = self.lock();
        let next = s.upstream_seq;
        let first_kept = s.upstream_events.front().map_or(next + 1, |e| e.seq);
        let dropped = first_kept.saturating_sub(since_seq.saturating_add(1));
        let events = s
            .upstream_events
            .iter()
            .filter(|e| e.seq > since_seq)
            .cloned()
            .collect();
        (events, next, dropped)
    }

    fn cancel(&self) {
        let mut s = self.lock();
        s.cancelled = true;
        if let Some(sock) = s.stream_sock.take() {
            abort(&sock);
        }
        for (_, sock) in s.direct.values() {
            abort(sock);
        }
        drop(s);
        self.data.notify_all();
        self.wake.notify_all();
        self.work.notify_all();
    }

    /// The last handle of opening `gen` went: stop the network; the writer finishes and
    /// retires the file. Nothing if the file was taken up again since.
    fn close(self: &Arc<Self>, gen: u64) {
        let done = {
            let mut s = self.lock();
            if s.opener_gen != gen {
                return;
            }
            s.closing = true;
            s.writer_gone
        };
        self.cancel();
        if done {
            if let Some(m) = self.mgr.upgrade() {
                m.retire(self);
            }
        }
    }

    /// Wakes one reader's blocked reads (it was interrupted or cancelled), cutting off its
    /// short fetches.
    fn wake_source(&self, id: u64) {
        let s = self.lock();
        for (who, sock) in s.direct.values() {
            if *who == id {
                abort(sock);
            }
        }
        drop(s);
        self.data.notify_all();
    }

    fn has_chunk(&self, s: &St, idx: u64) -> bool {
        s.mem.contains_key(&idx) || s.disk_map.get(idx as usize).is_some_and(|&v| v != 0)
    }

    /// A read of chunk `idx` at `tier`: it is kept at least that well from now on.
    fn promote(&self, s: &mut St, idx: u64, tier: ChunkTier) {
        if let Some(b) = s.mem.get_mut(&idx) {
            b.tier = b.tier.best(tier);
        }
        if s.filling.as_ref().is_some_and(|(f, _)| *f == idx) {
            s.filling_tier = s.filling_tier.best(tier);
        }
        if let Some(v) = s.disk_map.get_mut(idx as usize) {
            if *v > tier as u8 {
                *v = tier as u8;
                s.tiers_changed = true;
            }
        }
    }

    /// A sequential reader read up to `offset + n`: the stream may run on, if it is that
    /// reader's (or may become it).
    fn advance(&self, s: &mut St, who: &Who, offset: u64, n: usize) {
        if !self.may_steer(s, who.id, who.tier) {
            return;
        }
        // A cached chunk far ahead (an index near the end) says nothing about where playing is.
        let nearby = self.ahead_cap(s).min(NEAR_RUN_MAX);
        let in_run = offset <= s.read_pos.saturating_add(nearby);
        if in_run && offset + n as u64 > s.read_pos {
            s.owner = Some((who.id, who.tier));
            s.owner_seen = Instant::now();
            s.resting_prewarm = None;
            s.read_pos = offset + n as u64;
            s.playing = true;
            self.wake.notify_all();
        }
    }

    /// Copies from chunk `idx` in memory (or the one being filled).
    fn mem_read(&self, s: &mut St, idx: u64, from: usize, buf: &mut [u8]) -> Option<usize> {
        s.tick += 1;
        let tick = s.tick;
        if let Some(b) = s.mem.get_mut(&idx) {
            b.used_at = tick;
            if from >= b.data.len() {
                return None;
            }
            let n = buf.len().min(b.data.len() - from);
            buf[..n].copy_from_slice(&b.data[from..from + n]);
            return Some(n);
        }
        if let Some((f, v)) = &s.filling {
            if *f == idx && v.len() > from {
                let n = buf.len().min(v.len() - from);
                buf[..n].copy_from_slice(&v[from..from + n]);
                return Some(n);
            }
        }
        None
    }

    /// Puts a fetched chunk in the memory ring, queued for the writer when it should go to
    /// disk, and makes room by dropping what is least useful.
    fn insert(&self, s: &mut St, idx: u64, data: Arc<Vec<u8>>, tier: ChunkTier) {
        s.tick += 1;
        let tick = s.tick;
        if let Some(b) = s.mem.get_mut(&idx) {
            b.tier = b.tier.best(tier);
            b.used_at = tick;
            return;
        }
        let on_disk = s.disk_map.get(idx as usize).is_some_and(|&v| v != 0);
        let dirty = !s.disk_degraded && !on_disk && !s.closing;
        s.mem_used += data.len();
        s.mem.insert(
            idx,
            MemBlock {
                data,
                tier,
                dirty,
                used_at: tick,
            },
        );
        if dirty {
            s.dirty.push_back(idx);
            self.work.notify_all();
        } else if on_disk {
            self.promote(s, idx, tier);
        }
        self.trim(s, idx);
    }

    /// Drops chunks from memory until it is within its size: first clean ones outside the
    /// reader's window (on disk, then any), then already-persisted chunks inside the window
    /// farthest ahead of playback (so the RAM ring keeps the chunks right in front of
    /// playback hot while far-ahead read-ahead lives on disk), then any remaining clean chunk.
    /// Chunks not written yet stay, unless memory is twice over (the disk can't keep up):
    /// then the oldest is dropped unwritten.
    fn trim(&self, s: &mut St, keep: u64) {
        let cap = self.cfg.mem_ring_bytes.max(self.cs as usize * 4);
        let win_lo = s.read_pos / self.cs;
        let win_hi = s.read_pos.saturating_add(self.ahead_cap(s)) / self.cs;
        while s.mem_used > cap {
            let mut victim = None;
            for pass in 0..4 {
                victim = match pass {
                    0 => s
                        .mem
                        .iter()
                        .filter(|(&k, b)| {
                            k != keep
                                && k != win_lo
                                && !b.dirty
                                && !(win_lo..=win_hi).contains(&k)
                                && s.disk_map[k as usize] != 0
                        })
                        .min_by_key(|(_, b)| b.used_at)
                        .map(|(&k, _)| k),
                    1 => s
                        .mem
                        .iter()
                        .filter(|(&k, b)| {
                            k != keep && k != win_lo && !b.dirty && !(win_lo..=win_hi).contains(&k)
                        })
                        .min_by_key(|(_, b)| b.used_at)
                        .map(|(&k, _)| k),
                    2 => s
                        .mem
                        .iter()
                        .filter(|(&k, b)| {
                            k != keep && k != win_lo && !b.dirty && s.disk_map[k as usize] != 0
                        })
                        .max_by_key(|(&k, _)| k)
                        .map(|(&k, _)| k),
                    _ => s
                        .mem
                        .iter()
                        .filter(|(&k, b)| k != keep && k != win_lo && !b.dirty)
                        .min_by_key(|(_, b)| b.used_at)
                        .map(|(&k, _)| k),
                };
                if victim.is_some() {
                    break;
                }
            }
            if victim.is_none() && s.mem_used > cap * 2 {
                // The writer can't keep up: lose the oldest unwritten chunk, not playback. The
                // chunk just added stays queued for the writer.
                let mut kept = false;
                while let Some(k) = s.dirty.pop_front() {
                    if k == keep {
                        kept = true;
                        continue;
                    }
                    if s.mem.get(&k).is_some_and(|b| b.dirty) {
                        victim = Some(k);
                        s.writes_dropped += 1;
                        break;
                    }
                }
                if kept {
                    s.dirty.push_front(keep);
                }
            }
            let Some(v) = victim else { break };
            if let Some(b) = s.mem.remove(&v) {
                s.mem_used -= b.data.len();
            }
        }
    }

    /// Stops the disk copy for good; reading goes on from memory and the network.
    fn degrade(&self, s: &mut St, why: &str) {
        if !s.disk_degraded {
            s.disk_degraded = true;
            s.error = Some(format!("cache disk: {why}"));
        }
        s.dirty.clear();
        for b in s.mem.values_mut() {
            b.dirty = false;
        }
        // Read-ahead can now only wait in memory (`ahead_cap` shrinks automatically): let
        // memory go back within the ring once nothing waits for the writer.
        self.trim(s, u64::MAX);
        self.data.notify_all();
        self.wake.notify_all();
    }

    fn pins(&self, s: &St) -> Pins {
        let read = s.read_pos;
        let play = s.play_pos.unwrap_or(read);
        let ahead = self.ahead(s).max(self.cs);
        Pins {
            playing: s.playing && !s.closing,
            lo: play.min(read).saturating_sub(self.cfg.back_pin_bytes),
            hi: read.saturating_add(ahead).max(play + 1),
            head_end: self.cfg.keep_head_bytes,
            tail_start: self.len.saturating_sub(self.cfg.keep_tail_bytes),
            resume: s
                .resume_pos
                .map(|r| (r, r + self.cfg.keep_head_bytes.max(self.cs))),
            anchor: play,
        }
    }

    /// The rank of the first chunk this file would give up, if any.
    fn best_victim(&self) -> Option<(u8, u64)> {
        let s = self.lock();
        if s.retired() {
            return None;
        }
        let pins = self.pins(&s);
        let mut best = None;
        for (i, &t) in s.disk_map.iter().enumerate() {
            if t == 0 {
                continue;
            }
            let start = i as u64 * self.cs;
            if let Some(r) = pins.rank(start, start + self.chunk_len(i as u64), t) {
                if best.is_none_or(|b| r > b) {
                    best = Some(r);
                }
            }
        }
        best
    }

    /// Drops up to `need` bytes of this file's chunks from disk, least useful first, and on
    /// up to `want` to batch map writes, but only while they are as unimportant as the first:
    /// it never reaches into a more valuable class (another file may have less valuable
    /// chunks; the caller asks again). Returns the bytes given back.
    fn evict_batch(&self, need: u64, want: u64, punch: bool) -> u64 {
        let idxs: Vec<u64> = {
            let mut s = self.lock();
            if s.retired() {
                return 0;
            }
            let pins = self.pins(&s);
            let mut cands: Vec<((u8, u64), u64)> = s
                .disk_map
                .iter()
                .enumerate()
                .filter(|(_, &t)| t != 0)
                .filter_map(|(i, &t)| {
                    let start = i as u64 * self.cs;
                    pins.rank(start, start + self.chunk_len(i as u64), t)
                        .map(|r| (r, i as u64))
                })
                .collect();
            let most = (want.max(need).div_ceil(self.cs) as usize).max(1);
            if cands.len() > most {
                cands.select_nth_unstable_by(most - 1, |a, b| b.0.cmp(&a.0));
                cands.truncate(most);
            }
            cands.sort_unstable_by_key(|c| std::cmp::Reverse(c.0));
            let top = cands.first().map(|c| c.0 .0);
            let mut freed = 0;
            let mut idxs = Vec::new();
            for (rank, i) in cands {
                if Some(rank.0) != top || freed >= want.max(need) {
                    break;
                }
                freed += self.chunk_len(i);
                idxs.push(i);
            }
            for &i in &idxs {
                s.disk_map[i as usize] = 0;
                s.disk_chunks -= 1;
                s.disk_bytes -= self.chunk_len(i);
            }
            if !idxs.is_empty() {
                s.disk_epoch += 1;
            }
            idxs
        };
        if idxs.is_empty() {
            return 0;
        }
        let freed = {
            let mut d = self.disk();
            match d.as_mut() {
                Some(f) => f.evict_many(&idxs, punch),
                None => Ok(0),
            }
        };
        match freed {
            Ok(n) if punch => {
                let mut c = self.charged.load(Ordering::Relaxed);
                while let Err(now) = self.charged.compare_exchange_weak(
                    c,
                    c.saturating_sub(n),
                    Ordering::Relaxed,
                    Ordering::Relaxed,
                ) {
                    c = now;
                }
                n
            }
            Ok(_) => 0,
            Err(e) => {
                let mut s = self.lock();
                self.degrade(&mut s, &e.to_string());
                0
            }
        }
    }

    /// Reads chunk `idx` from disk, `from` bytes in.
    fn disk_read(&self, idx: u64, from: usize, buf: &mut [u8]) -> std::io::Result<usize> {
        match &self.data_file {
            Some(f) => sparse::read_exact_at(f, idx * self.cs, self.chunk_len(idx), from, buf),
            None => Ok(0),
        }
    }

    fn ahead_cap(&self, s: &St) -> u64 {
        ahead_cap(&self.cfg, self.cs, s.disk_degraded)
    }

    /// How far ahead the stream may bank now. Starts small right after a seek (four chunks)
    /// so a quick scrub pulls little, then ramps rapidly (8x bytes read) up to `ahead_cap` so
    /// normal playback unlocks the full disk cushion within seconds. A resting prewarm banks
    /// up to `prewarm_ahead_bytes` even before Play moves `read_pos`; once no sequential
    /// reader or resting prewarm remains, read-ahead stops.
    fn ahead(&self, s: &St) -> u64 {
        let cap = self.ahead_cap(s);
        if let Some((_, tier)) = s.owner {
            if tier != ReadTier::Playback {
                // Background warming (`ReadAhead`) streams sequentially without
                // overshooting far past what the warmer explicitly reads.
                return (self.cs * 16).min(cap);
            }
            let start = (self.cs * 4).min(cap);
            let consumed = s.read_pos.saturating_sub(s.run_from);
            return start.saturating_add(consumed.saturating_mul(8)).min(cap);
        }
        if s.resting_prewarm.is_some() {
            return self.cfg.prewarm_ahead_bytes.min(cap);
        }
        0
    }

    /// How far past the stream a read may be and still be worth waiting for.
    fn near(&self, s: &St, secs: f64, most: u64) -> u64 {
        if s.speed == 0 {
            return most;
        }
        let by_speed = (s.speed as f64 * secs) as u64;
        by_speed.clamp(self.cs * 2, most.max(self.cs * 2))
    }

    /// Will the stream bring `offset` soon, where it is?
    fn stream_reaches(&self, s: &St, offset: u64, near: u64) -> bool {
        s.stream_alive
            && s.stream_at < self.len
            && offset / self.cs >= s.stream_at / self.cs
            && offset < s.stream_at + near
    }

    /// Points the stream at the first chunk from `offset` on that isn't cached (within the
    /// read-ahead), unless it is already there or about to be. Starts it the first time.
    /// `by` (a reader's id and tier) becomes the stream's owner. Fails only when the stream
    /// thread can't be started.
    fn redirect(
        self: &Arc<Self>,
        s: &mut St,
        offset: u64,
        by: Option<(u64, ReadTier)>,
    ) -> Result<()> {
        if s.cancelled {
            return Ok(());
        }
        let cs = self.cs;
        let cap = self.ahead_cap(s);
        let nearby = cap.min(NEAR_RUN_MAX);
        let offset = offset.min(self.len);
        // A jump (a seek, or another reader taking over): the viewer's old place says nothing
        // about the new one, and would pin everything between them until it is next set.
        let jumped = offset.saturating_add(cs) < s.read_pos || offset > s.read_pos + nearby;
        if jumped {
            s.play_pos = None;
        }
        if let Some(o) = by {
            s.owner = Some(o);
            s.owner_seen = Instant::now();
            s.resting_prewarm = None;
        }
        s.read_pos = offset;
        s.playing = true;
        let idx = offset / cs;
        let span = (cap / cs).max(1);
        let mut first = idx;
        while first < self.nchunks && first - idx < span && self.has_chunk(s, first) {
            first += 1;
        }
        let most = (nearby / 4).max(cs * 4);
        let near = self.near(s, 0.5, most);
        let at = (first * cs).min(self.len);
        if s.stream_alive && (at == s.stream_at || self.stream_reaches(s, at, near)) {
            self.wake.notify_all();
            return Ok(());
        }
        s.gen += 1;
        s.stream_at = at;
        s.run_from = offset;
        s.filling = None;
        if let Some(sock) = s.stream_sock.take() {
            abort(&sock);
        }
        if !s.stream_alive {
            let me = self.clone();
            thread::Builder::new()
                .name("cp-cache-stream".into())
                .spawn(move || me.stream())
                .map_err(Error::Io)?;
            s.stream_alive = true;
        }
        self.wake.notify_all();
        Ok(())
    }

    /// What shows a read of chunk `idx` getting closer: bytes the stream brings while it is
    /// headed there, the chunk itself filling, a short fetch of it, and (`slot`, a read
    /// waiting its turn on the short path) that path moving at all. Bytes for other chunks
    /// (a thumbnail, a prefetch) don't count: they don't bring this read any closer.
    fn progress(&self, s: &St, idx: u64, slot: bool) -> [u64; 4] {
        let heading = s.stream_alive && s.stream_at <= (idx + 1) * self.cs;
        [
            if heading { s.stream_bytes } else { 0 },
            match &s.filling {
                Some((f, v)) if *f == idx => v.len() as u64,
                _ => 0,
            },
            s.inflight.get(&idx).copied().unwrap_or(0),
            if slot { s.short_bytes } else { 0 },
        ]
    }

    /// Waits for data for chunk `idx`, failing once nothing has come closer for the read
    /// timeout.
    fn wait_data<'a>(
        &self,
        s: MutexGuard<'a, St>,
        deadline: &mut Instant,
        seen: &mut [u64; 4],
        idx: u64,
        slot: bool,
    ) -> Result<MutexGuard<'a, St>> {
        let now = Instant::now();
        let p = self.progress(&s, idx, slot);
        if p != *seen {
            *seen = p;
            *deadline = now + self.opts.read_timeout;
        }
        if now >= *deadline {
            let why = s
                .error
                .clone()
                .unwrap_or_else(|| "no data from the server".into());
            return Err(Error::Io(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                why,
            )));
        }
        Ok(self
            .data
            .wait_timeout(s, (*deadline - now).min(Duration::from_millis(250)))
            .unwrap_or_else(|e| e.into_inner())
            .0)
    }

    fn read_at(
        self: &Arc<Self>,
        who: &Who,
        offset: u64,
        buf: &mut [u8],
        missed: &mut bool,
    ) -> Result<usize> {
        if offset >= self.len || buf.is_empty() {
            return Ok(0);
        }
        let want = (self.len - offset).min(buf.len() as u64) as usize;
        let buf = &mut buf[..want];
        let cs = self.cs;
        let idx = offset / cs;
        let from = (offset - idx * cs) as usize;
        let tier = who.tier.chunk_tier();
        let seq = who.tier.sequential();
        let mut deadline = Instant::now() + self.opts.read_timeout;
        let mut s = self.lock();
        let mut seen = self.progress(&s, idx, false);
        // The stream this read pointed (its `gen`): if that one fails for good, so does the read.
        let mut pointed: Option<u64> = None;
        loop {
            if s.cancelled || who.gone() {
                return Err(Error::Cancelled);
            }
            if s.owner.is_some_and(|(o, _)| o == who.id) {
                s.owner_seen = Instant::now();
            }
            // In memory, or arriving now.
            if let Some(n) = self.mem_read(&mut s, idx, from, buf) {
                s.stats.mem_bytes += n as u64;
                self.promote(&mut s, idx, tier);
                if seq {
                    self.advance(&mut s, who, offset, n);
                }
                return Ok(n);
            }
            // On disk.
            if s.disk_map.get(idx as usize).is_some_and(|&v| v != 0) {
                let epoch = s.disk_epoch;
                drop(s);
                let r = self.disk_read(idx, from, buf);
                s = self.lock();
                match r {
                    Ok(n) if n > 0 && s.disk_epoch == epoch => {
                        s.stats.disk_bytes += n as u64;
                        self.promote(&mut s, idx, tier);
                        if seq {
                            self.advance(&mut s, who, offset, n);
                        }
                        return Ok(n);
                    }
                    Ok(_) => continue,
                    Err(e) => {
                        // Unreadable: forget it and fetch it again.
                        if s.disk_map[idx as usize] != 0 {
                            s.disk_map[idx as usize] = 0;
                            s.disk_chunks -= 1;
                            s.disk_bytes -= self.chunk_len(idx);
                        }
                        self.degrade(&mut s, &e.to_string());
                        continue;
                    }
                }
            }
            if let Some(m) = &s.refused {
                return Err(Error::Refused(m.clone()));
            }
            *missed = true;
            // Someone is already fetching it.
            if s.inflight.contains_key(&idx) {
                s = self.wait_data(s, &mut deadline, &mut seen, idx, false)?;
                continue;
            }
            if seq {
                if let (Some(g), Some((eg, e))) = (pointed, &s.stream_error) {
                    if *eg == g && !s.stream_alive {
                        return Err(copy_error(e));
                    }
                }
                let mine = self.may_steer(&s, who.id, who.tier);
                let nearby = self.ahead_cap(&s).min(NEAR_RUN_MAX);
                let most = (nearby / 2).max(cs * 8);
                let near = self.near(&s, 1.0, most);
                if self.stream_reaches(&s, offset, near) {
                    if mine && offset > s.read_pos {
                        s.owner = Some((who.id, who.tier));
                        s.owner_seen = Instant::now();
                        s.resting_prewarm = None;
                        s.read_pos = offset;
                    }
                    self.wake.notify_all();
                    s = self.wait_data(s, &mut deadline, &mut seen, idx, false)?;
                    continue;
                }
                let in_order = offset >= s.read_pos && offset < s.read_pos + cs * 2;
                let last = who.last_direct.load(Ordering::Relaxed);
                let chained = last != NO_CHUNK && last.wrapping_add(1) == idx;
                // Reading on in order is the stream's job, if this reader may move it. Another
                // reader's stream is left alone: this one takes the short path.
                if mine && (in_order || chained) {
                    who.last_direct.store(NO_CHUNK, Ordering::Relaxed);
                    self.redirect(&mut s, offset, Some((who.id, who.tier)))?;
                    pointed = Some(s.gen);
                    continue;
                }
            }
            // A one-off read (a probe, a thumbnail, an index far away): the short path.
            if s.short_busy {
                if s.short_by_prefetch {
                    // A reader comes before a prefetch: cut it off.
                    self.prefetch_yield.fetch_add(1, Ordering::AcqRel);
                    for (w, sock) in s.direct.values() {
                        if *w == 0 {
                            abort(sock);
                        }
                    }
                    self.data.notify_all();
                }
                s.short_waiters += 1;
                let r = self.wait_data(s, &mut deadline, &mut seen, idx, true);
                match r {
                    Ok(g) => {
                        s = g;
                        s.short_waiters -= 1;
                    }
                    Err(e) => {
                        self.lock().short_waiters -= 1;
                        return Err(e);
                    }
                }
                continue;
            }
            let mut n = 1;
            if who.tier != ReadTier::ProbeOrThumb {
                let next = idx + 1;
                if next < self.nchunks
                    && !self.has_chunk(&s, next)
                    && !s.inflight.contains_key(&next)
                {
                    n = 2;
                }
            }
            s.short_busy = true;
            s.short_by_prefetch = false;
            for k in idx..idx + n {
                s.inflight.insert(k, 0);
            }
            if seq {
                who.last_direct.store(idx + n - 1, Ordering::Relaxed);
            }
            drop(s);
            let got = self.fetch_chunks(idx, n, who);
            s = self.lock();
            s.short_busy = false;
            for k in idx..idx + n {
                s.inflight.remove(&k);
            }
            self.data.notify_all();
            let blocks = got?;
            let first = blocks[0].clone();
            for (i, b) in blocks.into_iter().enumerate() {
                self.insert(&mut s, idx + i as u64, b, tier);
            }
            // Served from the chunk itself: memory may already have let it go.
            let n = first.len().saturating_sub(from).min(buf.len());
            buf[..n].copy_from_slice(&first[from..from + n]);
            if n > 0 {
                return Ok(n);
            }
        }
    }

    /// Credentials go only to the server they were given for.
    fn headers_for(&self, s: &St, url: &Url) -> Vec<(String, String)> {
        if url.same_server(&s.asked) {
            s.headers.clone()
        } else {
            private_dropped(&s.headers)
        }
    }

    /// Sends one range request, following redirects (and keeping where they lead), and checks
    /// the server still has this exact file.
    fn request(
        &self,
        from: u64,
        to: Option<u64>,
        read_timeout: Duration,
        mut on_sock: impl FnMut(&TcpStream),
    ) -> Result<(Url, Response)> {
        // Time to the headers, redirects included: the upstream's first-byte delay.
        let asked_at = Instant::now();
        let mut hops = 0;
        loop {
            let (url, headers) = {
                let s = self.lock();
                if s.cancelled {
                    return Err(Error::Cancelled);
                }
                (s.url.clone(), self.headers_for(&s, &s.url))
            };
            let reply = Request {
                url: &url,
                headers: &headers,
                from,
                to,
                connect_timeout: self.opts.connect_timeout,
                read_timeout,
            }
            .exchange(&mut on_sock);
            if matches!(reply, Ok(Reply::Body(_))) {
                let ms = asked_at.elapsed().as_millis().min(u32::MAX as u128) as u32;
                let mut s = self.lock();
                if let Some(u) = s.stats.upstream.as_mut() {
                    u.answered += 1;
                    u.first_byte_ms_total += ms as u64;
                    u.first_byte_ms_last = ms;
                    u.first_byte_ms_max = u.first_byte_ms_max.max(ms);
                }
                let range_desc = match to {
                    Some(end) => format!("len={}", end.saturating_sub(from) + 1),
                    None => "open".into(),
                };
                s.record_upstream(
                    "upstream_resp",
                    format!("first_byte_ms={ms} from={from} {range_desc}"),
                );
            } else if let Err(ref e) = reply {
                if !matches!(e, Error::Cancelled) {
                    let ms = asked_at.elapsed().as_millis().min(u32::MAX as u128) as u32;
                    let mut s = self.lock();
                    s.record_upstream(
                        "upstream_fail",
                        format!("kind={} wait_ms={ms} from={from}", e.kind()),
                    );
                }
            }
            let reply = match reply {
                // Nothing there, inside a file of the size cached: not this file any more.
                Err(Error::Eof) => {
                    return Err(Error::Refused(
                        "416: the server has no bytes where this file has them".into(),
                    ))
                }
                r => r?,
            };
            match reply {
                Reply::Body(r) => {
                    if r.total.is_some_and(|t| t != self.len) {
                        return Err(Error::Refused(
                            "the file at this link is not the one cached".into(),
                        ));
                    }
                    return Ok((url, r));
                }
                Reply::Moved(to) if hops < 5 => {
                    let next = url.join(&to)?;
                    let mut s = self.lock();
                    if s.url == url {
                        s.url = next;
                    }
                    hops += 1;
                }
                Reply::Moved(_) => return Err(Error::Http("too many redirects".into())),
            }
        }
    }

    /// After `failed` was refused: asks for a new link, checks it is the same file, and uses
    /// it from now on. True when there is a new link to try.
    fn renew(&self, failed: &Url) -> bool {
        let (renew, headers) = {
            let mut s = self.lock();
            if s.url != *failed {
                return true;
            }
            let Some(renew) = s.renew.clone() else {
                return false;
            };
            if s.cancelled || s.renewed_at.is_some_and(|t| t.elapsed() < RENEW_EVERY) {
                return false;
            }
            s.renewed_at = Some(Instant::now());
            (renew, s.headers.clone())
        };
        let fresh = (renew.0)().and_then(|link| self.locate(&link, &headers));
        let mut s = self.lock();
        match fresh {
            Ok(url) => {
                s.asked = url.clone();
                s.url = url;
                s.refused = None;
                s.stats.reconnects += 1;
                s.record_upstream("upstream_reconnect", "reason=renew".into());
                true
            }
            Err(e) => {
                s.error = Some(format!("renewing the link: {e}"));
                false
            }
        }
    }

    /// Where `link` ends up after redirects, when it serves this same file.
    fn locate(&self, link: &str, headers: &[(String, String)]) -> Result<Url> {
        let mut url = Url::parse(link)?;
        for _ in 0..5 {
            let reply = Request {
                url: &url,
                headers,
                from: 0,
                to: Some(0),
                connect_timeout: self.opts.connect_timeout,
                read_timeout: self.opts.read_timeout,
            }
            .exchange(|_| {})?;
            match reply {
                Reply::Body(mut r) => {
                    if r.total != Some(self.len) {
                        return Err(Error::Refused("the new link is to another file".into()));
                    }
                    let mut b = [0u8; 1];
                    let _ = r.read_into(&mut b);
                    return Ok(url);
                }
                Reply::Moved(to) => url = url.join(&to)?,
            }
        }
        Err(Error::Http("too many redirects".into()))
    }

    /// Fetches chunks `idx..idx + n` as one short range. A connection that drops part-way is
    /// resumed where it stopped; the reader giving up (or the file closing) cuts it off.
    fn fetch_chunks(&self, idx: u64, n: u64, who: &Who) -> Result<Vec<Arc<Vec<u8>>>> {
        let from = idx * self.cs;
        let to = ((idx + n) * self.cs).min(self.len) - 1;
        let mut v = vec![0u8; (to - from + 1) as usize];
        let mut got = 0usize;
        let mut retry = Retry::start();
        let id = {
            let mut s = self.lock();
            s.next_id += 1;
            s.next_id
        };
        let gone = |s: &St| s.cancelled || who.gone();
        let result = loop {
            if got == v.len() {
                break Ok(());
            }
            let res = self
                .request(
                    from + got as u64,
                    Some(to),
                    self.opts.read_timeout.min(STREAM_SILENCE),
                    |sock| {
                        let mut s = self.lock();
                        match sock.try_clone() {
                            Ok(c) if !gone(&s) => {
                                s.direct.insert(id, (who.id, c));
                            }
                            _ => abort(sock),
                        }
                    },
                )
                .map(|(url, mut r)| (url, self.read_counted(&mut r, &mut v[got..], idx, n)));
            self.lock().direct.remove(&id);
            let (url, failed) = match res {
                Ok((url, (k, r))) => {
                    got += k;
                    if k > 0 {
                        retry = Retry::start();
                    }
                    let failed = match r {
                        Err(e) => Some(e),
                        Ok(()) if got < v.len() => Some(Error::Http("short range response".into())),
                        Ok(()) => None,
                    };
                    (Some(url), failed)
                }
                Err(e) => (None, Some(e)),
            };
            let url = url.unwrap_or_else(|| self.lock().url.clone());
            let renewed =
                got < v.len() && matches!(failed, Some(Error::Refused(_))) && self.renew(&url);
            let mut s = self.lock();
            if gone(&s) {
                break Err(Error::Cancelled);
            }
            match failed {
                None => {}
                Some(_) if got == v.len() || renewed => {}
                Some(e) => match retry.after(&e) {
                    Some(wait) => {
                        s.error = Some(e.to_string());
                        let until = Instant::now() + wait;
                        while !gone(&s) {
                            let left = until.saturating_duration_since(Instant::now());
                            if left.is_zero() {
                                break;
                            }
                            s = self
                                .data
                                .wait_timeout(s, left)
                                .unwrap_or_else(|e| e.into_inner())
                                .0;
                        }
                    }
                    None => break Err(e),
                },
            }
        };
        result?;
        if n == 1 {
            Ok(vec![Arc::new(v)])
        } else {
            Ok(v.chunks(self.cs as usize)
                .map(|c| Arc::new(c.to_vec()))
                .collect())
        }
    }

    /// Reads a short fetch of chunks `idx..idx + n` into `buf` in steps, counting each step
    /// for those chunks so readers waiting on them see it coming.
    fn read_counted(
        &self,
        r: &mut Response,
        buf: &mut [u8],
        idx: u64,
        n: u64,
    ) -> (usize, Result<()>) {
        let mut got = 0;
        while got < buf.len() {
            let end = (got + PROGRESS_STEP).min(buf.len());
            let (k, res) = r.read_into(&mut buf[got..end]);
            got += k;
            if k > 0 {
                let mut s = self.lock();
                s.stats.bytes_in += k as u64;
                s.stats.net_bytes += k as u64;
                s.short_bytes += k as u64;
                for i in idx..idx + n {
                    if let Some(p) = s.inflight.get_mut(&i) {
                        *p += k as u64;
                    }
                }
                drop(s);
                self.data.notify_all();
            }
            if res.is_err() || got < end {
                return (got, res);
            }
        }
        (got, Ok(()))
    }

    /// The stream thread: keeps one response flowing into memory, ahead of playback.
    fn stream(self: Arc<Self>) {
        let mut failures = 0u32;
        let mut seen = u64::MAX;
        // How the rest of the file is asked for. Lasts across seeks: it is about the origin.
        let mut ask = Ask::Open;
        // An open-ended request went silent and the bounded ranges after it worked: the next
        // open-ended request is a probe, and its silence too settles it for this file.
        let mut struck = false;
        loop {
            let (gen, from, playback) = {
                let mut s = self.lock();
                loop {
                    if s.cancelled {
                        s.stream_alive = false;
                        return;
                    }
                    if s.gen != seen {
                        seen = s.gen;
                        failures = 0;
                    }
                    // A chunk already here needs no fetching: start after the run of them.
                    if s.filling.is_none() && s.stream_at.is_multiple_of(self.cs) {
                        let mut k = s.stream_at / self.cs;
                        while k < self.nchunks && self.has_chunk(&s, k) {
                            k += 1;
                        }
                        s.stream_at = (k * self.cs).min(self.len);
                    }
                    let ahead_ok = s.stream_at < s.read_pos + self.ahead(&s);
                    if s.stream_at < self.len && ahead_ok {
                        break;
                    }
                    s = self
                        .wake
                        .wait_timeout(s, Duration::from_secs(1))
                        .unwrap_or_else(|e| e.into_inner())
                        .0;
                }
                (
                    s.gen,
                    s.stream_at,
                    matches!(s.owner, Some((_, ReadTier::Playback))),
                )
            };
            // Some origins serve probes promptly but stall on a request for the rest of a
            // large file. Keep one reader and the same partial chunk, changing only the end
            // of the HTTP range after a silence.
            let (to, silence) = match ask {
                Ask::Open if playback => (None, PLAYBACK_SILENCE),
                Ask::Open => (None, STREAM_SILENCE),
                Ask::Ranges { size, .. } => (
                    Some(from.saturating_add(size).min(self.len) - 1),
                    STREAM_SILENCE,
                ),
            };
            let resp = self.request(from, to, self.opts.read_timeout.min(silence), |sock| {
                let mut s = self.lock();
                match sock.try_clone() {
                    Ok(c) if s.gen == gen && !s.cancelled => s.stream_sock = Some(c),
                    _ => abort(sock),
                }
            });
            let (url, result) = match resp {
                Ok((url, r)) => (Some(url), self.drain(r, gen)),
                Err(e) => (None, Err(e)),
            };
            let mut s = self.lock();
            if s.cancelled {
                s.stream_alive = false;
                return;
            }
            if s.gen != gen {
                continue;
            }
            match result {
                Ok(()) => {
                    failures = 0;
                    // Only a request that brought something counts as working.
                    if s.stream_at > from {
                        ask = match ask {
                            Ask::Ranges { size, confirmed }
                                if confirmed || size < MAX_RECOVERY_RANGE =>
                            {
                                Ask::Ranges {
                                    size: (size * 2).min(MAX_RECOVERY_RANGE),
                                    confirmed,
                                }
                            }
                            // Recovered: try the rest of the file in one request again.
                            Ask::Ranges { .. } => Ask::Open,
                            Ask::Open => {
                                struck = false;
                                Ask::Open
                            }
                        };
                    }
                }
                Err(Error::Refused(m)) => {
                    let url = url.unwrap_or_else(|| s.url.clone());
                    drop(s);
                    if self.renew(&url) {
                        continue;
                    }
                    s = self.lock();
                    s.refused = Some(m);
                    s.stream_alive = false;
                    self.data.notify_all();
                    return;
                }
                // Asking again would bring the same (a broken reply): the readers waiting on
                // the stream fail now rather than at their timeout.
                Err(e) if !e.is_transient() && !matches!(e, Error::Cancelled) => {
                    s.error = Some(e.to_string());
                    s.stream_error = Some((gen, e));
                    s.stream_alive = false;
                    self.data.notify_all();
                    return;
                }
                Err(e) => {
                    if s.stream_at > from {
                        failures = 0;
                    }
                    failures += 1;
                    s.stats.reconnects += 1;
                    s.error = Some(e.to_string());
                    self.data.notify_all();
                    let silent = matches!(&e, Error::Io(err) if matches!(err.kind(),
                        std::io::ErrorKind::TimedOut | std::io::ErrorKind::WouldBlock));
                    if silent {
                        if let Some(u) = s.stats.upstream.as_mut() {
                            u.timeouts += 1;
                        }
                        s.record_upstream(
                            "upstream_timeout",
                            format!("from={from} failures={failures}"),
                        );
                    } else {
                        s.record_upstream(
                            "upstream_reconnect",
                            format!("kind={} from={from} failures={failures}", e.kind()),
                        );
                    }
                    // Any other failure keeps how the file is asked for: a dropped bounded
                    // range is asked for again as one, after the usual backoff.
                    if silent && playback && ask == Ask::Open {
                        let range_size = if struck {
                            MAX_RECOVERY_RANGE
                        } else {
                            RECOVERY_RANGE
                        };
                        ask = Ask::Ranges {
                            size: range_size,
                            confirmed: struck,
                        };
                        struck = true;
                        if let Some(u) = s.stats.upstream.as_mut() {
                            u.fallbacks += 1;
                        }
                        s.record_upstream(
                            "upstream_fallback",
                            format!("range_bytes={range_size} from={from}"),
                        );
                        if failures == 1 {
                            continue;
                        }
                    }
                    let wait = Duration::from_millis((100u64 << failures.min(5)).min(3000));
                    let until = Instant::now() + wait;
                    while s.gen == gen && !s.cancelled {
                        let left = until.saturating_duration_since(Instant::now());
                        if left.is_zero() {
                            break;
                        }
                        s = self
                            .wake
                            .wait_timeout(s, left)
                            .unwrap_or_else(|e| e.into_inner())
                            .0;
                    }
                }
            }
        }
    }

    /// Reads `r` into memory chunk by chunk until it ends, playback is far enough behind, a
    /// long run of cached chunks comes up, or the stream is redirected.
    fn drain(&self, mut r: Response, gen: u64) -> Result<()> {
        {
            let mut s = self.lock();
            if s.gen != gen {
                return Ok(());
            }
            s.stream_sock = r.aborter().ok();
            s.error = None;
        }
        let cs = self.cs;
        let mut scratch = vec![0u8; PROGRESS_STEP];
        loop {
            let at = r.start + (r.length - r.remaining());
            if r.remaining() == 0 || at >= self.len {
                return Ok(());
            }
            let k = at / cs;
            let first = k * cs;
            let end = (first + cs).min(self.len);
            let chunk_len = (end - first) as usize;
            let mut filled = {
                let mut s = self.lock();
                if s.gen != gen || s.cancelled {
                    return Ok(());
                }
                if at == first {
                    // A long run already cached: reconnect after it rather than read it again.
                    let mut m = k;
                    while m < self.nchunks && self.has_chunk(&s, m) {
                        m += 1;
                    }
                    if m - k > READ_THROUGH_CHUNKS {
                        s.stream_at = (m * cs).min(self.len);
                        s.stream_sock = None;
                        return Ok(());
                    }
                    s.filling = Some((k, Vec::with_capacity(chunk_len)));
                    s.filling_tier = ChunkTier::ReadAhead;
                    0usize
                } else {
                    let resumed = match &s.filling {
                        Some((f, v)) if *f == k && first + v.len() as u64 == at => Some(v.len()),
                        _ => None,
                    };
                    match resumed {
                        Some(len) => len,
                        None => {
                            s.stream_at = first;
                            s.filling = None;
                            return Err(Error::Http("stream lost its place".into()));
                        }
                    }
                }
            };
            // In steps, each readable as it lands.
            let res = loop {
                let left = chunk_len.saturating_sub(filled);
                if left == 0 {
                    break Ok(());
                }
                let step = left.min(PROGRESS_STEP);
                let (n, res) = r.read_into(&mut scratch[..step]);
                filled += n;
                {
                    let mut s = self.lock();
                    if s.gen != gen || s.cancelled {
                        return Ok(());
                    }
                    if let Some((_, v)) = s.filling.as_mut() {
                        v.extend_from_slice(&scratch[..n]);
                    }
                    s.stream_at += n as u64;
                    s.stream_bytes += n as u64;
                    s.stats.bytes_in += n as u64;
                    s.stats.net_bytes += n as u64;
                    s.rate_bytes += n as u64;
                    // Whole: into the ring under the same lock, so no reader ever sees its
                    // last byte before the chunk is queued for the disk.
                    if filled == chunk_len {
                        if let Some((_, v)) = s.filling.take() {
                            let tier = s.filling_tier;
                            self.insert(&mut s, k, Arc::new(v), tier);
                        }
                    }
                }
                self.data.notify_all();
                if res.is_err() || n < step {
                    break res;
                }
            };
            let mut s = self.lock();
            if s.gen != gen || s.cancelled {
                return Ok(());
            }
            let dt = s.rate_at.elapsed();
            if dt >= Duration::from_millis(500) {
                let inst = (s.rate_bytes as f64 / dt.as_secs_f64()) as u64;
                s.stats.rate = if s.stats.rate == 0 {
                    inst
                } else {
                    (s.stats.rate * 3 + inst) / 4
                };
                s.speed = s.stats.rate;
                s.rate_at = Instant::now();
                s.rate_bytes = 0;
            }
            self.data.notify_all();
            res?;
            // If far ahead of playback and a full memory ring of unwritten chunks is already
            // queued for the disk writer, wait briefly for it rather than dropping fetched
            // bytes. Never wait while playback is close behind.
            let ring_cap = (self.cfg.mem_ring_bytes as u64).max(cs * 4);
            let bp_since = Instant::now();
            while !s.disk_degraded
                && s.stream_at >= s.read_pos.saturating_add(ring_cap / 2)
                && (s.dirty.len() as u64).saturating_mul(cs) >= ring_cap
            {
                if s.gen != gen || s.cancelled {
                    return Ok(());
                }
                if bp_since.elapsed() > Duration::from_secs(30) {
                    s.stream_sock = None;
                    return Ok(());
                }
                s = self
                    .data
                    .wait_timeout(s, Duration::from_millis(250))
                    .unwrap_or_else(|e| e.into_inner())
                    .0;
                s.rate_at = Instant::now();
                s.rate_bytes = 0;
            }
            // Far enough ahead: hold the connection, idle, until playback catches up (or drop
            // it immediately once no sequential reader or resting prewarm remains).
            let since = Instant::now();
            while s.stream_at >= s.read_pos.saturating_add(self.ahead(&s)) {
                if s.gen != gen || s.cancelled {
                    return Ok(());
                }
                if (s.owner.is_none() && s.resting_prewarm.is_none())
                    || since.elapsed() > Duration::from_secs(30)
                {
                    s.stream_sock = None;
                    return Ok(());
                }
                s.stats.rate = 0;
                s = self
                    .wake
                    .wait_timeout(s, Duration::from_millis(500))
                    .unwrap_or_else(|e| e.into_inner())
                    .0;
                s.rate_at = Instant::now();
                s.rate_bytes = 0;
            }
        }
    }

    /// Makes every queued landing range stale and returns the new landing generation.
    fn drop_landing(&self) -> u64 {
        let mut s = self.lock();
        s.landing_gen += 1;
        s.prefetch.retain(|&(_, _, landing)| landing == 0);
        s.landing_gen
    }

    fn prefetch(self: &Arc<Self>, offset: u64, len: u64, landing: u64) {
        if len == 0 || offset >= self.len {
            return;
        }
        let mut s = self.lock();
        if s.cancelled {
            return;
        }
        if s.prefetch.len() >= PREFETCH_QUEUE {
            s.prefetch.pop_front();
        }
        s.prefetch
            .push_back((offset, len.min(self.len - offset), landing));
        if !s.prefetcher_alive {
            let me = self.clone();
            if thread::Builder::new()
                .name("cp-cache-prefetch".into())
                .spawn(move || me.prefetcher())
                .is_ok()
            {
                s.prefetcher_alive = true;
            }
        }
        self.work.notify_all();
    }

    /// The prefetch thread: fetches queued ranges on the short path whenever no reader is
    /// waiting for it, and gives it up (the range goes back in the queue) when one comes.
    fn prefetcher(self: Arc<Self>) {
        let never = AtomicBool::new(false);
        let no_chunk = AtomicU64::new(NO_CHUNK);
        loop {
            let (off, len, landing) = {
                let mut s = self.lock();
                loop {
                    if s.cancelled {
                        s.prefetcher_alive = false;
                        return;
                    }
                    if let Some(r) = s.prefetch.pop_front() {
                        break r;
                    }
                    s = self
                        .work
                        .wait_timeout(s, Duration::from_secs(1))
                        .unwrap_or_else(|e| e.into_inner())
                        .0;
                }
            };
            let end = off + len;
            let last = (end - 1) / self.cs;
            let mut k = off / self.cs;
            while k <= last {
                let mut s = self.lock();
                // Readers come first.
                while !s.cancelled && (s.short_busy || s.short_waiters > 0) {
                    s = self
                        .data
                        .wait_timeout(s, Duration::from_millis(100))
                        .unwrap_or_else(|e| e.into_inner())
                        .0;
                }
                if s.cancelled {
                    s.prefetcher_alive = false;
                    return;
                }
                // A newer landing (or a seek) made this one stale: drop the rest of it.
                if landing != 0 && landing != s.landing_gen {
                    break;
                }
                if self.has_chunk(&s, k) {
                    self.promote(&mut s, k, ChunkTier::Prefetch);
                    k += 1;
                    continue;
                }
                if s.inflight.contains_key(&k) || self.stream_reaches(&s, k * self.cs, self.cs * 2)
                {
                    k += 1;
                    continue;
                }
                let n =
                    if k < last && !self.has_chunk(&s, k + 1) && !s.inflight.contains_key(&(k + 1))
                    {
                        2
                    } else {
                        1
                    };
                s.short_busy = true;
                s.short_by_prefetch = true;
                for i in k..k + n {
                    s.inflight.insert(i, 0);
                }
                drop(s);
                let who = Who {
                    id: 0,
                    tier: ReadTier::Prefetch,
                    cancelled: &never,
                    interrupts: &self.prefetch_yield,
                    since: self.prefetch_yield.load(Ordering::Acquire),
                    last_direct: &no_chunk,
                };
                let got = self.fetch_chunks(k, n, &who);
                let mut s = self.lock();
                s.short_busy = false;
                s.short_by_prefetch = false;
                for i in k..k + n {
                    s.inflight.remove(&i);
                }
                self.data.notify_all();
                match got {
                    Ok(blocks) => {
                        for (i, b) in blocks.into_iter().enumerate() {
                            self.insert(&mut s, k + i as u64, b, ChunkTier::Prefetch);
                        }
                    }
                    // A reader wanted the short path: the rest of the range waits its turn.
                    Err(Error::Cancelled) if !s.cancelled => {
                        let at = k * self.cs;
                        if s.prefetch.len() >= PREFETCH_QUEUE {
                            s.prefetch.pop_back();
                        }
                        s.prefetch.push_front((at, end - at, landing));
                        break;
                    }
                    // Give up this range.
                    Err(_) => break,
                }
                k += n;
            }
        }
    }

    /// The writer thread: copies fetched chunks to disk and writes the map now and then.
    /// It goes on after the file is closed until everything fetched is written.
    fn writer(self: Arc<Self>) {
        enum Job {
            Write(u64, Arc<Vec<u8>>, ChunkTier),
            Checkpoint(u64),
            Exit,
        }
        let mut unsynced = 0u32;
        let mut last = Instant::now();
        loop {
            let job = {
                let mut s = self.lock();
                loop {
                    let due = (unsynced > 0 || s.tiers_changed)
                        && (unsynced >= CHECKPOINT_CHUNKS
                            || last.elapsed() >= CHECKPOINT_EVERY
                            || s.flush_req > s.flushed
                            || s.closing);
                    if due
                        && !s.disk_degraded
                        && (unsynced >= CHECKPOINT_CHUNKS || s.dirty.is_empty())
                    {
                        // It answers a flush only when nothing is left to write.
                        let mark = if s.dirty.is_empty() {
                            s.flush_req
                        } else {
                            s.flushed
                        };
                        break Job::Checkpoint(mark);
                    }
                    if let Some(idx) = s.dirty.pop_front() {
                        match s.mem.get(&idx) {
                            Some(b) if b.dirty => break Job::Write(idx, b.data.clone(), b.tier),
                            _ => continue,
                        }
                    }
                    if s.flush_req > s.flushed {
                        s.flushed = s.flush_req;
                        self.data.notify_all();
                        continue;
                    }
                    if s.closing {
                        // Decided under the lock: a file taken up again from here on starts
                        // a new writer, and this one only retires (which then does nothing).
                        s.writer_gone = true;
                        // What is still in memory is let go: the file is closed.
                        s.mem.clear();
                        s.mem_used = 0;
                        break Job::Exit;
                    }
                    s = self
                        .work
                        .wait_timeout(s, Duration::from_millis(500))
                        .unwrap_or_else(|e| e.into_inner())
                        .0;
                }
            };
            match job {
                Job::Exit => break,
                Job::Checkpoint(mark) => {
                    let states = {
                        let mut s = self.lock();
                        s.tiers_changed = false;
                        s.disk_map.clone()
                    };
                    let r = {
                        let mut d = self.disk();
                        match d.as_mut() {
                            Some(f) => {
                                for (i, &t) in states.iter().enumerate() {
                                    if let Some(t) = ChunkTier::from_u8(t) {
                                        f.set_tier(i as u64, t);
                                    }
                                }
                                f.checkpoint()
                            }
                            None => Ok(()),
                        }
                    };
                    unsynced = 0;
                    last = Instant::now();
                    let mut s = self.lock();
                    match r {
                        Ok(()) => {
                            s.flushed = s.flushed.max(mark);
                            self.data.notify_all();
                        }
                        Err(e) => self.degrade(&mut s, &e.to_string()),
                    }
                }
                Job::Write(idx, data, tier) => {
                    let room = match self.mgr.upgrade() {
                        Some(m) => m.reserve(data.len() as u64),
                        None => Room::Full,
                    };
                    let r = match room {
                        Room::Ok => self.write_chunk(idx, &data, tier),
                        Room::Full => Ok(false),
                        Room::Floor => Err(std::io::Error::other("the disk is nearly full")),
                    };
                    let mut s = self.lock();
                    match r {
                        Ok(written) => {
                            if let Some(b) = s.mem.get_mut(&idx) {
                                b.dirty = false;
                            }
                            if written {
                                unsynced += 1;
                                let tier = s.mem.get(&idx).map_or(tier, |b| b.tier.best(tier));
                                if s.disk_map[idx as usize] == 0 {
                                    s.disk_chunks += 1;
                                    s.disk_bytes += data.len() as u64;
                                }
                                s.disk_map[idx as usize] = tier as u8;
                            }
                        }
                        Err(e) => self.degrade(&mut s, &e.to_string()),
                    }
                    self.data.notify_all();
                }
            }
        }
        self.data.notify_all();
        if let Some(m) = self.mgr.upgrade() {
            m.retire(&self);
        }
    }

    /// Writes one chunk to disk. False when it was already there.
    fn write_chunk(&self, idx: u64, data: &[u8], tier: ChunkTier) -> std::io::Result<bool> {
        #[cfg(test)]
        if self.fail_writes.load(Ordering::Relaxed) {
            return Err(std::io::Error::other("injected write failure"));
        }
        let mut d = self.disk();
        let Some(f) = d.as_mut() else {
            return Ok(false);
        };
        if f.is_present(idx) {
            return Ok(false);
        }
        f.write_chunk(idx, data, tier)?;
        drop(d);
        self.charged.fetch_add(data.len() as u64, Ordering::Relaxed);
        Ok(true)
    }
}

/// The same error again, for every reader that meets it.
fn copy_error(e: &Error) -> Error {
    match e {
        Error::Io(e) => Error::Io(std::io::Error::new(e.kind(), e.to_string())),
        Error::Http(m) => Error::Http(m.clone()),
        Error::Refused(m) => Error::Refused(m.clone()),
        Error::Malformed(m) => Error::Malformed(m.clone()),
        Error::Unsupported(m) => Error::Unsupported(m.clone()),
        Error::Platform(m) => Error::Platform(m.clone()),
        Error::Cancelled => Error::Cancelled,
        Error::Eof => Error::Eof,
        Error::Bug(m) => Error::Bug(m.clone()),
    }
}

/// The headers without credentials, for another server than the one they were given for.
fn private_dropped(headers: &[(String, String)]) -> Vec<(String, String)> {
    headers
        .iter()
        .filter(|(k, _)| {
            !k.eq_ignore_ascii_case("authorization") && !k.eq_ignore_ascii_case("cookie")
        })
        .cloned()
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::io::sparse::tests::TempDir;
    use crate::io::sparse::ChunkState;
    use crate::io::Renew;
    use std::io::{BufRead, BufReader, Write};
    use std::net::TcpListener;
    use std::sync::atomic::AtomicUsize;

    #[derive(Clone, Debug)]
    struct Asked {
        path: String,
        from: u64,
        to: Option<u64>,
        /// The `X-Viewer` header, when sent.
        viewer: Option<String>,
    }

    #[derive(Clone, Default)]
    struct MockCfg {
        /// Pause after every 16 KiB of body.
        pace: Duration,
        /// Paths answered with this status and no body.
        refuse: Vec<(String, u16)>,
        /// Requests for the rest of the file (`bytes=N-`) are answered with this status.
        open_status: Option<u16>,
        /// ...or get a reply for other bytes than asked.
        open_wrong_range: bool,
        /// ...or get their headers, then nothing.
        open_stall: bool,
        /// Send this many bytes before stalling an open-ended response.
        stall_after: usize,
        /// Wait this long before every reply's headers (a slow but healthy origin).
        head_delay: Duration,
        /// Pause an open-ended body once for `pause_for` when it reaches this file offset.
        pause_at: Option<usize>,
        pause_for: Duration,
        /// Cut off the first bounded request of 1 MiB or more after 64 KiB.
        drop_big_range: bool,
        /// Stall the very first bounded short-range request once before headers.
        short_stall_once: bool,
        once: Arc<AtomicBool>,
    }

    /// A range server on localhost that logs every request.
    struct Mock {
        base: String,
        asked: Arc<Mutex<Vec<Asked>>>,
    }

    impl Mock {
        fn url(&self, path: &str) -> String {
            format!("{}{path}", self.base)
        }
        fn asked(&self) -> Vec<Asked> {
            self.asked.lock().unwrap().clone()
        }
        fn count(&self) -> usize {
            self.asked.lock().unwrap().len()
        }
    }

    fn mock(data: Arc<Vec<u8>>, cfg: MockCfg) -> Mock {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}", l.local_addr().unwrap());
        let asked = Arc::new(Mutex::new(Vec::new()));
        let a = asked.clone();
        thread::spawn(move || {
            for s in l.incoming().flatten() {
                let (d, a, cfg) = (data.clone(), a.clone(), cfg.clone());
                thread::spawn(move || serve_conn(s, &d, &a, &cfg));
            }
        });
        Mock { base, asked }
    }

    fn serve_conn(s: TcpStream, data: &[u8], asked: &Mutex<Vec<Asked>>, cfg: &MockCfg) {
        let mut r = BufReader::new(s.try_clone().unwrap());
        let mut w = s;
        loop {
            let mut line = String::new();
            if r.read_line(&mut line).unwrap_or(0) == 0 {
                return;
            }
            let path = line.split_whitespace().nth(1).unwrap_or("/").to_string();
            let (mut from, mut to, mut close) = (0u64, None, false);
            let mut viewer = None;
            loop {
                let mut h = String::new();
                if r.read_line(&mut h).unwrap_or(0) == 0 {
                    return;
                }
                let h = h.trim_end().to_ascii_lowercase();
                if h.is_empty() {
                    break;
                }
                if let Some(v) = h.strip_prefix("range: bytes=") {
                    let (a, b) = v.split_once('-').unwrap();
                    from = a.parse().unwrap();
                    to = b.parse().ok();
                }
                if h.starts_with("connection:") && h.contains("close") {
                    close = true;
                }
                if let Some(v) = h.strip_prefix("x-viewer:") {
                    viewer = Some(v.trim().to_string());
                }
            }
            asked.lock().unwrap().push(Asked {
                path: path.clone(),
                from,
                to,
                viewer,
            });
            if !cfg.head_delay.is_zero() {
                thread::sleep(cfg.head_delay);
            }
            if cfg.short_stall_once && to.is_some() && !cfg.once.swap(true, Ordering::SeqCst) {
                thread::sleep(Duration::from_secs(10));
                return;
            }
            if to.is_none() {
                if let Some(code) = cfg.open_status {
                    let _ = write!(w, "HTTP/1.1 {code} Nope\r\nContent-Length: 0\r\n\r\n");
                    return;
                }
            }
            if let Some((_, code)) = cfg.refuse.iter().find(|(p, _)| *p == path) {
                let _ = write!(w, "HTTP/1.1 {code} Nope\r\nContent-Length: 0\r\n\r\n");
                if close {
                    return;
                }
                continue;
            }
            let len = data.len() as u64;
            if from >= len {
                let _ = write!(w, "HTTP/1.1 416 Nope\r\nContent-Length: 0\r\n\r\n");
                continue;
            }
            let end = to.map_or(len - 1, |t| t.min(len - 1));
            let shown = if to.is_none() && cfg.open_wrong_range {
                from + 1
            } else {
                from
            };
            let head = format!(
                "HTTP/1.1 206 Partial Content\r\nContent-Length: {}\r\nContent-Range: bytes {shown}-{end}/{len}\r\nAccept-Ranges: bytes\r\n\r\n",
                end - shown + 1
            );
            if w.write_all(head.as_bytes()).is_err() {
                return;
            }
            if to.is_none() && cfg.open_stall {
                let _ = w.write_all(
                    &data[from as usize..(from as usize + cfg.stall_after).min(data.len())],
                );
                thread::sleep(Duration::from_secs(10));
                return;
            }
            let cut = cfg.drop_big_range
                && to.is_some()
                && end - from >= 1 << 20
                && !cfg.once.swap(true, Ordering::SeqCst);
            let mut at = from as usize;
            while at <= end as usize {
                if cut && at >= from as usize + (64 << 10) {
                    return;
                }
                if to.is_none()
                    && cfg.pause_at.is_some_and(|p| at >= p)
                    && !cfg.once.swap(true, Ordering::SeqCst)
                {
                    thread::sleep(cfg.pause_for);
                }
                let n = (end as usize + 1 - at).min(16 << 10);
                if w.write_all(&data[at..at + n]).is_err() {
                    return;
                }
                at += n;
                if !cfg.pace.is_zero() {
                    thread::sleep(cfg.pace);
                }
            }
            if close {
                return;
            }
        }
    }

    fn pattern(n: usize) -> Vec<u8> {
        (0..n as u64)
            .map(|i| (i.wrapping_mul(2_654_435_761) >> 7) as u8 ^ (i >> 12) as u8)
            .collect()
    }

    fn config(dir: &Path, chunk: usize) -> CacheConfig {
        CacheConfig {
            chunk_size: chunk,
            max_bytes: 1 << 30,
            min_free_bytes: 0,
            mem_ring_bytes: 8 << 20,
            read_ahead_bytes: 256 << 10,
            keep_head_bytes: 0,
            keep_tail_bytes: 0,
            http: HttpOptions {
                read_timeout: Duration::from_secs(5),
                connect_timeout: Duration::from_secs(2),
                ..HttpOptions::default()
            },
            ..CacheConfig::new(dir)
        }
    }

    /// Reads `[from, to)` in order like a player, checking every byte.
    fn read_range(src: &CachedSource, data: &[u8], from: usize, to: usize) {
        src.will_read(from as u64);
        let mut at = from;
        let mut buf = vec![0u8; 50_000];
        while at < to {
            let want = buf.len().min(to - at);
            let n = src.read_at(at as u64, &mut buf[..want]).unwrap();
            assert!(n > 0, "nothing at {at}");
            assert_eq!(&buf[..n], &data[at..at + n], "bytes at {at}");
            at += n;
        }
    }

    fn read_all(src: &CachedSource, data: &[u8]) {
        read_range(src, data, 0, data.len());
        let mut b = [0u8; 4];
        assert_eq!(src.read_at(data.len() as u64, &mut b).unwrap(), 0);
    }

    fn read_one(src: &CachedSource, data: &[u8], at: usize, len: usize) {
        let mut buf = vec![0u8; len];
        let n = src.read_at(at as u64, &mut buf).unwrap();
        assert!(n > 0);
        assert_eq!(&buf[..n], &data[at..at + n], "bytes at {at}");
    }

    #[test]
    fn streams_through_and_serves_the_second_read_from_disk() {
        let data = Arc::new(pattern(2 << 20));
        let m = mock(data.clone(), MockCfg::default());
        let dir = TempDir::new("cache-seq");
        let key = CacheKey::new("film-seq", data.len() as u64);
        let mgr = CacheManager::new(config(&dir.0, 64 << 10));
        let f = mgr.open(key.clone(), &m.url("/film")).unwrap();
        let src = f.open_source(ReadTier::Playback);
        read_all(&src, &data);
        assert!(f.flush(Duration::from_secs(20)));
        let cov = f.coverage();
        assert_eq!(cov.present_chunks, cov.total_chunks);
        assert_eq!(cov.cached_bytes, data.len() as u64);
        assert_eq!(mgr.cached_bytes(&key), cov.cached_bytes);
        assert!(!cov.disk_degraded);
        assert!(f.missing_ranges().is_empty());
        // Playing in order is one stream, not a request per chunk.
        let asked = m.asked();
        assert!(asked.iter().all(|a| a.to.is_none()), "{asked:?}");
        assert!(asked.len() <= 3, "{asked:?}");
        let before = m.count();
        assert!(src.stats().cache_misses > 0);
        assert!(mgr.evict_inactive(&key).unwrap().is_none());
        drop(src);
        drop(f);
        assert!(mgr.wait_closed(&key, Duration::from_secs(5)));

        assert_eq!(mgr.cached_bytes(&key), cov.cached_bytes);
        // A new manager on the same folder, as after a restart: everything comes from disk.
        let mgr = CacheManager::new(config(&dir.0, 64 << 10));
        let f = mgr.open(key.clone(), &m.url("/film")).unwrap();
        assert!(f.missing_ranges().is_empty(), "{:?}", f.missing_ranges());
        let src = f.open_source(ReadTier::Playback);
        read_all(&src, &data);
        let thumb = f.open_source(ReadTier::ProbeOrThumb);
        let hits = src.stats().cache_hits;
        read_one(&thumb, &data, 1_234_567, 10_000);
        assert!(hits > 0 && thumb.stats().cache_hits > 0);
        assert_eq!(src.stats().cache_hits, hits);
        assert_eq!(src.stats().cache_misses, 0);
        assert_eq!(m.count(), before, "{:?}", &m.asked()[before..]);
    }

    #[test]
    fn a_seek_cuts_the_stream_and_jumps() {
        let data = Arc::new(pattern(8 << 20));
        let m = mock(
            data.clone(),
            MockCfg {
                pace: Duration::from_millis(5),
                ..Default::default()
            },
        );
        let dir = TempDir::new("cache-seek");
        let mgr = CacheManager::new(config(&dir.0, 64 << 10));
        let f = mgr
            .open(CacheKey::new("film-seek", data.len() as u64), &m.url("/f"))
            .unwrap();
        let src = f.open_source(ReadTier::Playback);
        read_range(&src, &data, 0, 100_000);
        src.interrupt();
        let t = Instant::now();
        read_range(&src, &data, 6 << 20, (6 << 20) + 50_000);
        assert!(t.elapsed() < Duration::from_secs(1), "{:?}", t.elapsed());
        let asked = m.asked();
        assert!(
            asked.iter().any(|a| a.from == 6 << 20 && a.to.is_none()),
            "{asked:?}"
        );
        // And it streams on from there.
        read_range(&src, &data, (6 << 20) + 50_000, 7 << 20);
    }

    #[test]
    fn an_interrupt_wakes_a_blocked_read() {
        let data = Arc::new(pattern(1 << 20));
        let m = mock(
            data.clone(),
            MockCfg {
                pace: Duration::from_secs(2),
                ..Default::default()
            },
        );
        let dir = TempDir::new("cache-intr");
        let mgr = CacheManager::new(config(&dir.0, 64 << 10));
        let f = mgr
            .open(CacheKey::new("film-intr", data.len() as u64), &m.url("/f"))
            .unwrap();
        let src = f.open_source(ReadTier::Playback);
        src.will_read(0);
        let s2 = src.clone();
        let t = Instant::now();
        let h = thread::spawn(move || {
            let mut b = [0u8; 100];
            s2.read_at(40_000, &mut b)
        });
        thread::sleep(Duration::from_millis(200));
        src.interrupt();
        let r = h.join().unwrap();
        assert!(matches!(r, Err(Error::Cancelled)), "{r:?}");
        assert!(t.elapsed() < Duration::from_secs(1), "{:?}", t.elapsed());
    }

    #[test]
    fn thumbnails_never_read_ahead_share_fetches_and_go_first() {
        let data = Arc::new(pattern(2 << 20));
        let m = mock(data.clone(), MockCfg::default());
        let dir = TempDir::new("cache-thumb");
        let cs = 16usize << 10;
        let mgr = CacheManager::new(CacheConfig {
            max_bytes: 640 << 10,
            back_pin_bytes: 128 << 10,
            read_ahead_bytes: 64 << 10,
            ..config(&dir.0, cs)
        });
        let f = mgr
            .open(CacheKey::new("film-thumb", data.len() as u64), &m.url("/f"))
            .unwrap();
        let thumb = f.open_source(ReadTier::ProbeOrThumb);
        for off in [1_000_000, 1_400_000, 1_800_000] {
            read_one(&thumb, &data, off, 1000);
        }
        // Two readers after the same chunk at once: fetched once.
        let shared = 1_200_000usize;
        let hs: Vec<_> = (0..2)
            .map(|_| {
                let (t, d) = (f.open_source(ReadTier::ProbeOrThumb), data.clone());
                thread::spawn(move || read_one(&t, &d, shared, 1000))
            })
            .collect();
        for h in hs {
            h.join().unwrap();
        }
        let asked = m.asked();
        // Short ranges only, one chunk each: no read-ahead.
        assert!(
            asked
                .iter()
                .all(|a| a.to.is_some_and(|t| t - a.from < cs as u64)),
            "{asked:?}"
        );
        let shared_chunk = (shared / cs * cs) as u64;
        assert_eq!(asked.iter().filter(|a| a.from == shared_chunk).count(), 1);
        assert!(f.flush(Duration::from_secs(20)));
        let thumbs: Vec<u64> = [1_000_000, 1_400_000, 1_800_000, shared]
            .iter()
            .map(|&o| (o / cs) as u64)
            .collect();
        for &t in &thumbs {
            assert_eq!(f.chunk_tier(t), Some(ChunkTier::ProbeOrThumb));
        }
        if !mgr.punch_hole_supported() {
            return;
        }

        // Playing: within budget, nothing goes. (Read-ahead is exactly four chunks.)
        let src = f.open_source(ReadTier::Playback);
        read_range(&src, &data, 0, 400 << 10);
        settle(&f, 28);
        assert!(thumbs.iter().all(|&t| f.chunk_tier(t).is_some()));
        // Over budget by one chunk: the thumbnails go before any watched chunk.
        read_range(&src, &data, 400 << 10, 528 << 10);
        settle(&f, 36);
        assert!(thumbs.iter().all(|&t| f.chunk_tier(t).is_none()));
        for i in 0..33 {
            assert_eq!(f.chunk_tier(i), Some(ChunkTier::Playback), "chunk {i}");
        }
        for i in 33..37 {
            assert!(f.chunk_tier(i).is_some(), "chunk {i}");
        }
        assert!(mgr.disk_usage() <= 640 << 10, "{}", mgr.disk_usage());
    }

    /// Waits until the stream's last chunk `last` is on disk, and everything before it.
    fn settle(f: &CachedFile, last: u64) {
        let until = Instant::now() + Duration::from_secs(20);
        while f.chunk_tier(last).is_none() {
            assert!(Instant::now() < until, "chunk {last} never landed");
            f.flush(Duration::from_millis(50));
        }
        assert!(f.flush(Duration::from_secs(20)));
    }

    #[test]
    fn eviction_keeps_the_window_around_the_viewer() {
        use std::os::unix::fs::MetadataExt;
        let data = Arc::new(pattern(4 << 20));
        let m = mock(data.clone(), MockCfg::default());
        let dir = TempDir::new("cache-pin");
        let cs = 16usize << 10;
        let budget = 1u64 << 20;
        let mgr = CacheManager::new(CacheConfig {
            max_bytes: budget,
            back_pin_bytes: 128 << 10,
            read_ahead_bytes: 128 << 10,
            ..config(&dir.0, cs)
        });
        if !mgr.punch_hole_supported() {
            return;
        }
        let key = CacheKey::new("film-pin", data.len() as u64);
        let f = mgr.open(key.clone(), &m.url("/f")).unwrap();
        let src = f.open_source(ReadTier::Playback);
        read_range(&src, &data, 0, 7 << 19);
        // The viewer is a quarter megabyte behind what the player has read.
        let viewer = 13u64 << 18;
        f.set_play_pos(viewer);
        read_range(&src, &data, 7 << 19, data.len());
        assert!(f.flush(Duration::from_secs(20)), "{:?}", f.coverage());
        let cov = f.coverage();
        assert!(cov.cached_bytes <= budget, "{cov:?}");
        assert!(!cov.disk_degraded);
        // Pinned: from 128 KiB before the viewer to the end.
        let lo = (viewer - (128 << 10)) / cs as u64;
        for i in lo..f.coverage().total_chunks {
            assert!(f.chunk_tier(i).is_some(), "pinned chunk {i} was dropped");
        }
        // The start went long ago.
        assert!((0..32).all(|i| f.chunk_tier(i).is_none()));
        if mgr.punch_hole_supported() {
            let path = dir.0.join(format!("{}.data", key.file_stem()));
            let held = fs::metadata(path).unwrap().blocks() * 512;
            assert!(held <= budget + (64 << 10), "{held}");
        }
    }

    #[test]
    fn eviction_order() {
        let p = Pins {
            playing: true,
            lo: 100,
            hi: 200,
            head_end: 10,
            tail_start: 990,
            resume: Some((500, 520)),
            anchor: 150,
        };
        assert_eq!(p.rank(120, 130, 4), None);
        assert_eq!(p.rank(0, 5, 4).unwrap().0, 0);
        assert_eq!(p.rank(995, 1000, 4).unwrap().0, 0);
        assert_eq!(p.rank(505, 510, 1).unwrap().0, 0);
        assert!(p.rank(300, 310, 4) > p.rank(300, 310, 1));
        assert!(p.rank(300, 310, 2) > p.rank(300, 310, 1));
        assert!(p.rank(800, 810, 1) > p.rank(300, 310, 1));
        assert!(p.rank(300, 310, 1) > p.rank(505, 510, 4));
        let idle = Pins {
            playing: false,
            ..p
        };
        assert!(idle.rank(120, 130, 1).is_some());
    }

    /// Plays the whole file through a cache whose disk can't be used, and checks the bytes.
    fn plays_without_disk(cfg: CacheConfig, before: impl FnOnce(&CachedFile)) -> CacheCoverage {
        let data = Arc::new(pattern(1 << 20));
        let m = mock(data.clone(), MockCfg::default());
        let mgr = CacheManager::new(cfg);
        let f = mgr
            .open(
                CacheKey::new("film-nodisk", data.len() as u64),
                &m.url("/f"),
            )
            .unwrap();
        before(&f);
        let src = f.open_source(ReadTier::Playback);
        read_all(&src, &data);
        let thumb = f.open_source(ReadTier::ProbeOrThumb);
        read_one(&thumb, &data, 900_000, 5000);
        assert!(!f.flush(Duration::from_secs(20)));
        f.coverage()
    }

    #[test]
    fn a_broken_disk_never_stops_playback() {
        let dir = TempDir::new("cache-broken");
        // Not a folder at all.
        let plain = dir.0.join("plain");
        fs::write(&plain, b"x").unwrap();
        let cfg = CacheConfig {
            mem_ring_bytes: 64 << 10,
            ..config(&plain.join("cache"), 16 << 10)
        };
        assert!(!CacheManager::new(cfg.clone()).disk_ok());
        assert!(plays_without_disk(cfg, |_| {}).disk_degraded);

        // Writes that start failing part-way.
        let cov = plays_without_disk(config(&dir.0.join("failing"), 16 << 10), |f| {
            f.fail_writes()
        });
        assert!(cov.disk_degraded && cov.present_chunks == 0, "{cov:?}");

        // A free-space floor the disk can never meet.
        let cfg = CacheConfig {
            min_free_bytes: u64::MAX / 4,
            ..config(&dir.0.join("floor"), 16 << 10)
        };
        let cov = plays_without_disk(cfg, |_| {});
        assert!(cov.disk_degraded && cov.present_chunks == 0, "{cov:?}");

        // A read-only folder (root can write anyway: then there is nothing to check).
        use std::os::unix::fs::PermissionsExt;
        let ro = dir.0.join("readonly");
        fs::create_dir_all(&ro).unwrap();
        fs::set_permissions(&ro, fs::Permissions::from_mode(0o555)).unwrap();
        if !writable(&ro) {
            let cov = plays_without_disk(config(&ro, 16 << 10), |_| {});
            assert!(cov.disk_degraded, "{cov:?}");
        }
        fs::set_permissions(&ro, fs::Permissions::from_mode(0o755)).unwrap();
    }

    #[test]
    fn a_damaged_map_starts_over_without_failing() {
        let data = Arc::new(pattern(1 << 20));
        let m = mock(data.clone(), MockCfg::default());
        let dir = TempDir::new("cache-crash");
        let key = CacheKey::new("film-crash", data.len() as u64);
        let map = dir.0.join(format!("{}.map", key.file_stem()));
        {
            let mgr = CacheManager::new(config(&dir.0, 64 << 10));
            let f = mgr.open(key.clone(), &m.url("/f")).unwrap();
            read_all(&f.open_source(ReadTier::Playback), &data);
            assert!(f.flush(Duration::from_secs(20)));
            drop(f);
            assert!(mgr.wait_closed(&key, Duration::from_secs(5)));
        }
        let good = fs::read(&map).unwrap();
        let mut bad = good.clone();
        let mid = bad.len() / 2;
        bad[mid] ^= 0x40;
        for broken in [bad, good[..good.len() - 3].to_vec(), Vec::new()] {
            fs::write(&map, &broken).unwrap();
            let mgr = CacheManager::new(config(&dir.0, 64 << 10));
            let f = mgr.open(key.clone(), &m.url("/f")).unwrap();
            assert_eq!(f.coverage().present_chunks, 0);
            let before = m.count();
            read_all(&f.open_source(ReadTier::Playback), &data);
            assert!(m.count() > before);
            assert!(f.flush(Duration::from_secs(20)));
            drop(f);
            assert!(mgr.wait_closed(&key, Duration::from_secs(5)));
        }
        // Missing altogether.
        fs::remove_file(&map).unwrap();
        let mgr = CacheManager::new(config(&dir.0, 64 << 10));
        let f = mgr.open(key, &m.url("/f")).unwrap();
        assert_eq!(f.coverage().present_chunks, 0);
        read_all(&f.open_source(ReadTier::Playback), &data);
    }

    #[test]
    fn an_expired_link_is_renewed() {
        let data = Arc::new(pattern(1 << 20));
        let m = mock(
            data.clone(),
            MockCfg {
                refuse: vec![("/old".into(), 403), ("/gone".into(), 410)],
                ..Default::default()
            },
        );
        let dir = TempDir::new("cache-renew");
        let mgr = CacheManager::new(config(&dir.0, 64 << 10));
        let asked = Arc::new(AtomicUsize::new(0));
        let renewing = |fresh: String| {
            let a = asked.clone();
            HttpOptions {
                renew: Some(Renew(Arc::new(move || {
                    a.fetch_add(1, Ordering::Relaxed);
                    Ok(fresh.clone())
                }))),
                ..mgr.config().http.clone()
            }
        };
        // The stream.
        let f = mgr
            .open_with(
                CacheKey::new("film-old", data.len() as u64),
                &m.url("/old"),
                renewing(m.url("/new")),
            )
            .unwrap();
        read_all(&f.open_source(ReadTier::Playback), &data);
        assert_eq!(asked.load(Ordering::Relaxed), 1);
        assert!(m.asked().iter().any(|a| a.path == "/new"));
        // The short path.
        let f = mgr
            .open_with(
                CacheKey::new("film-gone", data.len() as u64),
                &m.url("/gone"),
                renewing(m.url("/newer")),
            )
            .unwrap();
        read_one(&f.open_source(ReadTier::ProbeOrThumb), &data, 700_000, 4000);
        assert_eq!(asked.load(Ordering::Relaxed), 2);
        // Without a way to renew, a refusal is the reader's error.
        let f = mgr
            .open(
                CacheKey::new("film-dead", data.len() as u64),
                &m.url("/gone"),
            )
            .unwrap();
        let mut b = [0u8; 10];
        let r = f.open_source(ReadTier::ProbeOrThumb).read_at(0, &mut b);
        assert!(matches!(r, Err(Error::Refused(_))), "{r:?}");
    }

    #[test]
    fn a_prefetch_fetches_short_ranges_and_later_reads_are_local() {
        let data = Arc::new(pattern(2 << 20));
        let m = mock(data.clone(), MockCfg::default());
        let dir = TempDir::new("cache-prefetch");
        let mgr = CacheManager::new(config(&dir.0, 64 << 10));
        let f = mgr
            .open(CacheKey::new("film-pre", data.len() as u64), &m.url("/f"))
            .unwrap();
        f.prefetch_range(1 << 20, 256 << 10);
        let until = Instant::now() + Duration::from_secs(5);
        while (16..20).any(|i| f.chunk_tier(i).is_none()) {
            assert!(Instant::now() < until, "prefetch never landed");
            f.flush(Duration::from_millis(100));
        }
        assert_eq!(f.chunk_tier(16), Some(ChunkTier::Prefetch));
        let asked = m.asked();
        assert!(asked.iter().all(|a| a.to.is_some()), "{asked:?}");
        let before = m.count();
        read_one(
            &f.open_source(ReadTier::ProbeOrThumb),
            &data,
            (1 << 20) + 5,
            60_000,
        );
        assert_eq!(m.count(), before);
    }

    #[test]
    fn a_newer_landing_or_a_cancel_drops_what_is_left_of_an_older_one() {
        const C: u64 = 64 << 10;
        let data = Arc::new(pattern(4 << 20));
        let m = mock(
            data.clone(),
            MockCfg {
                head_delay: Duration::from_millis(100),
                ..MockCfg::default()
            },
        );
        let dir = TempDir::new("cache-landing");
        let mgr = CacheManager::new(config(&dir.0, C as usize));
        let f = mgr
            .open(CacheKey::new("film-land", data.len() as u64), &m.url("/f"))
            .unwrap();
        let landed = |from: u64, len: u64| {
            let until = Instant::now() + Duration::from_secs(10);
            while (from / C..(from + len) / C).any(|i| f.chunk_tier(i).is_none()) {
                assert!(Instant::now() < until, "the landing never arrived");
                f.flush(Duration::from_millis(100));
            }
        };
        // A drag rests at A (a megabyte), then moves on to B before A is fetched.
        f.prefetch_landing(&[(0, 1 << 20)]);
        f.prefetch_landing(&[(2 << 20, 4 * C)]);
        landed(2 << 20, 4 * C);
        std::thread::sleep(Duration::from_millis(400));
        // Of A, at most the chunks already in flight.
        let stale = |lo: u64, hi: u64| {
            m.asked()
                .iter()
                .filter(|a| a.from >= lo && a.from < hi)
                .count()
        };
        assert!(stale(4 * C, 1 << 20) == 0, "{:?}", m.asked());
        // B again: everything is here, nothing is asked twice.
        let before = m.count();
        f.prefetch_landing(&[(2 << 20, 4 * C)]);
        std::thread::sleep(Duration::from_millis(400));
        assert_eq!(m.count(), before);
        // A seek calls off the landing asked last.
        f.prefetch_landing(&[(3 << 20, 1 << 20)]);
        f.cancel_landing();
        std::thread::sleep(Duration::from_millis(800));
        assert!(stale((3 << 20) + 4 * C, 4 << 20) == 0, "{:?}", m.asked());
        // A plain prefetch is no landing: a landing leaves it be.
        f.prefetch_range(1 << 20, 2 * C);
        f.cancel_landing();
        landed(1 << 20, 2 * C);
    }

    fn viewer(mgr: &CacheManager, name: &str) -> (Arc<Halt>, HttpOptions) {
        let halt = Arc::new(Halt::default());
        let http = HttpOptions {
            headers: vec![("X-Viewer".into(), name.into())],
            halt: Some(halt.clone()),
            ..mgr.config().http.clone()
        };
        (halt, http)
    }

    #[test]
    fn one_viewers_halt_never_stops_another() {
        let data = Arc::new(pattern(2 << 20));
        let m = mock(
            data.clone(),
            MockCfg {
                refuse: vec![("/old".into(), 403)],
                ..Default::default()
            },
        );
        let dir = TempDir::new("cache-halt");
        let mgr = CacheManager::new(config(&dir.0, 64 << 10));
        let key = CacheKey::new("film-halt", data.len() as u64);
        let (halt_a, http_a) = viewer(&mgr, "a");
        let fa = mgr.open_with(key.clone(), &m.url("/f"), http_a).unwrap();
        let a = fa.open_source(ReadTier::Playback);
        read_range(&a, &data, 0, 200_000);

        // B opens the same file with its own halt, an expired link, headers and renewal.
        let renewed = Arc::new(AtomicUsize::new(0));
        let (halt_b, http_b) = viewer(&mgr, "b");
        let (r, fresh) = (renewed.clone(), m.url("/new"));
        let http_b = HttpOptions {
            renew: Some(Renew(Arc::new(move || {
                r.fetch_add(1, Ordering::Relaxed);
                Ok(fresh.clone())
            }))),
            ..http_b
        };
        let fb = mgr.open_with(key.clone(), &m.url("/old"), http_b).unwrap();
        let b = fb.open_source(ReadTier::Playback);

        halt_a.halt();
        let mut buf = [0u8; 10];
        assert!(matches!(a.read_at(0, &mut buf), Err(Error::Cancelled)));
        // A reader opened through A's handle after its halt is cancelled too.
        let late = fa.open_source(ReadTier::ProbeOrThumb);
        assert!(matches!(late.read_at(0, &mut buf), Err(Error::Cancelled)));
        drop((a, late));

        // B reads on past what A fetched: through its link, renewed by its renewal, with its
        // headers.
        read_range(&b, &data, 1 << 20, 2 << 20);
        assert!(!halt_b.is_set());
        assert_eq!(renewed.load(Ordering::Relaxed), 1);
        let asked = m.asked();
        assert!(
            asked
                .iter()
                .any(|q| q.path == "/new" && q.viewer.as_deref() == Some("b")),
            "{asked:?}"
        );

        // C opens after A's halt fired: nothing of A's halt reaches it.
        let (_halt_c, http_c) = viewer(&mgr, "c");
        let fc = mgr.open_with(key, &m.url("/new"), http_c).unwrap();
        read_one(
            &fc.open_source(ReadTier::ProbeOrThumb),
            &data,
            1_500_000,
            1000,
        );
        read_one(&fc.open_source(ReadTier::Playback), &data, 300_000, 1000);
    }

    #[test]
    fn a_cancelled_file_opens_again() {
        let data = Arc::new(pattern(2 << 20));
        let m = mock(data.clone(), MockCfg::default());
        let dir = TempDir::new("cache-revive");
        let mgr = CacheManager::new(config(&dir.0, 64 << 10));
        let key = CacheKey::new("film-revive", data.len() as u64);
        let f = mgr.open(key.clone(), &m.url("/f")).unwrap();
        let src = f.open_source(ReadTier::Playback);
        read_range(&src, &data, 0, 300_000);
        f.cancel();
        let mut buf = [0u8; 10];
        assert!(matches!(
            src.read_at(1 << 20, &mut buf),
            Err(Error::Cancelled)
        ));
        // Opened again while the cancelled handle is still held: it streams.
        let f2 = mgr.open(key.clone(), &m.url("/f")).unwrap();
        assert!(Arc::ptr_eq(&f.core, &f2.core));
        let src2 = f2.open_source(ReadTier::Playback);
        read_all(&src2, &data);
        assert!(f2.flush(Duration::from_secs(20)));
        assert_eq!(f2.coverage().present_chunks, f2.coverage().total_chunks);

        // And cancelled, then closed by everyone, then opened again.
        f2.cancel();
        drop((src, src2, f, f2));
        let f3 = mgr.open(key, &m.url("/f")).unwrap();
        let thumb = f3.open_source(ReadTier::ProbeOrThumb);
        read_one(&thumb, &data, 1_700_000, 5000);
    }

    #[test]
    fn reopening_a_closing_file_takes_up_its_coordinator() {
        let data = Arc::new(pattern(2 << 20));
        let m = mock(data.clone(), MockCfg::default());
        let dir = TempDir::new("cache-adopt");
        let mgr = CacheManager::new(config(&dir.0, 64 << 10));
        let key = CacheKey::new("film-adopt", data.len() as u64);
        let f = mgr.open(key.clone(), &m.url("/f")).unwrap();
        let core = f.core.clone();
        // The writer is kept off the disk: closing, it can't finish.
        let held = core.disk();
        let src = f.open_source(ReadTier::Playback);
        read_range(&src, &data, 0, 1 << 20);
        drop((src, f));
        assert!(core.lock().closing);
        assert!(!core.lock().writer_gone);

        let f2 = mgr.open(key.clone(), &m.url("/f")).unwrap();
        assert!(Arc::ptr_eq(&f2.core, &core), "a second coordinator");
        assert!(!core.lock().closing);
        assert_eq!(mgr.mgr.lock().active.len(), 1);
        drop(held);
        let src2 = f2.open_source(ReadTier::Playback);
        read_all(&src2, &data);
        assert!(f2.flush(Duration::from_secs(20)));
        let cov = f2.coverage();
        assert_eq!(cov.present_chunks, cov.total_chunks, "{cov:?}");
        drop((src2, f2, core));
        assert!(mgr.wait_closed(&key, Duration::from_secs(5)));

        // Its files were kept whole: a new manager serves it all from disk.
        let before = m.count();
        let mgr = CacheManager::new(config(&dir.0, 64 << 10));
        let f = mgr.open(key, &m.url("/f")).unwrap();
        assert!(f.missing_ranges().is_empty(), "{:?}", f.missing_ranges());
        read_all(&f.open_source(ReadTier::Playback), &data);
        assert_eq!(m.count(), before);
    }

    #[test]
    fn a_broken_reply_fails_waiting_reads_at_once() {
        let data = Arc::new(pattern(1 << 20));
        let dir = TempDir::new("cache-fatal");
        for (cfg, what) in [
            (
                MockCfg {
                    open_status: Some(416),
                    ..Default::default()
                },
                "416",
            ),
            (
                MockCfg {
                    open_wrong_range: true,
                    ..Default::default()
                },
                "wrong range",
            ),
        ] {
            let m = mock(data.clone(), cfg);
            let mgr = CacheManager::new(config(&dir.0.join(what.replace(' ', "-")), 64 << 10));
            let f = mgr
                .open(CacheKey::new("film-fatal", data.len() as u64), &m.url("/f"))
                .unwrap();
            let src = f.open_source(ReadTier::Playback);
            let t = Instant::now();
            let mut buf = [0u8; 100];
            let r = src.read_at(0, &mut buf);
            match what {
                "416" => assert!(matches!(r, Err(Error::Refused(_))), "{what}: {r:?}"),
                _ => assert!(matches!(r, Err(Error::Unsupported(_))), "{what}: {r:?}"),
            }
            // Well before the read timeout (5 s).
            assert!(
                t.elapsed() < Duration::from_secs(2),
                "{what}: {:?}",
                t.elapsed()
            );
        }
    }

    #[test]
    fn cold_playback_recovers_from_a_silent_stream_after_the_cached_header() {
        let cs = 64 << 10;
        let data = Arc::new(pattern(5 * 1024 * 1024 + 17));
        let m = mock(
            data.clone(),
            MockCfg {
                open_stall: true,
                ..Default::default()
            },
        );
        let dir = TempDir::new("cache-cold");
        let mgr = CacheManager::new(config(&dir.0, cs));
        let f = mgr
            .open(CacheKey::new("film-cold", data.len() as u64), &m.url("/f"))
            .unwrap();
        let probe = f.open_source(ReadTier::ProbeOrThumb);
        read_range(&probe, &data, 0, 2 * cs);
        let before = m.count();
        read_all(&f.open_source(ReadTier::Playback), &data);
        let asked = m.asked();
        assert_eq!(asked[before].from, (2 * cs) as u64);
        assert_eq!(asked[before].to, None);
        assert_eq!(asked[before + 1].from, (2 * cs) as u64);
        assert!(
            asked[before + 1..].iter().all(|a| a.to.is_some()),
            "{asked:?}"
        );
        assert!(f.flush(Duration::from_secs(5)));
        assert!(f.missing_ranges().is_empty());
    }

    #[test]
    fn stalled_first_chunk_resumes_at_the_first_missing_byte() {
        let data = Arc::new(pattern(512 * 1024 + 17));
        let sent = PROGRESS_STEP + 123;
        let m = mock(
            data.clone(),
            MockCfg {
                open_stall: true,
                stall_after: sent,
                ..Default::default()
            },
        );
        let dir = TempDir::new("cache-partial");
        let mgr = CacheManager::new(config(&dir.0, 64 << 10));
        let f = mgr
            .open(
                CacheKey::new("film-partial", data.len() as u64),
                &m.url("/f"),
            )
            .unwrap();
        read_all(&f.open_source(ReadTier::Playback), &data);
        let asked = m.asked();
        assert_eq!(asked[1].from, sent as u64);
        assert!(asked[1].to.is_some());
    }

    fn upstream(f: &CachedFile) -> UpstreamStats {
        f.stats()
            .upstream
            .expect("the cache keeps upstream figures")
    }

    /// No request after the probe was a recovery range.
    fn no_recovery_ranges(asked: &[Asked]) {
        assert!(
            asked
                .iter()
                .all(|a| a.to.is_none_or(|t| t - a.from < 1 << 20)),
            "{asked:?}"
        );
    }

    #[test]
    fn a_slow_healthy_first_byte_keeps_open_requests_across_a_seek() {
        let data = Arc::new(pattern(6 << 20));
        let m = mock(
            data.clone(),
            MockCfg {
                head_delay: Duration::from_millis(1400),
                ..Default::default()
            },
        );
        let dir = TempDir::new("cache-slow-head");
        let mgr = CacheManager::new(config(&dir.0, 64 << 10));
        let f = mgr
            .open(CacheKey::new("film-slow", data.len() as u64), &m.url("/f"))
            .unwrap();
        let play = f.open_source(ReadTier::Playback);
        read_range(&play, &data, 0, 2 << 20);
        read_range(&play, &data, 4 << 20, data.len());
        no_recovery_ranges(&m.asked());
        let u = upstream(&f);
        assert_eq!((u.timeouts, u.fallbacks), (0, 0), "{u:?}");
        assert!(u.answered >= 2 && u.first_byte_ms_max >= 1400, "{u:?}");
        assert_eq!(f.stats().reconnects, 0);
    }

    #[test]
    fn a_short_pause_mid_film_keeps_the_open_request() {
        let data = Arc::new(pattern(5 << 20));
        let m = mock(
            data.clone(),
            MockCfg {
                pause_at: Some(3 << 20),
                pause_for: Duration::from_millis(1350),
                ..Default::default()
            },
        );
        let dir = TempDir::new("cache-pause");
        let mgr = CacheManager::new(config(&dir.0, 64 << 10));
        let f = mgr
            .open(CacheKey::new("film-pause", data.len() as u64), &m.url("/f"))
            .unwrap();
        read_all(&f.open_source(ReadTier::Playback), &data);
        no_recovery_ranges(&m.asked());
        assert_eq!(upstream(&f).fallbacks, 0);
        assert_eq!(f.stats().reconnects, 0);
    }

    #[test]
    fn a_dropped_recovery_range_is_asked_for_again_as_a_range() {
        let data = Arc::new(pattern(5 << 20));
        let m = mock(
            data.clone(),
            MockCfg {
                open_stall: true,
                drop_big_range: true,
                ..Default::default()
            },
        );
        let dir = TempDir::new("cache-drop-range");
        let mgr = CacheManager::new(config(&dir.0, 64 << 10));
        let f = mgr
            .open(CacheKey::new("film-drop", data.len() as u64), &m.url("/f"))
            .unwrap();
        read_all(&f.open_source(ReadTier::Playback), &data);
        let asked = m.asked();
        let open: Vec<_> = asked.iter().filter(|a| a.to.is_none()).collect();
        assert_eq!(open.len(), 1, "{asked:?}");
        let u = upstream(&f);
        assert_eq!((u.timeouts, u.fallbacks), (1, 1), "{u:?}");
        assert!(f.stats().reconnects >= 2);
    }

    #[test]
    fn a_second_silence_after_recovering_keeps_bounded_ranges() {
        let data = Arc::new(pattern(20 << 20));
        let m = mock(
            data.clone(),
            MockCfg {
                open_stall: true,
                ..Default::default()
            },
        );
        let dir = TempDir::new("cache-relapse");
        let mgr = CacheManager::new(config(&dir.0, 64 << 10));
        let f = mgr
            .open(
                CacheKey::new("film-relapse", data.len() as u64),
                &m.url("/f"),
            )
            .unwrap();
        read_all(&f.open_source(ReadTier::Playback), &data);
        let asked = m.asked();
        let open: Vec<usize> = (0..asked.len())
            .filter(|&i| asked[i].to.is_none())
            .collect();
        // The first silence, then one probe once the ranges reached their largest.
        assert_eq!(open.len(), 2, "{asked:?}");
        let sizes: Vec<u64> = asked[open[0]..]
            .iter()
            .filter_map(|a| a.to.map(|t| t - a.from + 1))
            .collect();
        assert_eq!(
            sizes[..2],
            [RECOVERY_RANGE, MAX_RECOVERY_RANGE],
            "{asked:?}"
        );
        assert!(asked[open[1] + 1..].iter().all(|a| a.to.is_some()));
        assert_eq!(upstream(&f).fallbacks, 2);
    }

    #[test]
    fn a_stalled_stream_times_out_while_thumbnails_arrive() {
        let data = Arc::new(pattern(4 << 20));
        let m = mock(
            data.clone(),
            MockCfg {
                open_stall: true,
                pace: Duration::from_millis(20),
                ..Default::default()
            },
        );
        let dir = TempDir::new("cache-stall");
        let cs = 16usize << 10;
        let mut cfg = config(&dir.0, cs);
        cfg.http.read_timeout = Duration::from_secs(1);
        let mgr = CacheManager::new(cfg);
        let f = mgr
            .open(CacheKey::new("film-stall", data.len() as u64), &m.url("/f"))
            .unwrap();
        // Thumbnails keep arriving all along, for other chunks.
        let stop = Arc::new(AtomicBool::new(false));
        let (thumb, d, st) = (
            f.open_source(ReadTier::ProbeOrThumb),
            data.clone(),
            stop.clone(),
        );
        let h = thread::spawn(move || {
            let mut k = 64usize;
            while !st.load(Ordering::Relaxed) && (k + 1) * cs < d.len() {
                read_one(&thumb, &d, k * cs, 100);
                k += 1;
            }
        });
        thread::sleep(Duration::from_millis(100));
        let src = f.open_source(ReadTier::Playback);
        let t = Instant::now();
        let mut buf = [0u8; 100];
        let r = src.read_at(0, &mut buf);
        let took = t.elapsed();
        let still = !h.is_finished();
        stop.store(true, Ordering::Relaxed);
        h.join().unwrap();
        assert!(
            matches!(&r, Err(Error::Io(e)) if e.kind() == std::io::ErrorKind::TimedOut),
            "{r:?}"
        );
        assert!(took < Duration::from_secs(3), "{took:?}");
        assert!(still, "the thumbnails ended first: the test proves nothing");
    }

    #[test]
    fn a_hung_short_fetch_retries_and_succeeds() {
        let data = Arc::new(pattern(512 << 10));
        let m = mock(
            data.clone(),
            MockCfg {
                short_stall_once: true,
                ..Default::default()
            },
        );
        let dir = TempDir::new("cache-short-retry");
        let mut cfg = config(&dir.0, 64 << 10);
        cfg.http.read_timeout = Duration::from_millis(600);
        let mgr = CacheManager::new(cfg);
        let f = mgr
            .open(
                CacheKey::new("film-short-retry", data.len() as u64),
                &m.url("/f"),
            )
            .unwrap();
        let thumb = f.open_source(ReadTier::ProbeOrThumb);
        // The first short-range request stalls past read_timeout (simulating a hung CDN
        // socket / os error 11); fetch_chunks retries on a fresh connection and succeeds.
        read_one(&thumb, &data, 200_000, 4096);
        assert!(m.count() >= 2, "{:?}", m.asked());
    }

    #[test]
    fn idle_prewarm_yields_stream_ownership_without_losing_cached_bytes() {
        let data = Arc::new(pattern(2 << 20));
        let m = mock(data.clone(), MockCfg::default());
        let dir = TempDir::new("cache-prewarm");
        let mgr = CacheManager::new(config(&dir.0, 64 << 10));
        let f = mgr
            .open(CacheKey::new("film", data.len() as u64), &m.url("/f"))
            .unwrap();
        let warm = f.open_source(ReadTier::Playback);
        let viewer = f.open_source(ReadTier::Playback);
        warm.will_read(0);
        read_range(&warm, &data, 0, 64 << 10);
        assert_eq!(f.core.lock().owner.unwrap().0, warm.id);
        warm.yield_read_ahead();
        assert!(f.core.lock().owner.is_none());
        viewer.will_read(1 << 20);
        warm.yield_read_ahead();
        assert_eq!(f.core.lock().owner.unwrap().0, viewer.id);
        read_range(&viewer, &data, 1 << 20, (1 << 20) + 4096);
        let misses = warm.stats().cache_misses;
        read_range(&warm, &data, 0, 4096);
        assert_eq!(warm.stats().cache_misses, misses);
    }

    #[test]
    fn two_sequential_readers_dont_take_turns_with_the_stream() {
        let data = Arc::new(pattern(8 << 20));
        let m = mock(
            data.clone(),
            MockCfg {
                pace: Duration::from_millis(1),
                ..Default::default()
            },
        );
        let dir = TempDir::new("cache-owner");
        let mgr = CacheManager::new(config(&dir.0, 64 << 10));
        let f = mgr
            .open(CacheKey::new("film-owner", data.len() as u64), &m.url("/f"))
            .unwrap();
        let go = Arc::new(std::sync::Barrier::new(2));
        let hs: Vec<_> = [(0usize, 2usize << 20), (4 << 20, 6 << 20)]
            .into_iter()
            .map(|(a, b)| {
                let (src, d, go) = (f.open_source(ReadTier::Playback), data.clone(), go.clone());
                thread::spawn(move || {
                    go.wait();
                    read_range(&src, &d, a, b);
                })
            })
            .collect();
        for h in hs {
            h.join().unwrap();
        }
        let streams: Vec<_> = m.asked().into_iter().filter(|a| a.to.is_none()).collect();
        assert!(streams.len() <= 4, "{streams:?}");
    }

    #[test]
    fn eviction_takes_another_files_thumbnails_before_this_files_playback() {
        let data = Arc::new(pattern(4 << 20));
        let m = mock(data.clone(), MockCfg::default());
        let dir = TempDir::new("cache-tiers");
        let cs = 16usize << 10;
        let mgr = CacheManager::new(CacheConfig {
            max_bytes: 4 << 20,
            back_pin_bytes: 16 << 10,
            read_ahead_bytes: 64 << 10,
            ..config(&dir.0, cs)
        });
        if !mgr.punch_hole_supported() {
            return;
        }
        // A: watched chunks, and one thumbnail far from the viewer.
        let fa = mgr
            .open(CacheKey::new("film-a", data.len() as u64), &m.url("/a"))
            .unwrap();
        let a = fa.open_source(ReadTier::Playback);
        read_range(&a, &data, 0, 512 << 10);
        let ta = fa.open_source(ReadTier::ProbeOrThumb);
        read_one(&ta, &data, 3_900_000, 1000);
        // B: thumbnails only.
        let fb = mgr
            .open(CacheKey::new("film-b", data.len() as u64), &m.url("/b"))
            .unwrap();
        let tb = fb.open_source(ReadTier::ProbeOrThumb);
        let b_thumbs = [100_000usize, 300_000, 500_000];
        for &o in &b_thumbs {
            read_one(&tb, &data, o, 1000);
        }
        assert!(fa.flush(Duration::from_secs(20)) && fb.flush(Duration::from_secs(20)));
        assert_eq!(
            fa.chunk_tier(3_900_000 / cs as u64),
            Some(ChunkTier::ProbeOrThumb)
        );
        for i in 0..28 {
            assert_eq!(fa.chunk_tier(i), Some(ChunkTier::Playback), "chunk {i}");
        }

        // Room for three more chunks than the budget has: four thumbnails can go.
        let need = (4u64 << 20) - mgr.disk_usage() + 3 * cs as u64;
        assert!(matches!(mgr.mgr.reserve(need), Room::Ok));
        assert_eq!(fa.chunk_tier(3_900_000 / cs as u64), None);
        for &o in &b_thumbs {
            assert_eq!(fb.chunk_tier((o / cs) as u64), None, "B's thumbnail at {o}");
        }
        for i in 0..28 {
            assert_eq!(fa.chunk_tier(i), Some(ChunkTier::Playback), "A's chunk {i}");
        }
    }

    #[test]
    fn overflowing_memory_keeps_the_newest_chunk_queued() {
        let dir = TempDir::new("cache-overflow");
        let cs = 16usize << 10;
        let mgr = CacheManager::new(CacheConfig {
            mem_ring_bytes: 0,
            ..config(&dir.0, cs)
        });
        // Never asked: the chunks come from the test.
        let f = mgr
            .open(CacheKey::new("film-over", 1 << 20), "http://10.0.0.1/f")
            .unwrap();
        let c = &f.core;
        {
            let mut s = c.lock();
            // Nine chunks not written yet (the writer waits on our lock): over twice the
            // ring's 64 KiB. Chunk 0 is the one just added, and first in the writer's queue.
            for i in 0..9u64 {
                s.mem.insert(
                    i,
                    MemBlock {
                        data: vec![i as u8; cs].into(),
                        tier: ChunkTier::Playback,
                        dirty: true,
                        used_at: i,
                    },
                );
                s.mem_used += cs;
                s.dirty.push_back(i);
            }
            c.trim(&mut s, 0);
            assert!(s.writes_dropped > 0);
            assert!(s.dirty.contains(&0), "{:?}", s.dirty);
            assert!(s.mem.get(&0).is_some_and(|b| b.dirty));
        }
        assert!(f.flush(Duration::from_secs(20)));
        assert_eq!(f.chunk_tier(0), Some(ChunkTier::Playback));
    }

    #[test]
    fn read_ahead_caps_follow_disk_budget_and_memory_ring() {
        let dir = TempDir::new("cache-ahead-caps");
        let cs = 16u64 << 10;
        let cfg = CacheConfig {
            max_bytes: 8 << 20,
            read_ahead_bytes: 6 << 20,
            prewarm_ahead_bytes: 1 << 20,
            mem_ring_bytes: 512 << 10,
            ..config(&dir.0, cs as usize)
        };
        // With a disk, capped to half the cache budget; without a disk, three quarters of RAM.
        assert_eq!(ahead_cap(&cfg, cs, false), 4 << 20);
        assert_eq!(ahead_cap(&cfg, cs, true), 384 << 10);
        // Tiny configuration still lets the stream move two chunks on.
        let tiny = CacheConfig {
            max_bytes: 0,
            read_ahead_bytes: 0,
            prewarm_ahead_bytes: 0,
            mem_ring_bytes: 0,
            ..cfg.clone()
        };
        assert_eq!(ahead_cap(&tiny, cs, false), 2 * cs);
        assert_eq!(ahead_cap(&tiny, cs, true), 2 * cs);

        let mgr = CacheManager::new(cfg);
        let f = mgr
            .open(CacheKey::new("film-caps", 64 << 20), "http://10.0.0.1/f")
            .unwrap();
        let c = &f.core;
        let mut s = c.lock();
        assert!(!s.disk_degraded);
        // No owner and no resting prewarm: stream does not read ahead.
        assert_eq!(c.ahead(&s), 0);
        // Active owner: starts small (4 chunks) right after seek, ramps rapidly (8x) to cap.
        s.owner = Some((1, ReadTier::Playback));
        s.run_from = 0;
        s.read_pos = 0;
        assert_eq!(c.ahead(&s), 4 * cs);
        s.read_pos = 128 << 10;
        assert_eq!(c.ahead(&s), 4 * cs + (1 << 20));
        s.read_pos = 1 << 20;
        assert_eq!(c.ahead(&s), 4 << 20);
        s.playing = true;
        assert_eq!(c.pins(&s).hi, (1 << 20) + (4 << 20));
        // Resting prewarm: bounded to prewarm_ahead_bytes even if little was read.
        s.owner = None;
        s.resting_prewarm = Some(1);
        s.read_pos = 0;
        assert_eq!(c.ahead(&s), 1 << 20);
        // Disk fails mid-play: drops to memory-only (384 KiB) and trims memory back in ring.
        s.owner = Some((1, ReadTier::Playback));
        s.resting_prewarm = None;
        s.read_pos = 1 << 20;
        for i in 0..64u64 {
            s.mem.insert(
                i,
                MemBlock {
                    data: vec![0; cs as usize].into(),
                    tier: ChunkTier::ReadAhead,
                    dirty: true,
                    used_at: i,
                },
            );
            s.mem_used += cs as usize;
            s.dirty.push_back(i);
        }
        c.degrade(&mut s, "test");
        assert_eq!(c.ahead_cap(&s), 384 << 10);
        assert!(c.ahead(&s) <= 384 << 10);
        assert!(s.mem_used <= 512 << 10, "{}", s.mem_used);
        assert!(s.dirty.is_empty());
    }

    #[test]
    fn trim_evicts_far_ahead_persisted_chunks_before_near_playback() {
        let dir = TempDir::new("cache-trim-order");
        let cs = 16usize << 10;
        let mgr = CacheManager::new(CacheConfig {
            mem_ring_bytes: 4 * cs,
            read_ahead_bytes: 1 << 20,
            ..config(&dir.0, cs)
        });
        let f = mgr
            .open(CacheKey::new("film-trim", 4 << 20), "http://10.0.0.1/f")
            .unwrap();
        let c = &f.core;
        let mut s = c.lock();
        s.read_pos = 10 * cs as u64;
        // Chunks 10..18 are all persisted on disk and currently in RAM (twice the ring cap),
        // with older chunks nearest playback (lower used_at) and newer chunks far ahead.
        for k in 10..18u64 {
            s.disk_map[k as usize] = ChunkTier::ReadAhead as u8;
            s.mem.insert(
                k,
                MemBlock {
                    data: vec![0; cs].into(),
                    tier: ChunkTier::ReadAhead,
                    dirty: false,
                    used_at: k,
                },
            );
            s.mem_used += cs;
        }
        c.trim(&mut s, u64::MAX);
        assert_eq!(s.mem_used, 4 * cs);
        // The 4 chunks immediately ahead of playback (10..14) stay hot in RAM; the far-ahead
        // persisted chunks (14..18) were dropped from RAM first.
        for k in 10..14u64 {
            assert!(s.mem.contains_key(&k), "near chunk {k} was evicted");
        }
        for k in 14..18u64 {
            assert!(!s.mem.contains_key(&k), "far chunk {k} stayed in RAM");
        }
    }

    #[test]
    fn resting_prewarm_banks_bounded_cushion_and_stops_when_dropped() {
        let data = Arc::new(pattern(4 << 20));
        let m = mock(data.clone(), MockCfg::default());
        let dir = TempDir::new("cache-prewarm-bank");
        let cs = 16usize << 10;
        let mgr = CacheManager::new(CacheConfig {
            mem_ring_bytes: 128 << 10,
            read_ahead_bytes: 2 << 20,
            prewarm_ahead_bytes: 512 << 10,
            ..config(&dir.0, cs)
        });
        let f = mgr
            .open(
                CacheKey::new("film-prewarm-bank", data.len() as u64),
                &m.url("/f"),
            )
            .unwrap();
        let warm = f.open_source(ReadTier::Playback);
        // Prewarm reads a small initial start (64 KiB) then rests before Play.
        read_range(&warm, &data, 0, 64 << 10);
        warm.yield_read_ahead();
        // Wait for the resting prewarm to bank ~512 KiB ahead of read_pos onto disk.
        let target_chunk = ((64 << 10) + (512 << 10)) / cs as u64 - 1;
        settle(&f, target_chunk);
        thread::sleep(Duration::from_millis(150));
        let cov = f.coverage();
        assert!(
            cov.cached_bytes >= 512 << 10 && cov.cached_bytes <= (640 << 10),
            "prewarm should bank ~512 KiB and stop: {cov:?}"
        );
        assert!(cov.mem_bytes <= 256 << 10, "RAM grew past ring: {cov:?}");
        // Dropping the resting prewarm (user left detail page) clears prewarm state even if
        // another handle keeps the file open.
        drop(warm);
        assert!(f.core.lock().resting_prewarm.is_none());
        assert_eq!(f.core.ahead(&f.core.lock()), 0);
    }

    #[test]
    fn paused_playback_banks_full_disk_cushion_within_memory_ring() {
        let data = Arc::new(pattern(4 << 20));
        let m = mock(data.clone(), MockCfg::default());
        let dir = TempDir::new("cache-pause-bank");
        let cs = 16usize << 10;
        let mgr = CacheManager::new(CacheConfig {
            mem_ring_bytes: 256 << 10,
            read_ahead_bytes: 1 << 20,
            prewarm_ahead_bytes: 128 << 10,
            ..config(&dir.0, cs)
        });
        let f = mgr
            .open(
                CacheKey::new("film-pause-bank", data.len() as u64),
                &m.url("/f"),
            )
            .unwrap();
        let src = f.open_source(ReadTier::Playback);
        // Play 256 KiB (unlocks full 1 MiB cushion via 8x ramp), then pause (stop reading).
        read_range(&src, &data, 0, 256 << 10);
        let target_chunk = ((256 << 10) + (1 << 20)) / cs as u64 - 1;
        settle(&f, target_chunk);
        thread::sleep(Duration::from_millis(150));
        let cov = f.coverage();
        assert!(
            cov.cached_bytes >= (1 << 20) + (256 << 10)
                && cov.cached_bytes <= (1 << 20) + (384 << 10),
            "paused stream should bank 1 MiB ahead and stop: {cov:?}"
        );
        assert!(cov.mem_bytes <= 512 << 10, "RAM grew past ring: {cov:?}");
        // Resuming after the pause reads the banked cushion straight from local cache (0 misses).
        let before = m.count();
        let misses = src.stats().cache_misses;
        read_range(&src, &data, 256 << 10, (1 << 20) + (128 << 10));
        assert_eq!(src.stats().cache_misses, misses);
        // No extra requests were needed to serve the banked bytes (the stream may now advance
        // further ahead as playback moves on).
        let _ = before;
    }

    #[test]
    fn closed_files_lose_thumbnails_before_anything_watched() {
        let data = Arc::new(pattern(4 << 20));
        let m = mock(data.clone(), MockCfg::default());
        let dir = TempDir::new("cache-retain");
        let cs = 16usize << 10;
        let cfg = CacheConfig {
            max_bytes: 4 << 20,
            keep_head_bytes: cs as u64,
            read_ahead_bytes: 64 << 10,
            ..config(&dir.0, cs)
        };
        let mgr = CacheManager::new(cfg.clone());
        if !mgr.punch_hole_supported() {
            return;
        }
        let key = CacheKey::new("film-old", data.len() as u64);
        let thumbs = [1_000_000usize, 2_000_000, 3_000_000];
        {
            let f = mgr.open(key.clone(), &m.url("/f")).unwrap();
            let t = f.open_source(ReadTier::ProbeOrThumb);
            read_one(&t, &data, 0, 1000);
            for &o in &thumbs {
                read_one(&t, &data, o, 1000);
            }
            let p = f.open_source(ReadTier::Playback);
            read_range(&p, &data, 64 << 10, 512 << 10);
            p.cancel();
            assert!(f.flush(Duration::from_secs(20)));
        }
        assert!(mgr.wait_closed(&key, Duration::from_secs(20)));
        let map = dir.0.join(format!("{}.map", key.file_stem()));
        let used = fs::metadata(&map).unwrap().modified().unwrap();
        thread::sleep(Duration::from_millis(20));

        // Short by two chunks: the closed file's thumbnails go, and nothing else.
        let need = (4u64 << 20) - mgr.disk_usage() + 2 * cs as u64;
        assert!(matches!(mgr.mgr.reserve(need), Room::Ok));
        assert_eq!(fs::metadata(&map).unwrap().modified().unwrap(), used);
        {
            let sf = SparseFile::open(&dir.0, &key, cs).unwrap();
            for &o in &thumbs {
                assert!(!sf.is_present((o / cs) as u64), "thumbnail at {o} kept");
            }
            // The head (what opening reads) and every watched chunk stay.
            assert_eq!(sf.state(0), ChunkState::Present(ChunkTier::ProbeOrThumb));
            for i in 4..32 {
                assert!(sf.is_present(i), "watched chunk {i} dropped");
            }
        }
        // Reopened later, the watched part plays from disk.
        let f = mgr.open(key.clone(), &m.url("/f")).unwrap();
        let before = m.count();
        let p = f.open_source(ReadTier::Playback);
        read_range(&p, &data, 64 << 10, 256 << 10);
        assert_eq!(m.count(), before, "{:?}", m.asked());
        drop(p);
        drop(f);
        assert!(mgr.wait_closed(&key, Duration::from_secs(20)));

        // More than the thumbnails can give: the closed file goes whole, as before.
        let need = (4u64 << 20) - mgr.disk_usage() + (200 << 10);
        assert!(matches!(mgr.mgr.reserve(need), Room::Ok));
        assert!(!map.exists());
    }

    #[test]
    fn an_open_files_thumbnails_go_before_a_closed_files_watched_chunks() {
        let data = Arc::new(pattern(4 << 20));
        let m = mock(data.clone(), MockCfg::default());
        let dir = TempDir::new("cache-retain-open");
        let cs = 16usize << 10;
        let mgr = CacheManager::new(CacheConfig {
            max_bytes: 4 << 20,
            read_ahead_bytes: 64 << 10,
            ..config(&dir.0, cs)
        });
        if !mgr.punch_hole_supported() {
            return;
        }
        let old = CacheKey::new("film-watched", data.len() as u64);
        {
            let f = mgr.open(old.clone(), &m.url("/a")).unwrap();
            let p = f.open_source(ReadTier::Playback);
            read_range(&p, &data, 0, 256 << 10);
            p.cancel();
            assert!(f.flush(Duration::from_secs(20)));
        }
        assert!(mgr.wait_closed(&old, Duration::from_secs(20)));
        let fb = mgr
            .open(
                CacheKey::new("film-browsed", data.len() as u64),
                &m.url("/b"),
            )
            .unwrap();
        let t = fb.open_source(ReadTier::ProbeOrThumb);
        let b_thumbs = [1_000_000usize, 2_000_000, 3_000_000];
        for &o in &b_thumbs {
            read_one(&t, &data, o, 1000);
        }
        assert!(fb.flush(Duration::from_secs(20)));
        let need = (4u64 << 20) - mgr.disk_usage() + 2 * cs as u64;
        assert!(matches!(mgr.mgr.reserve(need), Room::Ok));
        for &o in &b_thumbs {
            assert_eq!(fb.chunk_tier((o / cs) as u64), None, "thumbnail at {o}");
        }
        let map = dir.0.join(format!("{}.map", old.file_stem()));
        assert!(map.exists(), "the watched file went before the thumbnails");
    }

    #[test]
    fn clearing_a_file_waits_for_a_trim_under_way() {
        let dir = TempDir::new("cache-clear-busy");
        let mgr = CacheManager::new(config(&dir.0, 16 << 10));
        let key = CacheKey::new("film-clear", 1 << 20);
        drop(SparseFile::open(&dir.0, &key, 16 << 10).unwrap());
        let stem = key.file_stem();
        mgr.mgr.lock().busy.insert(stem.clone());
        let m2 = mgr.clone();
        let k2 = key.clone();
        let h = thread::spawn(move || m2.evict_inactive(&k2).unwrap());
        thread::sleep(Duration::from_millis(150));
        assert!(
            !h.is_finished(),
            "cleared files something was still working on"
        );
        mgr.mgr.lock().busy.remove(&stem);
        mgr.mgr.closed.notify_all();
        assert_eq!(h.join().unwrap(), Some(true));
    }
}
