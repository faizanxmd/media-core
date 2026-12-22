//! The control thread: opens the file, starts the other threads, and runs the state machine.
//!
//! Phases: Opening → Buffering → Ready ⇄ Buffering … → Ended (or Failed). Within Ready the
//! clock runs only while the app wants to play. Every seek, track change and recovery goes
//! through `seek`, so there is exactly one way the pipeline restarts.
//!
//! Scrubbing sits beside that: while the app drags, each step is a generation of its own
//! that loads one keyframe and nothing else (`scrub`), the clock stands still and the sound
//! holds; letting go is a seek like any other.

use super::head_start::{HeadStart, Warm};
use super::loader::{self, LoaderControl, Primed, Roles};
use super::select::{self, Prefs, VideoSetup};
use super::state::{lock, AudioWant, Core, Msg, SeekTarget};
use super::{audio, subs, video, Event, Opened, Options, Phase, SeekMode};
use crate::platform::Platform;
use shared::bytes::Source;
use shared::container::{Demuxer, ScrubHints};
use shared::error::{Error, Result};
use shared::media::{Kind, MediaInfo, TrackId};
use shared::time::Us;
use std::collections::VecDeque;
use std::sync::atomic::Ordering;
use std::sync::mpsc::{Receiver, RecvTimeoutError};
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

/// Without word from the audio hardware this long after starting, run on system time.
const AUDIO_START_GRACE: Duration = Duration::from_millis(800);
/// Below this much loaded ahead while playing, stop and rebuffer.
const UNDERRUN: Us = Us::from_ms(500);
/// While film comes at least this many times as fast as it plays, a small reserve is enough
/// to start on.
const FAST_ENOUGH: f64 = 1.5;
/// How long to watch it come before believing that, and that small reserve.
const FAST_SEEN: Duration = Duration::from_millis(250);
const FAST_START: Us = Us::from_ms(1200);
/// What is on screen is told this often.
const TELL_EVERY: Duration = Duration::from_secs(1);
/// With the network failing and nothing left to play, give up after this long.
const GIVE_UP: Duration = Duration::from_secs(20);
/// With the file gone, a seek that can't be served from what is loaded fails after this.
const DEAD_WAIT: Duration = Duration::from_secs(1);
/// Running dry again within this long of the last resume counts as the same bad patch.
const REBUFFER_WINDOW: Duration = Duration::from_secs(60);

#[derive(Clone, Copy, PartialEq, Eq)]
enum StartKind {
    Normal,
    FileNavigation,
    CacheMiss,
}

/// TV traces showed fast landings within 460 ms. After a slower file seek the
/// ordinary 800 ms start leaves only 300 ms before underrun. Keep showing the
/// first picture immediately, but build the recovery reserve before rolling.
/// Elapsed time includes decoding and is not evidence of a network fault.
fn start_need(opts: &Options, start: StartKind, elapsed: Duration) -> Us {
    if start == StartKind::CacheMiss
        || (start == StartKind::FileNavigation && elapsed >= Duration::from_millis(500))
    {
        opts.start_reserve()
    } else {
        opts.start_after
    }
}

/// How much to load ahead before resuming after running dry for the `streak`th time in a bad
/// patch: more each time, so a weak link plays in longer runs instead of stuttering.
fn rebuffer_need(streak: u32, resume_after: Us, buffer_ahead: Us) -> Us {
    let more = match streak {
        0 | 1 => return resume_after,
        2 => Us::from_secs(6),
        _ => Us::from_secs(12),
    };
    more.min(Us(buffer_ahead.0 / 2)).max(resume_after)
}

/// How much is loaded ahead of `pos`: the lesser of video and active audio, so either lane
/// running low triggers rebuffering before hardware runs dry.
fn ahead_us(pos: Us, video: Option<Option<Us>>, audio_active: bool, audio_last: Option<Us>) -> Us {
    let v = video.map(|l| l.map_or(Us::ZERO, |t| t - pos));
    let a = audio_active.then(|| audio_last.map_or(Us::ZERO, |t| t - pos));
    match (v, a) {
        (Some(v), Some(a)) => v.min(a),
        (Some(v), None) => v,
        (None, Some(a)) => a,
        (None, None) => audio_last.map_or(Us::ZERO, |t| t - pos),
    }
}

struct Ctl {
    core: Arc<Core>,
    info: Arc<MediaInfo>,
    loader: Arc<LoaderControl>,
    /// Where a thumbnail drag's place goes, when the source takes it.
    hints: Option<ScrubHints>,
    roles: Roles,
    /// The video and audio lanes: they own the decoders.
    lanes: Vec<JoinHandle<()>>,
    /// Loader and subtitles: they may sit in a network read for a while.
    others: Vec<JoinHandle<()>>,
    phase: Phase,
    gen: u64,
    /// The generation the loader's current read began in (the last seek that went to the file).
    /// In-buffer seeks bump `gen` but keep the stream.
    stream: u64,
    target: Us,
    mode: SeekMode,
    start_kind: StartKind,
    rebuffering: bool,
    /// Times run dry in the current bad patch, and when playing last resumed after one.
    rebuffers: u32,
    resumed_at: Option<Instant>,
    video_ready: Option<Us>,
    audio_ready: bool,
    /// No sound here (a track that ends before the picture, or starts after it): the clock
    /// runs without waiting for the speakers.
    audio_absent: bool,
    /// A seamless audio switch cleared the audio queue while the picture plays on: don't let
    /// the momentarily empty audio queue trigger rebuffering until the new track arrives.
    audio_switching: bool,
    loader_ended: bool,
    video_ended: bool,
    audio_ended: bool,
    /// The TV turned compressed sound down once: every track is decoded here from then on.
    passthrough_refused: bool,
    /// The file's keyframe times, when it has an index.
    keyframes: Vec<Us>,
    /// The source re-reads the new sound alone on a sound switch (`Demuxer::reread`): the
    /// picture plays on. Else a switch is a seek.
    can_reread: bool,
    started_at: Option<Instant>,
    seek_at: Instant,
    first_frame_done: bool,
    /// When the video decoder froze, lately.
    stalls: VecDeque<Instant>,
    /// The network is failing under the loader (it keeps trying): the first error.
    trouble: Option<Error>,
    /// The app was told of network trouble, and that the film is late at the server.
    trouble_shown: bool,
    late_shown: bool,
    /// What the app heard last of an outage: up to where the film is saved.
    outage_shown: Option<Us>,
    /// When whoever sends the film last heard what is on screen, and whether it moved then.
    told_viewer: Option<(Instant, bool)>,
    /// While waiting to start: when film was first seen coming, and how much there was.
    coming: Option<(Instant, Us)>,
    /// The loader can't go on (the file is gone): what is loaded plays out, then this.
    loader_dead: Option<Error>,
    /// When the current wait for data began (entering Buffering).
    dry_since: Instant,
    /// Between the app's first `scrub` and the seek that ends the drag.
    scrubbing: bool,
    /// True while a scrub preview frame is in flight; further scrub steps coalesce into
    /// `pending_scrub` so rapid D-pad repeats never flush MediaCodec before a preview lands.
    scrub_in_flight: bool,
    pending_scrub: Option<Us>,
    /// When the current scrub step was asked for, and the source's byte count when the last
    /// preview landed (for the stats).
    scrub_at: Instant,
    scrub_mark: u64,
    scrub_ms_sum: u64,
}

