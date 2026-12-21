//! Containers: turning a file's bytes into tracks and packets.
//!
//! Each container is one `Format`. `open` reads the first bytes, asks every format how sure it
//! is that it can read them, and opens the best. Adding MP4 or MPEG-TS is adding a module and
//! a line to `FORMATS`.

pub mod mkv;
pub mod mp4;

use crate::codec::Transform;
use crate::error::{Error, Result};
use crate::io::{Reader, Source};
use crate::media::{MediaInfo, Packet, TrackId};
use crate::time::Us;

/// Packets `Demuxer::scrub_frame` reads looking for the keyframe before it gives up.
const SCRUB_LOOK: usize = 4096;

/// Where a keyframe of the main track sits in the file, from the container's index: what a
/// seek there reads first. For warming a cache ahead of a likely seek, never for reading.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct IndexedKeyframe {
    pub time: Us,
    /// The first byte a seek to `time` reads (an MKV cluster's header, the earliest sample
    /// of any track an MP4 seek starts at).
    pub head: u64,
    /// Where the keyframe's own bytes start, at or after `head` (a block inside a cluster,
    /// when the index says where).
    pub at: u64,
}

/// Passes a thumbnail drag's place to the source (`Demuxer::scrub_hints`).
pub type ScrubHints = std::sync::Arc<dyn Fn(Us) + Send + Sync>;

pub trait Demuxer: Send {
    fn info(&self) -> &MediaInfo;

    /// Let a remote sender rest between finishing a prewarm and taking it over.
    fn prewarm_idle(&mut self, _idle: bool) -> Result<()> {
        Ok(())
    }

    /// The next packet in file order, or `Error::Eof` at the end.
    fn read(&mut self) -> Result<Packet>;

    /// Moves to the last keyframe at or before `to` (of the main video track, or of all tracks
    /// when there is no video) and returns its time. The next `read` continues from there.
    fn seek(&mut self, to: Us) -> Result<Us>;

    /// True only when the last seek encountered missing bytes on this reader.
    fn seek_cache_miss(&self) -> bool {
        false
    }

    /// `seek` for a player that shows nothing before `to`: it decodes from the keyframe only
    /// to reach `to`. Returns the keyframe and, when the source left out pictures before `to`
    /// that nothing refers to (a `core://` server thins them), that `to`: the packets read
    /// from here up to it are then fit to reach `to`, never to be played from.
    fn seek_exact(&mut self, to: Us) -> Result<(Us, Option<Us>)> {
        Ok((self.seek(to)?, None))
    }

    /// Only packets of these tracks are returned; others are skipped without copying.
    fn select(&mut self, tracks: &[TrackId]);

    /// Whether the source can change tracks as `kind` on its side (a `core://` server that
    /// lists the feature). A file can't.
    fn can_transform(&self, _kind: Transform) -> bool {
        false
    }

    /// Has the source send `track` changed as `kind` from now on; `info` then describes the
    /// track as it will arrive. It lasts through seeks, track switches and reconnects.
    fn transform(&mut self, _track: TrackId, _kind: Transform) -> Result<()> {
        Err(Error::unsupported("this source can't transform tracks"))
    }

    /// Whether `reread` can work here: a `core://` server that lists the feature. A file
    /// can't (it would read everything again).
    fn can_reread(&self) -> bool {
        false
    }

    /// A seek to `to` that, until the read position passes file position `after`, returns
    /// only packets of `only`; past `after` (everything up to it was read already) every
    /// selected track again, from the first packet after it. A player switching sound uses it
    /// to fetch the new sound from where the film is without its pictures again. Returns the
    /// keyframe, as `seek` does.
    fn reread(&mut self, _to: Us, _only: &[TrackId], _after: u64) -> Result<Us> {
        Err(Error::unsupported(
            "this source can't re-read some tracks alone",
        ))
    }

    /// Keyframe times of the main video track, when the file has an index.
    fn keyframes(&self) -> &[Us] {
        &[]
    }

    /// The index's keyframes with where their bytes are, in time order: empty when the file
    /// has no index that says (or the bytes are elsewhere, over the network).
    fn keyframe_index(&self) -> Vec<IndexedKeyframe> {
        Vec::new()
    }

    /// Where to tell the source that a drag the app shows with its own thumbnails rests,
    /// so it can fetch ahead for a landing there: a `core://` server listing
    /// `FEATURE_SCRUB_HINT`. None for any other source. The handle works from any thread,
    /// even while this demuxer waits in a read, and is advice only: the read position, the
    /// selection and what `read` returns stay as they are.
    fn scrub_hints(&self) -> Option<ScrubHints> {
        None
    }

    /// A preview while scrubbing: the keyframe of `video` at or before `to`, and that one
    /// packet alone (None when the track has no keyframe from there on). Afterwards the read
    /// position is undefined until the next `seek`.
    ///
    /// This default seeks and reads up to the keyframe; a demuxer whose packets come over a
    /// network (`core://`) asks its server for just that packet instead.
    fn scrub_frame(&mut self, to: Us, video: TrackId) -> Result<(Us, Option<Packet>)> {
        let kf = self.seek(to)?;
        // The keyframe is the track's first packet after a seek; other tracks' packets
        // interleaved before it are passed over, but never a whole film of them.
        for _ in 0..SCRUB_LOOK {
            match self.read() {
                Ok(p) if p.track == video && p.key => return Ok((kf, Some(p))),
                Ok(_) => {}
                Err(Error::Eof) => break,
                Err(e) => return Err(e),
            }
        }
        Ok((kf, None))
    }

    /// A second demuxer over the same file that shares what opening this one parsed (tracks,
    /// index), so it reads nothing to get going: at the start, every track selected. None
    /// when this container can't (it learns its index as it reads).
    fn fork(&self) -> Option<Box<dyn Demuxer>> {
        None
    }

    /// `fork`, reading `src` instead: the same file opened again (a stream over the network
    /// whose first connection has closed). `src` must be the very same bytes.
    fn fork_onto(&self, _src: Source) -> Option<Box<dyn Demuxer>> {
        None
    }
}

pub trait Format: Sync {
    fn name(&self) -> &'static str;
    /// How sure this format is that it can read a file starting with `head`, 0 to 100.
    fn probe(&self, head: &[u8]) -> u8;
    fn open(&self, r: Reader) -> Result<Box<dyn Demuxer>>;
}

/// Every container the player reads, best match wins.
pub static FORMATS: &[&dyn Format] = &[&mkv::Matroska, &mp4::Mp4Format];

pub fn open(src: Source) -> Result<Box<dyn Demuxer>> {
    open_with_chunk(src, 64 * 1024)
}

/// Opens a container with a custom `Reader` refill chunk size (e.g. 256 KiB for local server files).
pub fn open_with_chunk(src: Source, chunk: usize) -> Result<Box<dyn Demuxer>> {
    let mut head = vec![0u8; 4096];
    let mut got = 0;
    while got < head.len() {
        let n = src.read_at(got as u64, &mut head[got..])?;
        if n == 0 {
            break;
        }
        got += n;
    }
    head.truncate(got);
    let best = FORMATS
        .iter()
        .map(|f| (f.probe(&head), f))
        .filter(|(score, _)| *score > 0)
        .max_by_key(|(score, _)| *score);
    match best {
        Some((_, f)) => f.open(Reader::with_chunk(src, chunk)),
        None => Err(Error::unsupported("container not recognised")),
    }
}
