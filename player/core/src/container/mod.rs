//! Containers: turning a file's bytes into tracks and packets.
//!
//! Each container is one `Format`. `open` reads the first bytes, asks every format how sure it
//! is that it can read them, and opens the best. Adding MP4 or MPEG-TS is adding a module and
//! a line to `FORMATS`.

pub mod mkv;
pub mod mp4;

use crate::error::{Error, Result};
use crate::io::{Reader, Source};
use crate::media::{MediaInfo, Packet, TrackId};
use crate::time::Us;

pub trait Demuxer: Send {
    fn info(&self) -> &MediaInfo;

    /// The next packet in file order, or `Error::Eof` at the end.
    fn read(&mut self) -> Result<Packet>;

    /// Moves to the last keyframe at or before `to` (of the main video track, or of all tracks
    /// when there is no video) and returns its time. The next `read` continues from there.
    fn seek(&mut self, to: Us) -> Result<Us>;

    /// Only packets of these tracks are returned; others are skipped without copying.
    fn select(&mut self, tracks: &[TrackId]);

    /// Keyframe times of the main video track, when the file has an index.
    fn keyframes(&self) -> &[Us] {
        &[]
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
        Some((_, f)) => f.open(Reader::new(src)),
        None => Err(Error::unsupported("container not recognised")),
    }
}