/// How the player gets its film.
pub(super) enum Start {
    Uri(String),
    /// A session a head start opened (or is still opening).
    Prepared(HeadStart),
}

/// Restarts of a frozen video decoder in `STALL_WINDOW` before giving up on it.
const MAX_STALL_RESTARTS: usize = 3;
const STALL_WINDOW: Duration = Duration::from_secs(30);

pub(super) fn run(core: Arc<Core>, rx: Receiver<Msg>, start: Start) {
    let opened_at = Instant::now();
    let (opened, primed) = match start {
        Start::Uri(uri) => (open(&core, &uri), None),
        Start::Prepared(pw) => prepared(&core, pw),
    };
    let mut ctl = match opened {
        Ok(c) => c,
        Err(e) => {
            // Whatever decoders open() made were dropped on the way out, and its claim on
            // the hardware with them.
            if matches!(e, Error::Cancelled) {
                return;
            }
            // The reason first: an app acts on Failed and would miss what came after.
            core.emit(Event::Error {
                kind: e.kind(),
                message: e.to_string(),
            });
            set_phase(&core, Phase::Failed);
            // Stay alive until told to stop, so the app's handle stays valid.
            while !matches!(rx.recv(), Ok(Msg::Stop) | Err(_)) {}
            return;
        }
    };
    ctl.seek_at = opened_at;
    let start = core.opts.start_at;
    // From the head start's seek and packets when it made the same choices; else as usual.
    ctl.seek_from(start, SeekMode::Exact, primed);
    {
        // The clock stands at the start now: it tells the position from here.
        let mut asked = lock(&core.asked);
        if *asked == Some(start) {
            *asked = None;
        }
    }
    loop {
        match rx.recv_timeout(Duration::from_millis(15)) {
            Ok(Msg::Stop) | Err(RecvTimeoutError::Disconnected) => break,
            Ok(m) => ctl.handle(m),
            Err(RecvTimeoutError::Timeout) => {}
        }
        if core.stopping() {
            break;
        }
        ctl.tick();
    }
    core.stop.store(true, Ordering::Release);
    ctl.loader.wake();
    // Decoders first: closing the player waits for exactly this (their claims on the
    // hardware end with their threads).
    for t in ctl.lanes.drain(..) {
        let _ = t.join();
    }
    for t in ctl.others.drain(..) {
        let _ = t.join();
    }
}

fn set_phase(core: &Core, p: Phase) {
    let mut cur = lock(&core.phase);
    if *cur != Some(p) {
        *cur = Some(p);
        drop(cur);
        core.emit(Event::Phase(p));
    }
}

/// The film as the player sees it: the container's tracks, and the subtitle files beside it.
pub(super) fn film_info(demux: &dyn Demuxer, opts: &Options) -> MediaInfo {
    let mut info = demux.info().clone();
    for (i, s) in opts.sidecars.iter().enumerate() {
        info.tracks
            .push(s.track(crate::subtitles::SIDECAR_BASE + i as u32));
    }
    info
}

/// The tracks playing starts with, chosen without making anything (as `open_with` chooses
/// them), and the subtitle tracks the loader reads.
pub(super) fn pick_tracks(
    info: &MediaInfo,
    p: &dyn Platform,
    prefs: &Prefs,
) -> (Roles, Vec<TrackId>) {
    let audio = select::pick_audio(info, p, prefs);
    let lang = audio
        .and_then(|id| info.track(id))
        .map(|t| t.language.clone());
    let roles = Roles {
        video: select::video_track(info, p),
        audio,
        subtitle: select::pick_subtitle(info, prefs, lang.as_deref()),
    };
    (roles, text_tracks(info))
}

/// Every subtitle track the player can show: all are loaded, for instant switching.
fn text_tracks(info: &MediaInfo) -> Vec<TrackId> {
    info.tracks
        .iter()
        .filter(|t| t.kind == Kind::Subtitle && crate::subtitles::supported(&t.codec))
        .map(|t| t.id)
        .collect()
}

/// A time to start or seek to, inside the film.
pub(super) fn clamp(to: Us, duration: Option<Us>) -> Us {
    match duration {
        Some(d) => to.min(d - Us::from_ms(500)).max(Us::ZERO),
        None => to.max(Us::ZERO),
    }
}

/// Where a skip of `delta` from `at` lands, and how. A keyframe near the target is instant
/// (one picture to decode): forward, the one closest to the target in [+0.6, +1.4]·delta and
/// past `at`; backward, the closest in [1.4, 0.5]·delta back and before `at`. Without one
/// (no index, or a group of pictures longer than the window) the exact target, so a skip
/// never lands short of where it was or back where it began.
pub(super) fn skip_target(
    keyframes: &[Us],
    at: Us,
    delta: Us,
    duration: Option<Us>,
) -> (Us, SeekMode) {
    let exact = (clamp(at + delta, duration), SeekMode::Exact);
    if delta == Us::ZERO {
        return exact;
    }
    let target = at + delta;
    let (lo, hi) = if delta > Us::ZERO {
        (at + Us(delta.0 * 6 / 10), at + Us(delta.0 * 14 / 10))
    } else {
        (at + Us(delta.0 * 14 / 10), at + Us(delta.0 * 5 / 10))
    };
    let start = keyframes.partition_point(|&k| k < lo);
    let best = keyframes[start..]
        .iter()
        .copied()
        .take_while(|&k| k <= hi)
        .filter(|&k| if delta > Us::ZERO { k > at } else { k < at })
        // Clamping would move it off the keyframe (past the end): no use.
        .filter(|&k| clamp(k, duration) == k)
        // Closest to the target; of two as close, the shorter jump.
        .min_by_key(|&k| ((k - target).0.abs(), (k - at).0.abs()));
    match best {
        Some(k) => (k, SeekMode::Keyframe),
        None => exact,
    }
}

/// Takes over a head start's session, waiting for it if it's still at work. Its seek and
/// packets come back for the first seek when it chose as the player does now.
fn prepared(core: &Arc<Core>, pw: HeadStart) -> (Result<Ctl>, Option<Primed>) {
    let uri = pw.uri().to_string();
    let waited = Instant::now();
    match pw.take(|| core.stopping()) {
        None | Some(Err(Error::Cancelled)) => (Err(Error::Cancelled), None),
        Some(Ok(w)) => {
            let ms = waited.elapsed().as_millis();
            core.log(&format!("prewarmed session taken over (waited {ms} ms)"));
            let Warm {
                source,
                demux,
                roles,
                target,
                primed,
                early,
            } = w;
            if early {
                let n = primed.packets.len();
                core.log(&format!("prewarm handed over early ({n} packets loaded)"));
            }
            match open_with(core, source, demux) {
                Ok(ctl) => {
                    core.stats().prewarmed = true;
                    core.stats().prewarm_early = early;
                    let same = (ctl.roles.video, ctl.roles.audio) == (roles.video, roles.audio)
                        && ctl.clamp(core.opts.start_at) == target;
                    if !same {
                        core.log("prewarm chose otherwise: seeking again");
                    }
                    (Ok(ctl), same.then_some(primed))
                }
                Err(e) => (Err(e), None),
            }
        }
        // The network let it down: the film may open now.
        Some(Err(e)) if e.is_transient() => {
            core.log(&format!("prewarm failed ({e}): opening afresh"));
            (open(core, &uri), None)
        }
        Some(Err(e)) => (Err(e), None),
    }
}

