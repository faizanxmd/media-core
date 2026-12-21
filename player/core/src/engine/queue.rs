//! Packet queues between the loader and each lane.
//!
//! Every packet carries the seek generation it was read in. A seek bumps the generation; a lane
//! that still holds an older generation knows to flush, so no lane ever decodes a packet from
//! before a seek.
//!
//! A queue also keeps what the lane already took, for a while: the *history*. A seek that lands
//! inside history or inside what is loaded ahead (every ±10 s skip, usually) moves the read
//! point instead of going back to the file: no network, no waiting (`rebase`).
//!
//! After an exact seek over `core://` the server may have left out the pictures before the
//! target that nothing refers to (they would only be decoded and thrown away). Those packets
//! still reach the target, but playing *from* among them would stutter: the queue remembers
//! the target as its `thinned_before`, and no rebase may start playing before it.

use crate::media::Packet;
use crate::time::Us;
use std::collections::VecDeque;
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::Duration;

pub enum Pop {
    Packet(Arc<Packet>),
    /// Nothing yet.
    Empty,
    /// The loader reached the end of the file for this generation.
    Ended,
    /// The queue moved on to a newer generation.
    Stale,
}

#[derive(Default)]
struct Q {
    items: VecDeque<Arc<Packet>>,
    /// Index in `items` of the next packet to hand out; everything before it is history.
    next: usize,
    ahead_bytes: usize,
    behind_bytes: usize,
    gen: u64,
    /// The generation of the last reset. Rebases keep the loader's stream going, so the
    /// loader may push under any generation from here to `gen` (it learns of rebases late).
    since: u64,
    ended: bool,
    /// Largest pts pushed.
    last: Option<Us>,
    /// Pictures before this were thinned out (an exact seek's pre-roll): fit to decode
    /// through, never to play from.
    thinned_before: Option<Us>,
    /// Since a `switch`: only this track's packets are taken (the loader may still push the
    /// old one's for a moment).
    only: Option<crate::media::TrackId>,
}

impl Q {
    fn accepts(&self, gen: u64) -> bool {
        (self.since..=self.gen).contains(&gen)
    }
}

/// How much history to keep.
#[derive(Clone, Copy, Debug)]
pub struct History {
    pub time: Us,
    pub bytes: usize,
}

pub struct Queue {
    q: Mutex<Q>,
    cv: Condvar,
    history: History,
}

impl Default for Queue {
    fn default() -> Self {
        Queue::new(History {
            time: Us::ZERO,
            bytes: 0,
        })
    }
}

impl Queue {
    pub fn new(history: History) -> Queue {
        Queue {
            q: Mutex::new(Q::default()),
            cv: Condvar::new(),
            history,
        }
    }

    fn lock(&self) -> MutexGuard<'_, Q> {
        self.q.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// Empties the queue (history too) and moves it to `gen`: a seek outside the buffer.
    pub fn reset(&self, gen: u64) {
        let mut q = self.lock();
        *q = Q {
            gen,
            since: gen,
            ..Q::default()
        };
        self.cv.notify_all();
    }

    /// Empties the queue (history too) for another track of the same stream, staying in its
    /// generation: a sound switch that leaves the picture as it is. From now on only `track`'s
    /// packets are taken, until the next reset.
    pub fn switch(&self, track: crate::media::TrackId) {
        let mut q = self.lock();
        let (gen, since) = (q.gen, q.since);
        *q = Q {
            gen,
            since,
            only: Some(track),
            ..Q::default()
        };
        self.cv.notify_all();
    }

    /// Adds a packet read in `gen`; dropped if the queue has moved on.
    pub fn push(&self, p: Packet, gen: u64) {
        let mut q = self.lock();
        if !q.accepts(gen) || q.only.is_some_and(|t| t != p.track) {
            return;
        }
        q.ahead_bytes += p.data.len();
        q.last = Some(q.last.map_or(p.pts, |l| l.max(p.pts)));
        q.items.push_back(Arc::new(p));
        self.cv.notify_all();
    }

    pub fn end(&self, gen: u64) {
        let mut q = self.lock();
        if q.accepts(gen) {
            q.ended = true;
            self.cv.notify_all();
        }
    }

    /// Takes the next packet of `gen`, waiting up to `wait` for one.
    pub fn pop(&self, gen: u64, wait: Duration) -> Pop {
        let mut q = self.lock();
        if q.gen != gen {
            return Pop::Stale;
        }
        if q.next >= q.items.len() && !q.ended && !wait.is_zero() {
            q = self
                .cv
                .wait_timeout(q, wait)
                .unwrap_or_else(|p| p.into_inner())
                .0;
            if q.gen != gen {
                return Pop::Stale;
            }
        }
        if q.next >= q.items.len() {
            return if q.ended { Pop::Ended } else { Pop::Empty };
        }
        let i = q.next;
        q.next += 1;
        let n = q.items[i].data.len();
        q.ahead_bytes -= n;
        let p = if self.history.bytes == 0 {
            // No history kept: hand the packet over without retaining a reference.
            q.next -= 1;
            q.items.pop_front().unwrap()
        } else {
            // O(1) atomic refcount bump instead of cloning the packet payload.
            q.behind_bytes += n;
            let p = Arc::clone(&q.items[i]);
            self.trim(&mut q);
            p
        };
        Pop::Packet(p)
    }

