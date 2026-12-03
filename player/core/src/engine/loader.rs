//! The loader: reads packets from the demuxer into the lanes' queues, keeping the buffer at
//! its target without ever going over its byte budget.

use super::core::{lock, Core, Msg};
use crate::container::Demuxer;
use crate::error::Error;
use crate::media::{Packet, TrackId};
use crate::time::Us;
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

/// Which track feeds which lane.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct Roles {
    pub video: Option<TrackId>,
    pub audio: Option<TrackId>,
    pub subtitle: Option<TrackId>,
}

impl Roles {
    /// What the loader reads: the picture, the sound, and every subtitle track in the file
    /// (they are small, and having them all makes switching subtitles instant).
    pub fn read(&self, texts: &[TrackId]) -> Vec<TrackId> {
        [self.video, self.audio]
            .into_iter()
            .flatten()
            .chain(texts.iter().copied())
            .collect()
    }
}

/// A seek a `Prewarm` already made: the keyframe it landed on and what it read from there.
pub(super) struct Primed {
    pub keyframe: Us,
    pub packets: Vec<Packet>,
    /// It read to the end of the file.
    pub ended: bool,
}

/// Where the loader goes next; a newer one replaces one not started yet.
enum Job {
    /// A seek to the time; `true`: an exact one (nothing before it is shown).
    Seek(u64, Us, bool),
    /// Only the picture's keyframe at or before the time, for a preview.
    Scrub(u64, Us),
    /// A seek already made: its packets go in, and reading carries on from there.
    Primed(u64, Us, Primed),
}

#[derive(Default)]
struct Pending {
    job: Option<Job>,
    /// A seek served from the queues: carry on reading, under this generation.
    regen: Option<u64>,
    roles: Option<Roles>,
}

/// Commands to the loader thread.
#[derive(Default)]
pub(super) struct LoaderControl {
    m: Mutex<Pending>,
    cv: Condvar,
}

impl LoaderControl {
    pub fn seek(&self, gen: u64, to: Us, exact: bool) {
        self.job(Job::Seek(gen, to, exact));
    }
    pub fn scrub(&self, gen: u64, to: Us) {
        self.job(Job::Scrub(gen, to));
    }
    pub fn primed(&self, gen: u64, to: Us, p: Primed) {
        self.job(Job::Primed(gen, to, p));
    }
    fn job(&self, j: Job) {
        lock(&self.m).job = Some(j);
        self.cv.notify_all();
    }
    pub fn regen(&self, gen: u64) {
        lock(&self.m).regen = Some(gen);
        self.cv.notify_all();
    }
    /// Takes effect at the next seek, which always follows.
    pub fn roles(&self, r: Roles) {
        lock(&self.m).roles = Some(r);
        self.cv.notify_all();
    }
    pub fn wake(&self) {
        self.cv.notify_all();
    }
    fn wait(&self, d: Duration) {
        let g = lock(&self.m);
        if g.job.is_none() && g.roles.is_none() && g.regen.is_none() {
            let _ = self.cv.wait_timeout(g, d);
        }
    }
}

/// After a network error, the next attempt waits this, doubling up to `RETRY_MAX`.
const RETRY_FIRST: Duration = Duration::from_millis(200);
const RETRY_MAX: Duration = Duration::from_secs(3);
/// Picking the stream up again seeks this far before the last keyframe read: a container
/// may interleave a little sound from before it after it.
const RESUME_BEFORE: Us = Us::from_secs(1);

/// What the loader is doing.
enum Doing {
    /// Nothing to read: the end, a lasting error, or a seek cut short (the next is coming).
    Idle,
    Reading,
    /// A network error: try again at `at`, the seek to `seek` (not done yet) or, with None,
    /// picking the stream up where it stopped.
    Retrying {
        at: Instant,
        seek: Option<Us>,
    },
}

/// Where the stream had got to, to pick it up again after an error: the demuxer is sought
/// back to before the last keyframe and every packet already read is skipped (by file
/// position: both containers hand packets out in file order; laced frames share one).
#[derive(Default)]
struct Place {
    key: Option<Us>,
    /// The last packet's file position, and how many were read at it.
    pos: Option<(u64, u32)>,
}