fn open(core: &Arc<Core>, uri: &str) -> Result<Ctl> {
    // A file, `http://` (we demux its bytes) or `core://` (the server sends packets).
    let (source, mut demux) = crate::source::open(uri, core.opts.http.clone())?;
    for line in select::adapt(demux.as_mut(), core.platform.as_ref(), &core.opts.prefs) {
        core.log(&line);
    }
    open_with(core, source, demux)
}

/// Chooses tracks and decoders for an opened film and starts the threads.
fn open_with(core: &Arc<Core>, source: Source, demux: Box<dyn Demuxer>) -> Result<Ctl> {
    *lock(&core.source) = Some(source);
    let info = Arc::new(film_info(demux.as_ref(), &core.opts));
    *lock(&core.duration) = info.duration;
    let p = core.platform.as_ref();
    let prefs = &core.opts.prefs;
    // Closed while the file was opening: make no decoders for a surface that may be gone.
    // Declared before the decoders, so it is let go of after them.
    let hw = core.take_hw().ok_or(Error::Cancelled)?;

    // A track that is there but can't play here fails the film, picture or sound: the app
    // then hands it to a player that may (ExoPlayer with its FFmpeg audio), at the same place.
    // Only a file without that kind of track at all plays without it.
    let video: Option<VideoSetup> = select::video(&info, p).transpose()?;
    let mut audio_id = select::pick_audio(&info, p, prefs);
    if audio_id.is_none() && info.of_kind(Kind::Audio).next().is_some() {
        return Err(Error::unsupported("no supported audio track"));
    }
    let audio_path = match audio_id.and_then(|id| info.track(id)) {
        Some(t) => match select::audio_path(t, p, prefs) {
            Ok(path) => Some(path),
            // Listed as playable, but its decoder wouldn't start: another track's may.
            Err(e) => {
                let other = info
                    .of_kind(Kind::Audio)
                    .filter(|o| o.id != t.id)
                    .find_map(|o| select::audio_path(o, p, prefs).ok().map(|a| (o.id, a)));
                let (id, path) = other.ok_or(e)?;
                audio_id = Some(id);
                Some(path)
            }
        },
        None => None,
    };
    if video.is_none() && audio_path.is_none() {
        return Err(Error::unsupported("nothing in this file can play here"));
    }
    let audio_lang = audio_id
        .and_then(|id| info.track(id))
        .map(|t| t.language.clone());
    let subtitle = select::pick_subtitle(&info, prefs, audio_lang.as_deref());
    lock(&core.cues).reset(subtitle);

    let roles = Roles {
        video: video.as_ref().map(|v| v.track),
        audio: audio_id,
        subtitle,
    };
    {
        let mut st = core.stats();
        if let Some(v) = &video {
            st.video_decoder = v.decoder.name();
            st.video_codec = v.label.clone();
        }
    }
    core.emit(Event::Opened(Opened {
        duration: info.duration,
        tracks: select::track_infos(&info, p, prefs),
        chapters: info.chapters.clone(),
        video: roles.video,
        audio: roles.audio,
        subtitle,
        keyframes: demux.keyframes().to_vec(),
    }));
    let keyframes = demux.keyframes().to_vec();
    let can_reread = demux.can_reread();
    let hints = demux.scrub_hints();

    let loader = Arc::new(LoaderControl::default());
    let (mut lanes, mut others) = (Vec::new(), Vec::new());
    // A panic in a thread becomes an error report; otherwise the player would hang silently.
    let spawn = |name: &str, report: fn(Error) -> Msg, f: Box<dyn FnOnce() + Send>| {
        let c = core.clone();
        std::thread::Builder::new()
            .name(name.into())
            .spawn(move || {
                if let Err(p) = std::panic::catch_unwind(std::panic::AssertUnwindSafe(f)) {
                    c.send(report(Error::from_panic(p.as_ref())));
                }
            })
            .map_err(Error::Io)
    };
    {
        let (c, l) = (core.clone(), loader.clone());
        let texts = text_tracks(&info);
        others.push(spawn(
            "cp-loader",
            Msg::LoaderCrashed,
            Box::new(move || loader::run(c, demux, l, roles, texts)),
        )?);
    }
    if let Some(v) = video {
        let aspect = info
            .track(v.track)
            .and_then(|t| t.video.as_ref())
            .map_or(1.0, display_aspect);
        let (c, h) = (core.clone(), hw.share());
        lanes.push(spawn(
            "cp-video",
            |error| Msg::LaneCrashed {
                kind: Kind::Video,
                error,
            },
            Box::new(move || video::run(c, v, aspect, h)),
        )?);
    }
    if let Some(a) = audio_path {
        let (c, h) = (core.clone(), hw.share());
        lanes.push(spawn(
            "cp-audio",
            |error| Msg::LaneCrashed {
                kind: Kind::Audio,
                error,
            },
            Box::new(move || audio::run(c, a, h)),
        )?);
    }
    {
        let (c, i) = (core.clone(), info.clone());
        others.push(spawn(
            "cp-subs",
            |error| Msg::LaneCrashed {
                kind: Kind::Subtitle,
                error,
            },
            Box::new(move || subs::run(c, i)),
        )?);
    }
    Ok(Ctl {
        core: core.clone(),
        info,
        loader,
        hints,
        roles,
        lanes,
        others,
        phase: Phase::Opening,
        gen: 0,
        stream: 0,
        target: Us::ZERO,
        mode: SeekMode::Exact,
        start_kind: StartKind::Normal,
        rebuffering: false,
        rebuffers: 0,
        resumed_at: None,
        video_ready: None,
        audio_ready: false,
        audio_absent: false,
        audio_switching: false,
        loader_ended: false,
        video_ended: false,
        audio_ended: false,
        passthrough_refused: false,
        keyframes,
        can_reread,
        started_at: None,
        seek_at: Instant::now(),
        first_frame_done: false,
        stalls: VecDeque::new(),
        trouble: None,
        trouble_shown: false,
        late_shown: false,
        outage_shown: None,
        told_viewer: None,
        coming: None,
        loader_dead: None,
        dry_since: Instant::now(),
        scrubbing: false,
        scrub_in_flight: false,
        pending_scrub: None,
        scrub_at: Instant::now(),
        scrub_mark: 0,
        scrub_ms_sum: 0,
    })
}

/// Pixel aspect ratio of the picture as it should be shown.
fn display_aspect(v: &shared::media::VideoParams) -> f32 {
    match v.display {
        Some((dw, dh)) if v.width > 0 && v.height > 0 => {
            (dw as f32 / dh as f32) / (v.width as f32 / v.height as f32)
        }
        _ => 1.0,
    }
}

