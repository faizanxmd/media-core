//! Where bytes come from.
//!
//! A `ByteSource` is a random-access byte array that may be slow: a local file, or a film the
//! `streaming` package brings over the network. Demuxers read it through a `Reader`, which
//! adds a cursor and a small buffer so parsing many tiny fields costs nothing.

mod file;
mod options;
mod reader;

pub use file::FileSource;
pub use options::{abort, Halt, HttpOptions, Renew};
pub use reader::Reader;

use crate::error::Result;
use crate::time::Us;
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
    /// How much film must be in hand at `from` for playing on from there not to run dry, at the
    /// speed it has been coming. None when that isn't known.
    fn reserve(&self, _from: Us) -> Option<Us> {
        None
    }
    /// From `from` on, the film needs more than the network to here brings.
    fn too_heavy(&self, _from: Us) -> bool {
        false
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
    /// How fast it comes when nothing here holds it up, bytes per second (0: not known).
    pub flat_out: u64,
    /// Bytes held in memory.
    pub cached: u64,
    pub reconnects: u32,
    /// What the disk cache's upstream requests met; none from sources that don't keep it.
    pub upstream: Option<UpstreamStats>,
}

/// The cloud origin as the disk cache saw it, counted from when the file opened. Every
/// field only grows except the `_last` ones, so two snapshots give one session's share.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct UpstreamStats {
    /// Requests answered with headers, and the waits for them (redirects included).
    pub answered: u32,
    pub first_byte_ms_total: u64,
    pub first_byte_ms_last: u32,
    /// How fast one connection brought film lately, in Mbps.
    pub connection_mbps_last: u32,
    /// Times the cache's stream sat silent past its allowance and was cut off.
    pub timeouts: u32,
    /// Of those, times an open-ended request was given up for bounded ranges.
    pub fallbacks: u32,
}

pub type Source = Arc<dyn ByteSource>;

/// A file in memory, for the tests of what reads files.
#[cfg(test)]
impl ByteSource for Vec<u8> {
    fn len(&self) -> Option<u64> {
        Some(self.len() as u64)
    }
    fn read_at(&self, offset: u64, buf: &mut [u8]) -> Result<usize> {
        let rest = self.get(offset as usize..).unwrap_or_default();
        let n = rest.len().min(buf.len());
        buf[..n].copy_from_slice(&rest[..n]);
        Ok(n)
    }
}

/// Who reads a film's bytes, and so how badly they are wanted.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Who {
    /// Someone watches it.
    Watching,
    /// A finger is on the scrub bar: one picture at a time, and nothing after it.
    Dragging,
    /// The film's page is open. Play may be next.
    Ready,
    /// It is being copied, to a phone for instance.
    Copying,
    /// All of it is wanted here, for good. It reads nothing.
    Keeping,
    /// The server wants to know something about it, or makes its scrub pictures.
    Looking,
}
