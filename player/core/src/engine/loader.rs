//! The loader: reads packets from the demuxer into the lanes' queues, keeping the buffer at
//! its target without ever going over its byte budget.

use super::core::{lock, Core, Msg};
use crate::container::Demuxer;
use crate::error::Error;
use crate::media::TrackId;
use crate::time::Us;
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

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
    fn read(&self, texts: &[TrackId]) -> Vec<TrackId> {
        [self.video, self.audio]
            .into_iter()
            .flatten()
            .chain(texts.iter().copied())
            .collect()
    }
}

#[derive(Default)]
struct Pending {
    seek: Option<(u64, Us)>,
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
    pub fn seek(&self, gen: u64, to: Us) {
        lock(&self.m).seek = Some((gen, to));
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
        if g.seek.is_none() && g.roles.is_none() && g.regen.is_none() {
            let _ = self.cv.wait_timeout(g, d);
        }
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
    let mut done = true;
    demux.select(&roles.read(&texts));
    loop {
        if core.stopping() {
            return;
        }
        let (seek, new_roles, regen) = {
            let mut p = lock(&ctl.m);
            (p.seek.take(), p.roles.take(), p.regen.take())
        };
        if let Some(g) = regen {
            gen = g;
        }
        if let Some(r) = new_roles {
            roles = r;
            demux.select(&roles.read(&texts));
        }
        if let Some((g, to)) = seek {
            gen = g;
            match demux.seek(to) {
                Ok(kf) => {
                    core.set_keyframe(gen, kf);
                    done = false;
                }
                // A newer seek interrupted this one's reading: it's next.
                Err(Error::Cancelled) => done = true,
                Err(e) => {
                    core.send(Msg::LoaderError { gen, error: e });
                    done = true;
                }
            }
        }
        if done {
            ctl.wait(Duration::from_millis(200));
            continue;
        }
        if full(&core, &roles) {
            ctl.wait(Duration::from_millis(15));
            continue;
        }
        // Read a small batch before checking for commands again.
        for _ in 0..32 {
            match demux.read() {
                Ok(p) => {
                    let q = if Some(p.track) == roles.video {
                        &core.video
                    } else if Some(p.track) == roles.audio {
                        &core.audio
                    } else if texts.contains(&p.track) {
                        &core.subs
                    } else {
                        continue;
                    };
                    q.push(p, gen);
                }
                Err(Error::Eof) => {
                    core.video.end(gen);
                    core.audio.end(gen);
                    core.subs.end(gen);
                    core.send(Msg::LoaderEnded { gen });
                    done = true;
                    break;
                }
                Err(Error::Cancelled) if core.stopping() => return,
                // Interrupted by a seek: it's next.
                Err(Error::Cancelled) => {
                    done = true;
                    break;
                }
                Err(e) => {
                    core.send(Msg::LoaderError { gen, error: e });
                    done = true;
                    break;
                }
            }
            if core.gen() != gen {
                break;
            }
        }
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