impl Ctl {
    fn has_video(&self) -> bool {
        self.roles.video.is_some()
    }
    fn has_audio(&self) -> bool {
        self.roles.audio.is_some()
    }

    fn handle(&mut self, m: Msg) {
        if let Msg::Seek(to, _) | Msg::Scrub(to) | Msg::CommitScrub(to, _) = &m {
            let mut asked = lock(&self.core.asked);
            if *asked == Some(*to) {
                *asked = None;
            }
        }
        // Failed is final: the app opens the film again (or falls back) to go on.
        if self.phase == Phase::Failed {
            return;
        }
        match m {
            Msg::Play(on) => {
                // A repeated play or pause changes nothing (restarting the clock would hiccup).
                let was = self.core.playing.swap(on, Ordering::Relaxed);
                if on && self.phase == Phase::Ended {
                    self.seek(Us::ZERO, SeekMode::Exact);
                } else if was != on && self.phase == Phase::Ready && !self.scrubbing {
                    // (While scrubbing the choice waits for the drag to end.)
                    if on {
                        self.start_clock();
                    } else {
                        self.stop_clock();
                    }
                }
            }
            Msg::Scrub(to) => self.scrub(to),
            // Never the playhead, the clock or a generation: only the source hears it.
            Msg::ScrubHint(to) => {
                if let Some(h) = &self.hints {
                    h(self.clamp(to));
                }
            }
            Msg::Skip(delta) => self.skip(delta),
            // Letting go of a drag is a seek: from the buffer if it can, else the file.
            Msg::Seek(to, mode) | Msg::CommitScrub(to, mode) => {
                self.seek_at = Instant::now();
                // A new place: its network luck starts afresh.
                self.rebuffers = 0;
                self.resumed_at = None;
                let mode = self.mode_for(to, mode);
                if self.seek_in_buffer(to, mode) {
                    self.core.log(&format!("seek to {to}: in the buffer"));
                } else {
                    self.core.log(&format!("seek to {to}: from the file"));
                    self.seek(to, mode);
                    self.start_kind = StartKind::FileNavigation;
                }
            }
            Msg::Audio(id) => self.switch_audio(id),
            Msg::Subtitle(id) => self.switch_subtitle(id),
            Msg::Stop => {}
            Msg::VideoReady { gen, pts } if gen == self.gen && self.scrubbing => {
                self.scrub_shown(pts)
            }
            Msg::VideoReady { gen, pts } if gen == self.gen => {
                self.video_ready = Some(pts);
                let ms = self.seek_at.elapsed().as_millis() as u32;
                self.core.log(&format!("picture at {pts} after {ms} ms"));
                let mut st = self.core.stats();
                if self.first_frame_done {
                    st.last_seek_ms = ms;
                } else {
                    st.startup_ms = ms;
                }
                drop(st);
                self.first_frame_done = true;
                self.core.emit(Event::FirstFrame);
            }
            Msg::AudioReady { gen } if gen == self.gen => {
                self.audio_ready = true;
                self.core.diag.audio_ready();
                let ms = self.seek_at.elapsed().as_millis();
                self.core.log(&format!("sound ready after {ms} ms"));
            }
            Msg::LaneEnded { kind, gen } if gen == self.gen => match kind {
                Kind::Video => self.video_ended = true,
                _ => self.audio_ended = true,
            },
            Msg::SeekCacheMiss { gen } if gen == self.gen => {
                self.start_kind = StartKind::CacheMiss;
            }
            // After in-buffer seeks the loader may still report under an older generation.
            Msg::LoaderEnded { gen } if gen >= self.stream => self.loader_ended = true,
            // While scrubbing every step starts the decoder again anyway.
            Msg::VideoStall { gen } if gen == self.gen && !self.scrubbing => self.stalled(),
            Msg::Repaired { kind, gen } if gen == self.gen && !self.scrubbing => {
                self.core
                    .log(&format!("{kind:?} decoder replaced: restarting here"));
                self.restart();
            }
            Msg::LoaderError { gen, error } if gen >= self.stream => {
                self.core
                    .log(&format!("loader stopped ({error}): playing what is loaded"));
                self.loader_dead = Some(error);
            }
            Msg::LoaderTrouble { gen, error } if gen >= self.stream => {
                self.core.log(&format!(
                    "network trouble ({error}): playing what is loaded"
                ));
                self.trouble.get_or_insert(error);
            }
            Msg::LoaderOk { gen } if gen >= self.stream => {
                self.trouble = None;
                self.show_trouble(false, self.late_shown);
            }
            Msg::LaneError { kind, gen, error } if gen == self.gen => match kind {
                Kind::Audio
                    if self.core.audio_passthrough.load(Ordering::Acquire)
                        && !self.passthrough_refused =>
                {
                    self.decode_instead(error)
                }
                Kind::Subtitle => self.core.emit(Event::Error {
                    kind: error.kind(),
                    message: format!("subtitles: {error}"),
                }),
                _ => self.fail(error),
            },
            // A lane that panicked is gone, whatever generation it was in.
            Msg::LaneCrashed { kind, error } => match kind {
                // Subtitles failing never stops the picture.
                Kind::Subtitle => self.core.emit(Event::Error {
                    kind: error.kind(),
                    message: format!("subtitles: {error}"),
                }),
                _ => self.fail(error),
            },
            Msg::LoaderCrashed(error) => self.fail(error),
            // The sound switch couldn't keep the picture: switch with a seek (the lane already
            // has, or will make, the new track's way to play).
            Msg::RereadFailed { gen } if gen >= self.stream => {
                self.core
                    .log("sound switch: the source can't send the sound alone; seeking");
                let at = self.position();
                self.seek(at, SeekMode::Exact);
            }
            _ => {} // a report from an older generation
        }
    }

    /// The decoder froze (seen on MediaTek after 4K seeks). The first time a flush is tried;
    /// after that, a new decoder; a few in a short while, and it is broken (the app falls back).
    fn stalled(&mut self) {
        let now = Instant::now();
        while self
            .stalls
            .front()
            .is_some_and(|t| now.duration_since(*t) > STALL_WINDOW)
        {
            self.stalls.pop_front();
        }
        self.stalls.push_back(now);
        if self.stalls.len() > MAX_STALL_RESTARTS {
            self.core.diag.fault("video_decoder");
            self.fail(Error::platform(
                "the video decoder stopped producing pictures",
            ));
            return;
        }
        if self.stalls.len() > 1 {
            self.core.replace_video.store(true, Ordering::Release);
        }
        self.restart();
    }

    /// Starts the pipeline again from where it is (after a repair): from the buffer when it
    /// can, so nothing is read again.
    fn restart(&mut self) {
        let at = self.position();
        if !self.seek_in_buffer(at, SeekMode::Exact) {
            self.seek(at, SeekMode::Exact);
        }
    }

    fn position(&self) -> Us {
        self.core.clock.now(self.core.now_ns())
    }

