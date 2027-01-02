//! The control thread: opens the file, starts the other threads, and runs the state machine.
//!
//! Phases: Opening → Buffering → Ready ⇄ Buffering … → Ended (or Failed). Within Ready the
//! clock runs only while the app wants to play. Every seek, track change and recovery goes
//! through `seek`, so there is exactly one way the pipeline restarts.
//!
//! Scrubbing sits beside that: while the app drags, each step is a generation of its own
//! that loads one keyframe and nothing else (`scrub`), the clock stands still and the sound
//! holds; letting go is a seek like any other.
//!
//! Here: the thread's loop and what it does with each message. `open` makes a session, `seek`
//! goes to another place, `tick` watches time go by, `tracks` changes sound and subtitles.

use super::head_start::HeadStart;
use super::loader::{LoaderControl, Roles};
use super::state::{lock, Core, Msg};
use super::{Event, Phase, SeekMode};
use shared::container::ScrubHints;
use shared::error::Error;
use shared::media::{Kind, MediaInfo};
use shared::time::Us;
use std::collections::VecDeque;
use std::sync::atomic::Ordering;
use std::sync::mpsc::{Receiver, RecvTimeoutError};
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

mod open;
mod seek;
mod tick;
mod tracks;

pub(super) use open::{film_info, pick_tracks};
use open::{open, prepared};
pub(super) use seek::clamp;

#[derive(Clone, Copy, PartialEq, Eq)]
enum StartKind {
    Normal,
    FileNavigation,
    CacheMiss,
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
    /// The app was told of network trouble, that the film is late at the server, and that it is
    /// too heavy for the network.
    trouble_shown: bool,
    late_shown: bool,
    heavy_shown: bool,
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
            core.emit(Event::from(&e));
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
                let mode = self.mode_for(to, mode);
                self.go("seek", to, mode);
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
                self.core.report.audio_ready();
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
            self.core.report.fault(Some("video_decoder"));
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

    fn fail(&mut self, e: Error) {
        if self.phase == Phase::Failed {
            return;
        }
        self.stop_clock();
        self.core.emit(Event::from(&e));
        self.enter(Phase::Failed);
    }
}
