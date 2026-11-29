//! MP4 (ISO BMFF, also MOV and M4V): normal files with sample tables in moov, and fragmented
//! ones whose samples are listed in a moof before each piece of media.
//!
//! Every track's samples are known up front (normal files) or learnt fragment by fragment as
//! reading reaches them (fragmented files), and kept as one flat list per track. Reading
//! always takes the selected sample that comes next in the file, so the network reads
//! forward; seeking is a binary search in those lists.

mod boxes;
mod samples;
mod tracks;

use self::boxes::{children, header, Bx};
use self::samples::{Defaults, Sample};
use self::tracks::{Shape, TrackDef};
use super::{Demuxer, Format};
use crate::error::{Error, Result};
use crate::io::Reader;
use crate::media::{Kind, MediaInfo, Packet, TrackId};
use crate::time::Us;
use std::collections::HashMap;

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

/// Fragments not yet read: where the next top-level box starts, and what reading them needs.
struct Fragments {
    next: u64,
    defaults: HashMap<u32, Defaults>,
}

pub struct Mp4 {
    r: Reader,
    info: MediaInfo,
    defs: Vec<TrackDef>,
    /// Per player track: its samples, in decode order.
    samples: Vec<Vec<Sample>>,
    /// Per player track: the next sample to read.
    next: Vec<usize>,
    selected: Vec<bool>,
    /// The track whose keyframes seeks land on.
    main: Option<usize>,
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
                _ => {}
            }
            // A damaged 64-bit size could wrap round to the start: that's the end instead.
            let Some(next) = at.checked_add(size) else {
                break;
            };
            at = next;
            // One box past moov says whether fragments follow.
            if moov.is_some() && &kind != b"moov" {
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
        for trak in children(moov.body).filter(|b| b.is(b"trak")) {
            let Some(mut def) = tracks::parse(trak, movie_ts)? else {
                continue;
            };
            let list = match trak.path(&[b"mdia", b"minf", b"stbl"]) {
                Some(stbl) => samples::from_stbl(stbl).unwrap_or_default(),
                None => Vec::new(),
            };
            def.track.id = defs.len() as TrackId;
            defs.push(def);
            samples.push(list);
        }
        if defs.is_empty() {
            return Err(Error::unsupported("mp4 with no audio or video"));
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
            next: first_moof.unwrap_or(at),
            defaults: samples::trex(m).into_iter().collect(),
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
            defs,
            samples,
            next: vec![0; n],
            selected: vec![true; n],
            main,
            keyframes: Vec::new(),
            frags,
            len,
        };
        if m.frags.is_some() {
            // The first fragment, so the first read has samples.
            m.scan_fragment()?;
        }
        m.index_keyframes();
        Ok(m)
    }

    fn time(&self, track: usize, ticks: i64) -> Us {
        let d = &self.defs[track];
        Us::from_ticks(ticks + d.shift, 1, d.timescale as u64)
    }

    fn index_keyframes(&mut self) {
        let Some(m) = self.main else { return };
        let from = self.keyframes.len();
        let times: Vec<Us> = self.samples[m]
            .iter()
            .filter(|s| s.key)
            .skip(from)
            .map(|s| self.time(m, s.pts()))
            .collect();
        self.keyframes.extend(times);
    }

    /// Reads the next moof (skipping whatever else is in the way). False when there are none left.
    fn scan_fragment(&mut self) -> Result<bool> {
        let Some(f) = self.frags.as_mut() else {
            return Ok(false);
        };
        let mut at = f.next;
        loop {
            let Some((kind, head, size)) = top(&mut self.r, at, self.len)? else {
                self.frags = None;
                return Ok(false);
            };
            if size == 0 || size < head as u64 {
                self.frags = None;
                return Ok(false);
            }
            if &kind != b"moof" {
                let Some(next) = at.checked_add(size) else {
                    self.frags = None;
                    return Ok(false);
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
            f.next = at + size;
            let defaults = f.defaults.clone();
            for traf in children(moof.body).filter(|b| b.is(b"traf")) {
                let next_dts = |id: u32| {
                    self.defs
                        .iter()
                        .position(|d| d.file_id == id)
                        .and_then(|i| self.samples[i].last())
                        .map_or(0, |s| s.dts + s.dur as i64)
                };
                let (id, list) = samples::from_traf(
                    traf,
                    at,
                    |id| defaults.get(&id).copied().unwrap_or_default(),
                    next_dts,
                )?;
                if let Some(i) = self.defs.iter().position(|d| d.file_id == id) {
                    self.samples[i].extend(list);
                }
            }
            self.index_keyframes();
            return Ok(true);
        }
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
            while self.frags.is_some()
                && self.samples[m]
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