    /// A keyframe seek lands on the keyframe before the target. Skipping forward inside a long
    /// group of pictures (x264's default is over 10 s) that would be at or behind where we are:
    /// the skip would go nowhere, over and over. Those seeks go exact instead.
    fn mode_for(&self, to: Us, mode: SeekMode) -> SeekMode {
        let at = self.position();
        let i = self.keyframes.partition_point(|&k| k <= to);
        match (mode, i.checked_sub(1).map(|i| self.keyframes[i])) {
            (SeekMode::Keyframe, Some(kf)) if to > at && kf <= at => SeekMode::Exact,
            _ => mode,
        }
    }

    /// A ±skip from where the film is (a remote's tap): onto a keyframe near the target when
    /// there is one (`skip_target`), from the queues when they hold it, else from the file.
    fn skip(&mut self, delta: Us) {
        let at = self.position();
        let (to, mode) = skip_target(&self.keyframes, at, delta, self.info.duration);
        self.seek_at = Instant::now();
        self.rebuffers = 0;
        self.resumed_at = None;
        if self.seek_in_buffer(to, mode) {
            self.core
                .log(&format!("skip {delta} to {to} ({mode:?}): in the buffer"));
        } else {
            self.core
                .log(&format!("skip {delta} to {to} ({mode:?}): from the file"));
            self.seek(to, mode);
            self.start_kind = StartKind::FileNavigation;
        }
    }

    /// The TV turned the compressed sound down (or stopped taking it): decode it here, from
    /// where we are, rather than play on silent. Every track from now on is decoded here.
    fn decode_instead(&mut self, e: Error) {
        // Handled here: the output's fault is no cause of a later error.
        self.core.diag.clear_fault();
        self.passthrough_refused = true;
        let mut prefs = self.core.opts.prefs.clone();
        prefs.passthrough = false;
        let p = self.core.platform.as_ref();
        let track = self
            .roles
            .audio
            .and_then(|id| self.info.track(id))
            .filter(|t| select::playable(t, p, &prefs))
            .cloned();
        match track {
            Some(track) => {
                self.core
                    .log(&format!("passthrough failed ({e}): decoding instead"));
                *lock(&self.core.audio_next) = Some(AudioWant {
                    track,
                    passthrough: false,
                });
                self.restart();
            }
            // Nothing here can play it: fail, so the app hands the film to a player that can.
            None => self.fail(e),
        }
    }

    fn clamp(&self, to: Us) -> Us {
        clamp(to, self.info.duration)
    }

    /// One step of a drag: the keyframe at or before `to`, on screen, alone. The clock
    /// stands at `to`; the sound pauses at the first step and holds until the drag ends.
    fn scrub(&mut self, to: Us) {
        let to = self.clamp(to);
        let now = self.core.now_ns();
        let first = !self.scrubbing;
        if first {
            self.scrubbing = true;
            // Before the generation moves: the audio lane must not take it for a seek.
            self.core.scrubbing.store(true, Ordering::Release);
            self.stop_clock();
            self.scrub_mark = self.source_bytes();
            if self.phase == Phase::Ended {
                self.phase = Phase::Buffering;
                set_phase(&self.core, Phase::Buffering);
            }
        }
        self.target = to;
        self.core.clock.set(to, now);
        if !self.has_video() {
            return; // nothing to preview: letting go seeks
        }
        // Coalesce rapid scrub ticks while a preview frame is in flight so hardware decoders
        // aren't flushed before finishing the frame; dispatch the latest target once it lands.
        if !first && self.scrub_in_flight && self.scrub_at.elapsed() < Duration::from_millis(250) {
            self.pending_scrub = Some(to);
            return;
        }
        self.dispatch_scrub(to, first);
    }

    fn dispatch_scrub(&mut self, to: Us, first: bool) {
        self.pending_scrub = None;
        self.scrub_in_flight = true;
        self.gen += 1;
        let gen = self.gen;
        self.stream = gen;
        self.core.set_seek(SeekTarget {
            gen,
            to,
            mode: SeekMode::Keyframe,
            keyframe: None,
        });
        self.core.video.reset(gen);
        self.core.audio.reset(gen);
        self.core.subs.reset(gen);
        lock(&self.core.cues).seeked();
        self.core.gen.store(gen, Ordering::Release);
        if first {
            // The loader may be waiting on the network for the film as it played: not wanted
            // now. Later steps let the one in flight land (it's a picture to show) and the
            // loader takes the newest step after it.
            if let Some(src) = lock(&self.core.source).as_ref() {
                src.interrupt();
            }
        }
        self.loader.scrub(gen, to);
        self.scrub_at = Instant::now();
        self.video_ready = None;
        self.loader_ended = false;
        self.loader_dead = None;
        self.video_ended = false;
        self.started_at = None;
    }

    /// The preview of the current step is on screen.
    fn scrub_shown(&mut self, pts: Us) {
        self.scrub_in_flight = false;
        let ms = self.scrub_at.elapsed().as_millis() as u32;
        let bytes = self.source_bytes();
        let mut st = self.core.stats();
        st.scrub_frames += 1;
        st.last_scrub_ms = ms;
        st.max_scrub_ms = st.max_scrub_ms.max(ms);
        self.scrub_ms_sum += ms as u64;
        st.avg_scrub_ms = self.scrub_ms_sum as f32 / st.scrub_frames as f32;
        st.scrub_bytes += bytes.saturating_sub(self.scrub_mark);
        drop(st);
        self.scrub_mark = bytes;
        self.core
            .log(&format!("scrub: picture at {pts} after {ms} ms"));
        if let Some(next) = self.pending_scrub.take() {
            self.dispatch_scrub(next, false);
        }
    }

    fn source_bytes(&self) -> u64 {
        lock(&self.core.source)
            .as_ref()
            .map_or(0, |s| s.stats().bytes_in)
    }

    /// The drag is over (a seek follows, or just happened): the audio lane follows the
    /// generations again. Called after the new generation is out, so the lane's one flush
    /// is for it.
    fn end_scrub(&mut self) {
        self.scrub_in_flight = false;
        self.pending_scrub = None;
        if std::mem::take(&mut self.scrubbing) {
            self.core.scrubbing.store(false, Ordering::Release);
        }
    }