impl Place {
    fn note(&mut self, p: &Packet, lead: Option<TrackId>) {
        self.pos = match self.pos {
            Some((at, n)) if at == p.pos => Some((at, n + 1)),
            _ => Some((p.pos, 1)),
        };
        if p.key && Some(p.track) == lead {
            self.key = Some(p.pts);
        }
    }
}

/// Packets read before an error, met again after picking the stream up.
struct Skip {
    pos: u64,
    left: u32,
}

impl Skip {
    fn passes(&mut self, p: &Packet) -> bool {
        if p.pos < self.pos {
            return true;
        }
        if p.pos == self.pos && self.left > 0 {
            self.left -= 1;
            return true;
        }
        false
    }
}

pub(super) fn run(
    core: Arc<Core>,
    mut demux: Box<dyn Demuxer>,
    ctl: Arc<LoaderControl>,
    mut roles: Roles,
    texts: Vec<TrackId>,
) {
    let mut gen = 0u64;
    let mut doing = Doing::Idle;
    // Where the current stream was sought to, and how far it got.
    let mut from = Us::ZERO;
    // The current seek shows nothing before `from` (the source may thin what is before).
    let mut exact = false;
    let mut place = Place::default();
    let mut skip: Option<Skip> = None;
    // Network errors in a row, and whether control was told of trouble.
    let mut fails = 0u32;
    let mut trouble = false;
    demux.select(&roles.read(&texts));
    loop {
        if core.stopping() {
            return;
        }
        let (job, new_roles, regen) = {
            let mut p = lock(&ctl.m);
            (p.job.take(), p.roles.take(), p.regen.take())
        };
        if let Some(g) = regen {
            gen = g;
        }
        if let Some(r) = new_roles {
            roles = r;
            demux.select(&roles.read(&texts));
        }
        let lead = roles.video.or(roles.audio);
        let mut attempt = None;
        if let Some(job) = job {
            place = Place::default();
            skip = None;
            match job {
                Job::Seek(g, to, ex) => {
                    gen = g;
                    from = to;
                    exact = ex;
                    attempt = Some(Some(to));
                }
                Job::Scrub(g, to) => {
                    gen = g;
                    from = to;
                    exact = false;
                    scrub(&core, &mut *demux, &roles, gen, to);
                    // Nothing more until the drag ends (a seek) or moves (another scrub).
                    doing = Doing::Idle;
                    continue;
                }
                Job::Primed(g, to, p) => {
                    gen = g;
                    from = to;
                    exact = false;
                    core.set_keyframe(gen, p.keyframe);
                    for pk in p.packets {
                        place.note(&pk, lead);
                        route(&core, &roles, &texts, pk, gen);
                    }
                    doing = if p.ended {
                        core.video.end(gen);
                        core.audio.end(gen);
                        core.subs.end(gen);
                        core.send(Msg::LoaderEnded { gen });
                        Doing::Idle
                    } else {
                        Doing::Reading
                    };
                }
            }
        } else if let Doing::Retrying { at, seek } = doing {
            let now = Instant::now();
            if now < at {
                ctl.wait(at - now);
                continue;
            }
            attempt = Some(seek);
        }
        if let Some(target) = attempt {
            // A seek, or picking the stream up again after an error.
            let to =
                target.unwrap_or_else(|| (place.key.unwrap_or(from) - RESUME_BEFORE).max(Us::ZERO));
            let sought = match target {
                Some(t) if exact => demux.seek_exact(t),
                _ => demux.seek(to).map(|kf| (kf, None)),
            };
            doing = match sought {
                Ok((kf, thinned)) => {
                    if let Some(at) = thinned {
                        // Before the packets: a seek served from the queues must see it.
                        core.video.thinned_before(gen, at);
                    }
                    match target {
                        Some(_) => core.set_keyframe(gen, kf),
                        None => {
                            skip = place.pos.map(|(pos, left)| Skip { pos, left });
                        }
                    }
                    Doing::Reading
                }
                // A newer seek interrupted this one's reading: it's next.
                Err(Error::Cancelled) => Doing::Idle,
                Err(e) if e.is_transient() => {
                    retry(&core, gen, e, &mut fails, &mut trouble, target)
                }
                Err(e) => {
                    core.send(Msg::LoaderError { gen, error: e });
                    Doing::Idle
                }
            };
        }
        match doing {
            Doing::Reading => {}
            Doing::Idle => {
                ctl.wait(Duration::from_millis(200));
                continue;
            }
            Doing::Retrying { .. } => continue,
        }
        if full(&core, &roles) {
            ctl.wait(Duration::from_millis(15));
            continue;
        }
        // Read a small batch before checking for commands again.
        for _ in 0..32 {
            match demux.read() {
                Ok(p) => {
                    if skip.as_mut().is_some_and(|s| s.passes(&p)) {
                        continue; // read before the error
                    }
                    skip = None;
                    fails = 0;
                    if std::mem::take(&mut trouble) {
                        core.send(Msg::LoaderOk { gen });
                    }
                    place.note(&p, lead);
                    route(&core, &roles, &texts, p, gen);
                }
                Err(Error::Eof) => {
                    core.video.end(gen);
                    core.audio.end(gen);
                    core.subs.end(gen);
                    core.send(Msg::LoaderEnded { gen });
                    doing = Doing::Idle;
                    break;
                }
                Err(Error::Cancelled) if core.stopping() => return,
                // Interrupted by a seek: it's next.
                Err(Error::Cancelled) => {
                    doing = Doing::Idle;
                    break;
                }
                // The network: what is loaded plays on while the stream is picked up again.
                Err(e) if e.is_transient() => {
                    doing = retry(&core, gen, e, &mut fails, &mut trouble, None);
                    break;
                }
                Err(e) => {
                    core.send(Msg::LoaderError { gen, error: e });
                    doing = Doing::Idle;
                    break;
                }
            }
            if core.gen() != gen {
                break;
            }
        }
    }
}

