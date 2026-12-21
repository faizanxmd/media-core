//! Where bytes come from.
//!
//! A `ByteSource` is a random-access byte array that may be slow: a local file, or a file on
//! the engine read over HTTP. Demuxers read it through a `Reader`, which adds a cursor and
//! a small buffer so parsing many tiny fields costs nothing.
//!
//! Sources keep the player's *back* buffer (bytes already read, kept for skipping back) and a
//! short read-ahead. The forward buffer is the engine's packet queues, measured in time.
//!
//! A `CacheManager` adds a disk cache in front of the network: `CachedSource`s share one
//! `CachedFile` per exact remote file, kept chunk by chunk in a sparse `SparseFile`.

mod cache;
mod cached;
mod file;
mod http;
mod net;
mod readahead;
mod reader;
mod sparse;

pub use cache::BlockCache;
pub use cached::{CacheConfig, CacheCoverage, CacheManager, CachedFile, CachedSource, ReadTier};
pub use file::FileSource;
pub use http::Url;
pub use net::{Halt, HttpOptions, HttpSource, Renew};
pub use readahead::FilmRateMeter;
pub use reader::Reader;
pub use sparse::{free_space, probe_punch_hole, CacheKey, ChunkState, ChunkTier, SparseFile};

use crate::error::Result;
use std::sync::Arc;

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
    /// A prepared reader is resting. Let other readers steer shared read-ahead
    /// immediately, without cancelling this source or discarding cached data.
    fn yield_read_ahead(&self) {}
    /// Wakes every blocked read with `Error::Cancelled`; the source is unusable afterwards.
    fn cancel(&self) {}
    /// Wakes the reads blocked right now with `Error::Cancelled`, and only those: the reader
    /// has moved on (a seek), and the source carries on.
    fn interrupt(&self) {}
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
        Ok(Arc::new(HttpSource::open(uri, opts)?))
    } else {
        let path = uri.strip_prefix("file://").unwrap_or(uri);
        Ok(Arc::new(FileSource::open(path)?))
    }
}
