//! MP4 (ISO BMFF, also MOV and M4V): normal files with sample tables in moov, and fragmented
//! ones whose samples are listed in a moof before each piece of media.
//!
//! Every track's samples are known up front (normal files) or learnt fragment by fragment as
//! reading reaches them (fragmented files), and kept as one flat list per track. Reading
//! always takes the selected sample that comes next in the file, so the network reads
//! forward; seeking is a binary search in those lists. A fragmented file's own index (sidx
//! at the start, or mfra at the end) says where each fragment is, so a seek far from what
//! is learnt starts over at the right fragment instead of reading every one on the way.

mod boxes;
mod samples;
mod tracks;

use self::boxes::{children, header, Bx};
use self::samples::{Defaults, Sample};
use self::tracks::{Shape, TrackDef};
use super::{Demuxer, Format, IndexedKeyframe};
use crate::error::{Error, Result};
use crate::io::{Reader, Source};
use crate::media::{Codec, Kind, MediaInfo, Packet, TrackId};
use crate::time::Us;
use std::collections::HashMap;
use std::sync::Arc;

pub struct Mp4Format;

impl Format for Mp4Format {
    fn name(&self) -> &'static str {
        "mp4"
    }
    fn probe(&self, head: &[u8]) -> u8 {
        match head.get(4..8) {
            Some(b"ftyp") => 100,
            Some(b"moov") | Some(b"mdat") | Some(b"free") | Some(b"wide") | Some(b"skip") => 60,
            _ => 0,
        }
    }
    fn open(&self, r: Reader) -> Result<Box<dyn Demuxer>> {
        Ok(Box::new(Mp4::open(r)?))
    }
}

/// Header boxes bigger than this aren't read (a broken size, or a hostile file).
const MAX_HEADER_BOX: u64 = 256 << 20;
/// No real sample comes near this (a 4K I-frame is a few MB).
const MAX_SAMPLE: u32 = 64 << 20;
/// Server-opened demuxers read local files in 256 KiB chunks; keep that size across forks.
const FORK_CHUNK: usize = 256 * 1024;

/// A fragmented file: what reading its fragments needs, and how far it has got.
struct Fragments {
    /// Where the next unread top-level box starts; None once every fragment is read.
    next: Option<u64>,
    defaults: HashMap<u32, Defaults>,
    /// Where fragments start (moof offset) by the main track's time, from the file's index;
    /// empty without one.
    index: Vec<(Us, u64)>,
    /// After starting over at an indexed fragment: its time, for runs without their own
    /// decode time (tfdt), which would otherwise count on from samples no longer kept.
    base: Option<Us>,
    /// Where the moof read last starts.
    last_moof: u64,
}

pub struct Mp4 {
    r: Reader,
    info: MediaInfo,
    defs: Arc<[TrackDef]>,
    /// Per player track: its samples, in decode order (shared with forks until a fragment
    /// adds to them).
    samples: Arc<Vec<Vec<Sample>>>,
    /// Per player track: the next sample to read.
    next: Vec<usize>,
    selected: Vec<bool>,
    /// The track whose keyframes seeks land on.
    main: Option<usize>,
    /// The main track's keyframes, when known up front (normal files, indexed fragments).
    keyframes: Vec<Us>,
    frags: Option<Fragments>,
    len: Option<u64>,
}