    /// A seek served from what is already loaded or kept: no file read, no network.
    /// False when the target is outside the queues (then `seek` goes to the file).
    fn seek_in_buffer(&mut self, to: Us, mode: SeekMode) -> bool {
        if !matches!(self.phase, Phase::Ready | Phase::Buffering) || !self.has_video() {
            return false;
        }
        let to = self.clamp(to);
        let old = self.gen;
        // The keyframe to decode from, and enough loaded past the target to play on.
        let Some(Some(kf)) = self.core.video.scan(old, |it| {
            it.filter(|p| p.key && p.pts <= to).map(|p| p.pts).last()
        }) else {
            return false;
        };
        let at = self.position();
        let mode = if mode == SeekMode::Keyframe && to > at && kf <= at {
            SeekMode::Exact // as in mode_for, for files without an index
        } else {
            mode
        };
        let loaded = self.core.video.last().unwrap_or(Us::ZERO);
        if loaded < to + Us::from_secs(1) && !self.loader_ended {
            return false;
        }
        let audio_from = if mode == SeekMode::Exact { to } else { kf };
        // Never play from inside an exact seek's thinned pre-roll (it would stutter): from
        // the file instead, whole.
        if !self.core.video.playable_from(audio_from) {
            return false;
        }
        let audio_start = |p: &shared::media::Packet| {
            p.pts + p.duration.unwrap_or(Us::ZERO) > audio_from || p.pts >= audio_from
        };
        if self.has_audio() {
            // The sound must cover the target from both sides, or the lanes would part ways.
            let covered = self
                .core
                .audio
                .scan(old, |it| {
                    let mut it = it.peekable();
                    it.peek().is_some_and(|p| p.pts <= audio_from) && it.any(audio_start)
                })
                .unwrap_or(false);
            if !covered {
                return false;
            }
        }
        let new = old + 1;
        if !self.core.video.rebase(old, new, |p| p.key && p.pts == kf) {
            return false;
        }
        // Checked just above under the same generation; false only if history was trimmed in
        // between: the file seek that follows resets every queue.
        if self.has_audio() && !self.core.audio.rebase(old, new, audio_start) {
            return false;
        }
        self.core.subs.rebase_or_end(old, new, |p| p.pts >= kf);
        lock(&self.core.cues).seeked();
        self.gen = new;
        let now = self.core.now_ns();
        self.core.audio_run.store(false, Ordering::Release);
        self.core.clock.set(to, now);
        self.core.set_seek(SeekTarget {
            gen: new,
            to,
            mode,
            keyframe: Some(kf),
        });
        self.core.gen.store(new, Ordering::Release);
        self.end_scrub();
        self.loader.regen(new);
        self.target = to;
        self.mode = mode;
        self.start_kind = StartKind::Normal;
        self.rebuffering = false;
        self.video_ready = None;
        self.audio_ready = !self.has_audio();
        self.audio_absent = false;
        self.audio_switching = false;
        self.video_ended = false;
        self.audio_ended = false;
        self.started_at = None;
        self.enter(Phase::Buffering);
        true
    }

    /// The one way the pipeline restarts from the file.
    fn seek(&mut self, to: Us, mode: SeekMode) {
        self.seek_from(to, mode, None)
    }

    /// `seek`, or with `primed` the seek a head start already made (its packets go straight to
    /// the queues and the loader reads on from there).
    fn seek_from(&mut self, to: Us, mode: SeekMode, primed: Option<Primed>) {
        let to = self.clamp(to);
        self.gen += 1;
        let gen = self.gen;
        self.stream = gen;
        let now = self.core.now_ns();
        self.core.audio_run.store(false, Ordering::Release);
        self.core.clock.set(to, now);
        self.core.set_seek(SeekTarget {
            gen,
            to,
            mode,
            keyframe: None,
        });
        self.core.video.reset(gen);
        self.core.audio.reset(gen);
        self.core.subs.reset(gen);
        lock(&self.core.cues).seeked();
        self.core.gen.store(gen, Ordering::Release);
        self.end_scrub();
        match primed {
            Some(p) => self.loader.primed(gen, to, p),
            None => {
                // A read for the old place may be waiting on the network: not wanted now.
                if let Some(src) = lock(&self.core.source).as_ref() {
                    src.interrupt();
                }
                self.loader.seek(gen, to, mode == SeekMode::Exact);
            }
        }
        // The loader tries the file again: it may be back.
        self.loader_dead = None;
        self.target = to;
        self.mode = mode;
        self.start_kind = StartKind::Normal;
        self.rebuffering = false;
        self.video_ready = None;
        self.audio_ready = !self.has_audio();
        self.audio_absent = false;
        self.audio_switching = false;
        self.loader_ended = false;
        self.video_ended = false;
        self.audio_ended = false;
        self.started_at = None;
        self.enter(Phase::Buffering);
    }

    fn enter(&mut self, p: Phase) {
        if p == Phase::Buffering {
            self.dry_since = Instant::now();
            self.coming = None;
        } else {
            self.show_trouble(self.trouble_shown, false);
        }
        self.phase = p;
        set_phase(&self.core, p);
    }

    fn start_clock(&mut self) {
        let now = self.core.now_ns();
        self.core
            .clock
            .start(now, self.has_audio() && !self.audio_absent);
        self.core.audio_run.store(true, Ordering::Release);
        self.started_at = Some(Instant::now());
    }

    fn stop_clock(&mut self) {
        self.core.audio_run.store(false, Ordering::Release);
        self.core.clock.stop(self.core.now_ns());
        self.started_at = None;
    }

    /// Where playing goes on from. A seek to a keyframe starts on the picture it landed on.
    fn start_at(&self) -> Us {
        let starting = self.phase == Phase::Buffering && !self.rebuffering;
        let landed = self
            .video_ready
            .filter(|_| starting && self.mode == SeekMode::Keyframe);
        landed.unwrap_or_else(|| self.position())
    }

    /// Film is coming clearly faster than it plays.
    fn comes_fast(&mut self) -> bool {
        let ahead = self.ahead();
        if ahead <= Us::ZERO {
            return false;
        }
        let (since, had) = *self.coming.get_or_insert((Instant::now(), ahead));
        let took = since.elapsed();
        took >= FAST_SEEN && (ahead - had).0 as f64 / 1e6 >= took.as_secs_f64() * FAST_ENOUGH
    }

    fn show_trouble(&mut self, trouble: bool, film_late: bool) {
        if (self.trouble_shown, self.late_shown) != (trouble, film_late) {
            (self.trouble_shown, self.late_shown) = (trouble, film_late);
            self.tell_network();
        }
    }

    fn tell_network(&self) {
        self.core.emit(Event::Network {
            trouble: self.trouble_shown,
            film_late: self.late_shown,
            saved_until: self.outage_shown,
        });
    }

    fn ahead(&self) -> Us {
        let audio_active = self.has_audio()
            && !self.audio_absent
            && !self.audio_ended
            && !self.loader_ended
            && !self.audio_switching;
        ahead_us(
            self.start_at(),
            self.has_video().then(|| self.core.video.last()),
            audio_active,
            self.core.audio.last(),
        )
    }

    /// Tells whoever sends the film what is on screen, so that they know what is urgent.
    fn tell_viewer(&mut self) {
        let moving = self.core.clock.running();
        let known = |(when, moved): (Instant, bool)| moved == moving && when.elapsed() < TELL_EVERY;
        if self.scrubbing || self.phase == Phase::Opening || self.told_viewer.is_some_and(known) {
            return;
        }
        self.told_viewer = Some((Instant::now(), moving));
        let at = self.position();
        let src = lock(&self.core.source).clone();
        if let Some(src) = src {
            src.viewer_at(at, moving);
            let outage = src.outage();
            if self.outage_shown != outage {
                self.outage_shown = outage;
                self.tell_network();
            }
        }
    }

