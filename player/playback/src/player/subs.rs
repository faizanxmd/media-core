//! The subtitle lane: decodes the chosen subtitle track into a store of cues and tells the app
//! whenever what should be on screen changes.

use super::queue::Pop;
use super::state::{lock, Core};
use super::Event;
use crate::subtitles::{self, Body, Cue, Decoder, Item, Sidecar, SIDECAR_BASE};
use shared::media::{MediaInfo, TrackId};
use shared::time::Us;
use std::sync::Arc;
use std::time::Duration;

/// Every cue decoded for the current track, in start order. Survives seeks: a cue is a fact
/// about the file, and seeking back should not lose one that started before the keyframe.
#[derive(Default)]
pub struct Store {
    track: Option<TrackId>,
    cues: Vec<Cue>,
    /// Picture bytes held by bitmap cues, and the most kept (the oldest go first; a seek back
    /// reads them again).
    bitmap_bytes: usize,
    max_bitmap_bytes: usize,
}

const MAX_CUES: usize = 4000;

fn bitmap_bytes(c: &Cue) -> usize {
    match &c.body {
        Body::Bitmap(b) => b.argb.len() * 4,
        _ => 0,
    }
}

impl Store {
    pub fn new(max_bitmap_bytes: usize) -> Store {
        Store {
            max_bitmap_bytes,
            ..Store::default()
        }
    }

    pub fn reset(&mut self, track: Option<TrackId>) {
        self.track = track;
        self.cues.clear();
        self.bitmap_bytes = 0;
    }

    /// A seek skips the packets in between, the one that would end a picture line among them:
    /// a line still open would stay on screen until the next. Dropped; read again if it's
    /// still current.
    pub fn seeked(&mut self) {
        self.cues
            .retain(|c| !(matches!(c.body, Body::Bitmap(_)) && c.end == Us::MAX));
        self.bitmap_bytes = self.cues.iter().map(bitmap_bytes).sum();
    }

    /// Drops the oldest cues while over either limit.
    fn trim(&mut self) {
        let (mut n, mut bytes) = (0, self.bitmap_bytes);
        while n < self.cues.len()
            && (self.cues.len() - n > MAX_CUES || bytes > self.max_bitmap_bytes)
        {
            bytes -= bitmap_bytes(&self.cues[n]);
            n += 1;
        }
        self.cues.drain(..n);
        self.bitmap_bytes = bytes;
    }

    fn add(&mut self, item: Item) {
        match item {
            Item::Clear(at) => {
                for c in self.cues.iter_mut() {
                    if matches!(c.body, Body::Bitmap(_)) && c.start < at && c.end > at {
                        c.end = at;
                    }
                }
            }
            Item::Cue(c) => {
                if self
                    .cues
                    .iter()
                    .any(|x| x.start == c.start && x.body == c.body)
                {
                    return; // read twice (a seek back over it)
                }
                let at = self.cues.partition_point(|x| x.start <= c.start);
                self.bitmap_bytes += bitmap_bytes(&c);
                self.cues.insert(at, c);
                self.trim();
            }
        }
    }

    /// A whole sidecar file's cues, if that track is still the one chosen.
    fn fill(&mut self, track: TrackId, cues: Vec<Cue>) {
        if self.track == Some(track) {
            self.cues = cues;
            self.bitmap_bytes = self.cues.iter().map(bitmap_bytes).sum();
        }
    }

    pub fn at(&self, t: Us) -> Vec<Cue> {
        let end = self.cues.partition_point(|c| c.start <= t);
        self.cues[..end]
            .iter()
            .rev()
            .take(64)
            .filter(|c| c.end > t)
            .cloned()
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
            .collect()
    }
}

/// Reads a sidecar whole. A file that can't be read just shows nothing; it never stops playback.
fn load(core: &Core, s: &Sidecar) -> Vec<Cue> {
    const MAX: u64 = 16 << 20;
    let read = || -> shared::error::Result<Vec<u8>> {
        let mut opts = core.opts.http.clone();
        opts.cache = 4 << 20;
        opts.read_ahead = 1 << 20;
        let src = streaming::open(&s.uri, opts)?;
        let len = src.len().unwrap_or(MAX).min(MAX);
        let mut buf = vec![0u8; len as usize];
        let mut at = 0usize;
        while at < buf.len() {
            match src.read_at(at as u64, &mut buf[at..]) {
                Ok(0) | Err(shared::error::Error::Eof) => break,
                Ok(n) => at += n,
                Err(e) => return Err(e),
            }
        }
        buf.truncate(at);
        src.cancel();
        Ok(buf)
    };
    match read() {
        Ok(b) => subtitles::file::parse(&b, &s.codec),
        Err(_) => Vec::new(),
    }
}

pub(super) fn run(core: Arc<Core>, info: Arc<MediaInfo>) {
    let mut track: Option<TrackId> = None;
    let mut dec: Option<Box<dyn Decoder>> = None;
    let mut showing: Vec<Cue> = Vec::new();
    let mut seen_gen = 0;
    while !core.stopping() {
        let gen = core.gen();
        if gen != seen_gen {
            // After a seek the packets pick up somewhere else: a picture decoder must not mix
            // what it held from before (objects, palettes, half an image) into the new place.
            seen_gen = gen;
            if let Some(id) = track.filter(|&id| id < SIDECAR_BASE) {
                dec = info.track(id).and_then(subtitles::decoder);
            }
        }
        {
            // Checked every turn: a switch to a sidecar doesn't restart the pipeline.
            let t = lock(&core.cues).track;
            if t != track {
                track = t;
                dec = None;
                match t {
                    Some(id) if id >= SIDECAR_BASE => {
                        if let Some(s) = core.opts.sidecars.get((id - SIDECAR_BASE) as usize) {
                            let cues = load(&core, s);
                            lock(&core.cues).fill(id, cues);
                        }
                    }
                    Some(id) => {
                        dec = info.track(id).and_then(subtitles::decoder);
                        // The line on screen now started a little while ago: decode what
                        // already went by, then carry on with new packets.
                        if let Some(d) = dec.as_mut() {
                            let items: Vec<Item> = core
                                .subs
                                .taken(gen, |p| p.track == id)
                                .iter()
                                .flat_map(|p| d.decode(p))
                                .collect();
                            let mut s = lock(&core.cues);
                            if s.track == Some(id) {
                                items.into_iter().for_each(|i| s.add(i));
                            }
                        }
                    }
                    None => {}
                }
            }
        }
        match core.subs.pop(gen, Duration::from_millis(40)) {
            // Every subtitle track is loaded; only the chosen one goes through its decoder
            // (a picture decoder keeps state, and another track's segments would garble it).
            Pop::Packet(p) if Some(p.track) == track => {
                if let Some(d) = dec.as_mut() {
                    let items = d.decode(&p);
                    let mut s = lock(&core.cues);
                    if s.track == track {
                        items.into_iter().for_each(|i| s.add(i));
                    }
                }
            }
            Pop::Packet(_) => {}
            Pop::Empty => {} // waited in pop
            // Nothing to wait on: the file's end (the last 40 s are all loaded), or a seek on
            // its way. Pace the screen updates instead of spinning.
            Pop::Stale | Pop::Ended => std::thread::sleep(Duration::from_millis(40)),
        }
        let now = core.clock.now(core.now_ns());
        let cues = lock(&core.cues).at(now);
        if cues != showing {
            showing = cues.clone();
            core.emit(Event::Cues(cues));
        }
    }
}