impl Mp4 {
    fn open(mut r: Reader) -> Result<Mp4> {
        let len = r.len();
        // Walk the top-level boxes until moov is found (it may come after the media).
        let mut at = 0u64;
        let mut moov: Option<Vec<u8>> = None;
        let mut first_moof: Option<u64> = None;
        // Segment indexes right after moov: (box offset, its size, its body).
        let mut sidx: Vec<(u64, u64, Vec<u8>)> = Vec::new();
        while let Some((kind, head, size)) = top(&mut r, at, len)? {
            let size = if size == 0 {
                len.map_or(0, |l| l - at)
            } else {
                size
            };
            if size < head as u64 {
                break;
            }
            match &kind {
                b"moov" => {
                    if size > MAX_HEADER_BOX {
                        return Err(Error::malformed("mp4 moov too large"));
                    }
                    r.seek(at + head as u64);
                    moov = Some(r.read_vec((size - head as u64) as usize)?);
                }
                b"moof" => first_moof = first_moof.or(Some(at)),
                b"sidx" if moov.is_some() && size <= MAX_HEADER_BOX => {
                    r.seek(at + head as u64);
                    sidx.push((at, size, r.read_vec((size - head as u64) as usize)?));
                }
                _ => {}
            }
            // A damaged 64-bit size could wrap round to the start: that's the end instead.
            let Some(next) = at.checked_add(size) else {
                break;
            };
            at = next;
            // One box past moov (and its segment indexes) says whether fragments follow.
            if moov.is_some() && &kind != b"moov" && &kind != b"sidx" {
                break;
            }
        }
        let moov = moov.ok_or_else(|| Error::malformed("mp4 without moov"))?;
        let moov = Bx {
            kind: *b"moov",
            body: &moov,
        };

        let (movie_ts, movie_dur) = mvhd(&moov)?;
        let mvex = moov.child(b"mvex");
        let mut defs = Vec::new();
        let mut samples = Vec::new();
        // A track whose tables don't read isn't offered; this says why when none is left.
        let mut broken = None;
        for trak in children(moov.body).filter(|b| b.is(b"trak")) {
            let Some(mut def) = tracks::parse(trak, movie_ts)? else {
                continue;
            };
            let pcm_frame = match (&def.track.codec, &def.track.audio) {
                (Codec::Pcm { bits, .. }, Some(a)) => {
                    Some(a.channels.max(1) as u32 * (*bits as u32).div_ceil(8))
                }
                _ => None,
            };
            let list = match trak.path(&[b"mdia", b"minf", b"stbl"]) {
                Some(stbl) => match samples::from_stbl(stbl, pcm_frame) {
                    Ok(list) => list,
                    Err(e) => {
                        broken.get_or_insert(e);
                        continue;
                    }
                },
                None => Vec::new(),
            };
            def.track.id = defs.len() as TrackId;
            defs.push(def);
            samples.push(list);
        }
        if defs.is_empty() {
            return Err(broken.unwrap_or_else(|| Error::unsupported("mp4 with no audio or video")));
        }
        for k in [Kind::Video, Kind::Audio] {
            if let Some(d) = defs.iter_mut().find(|d| d.track.kind == k) {
                d.track.default = true;
            }
        }
        let main = defs
            .iter()
            .position(|d| d.track.kind == Kind::Video)
            .or_else(|| defs.iter().position(|d| d.track.kind == Kind::Audio));

        let frags = mvex.map(|m| Fragments {
            next: Some(first_moof.unwrap_or(at)),
            defaults: samples::trex(m).into_iter().collect(),
            index: Vec::new(),
            base: None,
            last_moof: 0,
        });
        let fragment_dur = mvex
            .and_then(|m| m.child(b"mehd"))
            .and_then(|b| b.full().ok())
            .and_then(|(v, _, mut c)| c.uv(v).ok());

        let duration = match (movie_dur, fragment_dur) {
            (_, Some(d)) if d > 0 => Some(Us::from_ticks(d as i64, 1, movie_ts.max(1) as u64)),
            (d, _) if d > 0 => Some(Us::from_ticks(d as i64, 1, movie_ts.max(1) as u64)),
            _ => None,
        };
        let info = MediaInfo {
            container: "mp4",
            duration,
            tracks: defs.iter().map(|d| d.track.clone()).collect(),
            chapters: Vec::new(),
            title: None,
            seekable: true,
        };
        let n = defs.len();
        let mut m = Mp4 {
            r,
            info,
            defs: defs.into(),
            samples: Arc::new(samples),
            next: vec![0; n],
            selected: vec![true; n],
            main,
            keyframes: Vec::new(),
            frags,
            len,
        };
        if m.frags.is_some() {
            let index = m.fragment_index(&sidx).unwrap_or_default();
            // The first fragment, so the first read has samples.
            m.scan_fragment()?;
            m.calibrate(index);
            if m.info.duration.is_none() {
                // Nothing says how long: where the last fragment ends.
                m.info.duration = m.last_fragment_end().unwrap_or(None);
            }
        } else if let Some(t) = m.main {
            m.keyframes = m.samples[t]
                .iter()
                .filter(|s| s.key)
                .map(|s| m.time(t, s.pts()))
                .collect();
        }
        Ok(m)
    }

    /// Where the main track's fragments start, from the segment indexes after moov or the
    /// fragment index at the end of the file (read here). Empty when there is neither, or
    /// it doesn't make sense (then fragments are found by reading on, as without one).
    fn fragment_index(&mut self, sidx: &[(u64, u64, Vec<u8>)]) -> Result<Vec<(Us, u64)>> {
        let Some(m) = self.main else {
            return Ok(Vec::new());
        };
        let (id, timescale) = (self.defs[m].file_id, self.defs[m].timescale);
        let mut index = Vec::new();
        for (at, size, body) in sidx {
            let bx = Bx {
                kind: *b"sidx",
                body,
            };
            if let Some(i) = samples::sidx(bx, id, at + size)? {
                index = i;
                break;
            }
        }
        if index.is_empty() {
            if let Some(mfra) = self.read_mfra()? {
                let bx = Bx {
                    kind: *b"mfra",
                    body: &mfra,
                };
                index = samples::tfra(bx, id, timescale)?;
            }
        }
        // In order, and inside the file: anything else is an index not to trust.
        let ordered = index.windows(2).all(|w| w[0].0 <= w[1].0);
        let inside = index.iter().all(|e| self.len.is_none_or(|l| e.1 < l));
        if !ordered || !inside {
            return Ok(Vec::new());
        }
        Ok(index)
    }