    fn tick(&mut self) {
        self.tell_viewer();
        // While scrubbing nothing runs dry or ends: the app is choosing where to be.
        if self.phase == Phase::Failed {
            return;
        }
        if self.audio_switching
            && (self.loader_ended
                || self.audio_ended
                || self
                    .core
                    .audio
                    .last()
                    .is_some_and(|l| l - self.position() >= UNDERRUN))
        {
            self.audio_switching = false;
        }
        if self.scrubbing {
            if self.scrub_in_flight && self.scrub_at.elapsed() >= Duration::from_millis(250) {
                self.scrub_in_flight = false;
                if let Some(next) = self.pending_scrub.take() {
                    self.dispatch_scrub(next, false);
                }
            }
            return;
        }
        let playing = self.core.playing.load(Ordering::Relaxed);
        match self.phase {
            Phase::Buffering => {
                self.check_sound_here();
                // A lane that ended without a frame past the target (a seek into the last
                // moments) has nothing to wait for.
                let video = !self.has_video() || self.video_ready.is_some() || self.video_ended;
                let lanes = video && (self.audio_ready || self.audio_ended);
                let need = if self.rebuffering {
                    rebuffer_need(
                        self.rebuffers,
                        self.core.opts.resume_after,
                        self.core.opts.buffer_ahead,
                    )
                } else {
                    let need = start_need(&self.core.opts, self.start_kind, self.seek_at.elapsed());
                    if need > FAST_START && self.comes_fast() {
                        FAST_START
                    } else {
                        need
                    }
                };
                // A full byte budget also counts: the loader won't read more until playing
                // takes some (a high-bitrate scene can fill it short of `need`).
                let enough = self.loader_ended
                    || self.loader_dead.is_some()
                    || self.ahead() >= need
                    || self.core.buffer_full();
                if !(lanes && enough) {
                    self.waiting();
                } else {
                    if !self.rebuffering && self.mode == SeekMode::Keyframe {
                        // Start exactly on the picture the seek landed on.
                        let at = self.start_at();
                        self.core.clock.set(at, self.core.now_ns());
                    }
                    self.core.log(&format!(
                        "ready after {} ms, {} ms loaded ahead",
                        self.seek_at.elapsed().as_millis(),
                        self.ahead().0 / 1000
                    ));
                    if self.rebuffering {
                        self.resumed_at = Some(Instant::now());
                    }
                    self.rebuffering = false;
                    self.enter(Phase::Ready);
                    if playing {
                        self.start_clock();
                    }
                }
            }
            Phase::Ready => {
                if let Some(t) = self.started_at {
                    if self.core.clock.mode() == super::clock::Mode::AwaitingAudio
                        && t.elapsed() > AUDIO_START_GRACE
                    {
                        self.core
                            .log("no word from the audio hardware: running on system time");
                        self.core.clock.force_run(self.core.now_ns());
                    }
                }
                let video_done = !self.has_video() || self.video_ended;
                let audio_done = !self.has_audio() || self.audio_ended;
                if self.loader_ended && video_done && audio_done {
                    self.stop_clock();
                    self.enter(Phase::Ended);
                } else if playing && self.loader_dead.is_some() && self.ahead() <= Us::ZERO {
                    // Played out all there was; no more will come.
                    let e = self.loader_dead.take().unwrap();
                    self.fail(e);
                } else if playing
                    && !self.loader_ended
                    && self.loader_dead.is_none()
                    && self.ahead() < UNDERRUN
                {
                    self.stop_clock();
                    if self
                        .resumed_at
                        .is_none_or(|t| t.elapsed() >= REBUFFER_WINDOW)
                    {
                        self.rebuffers = 0;
                    }
                    self.rebuffers += 1;
                    self.rebuffering = true;
                    self.seek_at = Instant::now(); // for the log: time spent waiting
                    self.core.log("ran dry: waiting for the network");
                    self.enter(Phase::Buffering);
                }
            }
            _ => {}
        }
    }

    /// After a seek from the file, the picture loaded well past the target with not one
    /// packet of sound: the sound track doesn't cover this part (it ended, or starts later).
    /// Waiting for it would wait for the end of the file.
    fn check_sound_here(&mut self) {
        if self.audio_ready || !self.has_audio() || self.core.audio.last().is_some() {
            return;
        }
        let lead = Us::from_secs(2).min(Us(self.core.opts.buffer_ahead.0 / 2));
        let far = self.loader_ended
            || self.core.buffer_full()
            || self
                .core
                .video
                .last()
                .is_some_and(|l| l >= self.target + lead);
        if far {
            self.core.log("no sound here: playing the picture alone");
            self.audio_absent = true;
            self.audio_ready = true;
        }
    }

    /// Buffering and not ready yet: tells the app when the network is to blame, and gives up
    /// when nothing more is coming.
    fn waiting(&mut self) {
        let dry = self.dry_since.elapsed();
        if self.loader_dead.is_some() && dry > DEAD_WAIT {
            let e = self.loader_dead.take().unwrap();
            self.fail(e);
        } else if self.trouble.is_some() {
            self.show_trouble(true, false);
            if dry > GIVE_UP {
                let e = self.trouble.take().unwrap();
                self.fail(e);
            }
        } else {
            let late = lock(&self.core.source)
                .as_ref()
                .is_some_and(|s| s.waits_upstream());
            self.show_trouble(self.trouble_shown, late);
        }
    }

    fn fail(&mut self, e: Error) {
        if self.phase == Phase::Failed {
            return;
        }
        self.stop_clock();
        self.core.emit(Event::Error {
            kind: e.kind(),
            message: e.to_string(),
        });
        self.enter(Phase::Failed);
    }

    fn switch_audio(&mut self, id: shared::media::TrackId) {
        let Some(t) = self.info.track(id).filter(|t| t.kind == Kind::Audio) else {
            return;
        };
        if self.roles.audio == Some(id) {
            return;
        }
        let mut prefs = self.core.opts.prefs.clone();
        prefs.passthrough &= !self.passthrough_refused;
        // No lane to play it (the file had no sound at first), or no way to play this one
        // here: checked without making anything.
        let problem = if self.roles.audio.is_none() {
            Some(Error::unsupported("sound can't be played in this session"))
        } else if !select::playable(t, self.core.platform.as_ref(), &prefs) {
            Some(Error::unsupported(format!(
                "no way to play {} audio here",
                t.codec.label()
            )))
        } else {
            None
        };
        if let Some(e) = problem {
            self.core.emit(Event::Error {
                kind: e.kind(),
                message: e.to_string(),
            });
            return;
        }
        // The lane builds it, after letting go of the old one.
        *lock(&self.core.audio_next) = Some(AudioWant {
            track: t.clone(),
            passthrough: prefs.passthrough,
        });
        self.roles.audio = Some(id);
        let at = self.position();
        if self.seamless_switch() {
            // The picture, its decoder and the clock go on. Only the sound starts again: the
            // source sends the new track alone from here, then the stream on from where it
            // was read; the lane joins it to the clock to the sample.
            self.core.audio.switch(id);
            self.audio_ended = false;
            self.audio_switching = true;
            self.core.audio_switch.fetch_add(1, Ordering::AcqRel);
            self.loader.reread(at, self.roles);
            self.core.stats().seamless_audio_switches += 1;
            self.core.log(&format!(
                "sound switch to track {id} at {at}: the picture plays on"
            ));
        } else {
            self.loader.roles(self.roles);
            self.seek(at, SeekMode::Exact);
        }
        self.core.emit(Event::TracksChanged {
            audio: self.roles.audio,
            subtitle: self.roles.subtitle,
        });
    }

