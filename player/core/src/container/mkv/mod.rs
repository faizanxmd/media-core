//! Matroska and WebM (RFC 9559).
//!
//! Opening reads the header elements up to the first cluster and, through the SeekHead, the
//! Cues (the keyframe index, usually at the end of the file) as one small direct read. Packets
//! then come from clusters in file order (`cluster.rs`). A seek is one lookup in the Cues and
//! one jump: the reader never scans.

mod cluster;
pub mod ebml;
mod ids;
mod tracks;

use self::ebml::{children, header, Element};
use self::ids::*;
use self::tracks::Extra;
use super::{Demuxer, Format};
use crate::error::{Error, Result};
use crate::io::Reader;
use crate::media::{Chapter, Kind, MediaInfo, Packet, TrackId};
use crate::time::Us;
use std::collections::VecDeque;
use std::sync::Arc;

pub struct Matroska;

impl Format for Matroska {
    fn name(&self) -> &'static str {
        "matroska"
    }
    fn probe(&self, head: &[u8]) -> u8 {
        if !head.starts_with(&[0x1A, 0x45, 0xDF, 0xA3]) {
            return 0;
        }
        let has = |w: &[u8]| head.windows(w.len()).any(|x| x == w);
        if has(b"matroska") || has(b"webm") {
            100
        } else {
            50
        }
    }
    fn open(&self, r: Reader) -> Result<Box<dyn Demuxer>> {
        Ok(Box::new(Mkv::open(r)?))
    }
}

/// One keyframe index entry: a time and the cluster that holds it.
#[derive(Clone, Copy, Debug)]
struct Cue {
    time: Us,
    cluster: u64,
}

pub struct Mkv {
    r: Reader,
    info: MediaInfo,
    /// Per player track: its block number and demux details.
    extra: Vec<Extra>,
    selected: Vec<bool>,
    /// Nanoseconds per timestamp tick.
    scale_ns: u64,
    segment: u64,
    segment_end: Option<u64>,
    first_cluster: u64,
    cues: Arc<[Cue]>,
    keyframes: Arc<[Us]>,
    // Reading state.
    in_cluster: bool,
    cluster_end: Option<u64>,
    cluster_ts: i64,
    pending: VecDeque<Packet>,
}

#[derive(Default)]
struct Found {
    info: Option<u64>,
    tracks: Option<u64>,
    cues: Option<u64>,
    chapters: Option<u64>,
    /// A second SeekHead, usually at the end of the file, listing what the first could not.
    more: Option<u64>,
}

impl Mkv {
    pub fn open(mut r: Reader) -> Result<Mkv> {
        let ebml_head = header(&mut r)?;
        if ebml_head.id != EBML {
            return Err(Error::malformed("no EBML header"));
        }
        let mut doc = String::new();
        children(&mut r, &ebml_head, |r, e| {
            if e.id == DOC_TYPE {
                doc = ebml::string(r, e)?;
            }
            Ok(())
        })?;
        if doc != "matroska" && doc != "webm" {
            return Err(Error::unsupported(format!("EBML document type {doc:?}")));
        }
        r.seek(
            ebml_head
                .end()
                .ok_or_else(|| Error::malformed("EBML header of unknown size"))?,
        );
        let seg = header(&mut r)?;
        if seg.id != SEGMENT {
            return Err(Error::malformed("no Segment"));
        }
        let mut m = Mkv {
            info: MediaInfo {
                container: "matroska",
                ..Default::default()
            },
            extra: Vec::new(),
            selected: Vec::new(),
            scale_ns: 1_000_000,
            segment: seg.data,
            segment_end: seg.end(),
            first_cluster: 0,
            cues: Arc::from([]),
            keyframes: Arc::from([]),
            in_cluster: false,
            cluster_end: None,
            cluster_ts: 0,
            pending: VecDeque::new(),
            r,
        };
        m.read_header()?;
        m.info.seekable = !m.cues.is_empty() || m.r.len().is_some();
        m.keyframes = m.cues.iter().map(|c| c.time).collect();
        m.selected = vec![true; m.info.tracks.len()];
        let start = m.first_cluster;
        m.r.jump(start);
        Ok(m)
    }

    /// A fresh demuxer sharing everything `open` parsed, at the first cluster.
    fn forked(&self) -> Mkv {
        let mut r = Reader::new(self.r.source().clone());
        r.jump(self.first_cluster);
        Mkv {
            r,
            info: self.info.clone(),
            extra: self.extra.clone(),
            selected: vec![true; self.info.tracks.len()],
            scale_ns: self.scale_ns,
            segment: self.segment,
            segment_end: self.segment_end,
            first_cluster: self.first_cluster,
            cues: self.cues.clone(),
            keyframes: self.keyframes.clone(),
            in_cluster: false,
            cluster_end: None,
            cluster_ts: 0,
            pending: VecDeque::new(),
        }
    }