/// A packet to its lane's queue (or nowhere, for a track no lane plays).
fn route(core: &Core, roles: &Roles, texts: &[TrackId], p: Packet, gen: u64) {
    let q = if Some(p.track) == roles.video {
        &core.video
    } else if Some(p.track) == roles.audio {
        &core.audio
    } else if texts.contains(&p.track) {
        &core.subs
    } else {
        return;
    };
    q.push(p, gen);
}

/// A preview: the picture's keyframe at or before `to`, alone, and the end of the picture's
/// queue behind it (a hardware decoder gives up its last picture only at the end of input).
fn scrub(core: &Core, demux: &mut dyn Demuxer, roles: &Roles, gen: u64, to: Us) {
    let Some(video) = roles.video else { return };
    match demux.scrub_frame(to, video) {
        Ok((kf, frame)) => {
            // Kept from the packet's own time: the index may round it.
            let kf = frame.as_ref().map_or(kf, |p| p.pts.min(kf));
            core.set_keyframe(gen, kf);
            if let Some(p) = frame {
                core.video.push(p, gen);
            }
            core.video.end(gen);
        }
        // A newer scrub or seek cut it short: it's next.
        Err(Error::Cancelled) => {}
        // The drag goes on; the seek that ends it reports what's wrong, if it still is.
        Err(e) => core.log(&format!("scrub to {to}: {e}")),
    }
}

/// A network error: tells control the first time, and when to try again.
fn retry(
    core: &Core,
    gen: u64,
    e: Error,
    fails: &mut u32,
    trouble: &mut bool,
    seek: Option<Us>,
) -> Doing {
    core.log(&format!("loader: {e}; trying again"));
    if !std::mem::replace(trouble, true) {
        core.send(Msg::LoaderTrouble { gen, error: e });
    }
    let wait = (RETRY_FIRST * (1 << (*fails).min(5))).min(RETRY_MAX);
    *fails += 1;
    Doing::Retrying {
        at: Instant::now() + wait,
        seek,
    }
}

/// Is the buffer at its target (media time ahead) or its byte budget?
fn full(core: &Core, roles: &Roles) -> bool {
    if core.buffer_full() {
        return true;
    }
    let lead = if roles.video.is_some() {
        core.video.last()
    } else {
        core.audio.last()
    };
    let Some(last) = lead else { return false };
    let now = core.clock.now(core.now_ns());
    last - now >= core.opts.buffer_ahead
}