    /// Whether a sound switch can leave the picture as it is: the source can send the new sound
    /// alone, and the film is playing (or paused) with its stream going, not seeking, scrubbing
    /// or failing.
    fn seamless_switch(&self) -> bool {
        self.can_reread
            && self.phase == Phase::Ready
            && !self.scrubbing
            && self.has_video()
            && self.loader_dead.is_none()
    }

    fn switch_subtitle(&mut self, id: Option<shared::media::TrackId>) {
        if self.roles.subtitle == id {
            return;
        }
        if let Some(i) = id {
            if !self
                .info
                .track(i)
                .is_some_and(|t| t.kind == Kind::Subtitle && crate::subtitles::supported(&t.codec))
            {
                return;
            }
        }
        // Every subtitle track is loaded all along, so the lane switches on its own: it decodes
        // the new track's recent packets (to find the line on screen now) and carries on.
        self.roles.subtitle = id;
        lock(&self.core.cues).reset(id);
        self.core.emit(Event::TracksChanged {
            audio: self.roles.audio,
            subtitle: id,
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(x: f64) -> Us {
        Us((x * 1e6) as i64)
    }

    #[test]
    fn skips_snap_to_a_keyframe_in_the_window() {
        // Keyframes every 4 s.
        let kfs: Vec<Us> = (0..100).map(|i| s(i as f64 * 4.0)).collect();
        let dur = Some(s(400.0));
        // +10 s from 101 s: target 111, window [107, 115]: 108 and 112 qualify, 112 is closer.
        assert_eq!(
            skip_target(&kfs, s(101.0), s(10.0), dur),
            (s(112.0), SeekMode::Keyframe)
        );
        // -10 s from 101 s: target 91, window [87, 96]: 88 and 92, 92 is closer.
        assert_eq!(
            skip_target(&kfs, s(101.0), s(-10.0), dur),
            (s(92.0), SeekMode::Keyframe)
        );
        // -10 s from a keyframe (100 s, never itself): 88 and 92 are as close to 90, and
        // the shorter jump wins.
        assert_eq!(
            skip_target(&kfs, s(100.0), s(-10.0), dur),
            (s(92.0), SeekMode::Keyframe)
        );
        // A longer skip scales its window.
        assert_eq!(
            skip_target(&kfs, s(100.0), s(30.0), dur),
            (s(128.0), SeekMode::Keyframe)
        );
    }

    #[test]
    fn a_long_group_of_pictures_falls_back_to_exact() {
        // A 16 s group of pictures: nothing in [+6, +14] or [-14, -5].
        let kfs = vec![s(0.0), s(16.0), s(32.0), s(48.0)];
        let dur = Some(s(60.0));
        // From 17 s: +10 has no keyframe in [23, 31]; the one before the target (16) would
        // be a skip back. Exact instead.
        assert_eq!(
            skip_target(&kfs, s(17.0), s(10.0), dur),
            (s(27.0), SeekMode::Exact)
        );
        // From 47 s: -10 has none in [33, 42] (the one at 32 would be 15 s back).
        assert_eq!(
            skip_target(&kfs, s(47.0), s(-10.0), dur),
            (s(37.0), SeekMode::Exact)
        );
        // No index at all.
        assert_eq!(
            skip_target(&[], s(40.0), s(10.0), dur),
            (s(50.0), SeekMode::Exact)
        );
    }

    #[test]
    fn skips_stay_inside_the_film() {
        let kfs: Vec<Us> = (0..20).map(|i| s(i as f64 * 2.0)).collect();
        let dur = Some(s(39.0));
        // Near the start: back past 0 lands exactly at 0 (no keyframe in [-11, -2]).
        assert_eq!(
            skip_target(&kfs, s(3.0), s(-10.0), dur),
            (s(0.0), SeekMode::Exact)
        );
        // From 8 s: the keyframe at 0 is in [-6, 3], the closest to -2.
        assert_eq!(
            skip_target(&kfs, s(8.0), s(-10.0), dur),
            (s(0.0), SeekMode::Keyframe)
        );
        // Near the end: keyframes past duration - 0.5 s don't count; the exact target is
        // clamped.
        let (to, mode) = skip_target(&kfs, s(37.0), s(10.0), dur);
        assert_eq!((to, mode), (s(38.5), SeekMode::Exact));
    }

    #[test]
    fn confirmed_misses_and_slow_file_navigation_build_a_recovery_reserve() {
        let mut opts = Options::default();
        let slow = Duration::from_millis(500);
        assert_eq!(
            start_need(&opts, StartKind::CacheMiss, Duration::ZERO),
            opts.resume_after
        );
        assert_eq!(start_need(&opts, StartKind::Normal, slow), opts.start_after);
        assert_eq!(
            start_need(&opts, StartKind::FileNavigation, Duration::from_millis(499)),
            opts.start_after
        );
        assert_eq!(
            start_need(&opts, StartKind::FileNavigation, slow),
            opts.resume_after
        );
        opts.buffer_ahead = Us::from_secs(2);
        assert_eq!(
            start_need(&opts, StartKind::FileNavigation, slow),
            Us::from_secs(1)
        );
        opts.buffer_ahead = Us::from_secs(1);
        assert_eq!(
            start_need(&opts, StartKind::FileNavigation, slow),
            opts.start_after
        );
    }

    #[test]
    fn rebuffering_again_soon_waits_for_more() {
        let (resume, ahead) = (Us::from_ms(2500), Us::from_secs(40));
        assert_eq!(rebuffer_need(1, resume, ahead), resume);
        assert_eq!(rebuffer_need(2, resume, ahead), Us::from_secs(6));
        assert_eq!(rebuffer_need(3, resume, ahead), Us::from_secs(12));
        assert_eq!(rebuffer_need(9, resume, ahead), Us::from_secs(12));
        // Never past half the buffer, never below the first wait.
        assert_eq!(
            rebuffer_need(3, resume, Us::from_secs(10)),
            Us::from_secs(5)
        );
        assert_eq!(rebuffer_need(3, resume, Us::from_secs(2)), resume);
    }

    #[test]
    fn ahead_tracks_the_shorter_of_video_and_active_audio() {
        let pos = s(10.0);
        // Active audio running lower than video is reported so rebuffering starts in time.
        assert_eq!(
            ahead_us(pos, Some(Some(s(15.0))), true, Some(s(10.3))),
            Us::from_ms(300)
        );
        assert!(ahead_us(pos, Some(Some(s(15.0))), true, Some(s(10.3))) < UNDERRUN);
        // Active audio empty yields 0 even when video is well buffered.
        assert_eq!(ahead_us(pos, Some(Some(s(15.0))), true, None), Us::ZERO);
        // Inactive audio (absent, ended, loader ended, or switching) falls back to video.
        assert_eq!(
            ahead_us(pos, Some(Some(s(15.0))), false, Some(s(10.1))),
            Us::from_secs(5)
        );
        // Audio-only film still reports remaining audio after loader_ended.
        assert_eq!(ahead_us(pos, None, false, Some(s(12.0))), Us::from_secs(2));
    }
}
