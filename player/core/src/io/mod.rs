//! Where bytes come from.
//!
//! A `ByteSource` is a random-access byte array that may be slow: a local file, or a file on
//! the engine read over HTTP. Demuxers read it through a `Reader`, which adds a cursor and
//! a small buffer so parsing many tiny fields costs nothing.
//!
//! A film that comes over the network is read through a `House`: the part of the engine that
//! fetches, keeps and drops films for everyone at once. A file on this disk is just read.

mod fetcher;
mod file;
mod house;
mod http;
mod options;
mod reader;
mod sparse;
mod store;

pub use file::FileSource;
pub use house::{rough_first, Coverage, FilmReader, House, HouseConfig, KeyPicture, OpenFilm, Who};
pub use http::Url;
pub use options::{Halt, HttpOptions, Renew};
pub use reader::Reader;
pub use sparse::{free_space, probe_punch_hole, CacheKey, ChunkState, ChunkTier, SparseFile};

use crate::error::{Error, Result};
use crate::time::Us;
use std::sync::Arc;
use std::time::{Duration, Instant};

#[allow(clippy::len_without_is_empty)] // `len` is the file's size, when known
pub trait ByteSource: Send + Sync {
    /// Total size, when known.
    fn len(&self) -> Option<u64>;
    /// Reads up to `buf.len()` bytes at `offset`, blocking until at least one byte is there.
    /// Returns 0 only at the end of the source.
    fn read_at(&self, offset: u64, buf: &mut [u8]) -> Result<usize>;
    /// Says reading will continue in order from `offset` (after opening or a seek), so a
    /// network source can point its stream there before the first read asks.
    fn will_read(&self, _offset: u64) {}
    /// Says what this reader reads for from now on, which decides how badly its bytes are
    /// wanted and how far ahead they are fetched.
    fn reads_as(&self, _who: Who) {}
    /// Says which place of the film is on screen, and whether it moves.
    fn viewer_at(&self, _at: Us, _moving: bool) {}
    /// Wakes every blocked read with `Error::Cancelled`; the source is unusable afterwards.
    fn cancel(&self) {}
    /// Wakes the reads blocked right now with `Error::Cancelled`, and only those: the reader
    /// has moved on (a seek), and the source carries on.
    fn interrupt(&self) {}
    /// Calls `tell` now and then while a read here waits for bytes that are slow to come, on
    /// the thread that waits.
    fn tell_waits(&self, _tell: Box<dyn Fn() + Send + Sync>) {}
    /// While the film's source doesn't answer: up to which place of it, from where the viewer is,
    /// the film is saved all the same. None while it answers.
    fn outage(&self) -> Option<Us> {
        None
    }
    /// Whoever sends us this film is itself waiting for it.
    fn waits_upstream(&self) -> bool {
        false
    }
    fn stats(&self) -> SourceStats {
        SourceStats::default()
    }
    /// Bounded timestamped upstream events since `since_seq` (exclusive).
    /// Returns `(events, next_seq, dropped_before_window)`.
    fn upstream_events(&self, _since_seq: u64) -> (Vec<UpstreamEvent>, u64, u64) {
        (Vec::new(), 0, 0)
    }
}

/// One timestamped upstream event recorded by a cached remote source.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UpstreamEvent {
    pub seq: u64,
    pub at: std::time::Instant,
    pub kind: &'static str,
    pub detail: String,
}

#[derive(Clone, Copy, Debug, Default)]
pub struct SourceStats {
    /// Bytes received from the network or disk so far.
    pub bytes_in: u64,
    /// Bytes served from the local disk cache (0 when not a disk-cached source).
    pub disk_bytes: u64,
    /// Bytes served from the memory ring (0 when not tracked).
    pub mem_bytes: u64,
    /// Reads by this reader served immediately or requiring missing bytes.
    pub cache_hits: u64,
    pub cache_misses: u64,
    /// Bytes fetched upstream for the shared file, including read-ahead.
    pub net_bytes: u64,
    /// Recent throughput, bytes per second (0 when idle or unknown).
    pub rate: u64,
    /// Bytes held in memory.
    pub cached: u64,
    pub reconnects: u32,
    /// What the disk cache's upstream requests met; none from sources that don't keep it.
    pub upstream: Option<UpstreamStats>,
}

/// The cloud origin as the disk cache saw it, counted from when the file opened. Every
/// field only grows except `first_byte_ms_last`, so two snapshots give one session's share.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct UpstreamStats {
    /// Requests answered with headers, and the waits for them (redirects included).
    pub answered: u32,
    pub first_byte_ms_total: u64,
    pub first_byte_ms_last: u32,
    pub first_byte_ms_max: u32,
    /// Times the cache's stream sat silent past its allowance and was cut off.
    pub timeouts: u32,
    /// Of those, times an open-ended request was given up for bounded ranges.
    pub fallbacks: u32,
}

pub type Source = Arc<dyn ByteSource>;

/// Opens `uri`: `http://…` goes to the network, anything else is a file path.
pub fn open(uri: &str, opts: HttpOptions) -> Result<Source> {
    if uri.starts_with("http://") || uri.starts_with("https://") {
        Ok(from_network(uri, opts)?)
    } else {
        let path = uri.strip_prefix("file://").unwrap_or(uri);
        Ok(Arc::new(FileSource::open(path)?))
    }
}

/// A server that fails outright (busy, restarting, unreachable) is tried again this long
/// before opening fails.
const RETRY_FOR: Duration = Duration::from_secs(8);

/// A file at a link, held in memory as it is read: a house of its own, for one film.
fn from_network(url: &str, http: HttpOptions) -> Result<Arc<FilmReader>> {
    let link = options::Link::new(Url::parse(url)?, &http);
    let halted = || http.halt.as_ref().is_some_and(|h| h.is_set());
    let since = Instant::now();
    let mut wait = Duration::from_millis(100);
    let (link, size) = loop {
        match link.clone().look(&http) {
            _ if halted() => return Err(Error::Cancelled),
            Err(e) if e.is_transient() && since.elapsed() < RETRY_FOR => {
                wait = (wait * 2).min(Duration::from_millis(1600));
                let until = Instant::now() + wait;
                while Instant::now() < until && !halted() {
                    std::thread::sleep(Duration::from_millis(50));
                }
            }
            r => break r?,
        }
    };
    let house = House::new(HouseConfig::in_memory(http.cache));
    let film = house.open_link(CacheKey::new(url, size), link, http)?;
    Ok(film.reader(Who::Watching))
}
