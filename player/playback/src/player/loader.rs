//! The loader: reads packets from the demuxer into the lanes' queues, keeping the buffer at
//! its target without ever going over its byte budget.

use super::state::{lock, Core, Msg};
use shared::container::Demuxer;
use shared::error::Error;
use shared::media::{Codec, MediaInfo, Packet, TrackId};
use shared::time::Us;
use std::collections::HashMap;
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

/// A seek a `HeadStart` already made: the keyframe it landed on and what it read from there.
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
    /// A sound switch (the roles already name the new track): the new sound alone from the
    /// time, then the stream carries on past what was read, with the picture never read again.
    Reread(Us),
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
    /// Switches the sound to `roles`' from `at` (where the film is), keeping the picture.
    pub fn reread(&self, at: Us, roles: Roles) {
        let mut p = lock(&self.m);
        p.roles = Some(roles);
        p.job = Some(Job::Reread(at));
        drop(p);
        self.cv.notify_all();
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
/// Picking the stream up again seeks this far before the last keyframe read (or the end of
/// decoded sound, when that is earlier): a container may interleave a little sound from
/// before it after it, and a sound decoder may need a moment to find its feet.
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
/// back to before the last keyframe and every packet already read is skipped, track by track.
///
/// Most tracks are followed by file position: both containers hand packets out in file
/// order, laced frames share one (so how many were read at it is kept too), and a sidecar's
/// packets borrow the film's. Sound the server decodes to PCM as it streams has no place in
/// the file (its packets come at position 0) and is cut afresh by every decoder, so it is
/// followed by time instead: what comes again is trimmed, to the sample, to where the sound
/// had got to.
#[derive(Clone, Default)]
struct Place {
    key: Option<Us>,
    /// The furthest file position read, over the tracks followed by position.
    pos: Option<u64>,
    tracks: HashMap<TrackId, Mark>,
}

/// How far one track had got.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Mark {
    /// Its last packet's file position, and how many of its packets were read at it.
    At(u64, u32),
    /// Raw PCM: the end of the sound read.
    Until(Us),
}

/// A raw PCM track's shape, to trim its packets: bytes per frame, frames per second.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Raw {
    frame: usize,
    rate: u32,
}

/// The tracks whose packets are raw PCM (a track the server decodes, or PCM in the file).
fn raw_tracks(info: &MediaInfo) -> HashMap<TrackId, Raw> {
    info.tracks
        .iter()
        .filter_map(|t| {
            let Codec::Pcm { bits, .. } = t.codec else {
                return None;
            };
            let a = t.audio.as_ref()?;
            let frame = a.channels as usize * (bits as usize).div_ceil(8);
            (frame > 0 && a.sample_rate > 0).then_some((
                t.id,
                Raw {
                    frame,
                    rate: a.sample_rate,
                },
            ))
        })
        .collect()
}

/// Whether a packet is followed by time: raw PCM that says how long it is.
fn timed(p: &Packet, raws: &HashMap<TrackId, Raw>) -> bool {
    p.duration.is_some() && raws.contains_key(&p.track)
}

impl Place {
    fn note(&mut self, p: &Packet, lead: Option<TrackId>, raws: &HashMap<TrackId, Raw>) {
        let mark = if timed(p, raws) {
            let end = p.pts + p.duration.unwrap_or(Us::ZERO);
            match self.tracks.get(&p.track) {
                Some(&Mark::Until(e)) if e >= end => Mark::Until(e),
                _ => Mark::Until(end),
            }
        } else {
            self.pos = Some(self.pos.map_or(p.pos, |at| at.max(p.pos)));
            match self.tracks.get(&p.track) {
                Some(&Mark::At(at, n)) if at == p.pos => Mark::At(at, n + 1),
                _ => Mark::At(p.pos, 1),
            }
        };
        self.tracks.insert(p.track, mark);
        if p.key && Some(p.track) == lead {
            self.key = Some(p.pts);
        }
    }

    /// Where to pick the stream up again: before the last keyframe read, and before where
    /// any decoded sound had got to. The server decodes from the first packet it sends after
    /// the seek, and its sound comes out well behind the pictures read with it.
    fn resume(&self, from: Us) -> Us {
        let mut at = self.key.unwrap_or(from);
        for m in self.tracks.values() {
            if let &Mark::Until(end) = m {
                at = at.min(end);
            }
        }
        (at - RESUME_BEFORE).max(Us::ZERO)
    }
}