    fn read_header(&mut self) -> Result<()> {
        let mut found = Found::default();
        let mut seen = Found::default();
        self.r.seek(self.segment);
        // Top-level elements up to the first cluster.
        loop {
            let r = &mut self.r;
            let at = r.pos();
            if self.segment_end.is_some_and(|e| at >= e) {
                break;
            }
            let e = match header(r) {
                Ok(e) => e,
                Err(Error::Eof) => break,
                Err(e) => return Err(e),
            };
            if e.id == CLUSTER {
                self.first_cluster = at;
                break;
            }
            let rel = at - self.segment;
            match e.id {
                SEEK_HEAD => seek_head(r, &e, &mut found)?,
                INFO => seen.info = Some(rel),
                TRACKS => seen.tracks = Some(rel),
                CUES => seen.cues = Some(rel),
                CHAPTERS => seen.chapters = Some(rel),
                _ => {}
            }
            self.element(&e)?;
            match e.end() {
                Some(end) => self.r.seek(end),
                None => {
                    return Err(Error::malformed(format!(
                        "top-level {:#x} of unknown size",
                        e.id
                    )))
                }
            }
        }
        if self.first_cluster == 0 {
            return Err(Error::malformed("no clusters"));
        }
        // A chained SeekHead (one level is all muxers write).
        if let Some(pos) = found.more.take() {
            self.r.seek(self.segment.saturating_add(pos));
            if let Ok(e) = header(&mut self.r) {
                if e.id == SEEK_HEAD {
                    let _ = seek_head(&mut self.r, &e, &mut found);
                }
            }
        }
        // Whatever the SeekHead points to that wasn't before the first cluster (Cues, often).
        for (want, got) in [
            (found.info, seen.info),
            (found.tracks, seen.tracks),
            (found.chapters, seen.chapters),
            (found.cues, seen.cues),
        ] {
            if let (Some(pos), None) = (want, got) {
                self.r.seek(self.segment.saturating_add(pos));
                if let Ok(e) = header(&mut self.r) {
                    // A broken index is not fatal: the file still plays, seeking falls back to bisecting.
                    let _ = self.element(&e);
                }
            }
        }
        if self.info.tracks.is_empty() {
            return Err(Error::malformed("no tracks"));
        }
        Ok(())
    }

    /// Parses one top-level header element into `self`.
    fn element(&mut self, e: &Element) -> Result<()> {
        match e.id {
            INFO => self.parse_info(e),
            TRACKS => {
                let list = tracks::parse(&mut self.r, e)?;
                self.info.tracks.clear();
                self.extra.clear();
                for (t, x) in list {
                    self.info.tracks.push(t);
                    self.extra.push(x);
                }
                Ok(())
            }
            CUES => self.parse_cues(e),
            CHAPTERS => self.parse_chapters(e),
            _ => Ok(()),
        }
    }

    fn parse_info(&mut self, e: &Element) -> Result<()> {
        let mut dur = None;
        children(&mut self.r, e, |r, e| {
            match e.id {
                TIMESTAMP_SCALE => self.scale_ns = ebml::uint(r, e)?.max(1),
                DURATION => dur = Some(ebml::float(r, e)?),
                TITLE => self.info.title = Some(ebml::string(r, e)?),
                _ => {}
            }
            Ok(())
        })?;
        if let Some(d) = dur {
            self.info.duration = Some(Us((d * self.scale_ns as f64 / 1000.0) as i64));
        }
        Ok(())
    }

    fn parse_cues(&mut self, e: &Element) -> Result<()> {
        // Index the main video track; with no video, any track.
        let main = self
            .info
            .of_kind(Kind::Video)
            .next()
            .or(self.info.tracks.first())
            .map(|t| self.extra[t.id as usize].number);
        let scale = self.scale_ns;
        let seg = self.segment;
        let mut cues = Vec::new();
        children(&mut self.r, e, |r, e| {
            if e.id != CUE_POINT {
                return Ok(());
            }
            let mut time = 0u64;
            let mut pos = None;
            children(r, e, |r, e| {
                match e.id {
                    CUE_TIME => time = ebml::uint(r, e)?,
                    CUE_TRACK_POSITIONS => {
                        let (mut track, mut cluster) = (0u64, None);
                        children(r, e, |r, e| {
                            match e.id {
                                CUE_TRACK => track = ebml::uint(r, e)?,
                                CUE_CLUSTER_POSITION => cluster = Some(ebml::uint(r, e)?),
                                _ => {}
                            }
                            Ok(())
                        })?;
                        if pos.is_none() && (main.is_none() || main == Some(track)) {
                            pos = cluster;
                        }
                    }
                    _ => {}
                }
                Ok(())
            })?;
            if let Some(p) = pos {
                cues.push(Cue {
                    time: Us::from_ticks(time as i64, scale, 1_000_000_000),
                    cluster: seg.saturating_add(p),
                });
            }
            Ok(())
        })?;
        cues.sort_by_key(|c| c.time);
        cues.dedup_by_key(|c| c.time);
        self.cues = cues.into();
        Ok(())
    }

