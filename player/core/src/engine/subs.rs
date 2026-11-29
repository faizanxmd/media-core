//! The subtitle lane: decodes the chosen subtitle track into a store of cues and tells the app
//! whenever what should be on screen changes.

use super::core::{lock, Core};
use super::queue::Pop;
use super::Event;
use crate::media::{MediaInfo, TrackId};
use crate::subtitle::{self, Body, Cue, Decoder, Item, Sidecar, SIDECAR_BASE};
use crate::time::Us;
use std::sync::Arc;
use std::time::Duration;

/// Every cue decoded for the current track, in start order. Survives seeks: a cue is a fact
/// about the file, and seeking back should not lose one that started before the keyframe.
#[derive(Default)]
pub struct Store {
    track: Option<TrackId>,
    cues: Vec<Cue>,
}

const MAX_CUES: usize = 4000;

impl Store {
    pub fn reset(&mut self, track: Option<TrackId>) {
        self.track = track;
        self.cues.clear();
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
                self.cues.insert(at, c);
                if self.cues.len() > MAX_CUES {
                    self.cues.drain(..MAX_CUES / 4);
                }
            }
        }
    }

    /// A whole sidecar file's cues, if that track is still the one chosen.
    fn fill(&mut self, track: TrackId, cues: Vec<Cue>) {
        if self.track == Some(track) {
            self.cues = cues;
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
    let read = || -> crate::error::Result<Vec<u8>> {
        let mut opts = core.opts.http.clone();
        opts.cache = 4 << 20;
        opts.read_ahead = 1 << 20;
        let src = crate::io::open(&s.uri, opts)?;
        let len = src.len().unwrap_or(MAX).min(MAX);
        let mut buf = vec![0u8; len as usize];
        let mut at = 0usize;
        while at < buf.len() {
            match src.read_at(at as u64, &mut buf[at..]) {
                Ok(0) | Err(crate::error::Error::Eof) => break,
                Ok(n) => at += n,
                Err(e) => return Err(e),
            }
        }
        buf.truncate(at);
        src.cancel();
        Ok(buf)
    };
    match read() {
        Ok(b) => subtitle::file::parse(&b, &s.codec),
        Err(_) => Vec::new(),
    }
}

pub(super) fn run(core: Arc<Core>, info: Arc<MediaInfo>) {
    let mut track: Option<TrackId> = None;
    let mut dec: Option<Box<dyn Decoder>> = None;
    let mut showing: Vec<Cue> = Vec::new();
    while !core.stopping() {
        let gen = core.gen();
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
                        dec = info.track(id).and_then(subtitle::decoder);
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
            Pop::Packet(p) => {
                if let Some(d) = dec.as_mut() {
                    let items = d.decode(&p);
                    let mut s = lock(&core.cues);
                    if Some(p.track) == s.track {
                        for i in items {
                            s.add(i);
                        }
                    }
                }
            }
            Pop::Stale | Pop::Empty | Pop::Ended => {}
        }
        let now = core.clock.now(core.now_ns());
        let cues = lock(&core.cues).at(now);
        if cues != showing {
            showing = cues.clone();
            core.emit(Event::Cues(cues));
        }
    }
}