    /// Takes the index into use, its times set against the first fragment as read: writers
    /// differ on the timeline an index counts in (before or after the edit list, decode or
    /// presentation time), never on the order. One that doesn't start at the first fragment
    /// isn't used.
    fn calibrate(&mut self, index: Vec<(Us, u64)>) {
        let (Some(m), Some(f)) = (self.main, self.frags.as_ref()) else {
            return;
        };
        let first_key = self.samples[m].iter().find(|s| s.key);
        let (Some(e), Some(k)) = (index.first(), first_key) else {
            return;
        };
        if e.1 != f.last_moof {
            return;
        }
        let off = self.time(m, k.pts()) - e.0;
        let index: Vec<(Us, u64)> = index.into_iter().map(|(t, at)| (t + off, at)).collect();
        // Fragments start on keyframes: the index lists them all.
        self.keyframes = index.iter().map(|e| e.0).collect();
        if let Some(f) = self.frags.as_mut() {
            f.index = index;
        }
    }

    /// Where the main track's last indexed fragment ends (its last picture's end), read from
    /// its moof.
    fn last_fragment_end(&mut self) -> Result<Option<Us>> {
        let (Some(m), Some(f)) = (self.main, self.frags.as_ref()) else {
            return Ok(None);
        };
        let Some(&(time, at)) = f.index.last() else {
            return Ok(None);
        };
        let defaults = f.defaults.clone();
        let Some((kind, head, size)) = top(&mut self.r, at, self.len)? else {
            return Ok(None);
        };
        if &kind != b"moof" || size < head as u64 || size > MAX_HEADER_BOX {
            return Ok(None);
        }
        self.r.seek(at + head as u64);
        let body = self.r.read_vec((size - head as u64) as usize)?;
        let id = self.defs[m].file_id;
        let base = self.ticks(m, time);
        for traf in children(&body).filter(|b| b.is(b"traf")) {
            let get = |id| defaults.get(&id).copied().unwrap_or_default();
            let (track, list) = samples::from_traf(traf, at, get, |_| base)?;
            let end = list
                .iter()
                .map(|s| s.pts().saturating_add(s.dur as i64))
                .max();
            if let (true, Some(end)) = (track == id, end) {
                return Ok(Some(self.time(m, end)));
            }
        }
        Ok(None)
    }

    /// The fragment index at the end of the file (mfra), found from the mfro box that ends it.
    fn read_mfra(&mut self) -> Result<Option<Vec<u8>>> {
        let Some(len) = self.len.filter(|&l| l >= 16) else {
            return Ok(None);
        };
        self.r.seek(len - 16);
        let mut mfro = [0u8; 16];
        self.r.read_exact(&mut mfro)?;
        if &mfro[4..8] != b"mfro" {
            return Ok(None);
        }
        let size = u32::from_be_bytes([mfro[12], mfro[13], mfro[14], mfro[15]]) as u64;
        if !(16..=MAX_HEADER_BOX.min(len)).contains(&size) {
            return Ok(None);
        }
        self.r.seek(len - size);
        let b = self.r.read_vec(size as usize)?;
        match header(&b) {
            Some((kind, head, s)) if &kind == b"mfra" && s == size => Ok(Some(b[head..].to_vec())),
            _ => Ok(None),
        }
    }

    fn time(&self, track: usize, ticks: i64) -> Us {
        let d = &self.defs[track];
        Us::from_ticks(ticks.saturating_add(d.shift), 1, d.timescale as u64)
    }

    /// `t` in a track's ticks (the inverse of `time`).
    fn ticks(&self, track: usize, t: Us) -> i64 {
        let d = &self.defs[track];
        let v = t.0 as i128 * d.timescale as i128 / 1_000_000 - d.shift as i128;
        v.clamp(i64::MIN as i128, i64::MAX as i128) as i64
    }