/// Packets read before an error, met again after picking the stream up.
struct Skip {
    /// The furthest file position read: a packet before it of a track not read since the
    /// seek is from before where reading started (as it was skipped then, it is now).
    pos: Option<u64>,
    tracks: HashMap<TrackId, Mark>,
}

impl Skip {
    fn new(place: &Place) -> Option<Skip> {
        (place.pos.is_some() || !place.tracks.is_empty()).then(|| Skip {
            pos: place.pos,
            tracks: place.tracks.clone(),
        })
    }

    /// The packet as it goes on (trimmed, for PCM partly heard), or None: read before.
    fn pass(&mut self, mut p: Packet, raws: &HashMap<TrackId, Raw>) -> Option<Packet> {
        match self.tracks.get_mut(&p.track) {
            Some(Mark::At(at, left)) => {
                if p.pos < *at {
                    return None;
                }
                if p.pos == *at && *left > 0 {
                    *left -= 1;
                    return None;
                }
                self.tracks.remove(&p.track);
            }
            Some(&mut Mark::Until(end)) => {
                let dur = p.duration.unwrap_or(Us::ZERO);
                if p.pts < end {
                    if p.pts + dur <= end {
                        return None;
                    }
                    // Partly heard: the frames before `end` go.
                    let raw = raws.get(&p.track)?;
                    let gone = ((end - p.pts).0 as u64 * raw.rate as u64).div_ceil(1_000_000);
                    let bytes = usize::try_from(gone).ok()?.checked_mul(raw.frame)?;
                    if bytes >= p.data.len() {
                        return None;
                    }
                    let shift = Us((gone * 1_000_000 / raw.rate as u64) as i64);
                    p.data.drain(..bytes);
                    p.pts += shift;
                    p.duration = Some((dur - shift).max(Us::ZERO));
                }
                self.tracks.remove(&p.track);
            }
            None if timed(&p, raws) => {}
            None => {
                if self.pos.is_some_and(|at| p.pos < at) {
                    return None;
                }
            }
        }
        if !timed(&p, raws) && self.pos.is_some_and(|at| p.pos > at) {
            // Past everything read by position: those tracks are all through.
            self.pos = None;
            self.tracks.retain(|_, m| matches!(m, Mark::Until(_)));
        }
        Some(p)
    }

