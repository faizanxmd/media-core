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
//! When the folder is over budget, files no one has open go first (oldest first), then
//! chunks of open files by tier: thumbnails and probes, then unread read-ahead, prefetches,
//! and watched chunks, farthest from where the viewer is first. The window around the play
//! position is never dropped while playing; a file's head and tail, and its resume point, go
//! last of all.

use super::http::{abort, Reply, Request, Response, Url};
use super::sparse::{self, CacheKey, ChunkTier, SparseFile};
use super::{ByteSource, HttpOptions, SourceStats};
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
/// The stream counts what it reads in steps this big, so waiting readers see progress.
const PROGRESS_STEP: usize = 16 << 10;
/// Longest the stream's socket may stay silent before it reconnects.
const STREAM_SILENCE: Duration = Duration::from_secs(7);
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
/// How long opening waits for the same file's previous coordinator to finish writing.
const REOPEN_WAIT: Duration = Duration::from_secs(10);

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
    /// How far ahead of the reader the sequential stream runs.
    pub read_ahead_bytes: usize,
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
            read_ahead_bytes: 24 << 20,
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
    /// Signalled when an open file's coordinator has finished.
    closed: Condvar,
}

#[derive(Default)]
struct MgrState {
    active: HashMap<CacheKey, Active>,
    /// Files on disk no one has open, oldest use first.
    inactive: Vec<Inactive>,
}

struct Active {
    handle: Weak<CachedFile>,
    core: Weak<Core>,
}

