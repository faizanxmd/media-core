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
use super::{Demuxer, Format, IndexedKeyframe};
use crate::bytes::{Reader, Source};
use crate::error::{Error, Result};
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

/// Server-opened demuxers read local files in 256 KiB chunks; keep that size across forks.
const FORK_CHUNK: usize = 256 * 1024;

/// One keyframe index entry: a time, the cluster that holds it, and optionally the block's
/// byte offset within the cluster's payload (`CueRelativePosition`, RFC 9559).
#[derive(Clone, Copy, Debug)]
struct Cue {
    time: Us,
    cluster: u64,
    relative: Option<u64>,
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
    fn forked(&self, src: Source) -> Mkv {
        let mut r = Reader::with_chunk(src, FORK_CHUNK);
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
            let mut relative = None;
            children(r, e, |r, e| {
                match e.id {
                    CUE_TIME => time = ebml::uint(r, e)?,
                    CUE_TRACK_POSITIONS => {
                        let (mut track, mut cluster, mut rel) = (0u64, None, None);
                        children(r, e, |r, e| {
                            match e.id {
                                CUE_TRACK => track = ebml::uint(r, e)?,
                                CUE_CLUSTER_POSITION => cluster = Some(ebml::uint(r, e)?),
                                CUE_RELATIVE_POSITION => rel = Some(ebml::uint(r, e)?),
                                _ => {}
                            }
                            Ok(())
                        })?;
                        if pos.is_none()
                            && cluster.is_some()
                            && (main.is_none() || main == Some(track))
                        {
                            pos = cluster;
                            relative = rel;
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
                    relative,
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

    /// Positions the reader inside a cued cluster at `rel` bytes past its payload start,
    /// reading the cluster header and timestamp first. Falls back to `cluster_pos` if the
    /// header or offset is invalid or out of bounds.
    fn jump_relative(&mut self, cluster_pos: u64, rel: u64) -> Result<()> {
        self.r.seek(cluster_pos);
        let cl = match header(&mut self.r) {
            Ok(e) if e.id == CLUSTER => e,
            Ok(_) | Err(Error::Malformed(_) | Error::Eof) => {
                self.r.jump(cluster_pos);
                return Ok(());
            }
            Err(e) => return Err(e),
        };
        let Some(target) = cl.data.checked_add(rel) else {
            self.r.jump(cluster_pos);
            return Ok(());
        };
        let end_ok = cl.end().is_none_or(|end| target < end)
            && self.segment_end.is_none_or(|end| target < end)
            && self.r.len().is_none_or(|len| target < len);
        if !end_ok {
            self.r.jump(cluster_pos);
            return Ok(());
        }
        // Read the cluster's timestamp before jumping into the middle of the cluster.
        let mut ts = None;
        let mut ts_end = cl.data;
        while self.r.pos() < target {
            let child = match header(&mut self.r) {
                Ok(e) => e,
                Err(Error::Malformed(_) | Error::Eof) => break,
                Err(e) => return Err(e),
            };
            if child.id == CLUSTER_TIMESTAMP {
                match ebml::uint(&mut self.r, &child) {
                    Ok(v) => {
                        ts = Some(v as i64);
                        ts_end = child.end().unwrap_or(self.r.pos());
                    }
                    Err(Error::Malformed(_) | Error::Eof) => {}
                    Err(e) => return Err(e),
                }
                break;
            }
            if matches!(child.id, SIMPLE_BLOCK | BLOCK_GROUP) || ids::is_top_level(child.id) {
                break;
            }
            match child.end() {
                Some(next) if next <= target => self.r.seek(next),
                _ => break,
            }
        }
        if let Some(cluster_ts) = ts.filter(|_| target >= ts_end) {
            self.in_cluster = true;
            self.cluster_end = cl.end();
            self.cluster_ts = cluster_ts;
            self.r.jump(target);
        } else {
            self.r.jump(cluster_pos);
        }
        Ok(())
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
        self.cluster_end = None;
        self.cluster_ts = 0;
        if self.cues.is_empty() {
            let (pos, time) = self.bisect(to)?;
            self.r.jump(pos);
            return Ok(time);
        }
        let i = self
            .cues
            .partition_point(|c| c.time <= to)
            .saturating_sub(1);
        let cue = self.cues[i];
        // Before the look at the cluster's header: until it hears of the jump, the source goes
        // on fetching for the old place, and the header waits for that.
        self.r.jump(cue.cluster);
        if let Some(rel) = cue.relative {
            self.jump_relative(cue.cluster, rel)?;
        }
        Ok(cue.time)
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

    fn keyframe_index(&self) -> Vec<IndexedKeyframe> {
        self.cues
            .iter()
            .map(|c| IndexedKeyframe {
                time: c.time,
                head: c.cluster,
                // The relative position counts from the cluster's payload, a few header bytes
                // in: from the cluster plus it is at or just before the block.
                at: c
                    .relative
                    .and_then(|r| c.cluster.checked_add(r))
                    .filter(|&a| self.segment_end.is_none_or(|end| a < end))
                    .unwrap_or(c.cluster),
            })
            .collect()
    }

    fn fork_onto(&self, src: Source) -> Option<Box<dyn Demuxer>> {
        Some(Box::new(self.forked(src)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bytes::ByteSource;

    struct Mem(Vec<u8>);

    impl ByteSource for Mem {
        fn len(&self) -> Option<u64> {
            Some(self.0.len() as u64)
        }
        fn read_at(&self, offset: u64, buf: &mut [u8]) -> Result<usize> {
            let o = offset as usize;
            if o >= self.0.len() {
                return Ok(0);
            }
            let n = buf.len().min(self.0.len() - o);
            buf[..n].copy_from_slice(&self.0[o..o + n]);
            Ok(n)
        }
    }

    fn id_bytes(id: u32) -> Vec<u8> {
        let raw = id.to_be_bytes();
        let first = raw.iter().position(|&b| b != 0).unwrap_or(3);
        raw[first..].to_vec()
    }

    fn size_vint(n: u64) -> Vec<u8> {
        if n < 0x7F {
            vec![0x80 | n as u8]
        } else if n < 0x3FFF {
            vec![0x40 | (n >> 8) as u8, n as u8]
        } else {
            let mut b = [0u8; 4];
            b[0] = 0x10 | ((n >> 24) as u8 & 0x0F);
            b[1] = (n >> 16) as u8;
            b[2] = (n >> 8) as u8;
            b[3] = n as u8;
            b.to_vec()
        }
    }

    fn elem(id: u32, body: &[u8]) -> Vec<u8> {
        let mut out = id_bytes(id);
        out.extend_from_slice(&size_vint(body.len() as u64));
        out.extend_from_slice(body);
        out
    }

    fn uint_elem(id: u32, v: u64) -> Vec<u8> {
        let raw = v.to_be_bytes();
        let first = raw.iter().position(|&b| b != 0).unwrap_or(7);
        elem(id, &raw[first..])
    }

    fn simple_block(track: u8, rel_ts: i16, key: bool, payload: &[u8]) -> Vec<u8> {
        let mut body = Vec::with_capacity(4 + payload.len());
        body.push(0x80 | track);
        body.extend_from_slice(&rel_ts.to_be_bytes());
        body.push(if key { 0x80 } else { 0x00 });
        body.extend_from_slice(payload);
        elem(SIMPLE_BLOCK, &body)
    }

    fn cue_point(time: u64, track: u64, cluster_pos: u64, relative: Option<u64>) -> Vec<u8> {
        let mut pos = Vec::new();
        pos.extend_from_slice(&uint_elem(CUE_TRACK, track));
        pos.extend_from_slice(&uint_elem(CUE_CLUSTER_POSITION, cluster_pos));
        if let Some(rel) = relative {
            pos.extend_from_slice(&uint_elem(CUE_RELATIVE_POSITION, rel));
        }
        let mut cp = Vec::new();
        cp.extend_from_slice(&uint_elem(CUE_TIME, time));
        cp.extend_from_slice(&elem(CUE_TRACK_POSITIONS, &pos));
        elem(CUE_POINT, &cp)
    }

    /// Builds a minimal Matroska file with one multi-keyframe cluster and cues referencing
    /// both keyframes via `CueRelativePosition`, plus an optional bogus-offset third cue.
    fn multi_keyframe_mkv(bad_rel: Option<u64>) -> Vec<u8> {
        let ebml = elem(EBML, &elem(DOC_TYPE, b"matroska"));

        let info = elem(INFO, &uint_elem(TIMESTAMP_SCALE, 1_000_000));

        let mut video = Vec::new();
        video.extend_from_slice(&uint_elem(PIXEL_WIDTH, 1920));
        video.extend_from_slice(&uint_elem(PIXEL_HEIGHT, 1080));
        let mut track_entry = Vec::new();
        track_entry.extend_from_slice(&uint_elem(TRACK_NUMBER, 1));
        track_entry.extend_from_slice(&uint_elem(TRACK_TYPE, 1));
        track_entry.extend_from_slice(&elem(CODEC_ID, b"V_MPEG4/ISO/AVC"));
        track_entry.extend_from_slice(&elem(VIDEO, &video));
        let tracks = elem(TRACKS, &elem(TRACK_ENTRY, &track_entry));

        // Build one cluster containing two keyframes separated by a delta frame.
        let mut cluster_body = Vec::new();
        cluster_body.extend_from_slice(&uint_elem(CLUSTER_TIMESTAMP, 1_000));
        let rel_kf1 = cluster_body.len() as u64;
        cluster_body.extend_from_slice(&simple_block(1, 0, true, &[0x11; 16]));
        cluster_body.extend_from_slice(&simple_block(1, 500, false, &[0x22; 16]));
        let rel_kf2 = cluster_body.len() as u64;
        cluster_body.extend_from_slice(&simple_block(1, 2_000, true, &[0x33; 16]));
        cluster_body.extend_from_slice(&simple_block(1, 2_500, false, &[0x44; 16]));
        let cluster = elem(CLUSTER, &cluster_body);

        // Compute the cluster's offset inside Segment by building SeekHead -> Info, Tracks, Cues.
        // Put Cues before Cluster isn't needed if we know cluster's offset: compute iteratively.
        let mut cluster_pos = 0u64;
        let cues = loop {
            let mut cues_body = Vec::new();
            cues_body.extend_from_slice(&cue_point(1_000, 1, cluster_pos, Some(rel_kf1)));
            cues_body.extend_from_slice(&cue_point(3_000, 1, cluster_pos, Some(rel_kf2)));
            if let Some(rel) = bad_rel {
                cues_body.extend_from_slice(&cue_point(4_000, 1, cluster_pos, Some(rel)));
            }
            let c = elem(CUES, &cues_body);
            let actual = (info.len() + tracks.len() + c.len()) as u64;
            if actual == cluster_pos {
                break c;
            }
            cluster_pos = actual;
        };

        let mut seg_body = Vec::new();
        seg_body.extend_from_slice(&info);
        seg_body.extend_from_slice(&tracks);
        seg_body.extend_from_slice(&cues);
        seg_body.extend_from_slice(&cluster);
        let segment = elem(SEGMENT, &seg_body);

        let mut file = Vec::new();
        file.extend_from_slice(&ebml);
        file.extend_from_slice(&segment);
        file
    }

    #[test]
    fn seek_honors_cue_relative_position_inside_multi_keyframe_cluster() {
        let bytes = multi_keyframe_mkv(None);
        let mut mkv = Mkv::open(Reader::new(Arc::new(Mem(bytes)))).unwrap();
        assert_eq!(mkv.keyframes(), &[Us::from_secs(1), Us::from_secs(3)]);

        // Seeking to 3.2 s must jump directly to the second keyframe inside the cluster,
        // skipping the 1.0 s keyframe and 1.5 s delta frame completely.
        let kf = mkv.seek(Us::from_ms(3_200)).unwrap();
        assert_eq!(kf, Us::from_secs(3));
        let p = mkv.read().unwrap();
        assert_eq!(p.pts, Us::from_secs(3));
        assert!(p.key);
        assert_eq!(p.data, vec![0x33; 16]);

        let p2 = mkv.read().unwrap();
        assert_eq!(p2.pts, Us::from_ms(3_500));
        assert!(!p2.key);
        assert_eq!(p2.data, vec![0x44; 16]);
        assert!(matches!(mkv.read(), Err(Error::Eof)));
    }

    #[test]
    fn invalid_cue_relative_position_falls_back_to_cluster_start() {
        // An out-of-bounds CueRelativePosition must not fail: it falls back to cluster start.
        let bytes = multi_keyframe_mkv(Some(999_999));
        let mut mkv = Mkv::open(Reader::new(Arc::new(Mem(bytes)))).unwrap();
        let kf = mkv.seek(Us::from_secs(4)).unwrap();
        assert_eq!(kf, Us::from_secs(4));
        let p = mkv.read().unwrap();
        assert_eq!(p.pts, Us::from_secs(1));
        assert!(p.key);
        assert_eq!(p.data, vec![0x11; 16]);
    }
}