    /// Nothing more to skip.
    fn done(&self) -> bool {
        self.pos.is_none() && self.tracks.is_empty()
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
    // Raw PCM tracks, followed by time (looked at again at every seek: a track's changes are
    // made before its first).
    let mut raws = raw_tracks(demux.info());
    // After a sound switch: the file position past which the source sends every track again.
    // Until then only the new sound comes, and it is read whatever the buffer holds (the
    // picture's queue is full, but the sound at the playhead is still to come).
    let mut rereading: Option<u64> = None;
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
        let was = roles;
        if let Some(r) = new_roles {
            roles = r;
            demux.select(&roles.read(&texts));
        }
        let lead = roles.video.or(roles.audio);
        let mut attempt = None;
        if let Some(Job::Reread(at)) = job {
            raws = raw_tracks(demux.info());
            doing = match reread(&core, &mut *demux, &roles, &mut place, at, gen, rereading) {
                Some(after) => {
                    // The old sound won't come again: nothing of it to skip after an error.
                    if let Some(old) = was.audio.filter(|&a| Some(a) != roles.audio) {
                        place.tracks.remove(&old);
                    }
                    skip = None;
                    from = at;
                    exact = false;
                    rereading = Some(after);
                    Doing::Reading
                }
                None => Doing::Idle,
            };
        } else if let Some(job) = job {
            rereading = None;
            place = Place::default();
            skip = None;
            raws = raw_tracks(demux.info());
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
                    if demux.seek_cache_miss() {
                        core.send(Msg::SeekCacheMiss { gen });
                    }
                    core.set_keyframe(gen, p.keyframe);
                    for pk in p.packets {
                        place.note(&pk, lead, &raws);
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
                Job::Reread(_) => unreachable!("handled above"),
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
            let to = target.unwrap_or_else(|| place.resume(from));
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
                        Some(_) => {
                            if demux.seek_cache_miss() {
                                core.send(Msg::SeekCacheMiss { gen });
                            }
                            core.set_keyframe(gen, kf);
                        }
                        None => {
                            skip = Skip::new(&place);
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
        if rereading.is_none() && full(&core, &roles) {
            ctl.wait(Duration::from_millis(15));
            continue;
        }
        // Read a small batch before checking for commands again.
        for _ in 0..32 {
            match demux.read() {
                Ok(p) => {
                    let p = match skip.as_mut() {
                        Some(s) => match s.pass(p, &raws) {
                            Some(p) => p,
                            None => continue, // read before the error
                        },
                        None => p,
                    };
                    if skip.as_ref().is_some_and(Skip::done) {
                        skip = None;
                    }
                    fails = 0;
                    if std::mem::take(&mut trouble) {
                        core.send(Msg::LoaderOk { gen });
                    }
                    if rereading.is_some_and(|after| !timed(&p, &raws) && p.pos > after) {
                        rereading = None; // caught up: every track comes again
                    }
                    place.note(&p, lead, &raws);
                    route(&core, &roles, &texts, p, gen);
                }
                Err(Error::Eof) => {
                    rereading = None;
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

/// A sound switch at `at`: asks the source for the new sound alone from there, then the stream
/// on past everything read so far. Returns that file position, or None when it couldn't (control
/// is told, and switches with a seek instead; or a newer seek cut it short).
fn reread(
    core: &Core,
    demux: &mut dyn Demuxer,
    roles: &Roles,
    place: &mut Place,
    at: Us,
    gen: u64,
    rereading: Option<u64>,
) -> Option<u64> {
    // An earlier switch still catching up: the stream past it is only partly here (the
    // source holds the rest, kept for the player), and a new re-read would drop that for
    // good. A seek starts clean instead. (The source refuses too while it keeps any.)
    if rereading.is_some() {
        core.log("sound switch: the last one is still catching up; seeking instead");
        core.send(Msg::RereadFailed { gen });
        return None;
    }
    let (Some(after), Some(sound)) = (place.pos, roles.audio) else {
        core.send(Msg::RereadFailed { gen });
        return None;
    };
    match demux.reread(at, &[sound], after) {
        Ok(_) => {
            // Picking the stream up after an error goes from `at` (the sound) at the latest:
            // the last picture keyframe read is far past it.
            place.key = None;
            Some(after)
        }
        Err(Error::Cancelled) => None,
        Err(e) => {
            core.log(&format!("sound switch: {e}; seeking instead"));
            core.send(Msg::RereadFailed { gen });
            None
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

#[cfg(test)]
mod tests {
    use super::*;
    use shared::media::{AudioParams, Kind, Track};

    const VIDEO: TrackId = 0;
    const SOUND: TrackId = 1;
    const RATE: u32 = 48_000;

    fn info(pcm: bool) -> MediaInfo {
        let mut sound = Track {
            id: SOUND,
            kind: Kind::Audio,
            codec: Codec::Ac3,
            codec_id: String::new(),
            private: Vec::new().into(),
            language: String::new(),
            name: String::new(),
            default: true,
            forced: false,
            hearing_impaired: false,
            commentary: false,
            video: None,
            audio: Some(AudioParams {
                sample_rate: RATE,
                channels: 2,
                bits: 16,
            }),
        };
        if pcm {
            shared::codec::Transform::AudioPcm.apply_to(&mut sound);
        }
        let mut video = sound.clone();
        video.id = VIDEO;
        video.kind = Kind::Video;
        video.codec = Codec::H264;
        video.audio = None;
        MediaInfo {
            tracks: vec![video, sound],
            ..MediaInfo::default()
        }
    }

    fn packet(track: TrackId, pts: Us, dur: Us, key: bool, data: Vec<u8>, pos: u64) -> Packet {
        Packet {
            track,
            pts,
            dts: None,
            duration: Some(dur),
            key,
            data,
            pos,
        }
    }

    /// The film from `from`: a picture every 40 ms (a keyframe every second), each its own
    /// block in the file, and the sound beside it. Sound the server decodes comes from a new
    /// decoder, starting at the first sound packet after `from` and cut into 50 ms chunks
    /// from there (position 0), `lag` behind the pictures sent with it; otherwise it is
    /// 32 ms AC-3 frames, each its own block.
    fn film(from: Us, to: Us, pcm: bool, lag: Us) -> Vec<Packet> {
        let mut out = Vec::new();
        let frame = Us::from_ms(40);
        let mut i = from.0.div_euclid(frame.0);
        while Us(i * frame.0) < to {
            let pts = Us(i * frame.0);
            out.push(packet(
                VIDEO,
                pts,
                frame,
                i % 25 == 0,
                vec![0; 10],
                10_000 + i as u64 * 100,
            ));
            i += 1;
        }
        // AC-3 frames: 1536 samples.
        let ac3 = |n: i64| Us(n * 1536 * 1_000_000 / RATE as i64);
        let mut n = (from.0 * RATE as i64).div_euclid(1536 * 1_000_000);
        while ac3(n) < from {
            n += 1;
        }
        if pcm {
            let base = ac3(n);
            let chunk = RATE as u64 / 20;
            let mut frames = 0u64;
            loop {
                let pts = base + Us((frames * 1_000_000 / RATE as u64) as i64);
                if pts >= to {
                    break;
                }
                let end = base + Us(((frames + chunk) * 1_000_000 / RATE as u64) as i64);
                out.push(packet(
                    SOUND,
                    pts,
                    end - pts,
                    true,
                    vec![1; chunk as usize * 4],
                    0,
                ));
                frames += chunk;
            }
        } else {
            while ac3(n) < to {
                // Placed in the file just after the picture it goes with.
                let pos = 10_000 + (ac3(n).0 / frame.0) as u64 * 100 + 50;
                out.push(packet(
                    SOUND,
                    ac3(n),
                    ac3(n + 1) - ac3(n),
                    true,
                    vec![2; 8],
                    pos,
                ));
                n += 1;
            }
        }
        // In the order the server sends them: by time, the decoder's sound as it comes out.
        out.sort_by_key(|p| (p.pts + if p.pos == 0 { lag } else { Us::ZERO }, p.track));
        out
    }

    /// Reads `first` up to (not including) packet `cut`, picks the stream up again the way
    /// the loader does, and returns everything that went to the lanes.
    fn through_a_cut(pcm: bool, lag: Us, cut: impl Fn(&[Packet]) -> usize) -> Vec<Packet> {
        let raws = raw_tracks(&info(pcm));
        let first = film(Us::from_secs(10), Us::from_secs(20), pcm, lag);
        let cut = cut(&first);
        let mut place = Place::default();
        let mut got = Vec::new();
        for p in first.into_iter().take(cut) {
            place.note(&p, Some(VIDEO), &raws);
            got.push(p);
        }
        assert!(place.key.is_some(), "a keyframe read");
        let mut skip = Skip::new(&place);
        for p in film(place.resume(Us::from_secs(10)), Us::from_secs(20), pcm, lag) {
            let p = match skip.as_mut() {
                Some(s) => match s.pass(p, &raws) {
                    Some(p) => p,
                    None => continue,
                },
                None => p,
            };
            if skip.as_ref().is_some_and(Skip::done) {
                skip = None;
            }
            got.push(p);
        }
        got
    }

    /// Every picture once, in order; the sound unbroken, sample to sample.
    fn assert_whole(got: &[Packet]) {
        let pics: Vec<Us> = got
            .iter()
            .filter(|p| p.track == VIDEO)
            .map(|p| p.pts)
            .collect();
        let want: Vec<Us> = (250..500).map(|i| Us(i * 40_000)).collect();
        assert_eq!(pics, want, "pictures");
        let sound: Vec<&Packet> = got.iter().filter(|p| p.track == SOUND).collect();
        assert!(sound[0].pts <= Us::from_secs(10) + Us::from_ms(32));
        for w in sound.windows(2) {
            let end = w[0].pts + w[0].duration.unwrap();
            // Within a sample (21 µs at 48 kHz).
            assert!(
                (w[1].pts - end).abs() <= Us(21),
                "sound breaks: {:?} then {:?}",
                w[0],
                w[1]
            );
            // PCM's bytes match its time (trimmed in whole frames); AC-3 frames are 8 bytes.
            if w[1].data.len() == 8 {
                continue;
            }
            assert_eq!(
                w[1].data.len() as i64,
                (w[1].duration.unwrap().0 * RATE as i64 + 500_000) / 1_000_000 * 4,
                "{:?}",
                w[1]
            );
        }
        assert!(sound.last().unwrap().pts > Us::from_secs(19));
    }

    #[test]
    fn decoded_sound_last_before_the_cut_repeats_no_picture() {
        // The cut comes just after a PCM chunk, mid-film.
        let got = through_a_cut(true, Us::ZERO, |f| {
            f.iter()
                .rposition(|p| p.track == SOUND && p.pts < Us::from_ms(14_500))
                .unwrap()
                + 1
        });
        assert_whole(&got);
    }

    #[test]
    fn a_picture_last_before_the_cut_loses_no_decoded_sound() {
        let got = through_a_cut(true, Us::ZERO, |f| {
            f.iter()
                .rposition(|p| p.track == VIDEO && p.pts < Us::from_ms(14_500))
                .unwrap()
                + 1
        });
        assert_whole(&got);
    }

    #[test]
    fn every_cut_point_keeps_both_whole() {
        for (pcm, lag) in [
            (true, Us::ZERO),
            (true, Us::from_ms(300)),
            (false, Us::ZERO),
        ] {
            let n = film(Us::from_secs(10), Us::from_secs(20), pcm, lag).len();
            for cut in (30..n - 30).step_by(7) {
                let got = through_a_cut(pcm, lag, |_| cut);
                assert_whole(&got);
            }
        }
    }

    #[test]
    fn decoded_sound_far_behind_the_pictures_is_picked_up_where_it_was() {
        // The pictures were read 4 s past the sound the server had decoded by the cut: picking
        // up at the last keyframe would lose those 4 s of sound.
        let lag = Us::from_secs(4);
        let got = through_a_cut(true, lag, |f| {
            f.iter()
                .rposition(|p| p.track == VIDEO && p.pts < Us::from_ms(17_500))
                .unwrap()
                + 1
        });
        assert_whole(&got);
    }

    #[test]
    fn laced_frames_and_a_sidecar_are_counted_by_track() {
        // Three laced sound frames share a block; a sidecar's subtitle borrows the film's
        // position, as the server's sidecars do.
        let raws = HashMap::new();
        let read = vec![
            packet(VIDEO, Us(0), Us(40), true, vec![], 100),
            packet(SOUND, Us(0), Us(10), true, vec![], 200),
            packet(SOUND, Us(10), Us(10), true, vec![], 200),
            packet(2, Us(5), Us(10), true, vec![], 200),
            packet(SOUND, Us(20), Us(10), true, vec![], 200),
            packet(VIDEO, Us(40), Us(40), false, vec![], 300),
        ];
        let mut place = Place::default();
        for p in &read[..4] {
            place.note(p, Some(VIDEO), &raws);
        }
        let mut skip = Skip::new(&place).unwrap();
        let passed: Vec<Packet> = read
            .into_iter()
            .filter_map(|p| skip.pass(p, &raws))
            .collect();
        assert_eq!(
            passed.iter().map(|p| (p.track, p.pts)).collect::<Vec<_>>(),
            [(SOUND, Us(20)), (VIDEO, Us(40))]
        );
        assert!(skip.done());
    }

    #[test]
    fn partly_heard_pcm_is_trimmed_to_the_sample() {
        let raws = raw_tracks(&info(true));
        let mut place = Place::default();
        place.note(
            &packet(SOUND, Us(0), Us(50_000), true, vec![0; 2400 * 4], 0),
            Some(VIDEO),
            &raws,
        );
        let mut skip = Skip::new(&place).unwrap();
        // A new decoder's chunk from 30 ms: its first 20 ms (960 frames) were heard.
        let p = skip
            .pass(
                packet(SOUND, Us(30_000), Us(50_000), true, vec![0; 2400 * 4], 0),
                &raws,
            )
            .unwrap();
        assert_eq!(
            (p.pts, p.duration, p.data.len()),
            (Us(50_000), Some(Us(30_000)), 1440 * 4)
        );
        assert!(skip.done());
    }
}
