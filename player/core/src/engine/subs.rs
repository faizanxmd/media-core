//! The subtitle lane: decodes the chosen subtitle track into a store of cues and tells the app
//! whenever what should be on screen changes.

use super::core::{lock, Core};
use super::queue::Pop;
use super::Event;
use crate::media::{MediaInfo, TrackId};
use crate::subtitle::{self, Body, Cue, Decoder, Item};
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
                if self.cues.iter().any(|x| x.start == c.start && x.body == c.body) {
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

    pub fn at(&self, t: Us) -> Vec<Cue> {
        let end = self.cues.partition_point(|c| c.start <= t);
        self.cues[..end].iter().rev().take(64).filter(|c| c.end > t).cloned().collect::<Vec<_>>().into_iter().rev().collect()
    }
}

pub(super) fn run(core: Arc<Core>, info: Arc<MediaInfo>) {
    let mut gen = 0u64;
    let mut track: Option<TrackId> = None;
    let mut dec: Option<Box<dyn Decoder>> = None;
    let mut showing: Vec<Cue> = Vec::new();
    while !core.stopping() {
        let g = core.gen();
        if g != gen {
            gen = g;
            let t = lock(&core.cues).track;
            if t != track {
                track = t;
                dec = t.and_then(|id| info.track(id)).and_then(subtitle::decoder);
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