    /// Reads the next moof (skipping whatever else is in the way). False when there are none left.
    fn scan_fragment(&mut self) -> Result<bool> {
        let Some(mut at) = self.frags.as_ref().and_then(|f| f.next) else {
            return Ok(false);
        };
        let done = |m: &mut Mp4| {
            if let Some(f) = m.frags.as_mut() {
                f.next = None;
            }
            Ok(false)
        };
        loop {
            let Some((kind, head, size)) = top(&mut self.r, at, self.len)? else {
                return done(self);
            };
            if size == 0 || size < head as u64 {
                return done(self);
            }
            if &kind != b"moof" {
                let Some(next) = at.checked_add(size) else {
                    return done(self);
                };
                at = next;
                continue;
            }
            if size > MAX_HEADER_BOX {
                return Err(Error::malformed("mp4 moof too large"));
            }
            self.r.seek(at + head as u64);
            let body = self.r.read_vec((size - head as u64) as usize)?;
            let moof = Bx { kind, body: &body };
            let f = self.frags.as_mut().unwrap();
            f.next = at.checked_add(size);
            f.last_moof = at;
            let defaults = f.defaults.clone();
            let base = f.base;
            for traf in children(moof.body).filter(|b| b.is(b"traf")) {
                let next_dts = |id: u32| {
                    let i = self.defs.iter().position(|d| d.file_id == id);
                    match i.map(|i| (i, self.samples[i].last())) {
                        Some((_, Some(s))) => s.dts.saturating_add(s.dur as i64),
                        Some((i, None)) => base.map_or(0, |b| self.ticks(i, b)),
                        None => 0,
                    }
                };
                let (id, list) = samples::from_traf(
                    traf,
                    at,
                    |id| defaults.get(&id).copied().unwrap_or_default(),
                    next_dts,
                )?;
                if let Some(i) = self.defs.iter().position(|d| d.file_id == id) {
                    Arc::make_mut(&mut self.samples)[i].extend(list);
                }
            }
            return Ok(true);
        }
    }

    /// A seek outside the fragments learnt so far, in a file with an index: forgets them and
    /// starts over at the fragment before `to`, rather than reading every fragment between.
    fn start_over_near(&mut self, m: usize, to: Us) -> Result<()> {
        let Some(f) = self.frags.as_ref().filter(|f| !f.index.is_empty()) else {
            return Ok(());
        };
        // Learnt, or reached by reading on a fragment or two: nothing to start over for.
        let s = &self.samples[m];
        if let (Some(a), Some(b)) = (s.first(), s.last()) {
            let (from, upto) = (self.time(m, a.dts.min(a.pts())), self.time(m, b.dts));
            let between = f.index.iter().filter(|e| e.0 > upto && e.0 <= to).count();
            if from <= to && between <= 2 {
                return Ok(());
            }
        }
        // A little before: an index's time may be the fragment's first decode time, which
        // comes before the keyframe.
        let look = to - Us::from_ms(250);
        let i = f.index.partition_point(|e| e.0 <= look).saturating_sub(1);
        let (time, at) = f.index[i];
        for list in Arc::make_mut(&mut self.samples) {
            list.clear();
        }
        self.next.fill(0);
        if let Some(f) = self.frags.as_mut() {
            f.next = Some(at);
            f.base = Some(time);
        }
        self.scan_fragment()?;
        Ok(())
    }

    /// The selected track whose next sample comes first in the file.
    fn pick(&self) -> Option<usize> {
        (0..self.defs.len())
            .filter(|&t| self.selected[t] && self.next[t] < self.samples[t].len())
            .min_by_key(|&t| self.samples[t][self.next[t]].offset)
    }

    /// Times of a track's samples are monotonic in decode order: binary search on them.
    fn index_at(&self, t: usize, at: Us) -> usize {
        let s = &self.samples[t];
        s.partition_point(|x| self.time(t, x.dts) <= at)
            .saturating_sub(1)
    }
}

impl Demuxer for Mp4 {
    fn info(&self) -> &MediaInfo {
        &self.info
    }

    fn read(&mut self) -> Result<Packet> {
        loop {
            let Some(t) = self.pick() else {
                if self.scan_fragment()? {
                    continue;
                }
                return Err(Error::Eof);
            };
            let s = self.samples[t][self.next[t]];
            self.next[t] += 1;
            if s.size > MAX_SAMPLE {
                continue; // a damaged size table: skip the sample rather than allocate gigabytes
            }
            self.r.jump(s.offset);
            let mut data = self.r.read_vec(s.size as usize)?;
            if self.defs[t].shape == Shape::TimedText {
                let n = data
                    .get(..2)
                    .map_or(0, |b| u16::from_be_bytes([b[0], b[1]]) as usize);
                if n == 0 || n + 2 > data.len() {
                    continue; // an empty sample clears the screen; the cue's own end does that
                }
                data = data[2..2 + n].to_vec();
            }
            let pts = self.time(t, s.pts());
            return Ok(Packet {
                track: t as TrackId,
                pts,
                dts: Some(self.time(t, s.dts)),
                duration: Some(Us::from_ticks(
                    s.dur as i64,
                    1,
                    self.defs[t].timescale as u64,
                )),
                key: s.key,
                data,
                pos: s.offset,
            });
        }
    }

