//! Packet queues between the loader and each lane.
//!
//! Every packet carries the seek generation it was read in. A seek bumps the generation and
//! clears the queues; a lane that still holds an older generation knows to flush. No lane ever
//! decodes a packet from before a seek.

use crate::media::Packet;
use crate::time::Us;
use std::collections::VecDeque;
use std::sync::{Condvar, Mutex, MutexGuard};
use std::time::Duration;

pub enum Pop {
    Packet(Packet),
    /// Nothing yet.
    Empty,
    /// The loader reached the end of the file for this generation.
    Ended,
    /// The queue moved on to a newer generation.
    Stale,
}

#[derive(Default)]
struct Q {
    items: VecDeque<Packet>,
    bytes: usize,
    gen: u64,
    ended: bool,
    /// Largest pts pushed in this generation.
    last: Option<Us>,
}

#[derive(Default)]
pub struct Queue {
    q: Mutex<Q>,
    cv: Condvar,
}

impl Queue {
    fn lock(&self) -> MutexGuard<'_, Q> {
        self.q.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// Empties the queue and moves it to `gen`.
    pub fn reset(&self, gen: u64) {
        let mut q = self.lock();
        q.items.clear();
        q.bytes = 0;
        q.gen = gen;
        q.ended = false;
        q.last = None;
        self.cv.notify_all();
    }

    /// Adds a packet read in `gen`; dropped if the queue has moved on.
    pub fn push(&self, p: Packet, gen: u64) {
        let mut q = self.lock();
        if q.gen != gen {
            return;
        }
        q.bytes += p.data.len();
        q.last = Some(q.last.map_or(p.pts, |l| l.max(p.pts)));
        q.items.push_back(p);
        self.cv.notify_all();
    }

    pub fn end(&self, gen: u64) {
        let mut q = self.lock();
        if q.gen == gen {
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
        if q.items.is_empty() && !q.ended && !wait.is_zero() {
            q = self.cv.wait_timeout(q, wait).unwrap_or_else(|p| p.into_inner()).0;
            if q.gen != gen {
                return Pop::Stale;
            }
        }
        match q.items.pop_front() {
            Some(p) => {
                q.bytes -= p.data.len();
                Pop::Packet(p)
            }
            None if q.ended => Pop::Ended,
            None => Pop::Empty,
        }
    }

    /// Puts back a packet the decoder could not take yet.
    pub fn unpop(&self, p: Packet, gen: u64) {
        let mut q = self.lock();
        if q.gen == gen {
            q.bytes += p.data.len();
            q.items.push_front(p);
        }
    }

    pub fn bytes(&self) -> usize {
        self.lock().bytes
    }
    pub fn len(&self) -> usize {
        self.lock().items.len()
    }
    pub fn is_empty(&self) -> bool {
        self.lock().items.is_empty()
    }
    pub fn ended(&self) -> bool {
        self.lock().ended
    }
    /// Largest pts loaded in the current generation.
    pub fn last(&self) -> Option<Us> {
        self.lock().last
    }
    /// Wakes anyone waiting (on stop).
    pub fn wake(&self) {
        self.cv.notify_all();
    }
}