    /// Drops history beyond its limits.
    fn trim(&self, q: &mut Q) {
        let newest = q.next.checked_sub(1).map(|i| q.items[i].pts);
        while q.next > 0 {
            let old = &q.items[0];
            let too_old = newest.is_some_and(|n| n - old.pts > self.history.time);
            if !too_old && q.behind_bytes <= self.history.bytes {
                break;
            }
            let p = q.items.pop_front().unwrap();
            q.behind_bytes -= p.data.len();
            q.next -= 1;
        }
    }

    /// The stream read since the last reset left out pictures before `at` (an exact seek's
    /// pre-roll, thinned by the server): playing must never start before `at` from it.
    pub fn thinned_before(&self, gen: u64, at: Us) {
        let mut q = self.lock();
        if q.accepts(gen) {
            q.thinned_before = Some(q.thinned_before.map_or(at, |t| t.max(at)));
        }
    }

    /// Whether playing may start at `t` from what is held: false inside a thinned pre-roll.
    pub fn playable_from(&self, t: Us) -> bool {
        self.lock().thinned_before.is_none_or(|f| t >= f)
    }

    /// Moves the read point to the first packet (history or ahead) for which `start` is true,
    /// and the queue to `new_gen`. False (and nothing changed) when no packet qualifies.
    pub fn rebase(
        &self,
        from_gen: u64,
        new_gen: u64,
        mut start: impl FnMut(&Packet) -> bool,
    ) -> bool {
        let mut q = self.lock();
        if q.gen != from_gen {
            return false;
        }
        let Some(i) = q.items.iter().position(|p| start(p)) else {
            return false;
        };
        self.read_from(&mut q, i, new_gen);
        true
    }

    /// Like `rebase`, but with no packet qualifying the read point goes past everything held:
    /// the queue still moves to `new_gen` and keeps taking the loader's stream (a reset would
    /// drop what the loader pushes before it hears of the new generation).
    pub fn rebase_or_end(
        &self,
        from_gen: u64,
        new_gen: u64,
        mut start: impl FnMut(&Packet) -> bool,
    ) {
        let mut q = self.lock();
        if q.gen == from_gen {
            let i = q
                .items
                .iter()
                .position(|p| start(p))
                .unwrap_or(q.items.len());
            self.read_from(&mut q, i, new_gen);
        }
    }

    fn read_from(&self, q: &mut Q, i: usize, new_gen: u64) {
        // Recount bytes on both sides of the new read point.
        let behind: usize = q.items.iter().take(i).map(|p| p.data.len()).sum();
        let total = q.ahead_bytes + q.behind_bytes;
        q.next = i;
        q.behind_bytes = behind;
        q.ahead_bytes = total - behind;
        q.gen = new_gen;
        self.cv.notify_all();
    }

    /// Runs `f` over every packet held (history and ahead), in order, for `gen`.
    pub fn scan<T>(
        &self,
        gen: u64,
        f: impl FnOnce(&mut dyn Iterator<Item = &Packet>) -> T,
    ) -> Option<T> {
        let q = self.lock();
        if q.gen != gen {
            return None;
        }
        let mut it = q.items.iter().map(|p| p.as_ref());
        Some(f(&mut it))
    }

    /// Shared handles to the packets already taken (the history) that `want` picks, for `gen`.
    pub fn taken(&self, gen: u64, want: impl Fn(&Packet) -> bool) -> Vec<Arc<Packet>> {
        let q = self.lock();
        if q.gen != gen {
            return Vec::new();
        }
        q.items
            .range(..q.next)
            .filter(|p| want(p))
            .cloned()
            .collect()
    }

    /// Bytes loaded and not yet taken.
    pub fn bytes(&self) -> usize {
        self.lock().ahead_bytes
    }
    pub fn is_empty(&self) -> bool {
        let q = self.lock();
        q.next >= q.items.len()
    }
    /// Largest pts loaded.
    pub fn last(&self) -> Option<Us> {
        self.lock().last
    }
    /// Wakes anyone waiting (on stop).
    pub fn wake(&self) {
        self.cv.notify_all();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pkt(ms: i64, key: bool) -> Packet {
        Packet {
            track: 0,
            pts: Us::from_ms(ms),
            dts: None,
            duration: None,
            key,
            data: vec![0; 10],
            pos: 0,
        }
    }

    #[test]
    fn rebase_thinning_switch_and_history_trim() {
        let q = Queue::new(History {
            time: Us::from_secs(60),
            bytes: 1 << 20,
        });
        q.reset(1);
        q.thinned_before(1, Us::from_ms(400));
        for i in 0..10 {
            q.push(pkt(i * 100, i % 4 == 0), 1);
        }
        for _ in 0..7 {
            assert!(matches!(q.pop(1, Duration::ZERO), Pop::Packet(_)));
        }
        assert!(!q.playable_from(Us::ZERO) && q.playable_from(Us::from_ms(400)));
        assert!(q.rebase(1, 2, |p| p.key && p.pts == Us::from_ms(400)));
        q.push(pkt(1000, false), 1);
        assert_eq!(q.last(), Some(Us::from_ms(1000)));
        assert!(matches!(q.pop(1, Duration::ZERO), Pop::Stale));

        q.switch(7);
        q.push(pkt(1100, true), 1);
        assert!(q.is_empty());
        let mut p = pkt(1200, true);
        p.track = 7;
        q.push(p, 1);
        assert!(matches!(q.pop(2, Duration::ZERO), Pop::Packet(p) if p.track == 7));
    }
}