    fn parse_chapters(&mut self, e: &Element) -> Result<()> {
        let mut out = Vec::new();
        children(&mut self.r, e, |r, e| {
            if e.id != EDITION_ENTRY || !out.is_empty() {
                return Ok(()); // the first edition only
            }
            children(r, e, |r, e| {
                if e.id != CHAPTER_ATOM {
                    return Ok(());
                }
                let (mut start, mut title, mut hidden) = (0u64, String::new(), false);
                children(r, e, |r, e| {
                    match e.id {
                        CHAPTER_TIME_START => start = ebml::uint(r, e)?,
                        CHAPTER_FLAG_HIDDEN => hidden = ebml::uint(r, e)? != 0,
                        CHAPTER_DISPLAY if title.is_empty() => children(r, e, |r, e| {
                            if e.id == CHAP_STRING {
                                title = ebml::string(r, e)?;
                            }
                            Ok(())
                        })?,
                        _ => {}
                    }
                    Ok(())
                })?;
                if !hidden {
                    out.push(Chapter {
                        start: Us((start / 1000) as i64),
                        title,
                    });
                }
                Ok(())
            })
        })?;
        self.info.chapters = out;
        Ok(())
    }

    fn track_for_number(&self, number: u64) -> Option<TrackId> {
        self.extra
            .iter()
            .position(|x| x.number == number)
            .map(|i| i as TrackId)
    }

    fn ticks(&self, t: i64) -> Us {
        Us::from_ticks(t, self.scale_ns, 1_000_000_000)
    }

    /// Without Cues: bisect the file by cluster timestamps. About 20 small reads.
    fn bisect(&mut self, to: Us) -> Result<(u64, Us)> {
        let mut lo = self.first_cluster;
        let mut hi = self.segment_end.or(self.r.len()).unwrap_or(lo);
        let mut best = (self.first_cluster, Us::ZERO);
        for _ in 0..24 {
            if hi <= lo + (1 << 20) {
                break;
            }
            let mid = lo + (hi - lo) / 2;
            match self.cluster_at_or_after(mid)? {
                Some((pos, ts)) if ts <= to => {
                    best = (pos, ts);
                    lo = pos + 1;
                }
                _ => hi = mid,
            }
        }
        Ok(best)
    }

    /// The first cluster starting at or after `from`, with its timestamp.
    fn cluster_at_or_after(&mut self, from: u64) -> Result<Option<(u64, Us)>> {
        let Some(pos) = cluster::find_cluster(&mut self.r, from, 16 << 20)? else {
            return Ok(None);
        };
        self.r.seek(pos);
        let e = header(&mut self.r)?;
        let ts_el = header(&mut self.r)?;
        if ts_el.id != CLUSTER_TIMESTAMP {
            return Ok(None);
        }
        let ts = ebml::uint(&mut self.r, &ts_el)? as i64;
        let _ = e;
        Ok(Some((pos, self.ticks(ts))))
    }
}

fn seek_head(r: &mut Reader, e: &Element, found: &mut Found) -> Result<()> {
    children(r, e, |r, e| {
        if e.id != SEEK {
            return Ok(());
        }
        let (mut id, mut pos) = (0u32, None);
        children(r, e, |r, e| {
            match e.id {
                SEEK_ID => {
                    id = ebml::bytes(r, e)?
                        .iter()
                        .fold(0u32, |a, b| (a << 8) | *b as u32)
                }
                SEEK_POSITION => pos = Some(ebml::uint(r, e)?),
                _ => {}
            }
            Ok(())
        })?;
        match id {
            INFO => found.info = found.info.or(pos),
            TRACKS => found.tracks = found.tracks.or(pos),
            CUES => found.cues = found.cues.or(pos),
            CHAPTERS => found.chapters = found.chapters.or(pos),
            SEEK_HEAD => found.more = found.more.or(pos),
            _ => {}
        }
        Ok(())
    })
}

impl Demuxer for Mkv {
    fn info(&self) -> &MediaInfo {
        &self.info
    }

    fn read(&mut self) -> Result<Packet> {
        self.next_packet()
    }

    fn seek(&mut self, to: Us) -> Result<Us> {
        self.pending.clear();
        self.in_cluster = false;
        let (pos, time) = if self.cues.is_empty() {
            self.bisect(to)?
        } else {
            let i = self
                .cues
                .partition_point(|c| c.time <= to)
                .saturating_sub(1);
            (self.cues[i].cluster, self.cues[i].time)
        };
        self.r.jump(pos);
        Ok(time)
    }

    fn select(&mut self, tracks: &[TrackId]) {
        for (i, s) in self.selected.iter_mut().enumerate() {
            *s = tracks.contains(&(i as TrackId));
        }
        self.pending.retain(|p| tracks.contains(&p.track));
    }

    fn keyframes(&self) -> &[Us] {
        &self.keyframes
    }

    fn fork(&self) -> Option<Box<dyn Demuxer>> {
        Some(Box::new(self.forked()))
    }
}