    fn seek(&mut self, to: Us) -> Result<Us> {
        // A fragmented file is learnt up to the target first.
        if let Some(m) = self.main {
            self.start_over_near(m, to)?;
            while self.samples[m]
                .last()
                .is_none_or(|s| self.time(m, s.dts) < to)
            {
                if !self.scan_fragment()? {
                    break;
                }
            }
        }
        let landed = match self.main {
            Some(m) => {
                let s = &self.samples[m];
                let mut i = self.index_at(m, to);
                while i > 0 && !s[i].key {
                    i -= 1;
                }
                self.next[m] = i;
                s.get(i).map_or(Us::ZERO, |x| self.time(m, x.pts()))
            }
            None => to,
        };
        for t in 0..self.defs.len() {
            if Some(t) != self.main {
                self.next[t] = self.index_at(t, landed);
            }
        }
        if let Some(t) = self.pick() {
            let off = self.samples[t][self.next[t]].offset;
            self.r.jump(off);
        }
        Ok(landed)
    }

    fn select(&mut self, tracks: &[TrackId]) {
        for (i, s) in self.selected.iter_mut().enumerate() {
            *s = tracks.contains(&(i as TrackId));
        }
    }

    fn keyframes(&self) -> &[Us] {
        &self.keyframes
    }

    fn keyframe_index(&self) -> Vec<IndexedKeyframe> {
        if let Some(f) = &self.frags {
            // Fragments start on keyframes, and a seek reads from the fragment's moof.
            return f
                .index
                .iter()
                .map(|&(time, at)| IndexedKeyframe { time, head: at, at })
                .collect();
        }
        let Some(m) = self.main else {
            return Vec::new();
        };
        let mut out = Vec::new();
        for s in self.samples[m].iter().filter(|s| s.key) {
            let time = self.time(m, s.pts());
            // A seek starts at the earliest sample any track has there (sound interleaved
            // a little before the picture, say), as `seek` and `pick` do.
            let head = (0..self.defs.len())
                .filter(|&t| t != m)
                .filter_map(|t| self.samples[t].get(self.index_at(t, time)))
                .map(|x| x.offset)
                .fold(s.offset, u64::min);
            out.push(IndexedKeyframe {
                time,
                head,
                at: s.offset,
            });
        }
        out.sort_by_key(|k| k.time);
        out
    }

    fn fork(&self) -> Option<Box<dyn Demuxer>> {
        self.fork_onto(self.r.source().clone())
    }

    fn fork_onto(&self, src: Source) -> Option<Box<dyn Demuxer>> {
        if self.frags.is_some() {
            return None; // learnt fragment by fragment: a fork would have to learn it again
        }
        let n = self.defs.len();
        Some(Box::new(Mp4 {
            r: Reader::with_chunk(src, FORK_CHUNK),
            info: self.info.clone(),
            defs: self.defs.clone(),
            samples: self.samples.clone(),
            next: vec![0; n],
            selected: vec![true; n],
            main: self.main,
            keyframes: self.keyframes.clone(),
            frags: None,
            len: self.len,
        }))
    }
}

/// The header of the top-level box at `at`, or None at the end of the file.
fn top(r: &mut Reader, at: u64, len: Option<u64>) -> Result<Option<([u8; 4], usize, u64)>> {
    if len.is_some_and(|l| at + 8 > l) {
        return Ok(None);
    }
    r.seek(at);
    let mut b = [0u8; 16];
    let want = len.map_or(16, |l| (l - at).min(16) as usize);
    match r.read_exact(&mut b[..want]) {
        Ok(()) => {}
        Err(Error::Eof) => return Ok(None),
        Err(e) => return Err(e),
    }
    Ok(header(&b[..want]))
}

fn mvhd(moov: &Bx) -> Result<(u32, u64)> {
    let b = moov
        .child(b"mvhd")
        .ok_or_else(|| Error::malformed("mp4 without mvhd"))?;
    let (v, _, mut c) = b.full()?;
    c.uv(v)?;
    c.uv(v)?;
    let ts = c.u32()?;
    let dur = c.uv(v)?;
    Ok((ts, dur))
}