struct Inactive {
    stem: String,
    bytes: u64,
    used: SystemTime,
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
                }),
                closed: Condvar::new(),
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

    /// Opens `key` at `url` with the manager's HTTP options.
    pub fn open(&self, key: CacheKey, url: &str) -> Result<Arc<CachedFile>> {
        self.open_with(key, url, self.mgr.cfg.http.clone())
    }

    /// Opens `key` at `url`. A file already open is shared (and given the newer link); one
    /// still finishing its writes is waited for.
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
        let until = Instant::now() + REOPEN_WAIT;
        let mut st = self.mgr.lock();
        loop {
            if let Some(a) = st.active.get(&key) {
                if let Some(h) = a.handle.upgrade() {
                    h.core.use_link(url);
                    return Ok(h);
                }
                if a.core.strong_count() > 0 && Instant::now() < until {
                    st = self
                        .mgr
                        .closed
                        .wait_timeout(st, Duration::from_millis(50))
                        .unwrap_or_else(|e| e.into_inner())
                        .0;
                    continue;
                }
                st.active.remove(&key);
            }
            break;
        }
        let stem = key.file_stem();
        st.inactive.retain(|i| i.stem != stem);
        let core = Arc::new(Core::new(&self.mgr, key.clone(), url, http));
        let handle = Arc::new(CachedFile { core: core.clone() });
        st.active.insert(
            key,
            Active {
                handle: Arc::downgrade(&handle),
                core: Arc::downgrade(&core),
            },
        );
        drop(st);
        if core.data_file.is_some() {
            let w = core.clone();
            thread::Builder::new()
                .name("cp-cache-write".into())
                .spawn(move || w.writer())
                .map_err(Error::Io)?;
        } else {
            core.mark_writer_done();
        }
        Ok(handle)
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
    fn reserve(&self, need: u64) -> Room {
        let cfg = &self.cfg;
        let slack = (cfg.max_bytes / 16).min(EVICT_SLACK_MAX);
        let mut st = self.lock();
        for _ in 0..256 {
            let total = st.total();
            let free = sparse::free_space(&cfg.dir);
            let floor_short = free.map_or(0, |f| {
                need.saturating_add(cfg.min_free_bytes).saturating_sub(f)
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
            let short = over.max(floor_short);
            let want = short + slack;
            // Files no one has open go first, the longest unused first.
            if let Some(i) = (0..st.inactive.len()).min_by_key(|&i| st.inactive[i].used) {
                let gone = st.inactive.remove(i);
                let _ = fs::remove_file(cfg.dir.join(format!("{}.data", gone.stem)));
                let _ = fs::remove_file(cfg.dir.join(format!("{}.map", gone.stem)));
                continue;
            }
            // Without hole punching, dropping a chunk frees nothing.
            if !self.punch {
                return fail;
            }
            let cores: Vec<Arc<Core>> = st
                .active
                .values()
                .filter_map(|a| a.core.upgrade())
                .collect();
            let Some(victim) = cores
                .iter()
                .filter_map(|c| c.best_victim().map(|r| (r, c)))
                .max_by_key(|(r, _)| *r)
                .map(|(_, c)| c.clone())
            else {
                return fail;
            };
            if victim.evict_batch(short, want, self.punch) == 0 {
                return fail;
            }
        }
        Room::Full
    }

    /// A file's coordinator finished: its bytes now count as a file no one has open.
    fn retire(&self, core: &Arc<Core>) {
        let mut st = self.lock();
        let mine = st
            .active
            .get(&core.key)
            .is_some_and(|a| std::ptr::eq(a.core.as_ptr(), Arc::as_ptr(core)));
        if mine {
            st.active.remove(&core.key);
        }
        if core.data_file.is_some() {
            let stem = core.key.file_stem();
            st.inactive.retain(|i| i.stem != stem);
            st.inactive.push(Inactive {
                stem,
                bytes: core.charged.load(Ordering::Relaxed),
                used: SystemTime::now(),
            });
        }
        self.closed.notify_all();
    }
}

/// Can files be made in `dir`?
fn writable(dir: &Path) -> bool {
    let p = dir.join(format!(".write-probe-{}", std::process::id()));
    let ok = File::create(&p).is_ok();
    let _ = fs::remove_file(&p);
    ok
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
        if name.ends_with(".map.tmp") || name.starts_with(".punch-probe") {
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

/// One exact remote file, shared by all its readers. Dropping the last handle stops its
/// network work; its writer finishes the disk copy in the background.
pub struct CachedFile {
    core: Arc<Core>,
}

impl Drop for CachedFile {
    fn drop(&mut self) {
        self.core.close();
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
    pub fn open_source(self: &Arc<Self>, tier: ReadTier) -> Arc<CachedSource> {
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
        });
        if let Some(h) = &self.core.opts.halt {
            let weak: Weak<dyn ByteSource> = Arc::downgrade(&src) as Weak<dyn ByteSource>;
            h.watch_source(weak);
        }
        src
    }

    /// Where the viewer is: anchors the window kept on disk while playing.
    pub fn set_play_pos(&self, offset: u64) {
        let mut s = self.core.lock();
        s.play_pos = Some(offset.min(self.core.len));
        s.playing = true;
    }

    /// Where playing would resume next time: kept on disk above ordinary watched chunks.
    pub fn set_resume_pos(&self, offset: Option<u64>) {
        self.core.lock().resume_pos = offset.map(|o| o.min(self.core.len));
    }

    /// Fetches `[offset, offset + len)` in the background on the short-range path, ahead of a
    /// likely seek, without moving playback's stream.
    pub fn prefetch_range(&self, offset: u64, len: u64) {
        self.core.prefetch(offset, len);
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
        };
        self.file.core.read_at(&who, offset, buf)
    }
    fn will_read(&self, offset: u64) {
        if self.tier.sequential() {
            let c = &self.file.core;
            let mut s = c.lock();
            c.redirect(&mut s, offset);
        }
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
        self.file.core.stats()
    }
}

/// The reader behind one read: whether it has given up.
struct Who<'a> {
    id: u64,
    tier: ReadTier,
    cancelled: &'a AtomicBool,
    interrupts: &'a AtomicU64,
    since: u64,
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
        if !e.is_transient() || self.since.elapsed() >= RETRY_FOR {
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

struct MemBlock {
    data: Arc<[u8]>,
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
    renewed_at: Option<Instant>,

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
    /// The furthest point playback has read to.
    read_pos: u64,
    /// Where the stream last moved to: its read-ahead grows with what is read past it.
    run_from: u64,
    play_pos: Option<u64>,
    resume_pos: Option<u64>,
    playing: bool,
    /// The last chunk fetched on the short path for playback: reading the next one means a
    /// new sequential run.
    last_direct: Option<u64>,
    speed: u64,
    rate_at: Instant,
    rate_bytes: u64,

    // The short-range path.
    inflight: HashSet<u64>,
    short_busy: bool,
    short_waiters: u32,
    /// Sockets of short fetches under way: fetch id → (reader id, socket).
    direct: HashMap<u64, (u64, TcpStream)>,
    next_id: u64,
    prefetch: VecDeque<(u64, u64)>,
    prefetcher_alive: bool,

    cancelled: bool,
    closing: bool,
    refused: Option<String>,
    error: Option<String>,
    stats: SourceStats,
}

struct Core {
    key: CacheKey,
    len: u64,
    cs: u64,
    nchunks: u64,
    cfg: CacheConfig,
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
    #[cfg(test)]
    fail_writes: AtomicBool,
}

impl Core {
    fn new(mgr: &Arc<Mgr>, key: CacheKey, url: Url, http: HttpOptions) -> Core {
        let cfg = mgr.cfg.clone();
        let cs = cfg.chunk_size.max(4096) as u64;
        let len = key.size;
        let nchunks = len.div_ceil(cs);
        let disk = if mgr.disk_ok {
            SparseFile::open(&cfg.dir, &key, cs as usize).ok()
        } else {
            None
        };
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
                renewed_at: None,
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
                writer_gone: false,
                stream_alive: false,
                stream_at: len,
                gen: 0,
                stream_sock: None,
                filling: None,
                filling_tier: ChunkTier::ReadAhead,
                read_pos: 0,
                run_from: 0,
                play_pos: None,
                resume_pos: None,
                playing: false,
                last_direct: None,
                speed: 0,
                rate_at: Instant::now(),
                rate_bytes: 0,
                inflight: HashSet::new(),
                short_busy: false,
                short_waiters: 0,
                direct: HashMap::new(),
                next_id: 0,
                prefetch: VecDeque::new(),
                prefetcher_alive: false,
                cancelled: false,
                closing: false,
                refused: None,
                error: None,
                stats: SourceStats::default(),
            }),
            key,
            len,
            cs,
            nchunks,
            opts: http,
            cfg,
            mgr: Arc::downgrade(mgr),
            punch: mgr.punch,
            data: Condvar::new(),
            wake: Condvar::new(),
            work: Condvar::new(),
            disk: Mutex::new(disk),
            data_file,
            charged: AtomicU64::new(charged),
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

    /// A newer link to the same file, from a later open.
    fn use_link(&self, url: Url) {
        let mut s = self.lock();
        if s.url != url {
            s.headers = self.opts.headers.clone();
            s.asked = url.clone();
            s.url = url;
            s.refused = None;
        }
    }

    fn mark_writer_done(&self) {
        let mut s = self.lock();
        s.writer_gone = true;
        drop(s);
        self.data.notify_all();
    }

    fn stats(&self) -> SourceStats {
        let s = self.lock();
        SourceStats {
            cached: s.mem_used as u64,
            ..s.stats
        }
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

    /// The last handle went: stop the network; the writer finishes and retires the file.
    fn close(self: &Arc<Self>) {
        self.lock().closing = true;
        self.cancel();
        if self.data_file.is_none() {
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

    /// Playback read up to `offset + n`: the stream may run on.
    fn advance(&self, s: &mut St, offset: u64, n: usize) {
        // A cached chunk far ahead (an index near the end) says nothing about where playing is.
        let in_run = offset <= s.read_pos + self.cfg.read_ahead_bytes as u64;
        if in_run && offset + n as u64 > s.read_pos {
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
    fn insert(&self, s: &mut St, idx: u64, data: Arc<[u8]>, tier: ChunkTier) {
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

    /// Drops chunks from memory until it is within its size: first ones also on disk and
    /// outside the reader's window, then any clean one outside it, then inside it. Chunks
    /// not written yet stay, unless memory is twice over (the disk can't keep up): then the
    /// oldest is dropped unwritten.
    fn trim(&self, s: &mut St, keep: u64) {
        let cap = self.cfg.mem_ring_bytes.max(self.cs as usize * 4);
        let win_lo = s.read_pos / self.cs;
        let win_hi = (s.read_pos + self.cfg.read_ahead_bytes as u64) / self.cs;
        while s.mem_used > cap {
            let mut victim = None;
            for pass in 0..3 {
                victim = s
                    .mem
                    .iter()
                    .filter(|(k, b)| {
                        let k = **k;
                        let in_win = (win_lo..=win_hi).contains(&k);
                        k != keep
                            && k != win_lo
                            && !b.dirty
                            && match pass {
                                0 => !in_win && s.disk_map[k as usize] != 0,
                                1 => !in_win,
                                _ => true,
                            }
                    })
                    .min_by_key(|(_, b)| b.used_at)
                    .map(|(k, _)| *k);
                if victim.is_some() {
                    break;
                }
            }
            if victim.is_none() && s.mem_used > cap * 2 {
                // The writer can't keep up: lose the oldest unwritten chunk, not playback.
                while let Some(k) = s.dirty.pop_front() {
                    if k != keep && s.mem.get(&k).is_some_and(|b| b.dirty) {
                        victim = Some(k);
                        s.writes_dropped += 1;
                        break;
                    }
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
        self.data.notify_all();
    }

    fn pins(&self, s: &St) -> Pins {
        let read = s.read_pos;
        let play = s.play_pos.unwrap_or(read);
        Pins {
            playing: s.playing && !s.closing,
            lo: play.min(read).saturating_sub(self.cfg.back_pin_bytes),
            hi: read
                .saturating_add(self.cfg.read_ahead_bytes as u64)
                .max(play + 1),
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

    /// Drops at least `need` bytes of this file's chunks from disk (fewer if that is all it
    /// may), least useful first, and up to `want` while they are as unimportant as the first:
    /// batching never reaches into a more valuable class. Returns the bytes given back.
    fn evict_batch(&self, need: u64, want: u64, punch: bool) -> u64 {
        let idxs: Vec<u64> = {
            let mut s = self.lock();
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
                if freed >= need && (freed >= want || Some(rank.0) != top) {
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

    /// How far ahead the stream may run now: a little after it moved, more the further the
    /// reader has read on since.
    fn ahead(&self, s: &St) -> u64 {
        let most = self.cfg.read_ahead_bytes as u64;
        let start = (self.cs * 4).min(most);
        (start + s.read_pos.saturating_sub(s.run_from)).min(most)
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
    fn redirect(self: &Arc<Self>, s: &mut St, offset: u64) {
        if s.cancelled {
            return;
        }
        let cs = self.cs;
        s.read_pos = offset.min(self.len);
        s.playing = true;
        let idx = offset / cs;
        let span = (self.cfg.read_ahead_bytes as u64 / cs).max(1);
        let mut first = idx;
        while first < self.nchunks && first - idx < span && self.has_chunk(s, first) {
            first += 1;
        }
        let most = (self.cfg.read_ahead_bytes as u64 / 4).max(cs * 4);
        let near = self.near(s, 0.5, most);
        let at = (first * cs).min(self.len);
        if s.stream_alive && (at == s.stream_at || self.stream_reaches(s, at, near)) {
            self.wake.notify_all();
            return;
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
            if thread::Builder::new()
                .name("cp-cache-stream".into())
                .spawn(move || me.stream())
                .is_ok()
            {
                s.stream_alive = true;
            }
        }
        self.wake.notify_all();
    }

    /// Waits for data, failing once nothing has arrived for the read timeout.
    fn wait_data<'a>(
        &self,
        s: MutexGuard<'a, St>,
        deadline: &mut Instant,
        seen: &mut u64,
    ) -> Result<MutexGuard<'a, St>> {
        let now = Instant::now();
        if s.stats.bytes_in != *seen {
            *seen = s.stats.bytes_in;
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

    fn read_at(self: &Arc<Self>, who: &Who, offset: u64, buf: &mut [u8]) -> Result<usize> {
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
        let mut seen = s.stats.bytes_in;
        loop {
            if s.cancelled || who.gone() {
                return Err(Error::Cancelled);
            }
            // In memory, or arriving now.
            if let Some(n) = self.mem_read(&mut s, idx, from, buf) {
                self.promote(&mut s, idx, tier);
                if seq {
                    self.advance(&mut s, offset, n);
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
                        self.promote(&mut s, idx, tier);
                        if seq {
                            self.advance(&mut s, offset, n);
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
            // Someone is already fetching it.
            if s.inflight.contains(&idx) {
                s = self.wait_data(s, &mut deadline, &mut seen)?;
                continue;
            }
            if seq {
                let most = (self.cfg.read_ahead_bytes as u64 / 2).max(cs * 8);
                let near = self.near(&s, 1.0, most);
                if self.stream_reaches(&s, offset, near) {
                    if offset > s.read_pos {
                        s.read_pos = offset;
                    }
                    self.wake.notify_all();
                    s = self.wait_data(s, &mut deadline, &mut seen)?;
                    continue;
                }
                let in_order = offset >= s.read_pos && offset < s.read_pos + cs * 2;
                if in_order || s.last_direct == Some(idx.wrapping_sub(1)) {
                    // Reading on in order: that is the stream's job.
                    s.last_direct = None;
                    self.redirect(&mut s, offset);
                    continue;
                }
            }
            // A one-off read (a probe, a thumbnail, an index far away): the short path.
            if s.short_busy {
                s.short_waiters += 1;
                let r = self.wait_data(s, &mut deadline, &mut seen);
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
                if next < self.nchunks && !self.has_chunk(&s, next) && !s.inflight.contains(&next) {
                    n = 2;
                }
            }
            s.short_busy = true;
            for k in idx..idx + n {
                s.inflight.insert(k);
            }
            if seq {
                s.last_direct = Some(idx + n - 1);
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
            let reply = reply?;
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
        let Some(renew) = self.opts.renew.clone() else {
            return false;
        };
        {
            let mut s = self.lock();
            if s.url != *failed {
                return true;
            }
            if s.cancelled || s.renewed_at.is_some_and(|t| t.elapsed() < RENEW_EVERY) {
                return false;
            }
            s.renewed_at = Some(Instant::now());
        }
        let fresh = (renew.0)().and_then(|link| self.locate(&link));
        let mut s = self.lock();
        match fresh {
            Ok(url) => {
                s.asked = url.clone();
                s.url = url;
                s.refused = None;
                s.stats.reconnects += 1;
                true
            }
            Err(e) => {
                s.error = Some(format!("renewing the link: {e}"));
                false
            }
        }
    }

    /// Where `link` ends up after redirects, when it serves this same file.
    fn locate(&self, link: &str) -> Result<Url> {
        let mut url = Url::parse(link)?;
        let headers = self.opts.headers.clone();
        for _ in 0..5 {
            let reply = Request {
                url: &url,
                headers: &headers,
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
    fn fetch_chunks(&self, idx: u64, n: u64, who: &Who) -> Result<Vec<Arc<[u8]>>> {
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
                    self.opts.read_timeout,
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
                .map(|(url, mut r)| (url, r.read_into(&mut v[got..])));
            self.lock().direct.remove(&id);
            let (url, failed) = match res {
                Ok((url, (k, r))) => {
                    got += k;
                    self.lock().stats.bytes_in += k as u64;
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
        Ok(v.chunks(self.cs as usize).map(Arc::<[u8]>::from).collect())
    }

    fn stream_timeout(&self) -> Duration {
        self.opts.read_timeout.min(STREAM_SILENCE)
    }

    /// The stream thread: keeps one response flowing into memory, ahead of playback.
    fn stream(self: Arc<Self>) {
        let mut failures = 0u32;
        let mut seen = u64::MAX;
        loop {
            let (gen, from) = {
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
                (s.gen, s.stream_at)
            };
            let resp = self.request(from, None, self.stream_timeout(), |sock| {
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
                Ok(()) => failures = 0,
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
                Err(e) => {
                    if s.stream_at > from {
                        failures = 0;
                    }
                    failures += 1;
                    s.stats.reconnects += 1;
                    s.error = Some(e.to_string());
                    self.data.notify_all();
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
            {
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
                    s.filling = Some((k, Vec::with_capacity((end - first) as usize)));
                    s.filling_tier = ChunkTier::ReadAhead;
                } else {
                    let resumed = matches!(&s.filling, Some((f, v)) if *f == k && first + v.len() as u64 == at);
                    if !resumed {
                        s.stream_at = first;
                        s.filling = None;
                        return Err(Error::Http("stream lost its place".into()));
                    }
                }
            }
            // In steps, each readable as it lands.
            let res = loop {
                let left = {
                    let s = self.lock();
                    match &s.filling {
                        Some((f, v)) if *f == k => (end - first) as usize - v.len(),
                        _ => 0,
                    }
                };
                if left == 0 {
                    break Ok(());
                }
                let step = left.min(PROGRESS_STEP);
                let (n, res) = r.read_into(&mut scratch[..step]);
                {
                    let mut s = self.lock();
                    if s.gen != gen || s.cancelled {
                        return Ok(());
                    }
                    if let Some((_, v)) = s.filling.as_mut() {
                        v.extend_from_slice(&scratch[..n]);
                    }
                    s.stream_at += n as u64;
                    s.stats.bytes_in += n as u64;
                    s.rate_bytes += n as u64;
                    // Whole: into the ring under the same lock, so no reader ever sees its
                    // last byte before the chunk is queued for the disk.
                    let whole = s
                        .filling
                        .as_ref()
                        .is_some_and(|(_, v)| v.len() as u64 == end - first);
                    if whole {
                        let (_, v) = s.filling.take().unwrap();
                        let tier = s.filling_tier;
                        self.insert(&mut s, k, Arc::from(v), tier);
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
            // Far enough ahead: hold the connection, idle, until playback catches up.
            let since = Instant::now();
            while s.stream_at >= s.read_pos + self.ahead(&s) {
                if s.gen != gen || s.cancelled {
                    return Ok(());
                }
                if since.elapsed() > Duration::from_secs(30) {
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

    fn prefetch(self: &Arc<Self>, offset: u64, len: u64) {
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
        s.prefetch.push_back((offset, len.min(self.len - offset)));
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
    /// waiting for it.
    fn prefetcher(self: Arc<Self>) {
        let never = AtomicBool::new(false);
        let ints = AtomicU64::new(0);
        let who = Who {
            id: 0,
            tier: ReadTier::Prefetch,
            cancelled: &never,
            interrupts: &ints,
            since: 0,
        };
        loop {
            let (off, len) = {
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
            let last = (off + len - 1) / self.cs;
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
                if self.has_chunk(&s, k) {
                    self.promote(&mut s, k, ChunkTier::Prefetch);
                    k += 1;
                    continue;
                }
                if s.inflight.contains(&k) || self.stream_reaches(&s, k * self.cs, self.cs * 2) {
                    k += 1;
                    continue;
                }
                let n = if k < last && !self.has_chunk(&s, k + 1) && !s.inflight.contains(&(k + 1))
                {
                    2
                } else {
                    1
                };
                s.short_busy = true;
                for i in k..k + n {
                    s.inflight.insert(i);
                }
                drop(s);
                let got = self.fetch_chunks(k, n, &who);
                let mut s = self.lock();
                s.short_busy = false;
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
            Write(u64, Arc<[u8]>, ChunkTier),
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
        {
            let mut s = self.lock();
            s.writer_gone = true;
            // What is still in memory is let go: the file is closed.
            s.mem.clear();
            s.mem_used = 0;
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
    use crate::io::Renew;
    use std::io::{BufRead, BufReader, Write};
    use std::net::TcpListener;
    use std::sync::atomic::AtomicUsize;

    #[derive(Clone, Debug)]
    struct Asked {
        path: String,
        from: u64,
        to: Option<u64>,
    }

    #[derive(Clone, Default)]
    struct MockCfg {
        /// Pause after every 16 KiB of body.
        pace: Duration,
        /// Paths answered with this status and no body.
        refuse: Vec<(String, u16)>,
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
            }
            asked.lock().unwrap().push(Asked {
                path: path.clone(),
                from,
                to,
            });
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
            let head = format!(
                "HTTP/1.1 206 Partial Content\r\nContent-Length: {}\r\nContent-Range: bytes {from}-{end}/{len}\r\nAccept-Ranges: bytes\r\n\r\n",
                end - from + 1
            );
            if w.write_all(head.as_bytes()).is_err() {
                return;
            }
            let mut at = from as usize;
            while at <= end as usize {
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
        assert!(!cov.disk_degraded);
        assert!(f.missing_ranges().is_empty());
        // Playing in order is one stream, not a request per chunk.
        let asked = m.asked();
        assert!(asked.iter().all(|a| a.to.is_none()), "{asked:?}");
        assert!(asked.len() <= 3, "{asked:?}");
        let before = m.count();
        drop(src);
        drop(f);
        assert!(mgr.wait_closed(&key, Duration::from_secs(5)));

        // A new manager on the same folder, as after a restart: everything comes from disk.
        let mgr = CacheManager::new(config(&dir.0, 64 << 10));
        let f = mgr.open(key.clone(), &m.url("/film")).unwrap();
        assert!(f.missing_ranges().is_empty(), "{:?}", f.missing_ranges());
        let src = f.open_source(ReadTier::Playback);
        read_all(&src, &data);
        let thumb = f.open_source(ReadTier::ProbeOrThumb);
        read_one(&thumb, &data, 1_234_567, 10_000);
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
}
