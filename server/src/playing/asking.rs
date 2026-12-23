//! What a player asks for while it is connected, read on a thread of its own, so that a seek
//! is seen between any two packets.

use crate::playing::landing::ScrubAhead;
use shared::bytes::Source;
use shared::codec::Transform;
use shared::media::TrackId;
use shared::protocol::{self, ClientMsg};
use shared::Us;
use std::io::BufReader;
use std::net::TcpStream;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Condvar, Mutex, MutexGuard};
use std::time::Instant;

/// Where the player wants to be.
pub struct Seek {
    /// The number everything sent for it carries.
    pub gen: u64,
    pub to: Us,
    pub kind: SeekKind,
}

pub enum SeekKind {
    Plain,
    /// One picture, while the finger is still on the scrub bar.
    Scrub,
    /// Pictures before the target that nothing refers to may be left out.
    Exact,
    /// A track was switched: only these are sent until the film is read past `after`, the
    /// player having kept everything up to there.
    Reread {
        only: Vec<TrackId>,
        after: u64,
    },
}

/// What the sender has still to do.
#[derive(Default)]
pub struct Asked {
    /// Only the latest matters.
    pub seek: Option<Seek>,
    pub select: Option<Vec<TrackId>>,
    /// Tracks to change from now on, in the order asked.
    pub transforms: Vec<(TrackId, Transform)>,
    /// A sound decoder has PCM ready.
    pub pcm_ready: bool,
    /// The film's source stopped answering (up to here the film is saved), or answers again.
    pub outage: Option<Option<Us>>,
    /// How heavy the film is from place to place.
    pub weight: bool,
}

#[derive(Default)]
pub struct Requests {
    pub asked: Asked,
    /// The player's latest ACK, and when it came in.
    pub ack: Option<(u64, Instant)>,
    /// The player isn't there yet: get ready, then wait.
    pub head_start_idle: bool,
    pub closed: bool,
    /// The film was deleted.
    pub deleted: bool,
}

impl Requests {
    /// Whether the sender has anything to look at, besides an ACK.
    pub fn any(&self) -> bool {
        let a = &self.asked;
        self.closed
            || self.deleted
            || self.head_start_idle
            || a.seek.is_some()
            || a.select.is_some()
            || !a.transforms.is_empty()
            || a.pcm_ready
            || a.outage.is_some()
            || a.weight
    }
}

/// Where the requests lie until the sender takes them.
#[derive(Default)]
pub struct Inbox {
    requests: Mutex<Requests>,
    changed: Condvar,
    /// The player wants to hear when it is the film that is late.
    pub tell_waits: AtomicBool,
}

impl Inbox {
    pub fn lock(&self) -> MutexGuard<'_, Requests> {
        self.requests.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// Changes something and wakes the sender.
    pub fn put(&self, change: impl FnOnce(&mut Requests)) {
        change(&mut self.lock());
        self.changed.notify_all();
    }

    pub fn wait_until(&self, ready: impl Fn(&Requests) -> bool) {
        let waited = self.changed.wait_while(self.lock(), |q| !ready(q));
        drop(waited);
    }
}

/// Reads until the player closes or the connection breaks. `ahead` fetches where a finger
/// rests on the scrub bar.
pub fn read(mut r: BufReader<TcpStream>, inbox: &Inbox, src: &Source, ahead: Option<ScrubAhead>) {
    let mut outage = None;
    loop {
        let (gen, to, kind) = match protocol::read_client(&mut r) {
            Ok(ClientMsg::Seek { gen, to }) => (gen, to, SeekKind::Plain),
            Ok(ClientMsg::Scrub { gen, to }) => (gen, to, SeekKind::Scrub),
            Ok(ClientMsg::SeekExact { gen, to }) => (gen, to, SeekKind::Exact),
            Ok(ClientMsg::Reread {
                gen,
                to,
                only,
                after,
            }) => (gen, to, SeekKind::Reread { only, after }),
            // Advice only: no answer, the stream untouched.
            Ok(ClientMsg::ScrubHint { to }) => {
                if let Some(a) = &ahead {
                    a.hint(to);
                }
                continue;
            }
            Ok(ClientMsg::ViewerAt { at, moving }) => {
                src.viewer_at(at, moving);
                let saved = src.outage();
                if saved != outage {
                    outage = saved;
                    inbox.put(|q| q.asked.outage = Some(saved));
                }
                continue;
            }
            Ok(ClientMsg::TellWaits) => {
                inbox.tell_waits.store(true, Ordering::Relaxed);
                continue;
            }
            Ok(ClientMsg::TellWeight) => {
                inbox.put(|q| q.asked.weight = true);
                continue;
            }
            Ok(ClientMsg::HeadStartIdle(idle)) => {
                inbox.put(|q| q.head_start_idle = idle);
                continue;
            }
            Ok(ClientMsg::Select { tracks }) => {
                inbox.put(|q| q.asked.select = Some(tracks));
                continue;
            }
            Ok(ClientMsg::Transform { track, kind }) => {
                inbox.put(|q| q.asked.transforms.push((track, kind)));
                continue;
            }
            Ok(ClientMsg::Ack { received }) => {
                inbox.put(|q| {
                    if q.ack.is_none_or(|(before, _)| received > before) {
                        q.ack = Some((received, Instant::now()));
                    }
                });
                continue;
            }
            Ok(ClientMsg::Open { .. } | ClientMsg::Close) | Err(_) => {
                drop(ahead);
                inbox.put(|q| q.closed = true);
                src.cancel();
                return;
            }
        };
        match &ahead {
            Some(a) if matches!(kind, SeekKind::Scrub) => a.hint(to),
            Some(a) => a.cancel(),
            None => {}
        }
        inbox.put(|q| {
            q.asked.seek = Some(Seek { gen, to, kind });
            // What is being read for the place before is no longer wanted. Now, before the
            // sender can take this seek: its own reading must not be the one called off.
            src.interrupt();
        });
    }
}
