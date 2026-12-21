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
//! The stream banks generously ahead onto disk (default 1 GiB) while keeping memory bounded
//! to a small ring (default 32 MiB) holding the chunks immediately ahead of playback. A
//! resting prewarm banks a smaller cushion (default 256 MiB) before Play.

mod engine;
mod manager;
mod workers;

#[cfg(test)]
mod tests;

pub use manager::CacheManager;

use super::http::Url;
use super::sparse::{self, CacheKey, ChunkTier, SparseFile};
use super::{ByteSource, Halt, HttpOptions, Renew, SourceStats, UpstreamEvent};
use crate::error::{Error, Result};
use manager::Mgr;
use std::collections::{HashMap, VecDeque};
use std::fs::File;
use std::net::TcpStream;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, Weak};
use std::time::{Duration, Instant};

/// How long a server that fails outright is tried again before the error counts.
const RETRY_FOR: Duration = Duration::from_secs(8);
/// Minimum retries for a transient short-range failure.
const SHORT_RETRIES: u32 = 1;
/// The stream counts what it reads in steps this big while a reader is waiting for it.
const PROGRESS_STEP: usize = 16 << 10;
/// Larger read step when no reader is waiting (4x fewer mutex locks during read-ahead).
const STREAM_STEP: usize = 64 << 10;
/// Longest a short fetch's first try may stay silent before it is asked again (a hung
/// connection). The next try gets the full read timeout, as a cold link can just be slow.
const SHORT_FIRST_TRY: Duration = Duration::from_millis(if cfg!(test) { 400 } else { 7000 });
/// Longest the stream's socket may stay silent before it reconnects.
const STREAM_SILENCE: Duration = Duration::from_secs(7);
/// How long an open-ended playback request may stay silent before retrying as a bounded range.
const PLAYBACK_SILENCE: Duration = Duration::from_secs(3);
/// First bounded range after an open-ended request went silent; doubles up to `MAX_RECOVERY_RANGE`.
const RECOVERY_RANGE: u64 = 4 << 20;
#[cfg(not(test))]
const MAX_RECOVERY_RANGE: u64 = 32 << 20;
#[cfg(test)]
const MAX_RECOVERY_RANGE: u64 = 8 << 20;
/// A link is asked for again at most this often.
const RENEW_EVERY: Duration = Duration::from_secs(10);
/// The map is written at least this often while chunks are being written...
const CHECKPOINT_EVERY: Duration = Duration::from_secs(10);
/// ...and after this many chunks (64 MiB at 256 KiB chunks), whichever comes first.
const CHECKPOINT_CHUNKS: u32 = 256;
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
/// Max forward distance from `read_pos` that still counts as an in-run sequential advance.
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
    pub read_ahead_bytes: u64,
    /// How far ahead a resting prewarmed stream quietly banks onto disk before Play.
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

    pub fn len(&self) -> u64 {
        self.core.len
    }

    pub fn is_empty(&self) -> bool {
        self.core.len == 0
    }

    pub fn open_source(self: &Arc<Self>, tier: ReadTier) -> Arc<CachedSource> {
        self.open_source_with(tier, self.halt.clone())
    }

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

    /// Fetches `[offset, offset + len)` in the background on the short-range path.
    pub fn prefetch_range(&self, offset: u64, len: u64) {
        self.core.prefetch(offset, len, 0);
    }

    /// Prefetches where a seek will likely land, replacing any unfetched ranges of prior landings.
    pub fn prefetch_landing(&self, ranges: &[(u64, u64)]) {
        let gen = self.core.drop_landing();
        for &(offset, len) in ranges {
            self.core.prefetch(offset, len, gen);
        }
    }

    /// Calls off the landing asked last.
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

/// What may be dropped from disk, and in which order.
struct Pins {
    playing: bool,
    lo: u64,
    hi: u64,
    head_end: u64,
    tail_start: u64,
    resume: Option<(u64, u64)>,
    anchor: u64,
}

impl Pins {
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
    Open,
    Ranges { size: u64, confirmed: bool },
}

struct MemBlock {
    data: Arc<Vec<u8>>,
    tier: ChunkTier,
    dirty: bool,
    used_at: u64,
}

struct St {
    url: Url,
    asked: Url,
    headers: Vec<(String, String)>,
    renew: Option<Renew>,
    renewed_at: Option<Instant>,
    opener_gen: u64,

    mem: HashMap<u64, MemBlock>,
    mem_used: usize,
    tick: u64,
    dirty: VecDeque<u64>,

    disk_map: Vec<u8>,
    disk_bytes: u64,
    disk_chunks: u64,
    disk_epoch: u64,
    tiers_changed: bool,
    disk_degraded: bool,
    /// The last chunk found no room (everything else is pinned): bank no further than memory
    /// holds until one fits again, or the film is fetched, dropped and fetched again.
    disk_full: bool,
    writes_dropped: u64,
    flush_req: u64,
    flushed: u64,
    writer_gone: bool,

    stream_alive: bool,
    stream_at: u64,
    gen: u64,
    stream_sock: Option<TcpStream>,
    filling: Option<(u64, Vec<u8>)>,
    filling_tier: ChunkTier,
    read_pos: u64,
    owner: Option<(u64, ReadTier)>,
    owner_seen: Instant,
    resting_prewarm: Option<u64>,
    stream_bytes: u64,
    stream_error: Option<(u64, Error)>,
    run_from: u64,
    play_pos: Option<u64>,
    resume_pos: Option<u64>,
    playing: bool,
    speed: u64,
    rate_at: Instant,
    rate_bytes: u64,

    inflight: HashMap<u64, u64>,
    short_busy: bool,
    short_by_prefetch: bool,
    short_waiters: u32,
    short_bytes: u64,
    direct: HashMap<u64, (u64, TcpStream)>,
    next_id: u64,
    prefetch: VecDeque<(u64, u64, u64)>,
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

    fn retired(&self) -> bool {
        self.closing && self.writer_gone
    }
}

/// Maximum forward cushion the sequential stream may bank ahead of the reader.
/// `mem_only`: chunks are not reaching the disk, so the cushion must fit the memory ring.
fn ahead_cap(cfg: &CacheConfig, cs: u64, mem_only: bool) -> u64 {
    let floor = cs * 2;
    let mut cap = cfg.read_ahead_bytes;
    if mem_only || cfg.max_bytes == 0 {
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
    opts: HttpOptions,
    mgr: Weak<Mgr>,
    punch: bool,
    st: Mutex<St>,
    data: Condvar,
    data_waiters: AtomicU32,
    wake: Condvar,
    work: Condvar,
    disk: Mutex<Option<SparseFile>>,
    data_file: Option<File>,
    charged: AtomicU64,
    prefetch_yield: AtomicU64,
    #[cfg(test)]
    fail_writes: AtomicBool,
}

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

fn private_dropped(headers: &[(String, String)]) -> Vec<(String, String)> {
    headers
        .iter()
        .filter(|(k, _)| {
            !k.eq_ignore_ascii_case("authorization") && !k.eq_ignore_ascii_case("cookie")
        })
        .cloned()
        .collect()
}
